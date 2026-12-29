use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use rusqlite::{Transaction, params};

use super::{Content, Posted, Store, insert_message};
use crate::{
    chat::{Chat, Delegation, Directory, Handle, MessageId, Presence, Report, ReportKind},
    config::{Agent, Policy},
};

pub(super) fn load(tx: &Transaction<'_>) -> Result<BTreeMap<Handle, Delegation>> {
    // An assignment is created with the worker's first message. Parents
    // therefore precede their children, even if they have since detached.
    let mut stmt =
        tx.prepare("SELECT agent, parent, template, task FROM delegations ORDER BY task")?;
    let mut rows = stmt.query([])?;
    let mut tasks = BTreeMap::<Handle, Delegation>::new();
    while let Some(row) = rows.next()? {
        let agent: Handle = row.get::<_, String>(0)?.parse()?;
        let parent = row.get::<_, String>(1)?.parse()?;
        let depth = tasks.get(&parent).map_or(1, |p| p.depth + 1);
        tasks.insert(
            agent,
            Delegation {
                parent,
                depth,
                template: row.get::<_, String>(2)?.parse()?,
                task: MessageId(row.get(3)?),
            },
        );
    }
    Ok(tasks)
}

impl Store {
    pub(crate) fn dismiss_agent(
        &mut self,
        parent: &Handle,
        agent: &Handle,
        state: Presence,
    ) -> Result<()> {
        ensure!(
            self.directory
                .delegations
                .get(agent)
                .is_some_and(|job| &job.parent == parent),
            "you can only dismiss a worker you spawned"
        );
        ensure!(
            matches!(state, Presence::Idle | Presence::Offline),
            "{agent} still has work in progress"
        );
        ensure!(
            self.pending_questions(agent)?.is_empty(),
            "{agent} has pending questions"
        );
        self.detach(agent)
    }

    /// Commit the handle and the first private delivery together. The new
    /// runtime can start later, including after an interrupted launch.
    pub fn spawn_agent(
        &mut self,
        parent: &Handle,
        policy: &Policy,
        template: &Handle,
        name: Option<Handle>,
        task: &str,
    ) -> Result<(Handle, MessageId)> {
        ensure!(
            self.directory.agents.contains_key(parent),
            "parent is not attached"
        );
        ensure!(!task.trim().is_empty(), "provide a task for the new agent");
        let depth = self.directory.depth(parent);
        let template = policy
            .spawn_templates(depth)
            .iter()
            .find(|agent| &agent.name == template)
            .with_context(|| {
                format!("Cannot spawn {template} at depth {depth}. Check list_chats for templates.")
            })?;
        let tx = self.db.transaction()?;
        // Detached participants still own their names, histories and memberships.
        let mut reserved = tx
            .prepare("SELECT name FROM agents")?
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|name| name?.parse::<Handle>())
            .collect::<Result<BTreeSet<_>>>()?;
        reserved.insert(self.directory.human.clone());
        let name = match name {
            Some(name) => {
                ensure!(!reserved.contains(&name), "{name} is already in use");
                name
            }
            None => template
                .name
                .available(|name| name == &template.name || reserved.contains(name)),
        };
        let profile = Agent {
            name: name.clone(),
            ..template.clone()
        };
        tx.execute(
            "INSERT INTO agents(profile) VALUES (?)",
            [serde_json::to_string(&profile)?],
        )?;
        let dm = Chat::direct(parent.clone(), name.clone())?;
        let id = insert_message(
            &tx,
            &dm,
            parent,
            Content::Message(task, &[]),
            std::slice::from_ref(&name),
        )?;
        tx.execute(
            "INSERT INTO delegations(agent, parent, template, task) VALUES (?, ?, ?, ?)",
            params![
                name.to_string(),
                parent.to_string(),
                template.name.to_string(),
                id.0
            ],
        )?;
        tx.commit()?;
        self.directory.agents.insert(name.clone(), profile);
        self.directory.delegations.insert(
            name.clone(),
            Delegation {
                parent: parent.clone(),
                depth: depth + 1,
                template: template.name.clone(),
                task: id,
            },
        );
        Ok((name, id))
    }
}

pub(super) enum WorkerResult<'a> {
    Answer(&'a str),
    LaunchFailed,
    TurnFailed,
}

pub(super) fn report(
    tx: &Transaction<'_>,
    directory: &Directory,
    worker: &Handle,
    result: WorkerResult<'_>,
) -> Result<Option<(Chat, Posted)>> {
    let Some(task) = directory.delegations.get(worker) else {
        return Ok(None);
    };
    let (text, kind) = match result {
        WorkerResult::Answer(text) => (text, ReportKind::Final),
        WorkerResult::LaunchFailed => (
            "[Narwhal] Worker failed to start. Pending messages remain queued.",
            ReportKind::Failure,
        ),
        WorkerResult::TurnFailed => (
            "[Narwhal] Worker turn failed. Check for partial work before retrying.",
            ReportKind::Failure,
        ),
    };
    let chat = Chat::direct(worker.clone(), task.parent.clone())?;
    let recipients = directory
        .attached(&task.parent)
        .then(|| task.parent.clone())
        .into_iter()
        .collect::<Vec<_>>();
    let content = Content::Report(
        text,
        Report {
            task: task.task,
            kind,
        },
    );
    let id = insert_message(tx, &chat, worker, content, &recipients)?;
    Ok(Some((chat, Posted { id, recipients })))
}
