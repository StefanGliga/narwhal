//! One owner for chat mutations, runtime state and delivery acknowledgements.
//! Runtime and MCP tasks never wait for each other to finish a turn.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::PathBuf,
};

use anyhow::{Context, Result, ensure};
use tokio::task::JoinHandle;
use tokio_stream::{StreamExt, StreamMap, StreamNotifyClose, wrappers::UnboundedReceiverStream};

use crate::{
    chat::{Channel, Chat, Handle, MessageId, Outcome, Presence},
    config::{Agent, Backend, Permissions, Policy},
    mcp::Change,
    question::{Delivery as QuestionDelivery, PendingQuestion, QuestionId, Reply, ToolReply},
    runtime::{Delivery, Event, Input, Launch, Request, RequestId, Runtime, Usage},
    store::{Disconnect, Image, Posted, Store},
};

pub struct Session {
    store: Store,
    executable: PathBuf,
    policy: Policy,
    agents: BTreeMap<Handle, LiveAgent>,
    streams: StreamMap<Handle, StreamNotifyClose<UnboundedReceiverStream<Event>>>,
    requests: VecDeque<(Handle, Request)>,
    questions: BTreeMap<QuestionId, PendingQuestion>,
    retiring: Vec<JoinHandle<()>>,
}

pub struct LiveAgent {
    runtime: Runtime,
    pub permissions: Permissions,
    needs_introduction: bool,
    pub status: Status,
    pub models: Vec<String>,
    pub usage: Usage,
    pub streaming: Option<(&'static str, String)>,
    pub uncertain: Vec<MessageId>,
}

#[derive(Debug)]
pub enum Status {
    Connecting,
    Online {
        native_id: String,
        work: Work,
        steering: bool,
    },
    Offline(String),
}

#[derive(Debug)]
pub enum Work {
    Accepting(BTreeSet<MessageId>),
    Stopping(BTreeSet<MessageId>),
}

impl Status {
    pub fn presence(&self) -> Presence {
        match self {
            Self::Connecting => Presence::Connecting,
            Self::Online {
                work: Work::Stopping(_),
                ..
            } => Presence::Stopping,
            Self::Online {
                work: Work::Accepting(ids),
                ..
            } if ids.is_empty() => Presence::Idle,
            Self::Online { .. } => Presence::Working,
            Self::Offline(_) => Presence::Offline,
        }
    }

    pub fn idle(&self) -> bool {
        self.presence() == Presence::Idle
    }

    pub fn busy(&self) -> bool {
        matches!(self.presence(), Presence::Working | Presence::Stopping)
    }

    fn finished(&mut self, id: MessageId) {
        if let Self::Online { work, .. } = self {
            let (Work::Accepting(ids) | Work::Stopping(ids)) = work;
            ids.remove(&id);
            if ids.is_empty() {
                *work = Work::Accepting(BTreeSet::new());
            }
        }
    }
}

pub enum Update {
    Posted(Chat, MessageId),
    Created(Channel),
    Spawned(Handle),
    Dismissed(Handle),
    Agent(Handle),
    Streaming(Handle),
    Attention(Handle, String),
}

impl Session {
    pub fn open(store: Store, executable: PathBuf, policy: Policy) -> Result<Self> {
        let names: Vec<_> = store.directory().agents.keys().cloned().collect();
        let mut session = Self {
            store,
            executable,
            policy,
            agents: BTreeMap::new(),
            streams: StreamMap::new(),
            requests: VecDeque::new(),
            questions: BTreeMap::new(),
            retiring: Vec::new(),
        };
        for name in names {
            session.start(&name)?;
        }
        Ok(session)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }
    pub fn policy(&self) -> &Policy {
        &self.policy
    }
    pub fn agents(&self) -> &BTreeMap<Handle, LiveAgent> {
        &self.agents
    }
    pub fn requests(&self) -> &VecDeque<(Handle, Request)> {
        &self.requests
    }

    pub fn questions(&self) -> &BTreeMap<QuestionId, PendingQuestion> {
        &self.questions
    }

    pub fn answer_question(&mut self, id: QuestionId, reply: Reply) -> Result<Chat> {
        let std::collections::btree_map::Entry::Occupied(entry) = self.questions.entry(id) else {
            anyhow::bail!("question already closed")
        };
        let inquiry = entry.get();
        let response = inquiry.resolve(reply)?;
        let chat = self.store.answer(inquiry, &response)?;
        let inquiry = entry.remove();
        match inquiry.delivery {
            QuestionDelivery::Tool(waiter) => waiter
                .send(ToolReply {
                    question_id: id,
                    from: self.store.directory().human.clone(),
                    response,
                })
                .map_err(|_| anyhow::anyhow!("answer saved but the waiting tool disconnected"))?,
            QuestionDelivery::DirectMessage => self.deliver_pending(&inquiry.agent)?,
        }
        Ok(chat)
    }

    fn close_waiting_questions(&mut self, name: &Handle) {
        self.questions
            .retain(|_, q| q.agent != *name || !q.blocking());
    }

    pub fn request(&self, who: &Handle, id: &RequestId) -> Option<&Request> {
        self.requests
            .iter()
            .find_map(|(owner, request)| (owner == who && request.id == *id).then_some(request))
    }

    /// A decision belongs to the exact provider request the user reviewed.
    /// Different agents can reuse the same JSON-RPC identifier.
    pub fn respond(
        &mut self,
        who: &Handle,
        id: &RequestId,
        answer: impl FnOnce(&Request) -> Result<()>,
    ) -> Result<()> {
        let request = self.request(who, id).context("request expired")?;
        answer(request)?;
        self.requests
            .retain(|(owner, req)| owner != who || req.id != *id);
        Ok(())
    }

    fn start(&mut self, name: &Handle) -> Result<()> {
        let directory = self.store.directory();
        let agent = directory
            .agents
            .get(name)
            .context("agent not attached")?
            .clone();
        let native = self.store.native(name)?;
        let needs_introduction = !native.introduced;
        let uncertain = self.store.uncertain(name)?;
        // An agent-selected alias must never change the template's access.
        let permission_key = directory
            .delegations
            .get(name)
            .map_or(name, |d| &d.template);
        let permissions = self.policy.for_agent(permission_key);
        for question in self.store.pending_questions(name)? {
            self.questions.insert(question.id, question);
        }
        let custom = self.policy.custom(&agent.backend);
        let (runtime, stream) = Runtime::start(Launch {
            custom: custom.cloned(),
            permissions,
            agent,
            native,
            workspace: self.store.workspace.clone(),
            executable: self.executable.clone(),
        });
        self.agents.insert(
            name.clone(),
            LiveAgent {
                runtime,
                permissions,
                needs_introduction,
                uncertain,
                status: Status::Connecting,
                models: Vec::new(),
                usage: Usage::default(),
                streaming: None,
            },
        );
        self.streams
            .insert(name.clone(), StreamNotifyClose::new(stream));
        Ok(())
    }

    fn retire(&mut self, name: &Handle) -> Result<()> {
        self.flush(name)?;
        self.streams.remove(name);
        self.requests.retain(|(agent, _)| agent != name);
        self.questions.retain(|_, q| q.agent != *name);
        let agent = self.agents.remove(name).context("agent not attached")?;
        self.retiring.retain(|task| !task.is_finished());
        self.retiring.push(agent.runtime.stop());
        Ok(())
    }

    fn check_idle(&self, name: &Handle) -> Result<()> {
        let agent = self.agents.get(name).context("unknown agent")?;
        ensure!(!agent.status.busy(), "interrupt {name} first");
        Ok(())
    }

    pub fn restart(&mut self, name: &Handle) -> Result<()> {
        let agent = self.agents.get(name).context("unknown agent")?;
        if let Status::Online {
            work: Work::Accepting(ids),
            ..
        } = &agent.status
        {
            ensure!(ids.is_empty(), "interrupt {name} first");
        }
        self.retire(name)?;
        self.start(name)
    }

    pub fn fresh_context(&mut self, name: &Handle) -> Result<()> {
        self.check_idle(name)?;
        self.store.fresh_context(name)?;
        self.retire(name)?;
        self.start(name)
    }

    pub fn set_model(
        &mut self,
        name: &Handle,
        model: String,
        effort: Option<String>,
    ) -> Result<()> {
        self.check_idle(name)?;
        self.store.set_model(name, model, effort)?;
        self.retire(name)?;
        self.start(name)
    }

    pub fn add(&mut self, agent: Agent) -> Result<()> {
        let name = agent.name.clone();
        ensure!(
            self.policy.backends().any(|b| b == &agent.backend),
            "unknown harness {}",
            agent.backend.id()
        );
        self.store.add_agent(agent)?;
        self.start(&name)
    }

    pub fn attach(&mut self, name: &Handle) -> Result<()> {
        self.store.attach(name)?;
        self.start(name)
    }

    pub fn detach(&mut self, name: &Handle) -> Result<()> {
        self.check_idle(name)?;
        self.store.detach(name)?;
        self.retire(name)
    }

    pub fn create_group(&mut self, channel: Channel, members: BTreeSet<Handle>) -> Result<()> {
        self.store
            .create_group(&self.store.directory().human.clone(), channel, members)
    }

    pub fn post(&mut self, chat: &Chat, body: &str, images: &[Image]) -> Result<MessageId> {
        let sender = self.store.directory().human.clone();
        let posted = self.store.post(&sender, chat, body, images)?;
        self.wake(&posted)?;
        Ok(posted.id)
    }

    fn wake(&mut self, posted: &Posted) -> Result<()> {
        for recipient in &posted.recipients {
            self.deliver_pending(recipient)?;
        }
        Ok(())
    }

    fn deliver_pending(&mut self, name: &Handle) -> Result<()> {
        let agent = self.agents.get_mut(name).context("agent not attached")?;
        let Status::Online {
            native_id,
            steering,
            work: Work::Accepting(active),
        } = &mut agent.status
        else {
            return Ok(());
        };
        for message in self.store.pending(name)? {
            if !*steering && !active.is_empty() {
                break;
            }
            let id = message.id;
            // Workers can join between launch and the first incoming message.
            let introduction = agent.needs_introduction.then(|| {
                let directory = self.store.directory();
                directory.introduction(&directory.agents[name], &self.policy)
            });
            let text = message.input(introduction.as_deref())?;
            let images = self.store.images(id)?;
            self.store.dispatch(name, id, native_id)?;
            if agent
                .runtime
                .commands
                .send(Input::Deliver(Delivery { id, text, images }))
                .is_err()
            {
                // The closed event stream will mark this delivery uncertain
                // and report the disconnect to the parent exactly once.
                break;
            }
            agent.needs_introduction = false;
            active.insert(id);
            self.store.record(
                name,
                "Incoming",
                &format!(
                    "#{}  {} → {}\n{}",
                    id.0, message.from, message.to, message.message
                ),
            )?;
        }
        Ok(())
    }

    pub fn retry(&mut self, name: &Handle, id: MessageId) -> Result<()> {
        let agent = self.agents.get_mut(name).context("agent not attached")?;
        self.store.retry(name, id)?;
        agent.uncertain.retain(|message| *message != id);
        if matches!(agent.status, Status::Offline(_)) {
            self.restart(name)
        } else {
            self.deliver_pending(name)
        }
    }

    pub fn interrupt(&mut self, name: &Handle) -> Result<()> {
        let agent = self.agents.get_mut(name).context("agent not attached")?;
        self.store.interrupt(name)?;
        if let Status::Online { work, .. } = &mut agent.status
            && let Work::Accepting(ids) = work
            && !ids.is_empty()
        {
            let _ = agent.runtime.commands.send(Input::Interrupt);
            *work = Work::Stopping(std::mem::take(ids));
        }
        self.requests.retain(|(who, request)| {
            if who == name {
                let _ = request.deny();
                false
            } else {
                true
            }
        });
        self.close_waiting_questions(name);
        Ok(())
    }

    pub fn stop_all(&mut self) -> Result<()> {
        for name in self.agents.keys().cloned().collect::<Vec<_>>() {
            self.interrupt(&name)?;
        }
        Ok(())
    }

    pub async fn shutdown(mut self) -> Result<()> {
        for name in self.agents.keys().cloned().collect::<Vec<_>>() {
            self.store.disconnected(&name, Disconnect::Shutdown)?;
            self.retire(&name)?;
        }
        for task in self.retiring {
            task.await?;
        }
        Ok(())
    }

    fn flush(&mut self, name: &Handle) -> Result<()> {
        if let Some((label, body)) = self.agents.get_mut(name).and_then(|a| a.streaming.take()) {
            self.store.record(name, label, &body)?;
        }
        Ok(())
    }

    pub async fn next_update(&mut self) -> Result<Update> {
        loop {
            let Some((name, event)) = self.streams.next().await else {
                return std::future::pending().await;
            };
            let event = match event {
                Some(event) => event,
                None if matches!(self.agents[&name].status, Status::Offline(_)) => continue,
                None => Event::Offline("agent task ended".into()),
            };
            return self.apply(name, event);
        }
    }

    fn apply(&mut self, name: Handle, event: Event) -> Result<Update> {
        if !matches!(event, Event::Delta(..) | Event::Usage(_)) {
            self.flush(&name)?;
        }
        match event {
            Event::Ask(call) => {
                if matches!(
                    self.agents[&name].status,
                    Status::Online {
                        work: Work::Accepting(_),
                        ..
                    }
                ) && let Some(question) = call.register(&name, &mut self.store)
                {
                    let id = question.id;
                    let chat = Chat::direct(name, self.store.directory().human.clone())?;
                    self.questions.insert(id, question);
                    return Ok(Update::Posted(chat, id.0));
                }
            }
            Event::QuestionClosed(id) => {
                if self
                    .questions
                    .get(&id)
                    .is_some_and(|q| q.agent == name && q.blocking())
                {
                    self.questions.remove(&id);
                }
            }
            Event::Tool(call) => match call.resolve(&name, &mut self.store, &self.policy, |who| {
                self.agents.get(who).map(|agent| agent.status.presence())
            }) {
                Some(Change::Spawned(worker)) => {
                    self.start(&worker)?;
                    return Ok(Update::Spawned(worker));
                }
                Some(Change::Dismissed(worker)) => {
                    self.retire(&worker)?;
                    return Ok(Update::Dismissed(worker));
                }
                Some(Change::Posted(chat, posted)) => {
                    self.wake(&posted)?;
                    return Ok(Update::Posted(chat, posted.id));
                }
                Some(Change::Created(channel)) => return Ok(Update::Created(channel)),
                None => {}
            },
            Event::Online {
                native_id,
                models,
                steering,
            } => {
                let agent = self.agents.get_mut(&name).context("missing agent")?;
                agent.status = Status::Online {
                    steering,
                    native_id,
                    work: Work::Accepting(BTreeSet::new()),
                };
                agent.models = models;
                self.deliver_pending(&name)?;
            }
            Event::Finished(ids, outcome) => {
                let report = self.store.finish(&name, &ids, &outcome)?;
                let agent = self.agents.get_mut(&name).context("missing agent")?;
                for id in ids {
                    agent.status.finished(id);
                }
                if let Outcome::Failed(reason) = &outcome {
                    self.store.record(&name, "Error", reason)?;
                    agent.uncertain = self.store.uncertain(&name)?;
                }
                if agent.status.idle() {
                    self.requests.retain(|(a, _)| a != &name);
                    self.close_waiting_questions(&name);
                    self.deliver_pending(&name)?;
                }
                if let Some((chat, posted)) = report {
                    self.wake(&posted)?;
                    return Ok(Update::Posted(chat, posted.id));
                }
                if let Outcome::Failed(reason) = outcome {
                    return Ok(Update::Attention(name, reason));
                }
            }
            Event::Request(request) => {
                self.store.record(&name, &request.title, &request.details)?;
                if self.agents[&name].permissions == Permissions::Unrestricted
                    && matches!(
                        self.store.directory().agents[&name].backend,
                        Backend::OpenCode | Backend::Custom(_)
                    )
                    && request.is_permission()
                {
                    request.allow()?;
                } else {
                    self.requests.push_back((name.clone(), request));
                }
            }
            Event::Resolved(id) => self
                .requests
                .retain(|(who, req)| who != &name || req.id != id),
            Event::Log(label, body) => {
                if !body.trim().is_empty() {
                    self.store.record(&name, label, &body)?;
                }
            }
            Event::Delta(label, text) => {
                let changed_label = self.agents[&name]
                    .streaming
                    .as_ref()
                    .is_some_and(|(old, _)| old != &label);
                if changed_label {
                    self.flush(&name)?;
                }
                let agent = self.agents.get_mut(&name).context("missing agent")?;
                agent
                    .streaming
                    .get_or_insert_with(|| (label, String::new()))
                    .1
                    .push_str(&text);
                if !changed_label {
                    return Ok(Update::Streaming(name));
                }
            }
            Event::Flush => {}
            Event::Usage(usage) => {
                let current = &mut self.agents.get_mut(&name).context("missing agent")?.usage;
                current.used = usage.used.or(current.used);
                current.capacity = usage.capacity.or(current.capacity);
                current.total = usage.total.or(current.total);
            }
            Event::Warning(message) => {
                self.store.record(&name, "Warning", &message)?;
                return Ok(Update::Attention(name, message));
            }
            Event::Offline(message) => {
                self.requests.retain(|(a, _)| a != &name);
                self.close_waiting_questions(&name);
                let report = self.store.disconnected(&name, Disconnect::Failed)?;
                let agent = self.agents.get_mut(&name).context("missing agent")?;
                agent.status = Status::Offline(message.clone());
                agent.uncertain = self.store.uncertain(&name)?;
                self.store.record(&name, "Offline", &message)?;
                if let Some((chat, posted)) = report {
                    self.wake(&posted)?;
                    return Ok(Update::Posted(chat, posted.id));
                }
                return Ok(Update::Attention(name, message));
            }
        }
        Ok(Update::Agent(name))
    }
}
