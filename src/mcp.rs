//! One private socket per native runtime. The stdio child is just a byte relay.
//! Its connection to the owner determines the sender, including after a reconnect.

use std::{
    collections::BTreeSet,
    fs::Permissions,
    io,
    net::Shutdown,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    pin::Pin,
    task::{Poll, ready},
};

use anyhow::{Context, Result, ensure};
use rmcp::{
    RoleServer, ServiceExt, handler::server::wrapper::Parameters, model::MetaObject, schemars,
    service::RequestContext, tool, tool_router,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, ReadBuf},
    net::{UnixListener, unix::OwnedReadHalf},
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use crate::{
    chat::{Channel, Chat, Handle, MessageId, Presence},
    config::Policy,
    question::{Batch, Delivery, PendingQuestion, Question, QuestionId},
    runtime::Event,
    store::{Posted, Store},
};

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SendMessage {
    /// A chat such as #common or a single participant such as @user.
    to: String,
    /// The message to publish. Markdown is supported.
    message: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SpawnAgent {
    /// A template handle from list_chats().spawn_templates, e.g. @neon.
    #[schemars(with = "String")]
    template: Handle,
    /// A self-contained assignment sent as a private DM. No history is copied.
    #[schemars(length(min = 1))]
    task: String,
    /// Optional unused @handle. Omit for an automatically numbered handle.
    #[schemars(with = "Option<String>")]
    name: Option<Handle>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct DismissAgent {
    /// The @handle of an idle or offline worker you spawned.
    #[schemars(with = "String")]
    agent: Handle,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct AskQuestion {
    /// One short batch, preferably 1–3 related questions, in display order.
    #[schemars(with = "Vec<Question>", length(min = 1))]
    questions: Batch,
    /// Required. False waits for the answers. True returns immediately and
    /// delivers the answers later as a new DM from the human.
    #[serde(rename = "async")]
    asynchronous: bool,
}

pub struct QuestionCall {
    batch: Batch,
    delivery: Delivery,
    receipt: oneshot::Sender<Result<QuestionId, String>>,
}

impl QuestionCall {
    pub(crate) fn register(self, agent: &Handle, store: &mut Store) -> Option<PendingQuestion> {
        match store.ask(agent, self.batch, self.delivery) {
            Ok(inquiry) => {
                let _ = self.receipt.send(Ok(inquiry.id));
                Some(inquiry)
            }
            Err(error) => {
                let _ = self.receipt.send(Err(format!("{error:#}")));
                None
            }
        }
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateChat {
    /// A unique #channel name.
    #[schemars(with = "String")]
    name: Channel,
    /// Other participant handles. You are included automatically.
    #[schemars(with = "Vec<String>")]
    participants: BTreeSet<Handle>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadHistory {
    /// A #channel or the @handle of your DM partner.
    chat: String,
    /// Only messages older than this message ID.
    #[schemars(with = "Option<i64>")]
    before: Option<MessageId>,
    /// Number of messages, from 1 to 100. Defaults to 20.
    limit: Option<u32>,
}

enum Action {
    Send(SendMessage),
    Spawn(SpawnAgent),
    Dismiss(DismissAgent),
    Create(CreateChat),
    List,
    History(ReadHistory),
}

pub struct Call {
    action: Action,
    reply: oneshot::Sender<Result<String, String>>,
}

pub enum Change {
    Posted(Chat, Posted),
    Created(Channel),
    Spawned(Handle),
    Dismissed(Handle),
}

impl Call {
    /// The receipt depends only on the local transaction, never on a peer's response.
    pub fn resolve(
        self,
        from: &Handle,
        store: &mut Store,
        policy: &Policy,
        presence: impl Fn(&Handle) -> Option<Presence>,
    ) -> Option<Change> {
        let result = self.action.run(from, store, policy, presence);
        let (reply, change) = match result {
            Ok((response, change)) => (Ok(response.to_string()), change),
            Err(error) => (Err(format!("{error:#}")), None),
        };
        let _ = self.reply.send(reply);
        change
    }
}

impl Action {
    fn run(
        self,
        from: &Handle,
        store: &mut Store,
        policy: &Policy,
        presence: impl Fn(&Handle) -> Option<Presence>,
    ) -> Result<(Value, Option<Change>)> {
        let directory = store.directory();
        ensure!(
            directory.agents.contains_key(from),
            "agent no longer attached"
        );
        if matches!(self, Self::Spawn(_) | Self::Dismiss(_)) {
            ensure!(presence(from) == Some(Presence::Working), "no active turn");
        }
        match self {
            Action::Spawn(request) => {
                let (agent, task) = store.spawn_agent(
                    from,
                    policy,
                    &request.template,
                    request.name,
                    &request.task,
                )?;
                Ok((
                    json!({"agent":agent, "task_id":task, "status":"queued"}),
                    Some(Change::Spawned(agent)),
                ))
            }
            Action::Dismiss(request) => {
                let state = presence(&request.agent).context("worker is not attached")?;
                store.dismiss_agent(from, &request.agent, state)?;
                Ok((
                    json!({"dismissed":request.agent}),
                    Some(Change::Dismissed(request.agent)),
                ))
            }
            Action::Send(request) => {
                let chat = directory.address(from, &request.to)?;
                let posted = store.post(from, &chat, &request.message, &[])?;
                Ok((
                    json!({"sent": posted.id, "to": request.to}),
                    Some(Change::Posted(chat, posted)),
                ))
            }
            Action::Create(request) => {
                let channel = request.name;
                store.create_group(from, channel.clone(), request.participants)?;
                Ok((json!({"created": channel}), Some(Change::Created(channel))))
            }
            Action::List => {
                let groups = directory.groups.iter()
                    .filter(|(_, members)| members.contains(from))
                    .map(|(channel, members)| json!({
                        "chat": channel,
                        "members": members.iter().filter(|m| directory.attached(m)).collect::<Vec<_>>()
                    })).collect::<Vec<_>>();
                let agents = directory
                    .agents
                    .values()
                    .map(|a| {
                        let mut entry = json!({
                            "name": a.name, "backend": a.backend, "model": a.model,
                            "status": presence(&a.name)
                        });
                        if let Some(task) = directory.delegations.get(&a.name) {
                            entry["parent"] = json!(task.parent);
                            entry["task_id"] = json!(task.task);
                        }
                        entry
                    })
                    .collect::<Vec<_>>();
                let common = directory
                    .subscribed(from, &Chat::common())
                    .then_some("#common");
                let depth = directory.depth(from);
                let templates = policy
                    .spawn_templates(depth)
                    .iter()
                    .map(|t| {
                        json!({
                            "name": t.name, "backend": t.backend, "model": t.model,
                            "effort": t.effort, "permissions": policy.for_agent(&t.name)
                        })
                    })
                    .collect::<Vec<_>>();
                Ok((
                    json!({
                        "you": from, "human": directory.human, "agents": agents,
                        "common": common, "groups": groups,
                        "spawn_templates": templates, "depth": depth, "max_spawn_depth": policy.max_spawn_depth,
                    }),
                    None,
                ))
            }
            Action::History(request) => {
                let limit = request.limit.unwrap_or(20);
                ensure!(
                    (1..=100).contains(&limit),
                    "limit must be between 1 and 100"
                );
                let chat = directory.address(from, &request.chat)?;
                let messages = store.history(&chat, request.before, limit)?;
                Ok((serde_json::to_value(messages)?, None))
            }
        }
    }
}

#[derive(Clone)]
struct Tools {
    events: mpsc::UnboundedSender<Event>,
    disconnected: CancellationToken,
}

impl Tools {
    async fn request(&self, action: Action) -> Result<String, String> {
        let (reply, result) = oneshot::channel();
        self.events
            .send(Event::Tool(Call { action, reply }))
            .map_err(|_| "session ended")?;
        result.await.map_err(|_| "session ended".to_owned())?
    }
}

fn always_load() -> MetaObject {
    MetaObject(
        [("antigravity/alwaysLoad".into(), Value::Bool(true))]
            .into_iter()
            .collect(),
    )
}

#[tool_router(server_handler)]
impl Tools {
    /// Start a fresh Narwhal worker asynchronously from a configured template.
    /// Its final answers come back to you privately. It shares the checkout,
    /// can use DMs and groups, and has no access to #common.
    #[tool(meta = always_load(), annotations(destructive_hint = false, open_world_hint = false))]
    async fn spawn_agent(
        &self,
        Parameters(request): Parameters<SpawnAgent>,
    ) -> Result<String, String> {
        self.request(Action::Spawn(request)).await
    }

    /// Detach your idle or offline Narwhal worker and cancel queued work. History is kept.
    #[tool(meta = always_load(), annotations(destructive_hint = false, open_world_hint = false))]
    async fn dismiss_agent(
        &self,
        Parameters(request): Parameters<DismissAgent>,
    ) -> Result<String, String> {
        self.request(Action::Dismiss(request)).await
    }

    /// Publish a message in Narwhal. Use ask_question for decisions from the human.
    #[tool(meta = always_load(), annotations(destructive_hint = false, open_world_hint = false))]
    async fn send_message(
        &self,
        Parameters(request): Parameters<SendMessage>,
    ) -> Result<String, String> {
        self.request(Action::Send(request)).await
    }

    /// Ask the human in your private Narwhal DM. Prefer this tool for clarification
    /// and choices. Never use it to grant tool permissions. Always specify async.
    #[tool(meta = always_load(), annotations(destructive_hint = false, open_world_hint = false))]
    async fn ask_question(
        &self,
        Parameters(request): Parameters<AskQuestion>,
        context: RequestContext<RoleServer>,
    ) -> Result<String, String> {
        let (delivery, waiter) = if request.asynchronous {
            (Delivery::DirectMessage, None)
        } else {
            let (send, receive) = oneshot::channel();
            (Delivery::Tool(send), Some(receive))
        };
        let (receipt, registered) = oneshot::channel();
        self.events
            .send(Event::Ask(QuestionCall {
                batch: request.questions,
                delivery,
                receipt,
            }))
            .map_err(|_| "session ended")?;
        let id = registered.await.map_err(|_| "question cancelled")??;
        let Some(waiter) = waiter else {
            return Ok(json!({"status":"pending", "question_id":id}).to_string());
        };
        let cancelled = async {
            tokio::select! {
                _ = context.ct.cancelled() => {}
                _ = self.disconnected.cancelled() => {}
            }
        };
        tokio::select! {
            result = waiter => Ok(json!(result.map_err(|_| "question closed")?).to_string()),
            _ = cancelled => {
                let _ = self.events.send(Event::QuestionClosed(id));
                Err("question cancelled".into())
            }
        }
    }

    /// Create a group chat with selected participants. No message is sent until you post.
    #[tool(meta = always_load(), annotations(destructive_hint = false, open_world_hint = false))]
    async fn create_chat(
        &self,
        Parameters(request): Parameters<CreateChat>,
    ) -> Result<String, String> {
        self.request(Action::Create(request)).await
    }

    /// List your identity, accessible chats, active agents and available spawn_templates.
    #[tool(meta = always_load(), annotations(read_only_hint = true, open_world_hint = false))]
    async fn list_chats(&self) -> Result<String, String> {
        self.request(Action::List).await
    }

    /// Read earlier messages from an accessible conversation in oldest-first order.
    #[tool(meta = always_load(), annotations(read_only_hint = true, open_world_hint = false))]
    async fn read_history(
        &self,
        Parameters(request): Parameters<ReadHistory>,
    ) -> Result<String, String> {
        self.request(Action::History(request)).await
    }
}

/// rmcp drains pending responses on EOF before cancelling their handlers.
/// A human question has no useful response to drain once its client is gone.
struct ClientInput {
    reader: OwnedReadHalf,
    disconnected: CancellationToken,
}

impl AsyncRead for ClientInput {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let available = buf.remaining();
        let result = ready!(Pin::new(&mut self.reader).poll_read(cx, buf));
        if result.is_err() || (available != 0 && available == buf.remaining()) {
            self.disconnected.cancel();
        }
        Poll::Ready(result)
    }
}

pub struct Bridge {
    _directory: tempfile::TempDir,
    listener: UnixListener,
    pub path: PathBuf,
}

impl Bridge {
    pub fn bind() -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("narwhal-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let path = dir.path().join("mcp");
        let listener = UnixListener::bind(&path).context("binding the local MCP socket")?;
        Ok(Self {
            _directory: dir,
            listener,
            path,
        })
    }

    pub async fn serve(&self, tx: mpsc::UnboundedSender<Event>) -> Result<()> {
        let mut clients = JoinSet::<Result<()>>::new();
        loop {
            tokio::select! {
                stream = self.listener.accept() => {
                    let (stream, _) = stream?;
                    let (reader, writer) = stream.into_split();
                    let disconnected = CancellationToken::new();
                    let tools = Tools { events: tx.clone(), disconnected: disconnected.clone() };
                    let input = ClientInput { reader, disconnected };
                    clients.spawn(async move {
                        tools.serve((input, writer)).await?.waiting().await?;
                        Ok(())
                    });
                }
                Some(outcome) = clients.join_next(), if !clients.is_empty() => {
                    if let Err(error) = outcome.map_err(anyhow::Error::from).and_then(|r| r) {
                        let _ = tx.send(Event::Warning(format!("MCP connection: {error:#}")));
                    }
                }
            }
        }
    }
}

pub fn relay(path: &Path) -> Result<()> {
    let mut socket = UnixStream::connect(path).context("connecting to the Narwhal session")?;
    let mut upstream = socket.try_clone()?;
    // The agent can hold stdin open even after the harness exits. Don't wait for
    // that reader on shutdown. This relay runs in its own short-lived process.
    std::thread::spawn(move || {
        let _ = transfer(io::stdin().lock(), &mut upstream);
        let _ = upstream.shutdown(Shutdown::Write);
    });
    transfer(&mut socket, io::stdout().lock())?;
    Ok(())
}

// std::io::copy can splice a socket into a pipe while holding the pipe
// lock on Linux. A client reading that pipe can then block its own event loop.
fn transfer(mut reader: impl io::Read, mut writer: impl io::Write) -> io::Result<()> {
    let mut buf = [0; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                writer.write_all(&buf[..n])?;
                writer.flush()?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}
