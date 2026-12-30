mod catalog;
mod delegations;
mod questions;

pub use catalog::{Catalog, Summary};
use delegations::WorkerResult;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, Transaction, params};
use uuid::Uuid;

use crate::{
    chat::{Channel, Chat, Directory, Handle, Message, MessageId, Outcome, Report, ReportKind},
    config::{Agent, check_roster},
};

const SCHEMA: &[&str] = &[
    include_str!("schema.sql"),
    include_str!("store/questions.sql"),
    include_str!("store/delegations.sql"),
];

fn migrate(tx: &Transaction<'_>, from: usize) -> Result<()> {
    for change in &SCHEMA[from..] {
        tx.execute_batch(change)?;
    }
    Ok(())
}

pub struct Store {
    db: Connection,
    directory: Directory,
    pub id: Uuid,
    pub workspace: PathBuf,
    _lease: File,
}

#[derive(Clone, Debug)]
pub struct Image {
    pub name: String,
    pub mime: String,
    pub data: Vec<u8>,
}

pub struct Posted {
    pub id: MessageId,
    pub recipients: Vec<Handle>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ActivityId(pub i64);

#[derive(Debug)]
pub struct Activity {
    pub id: ActivityId,
    pub label: String,
    pub body: String,
    pub created: i64,
}

pub struct NativeSession {
    pub id: Option<String>,
    pub introduced: bool,
}

fn session_dir(root: &Path, id: Uuid) -> PathBuf {
    root.join(id.simple().to_string())
}

fn lease(dir: &Path) -> Result<File> {
    let file = File::options()
        .create(true)
        .append(true)
        .open(dir.join("lock"))?;
    file.try_lock()
        .context("another Narwhal instance has this session open")?;
    Ok(file)
}

fn connect(dir: &Path) -> Result<Connection> {
    let db = Connection::open(dir.join("session.sqlite3"))?;
    db.pragma_update(None, "foreign_keys", true)?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", "FULL")?;
    Ok(db)
}

impl Store {
    pub fn create<'a>(
        root: &Path,
        workspace: &Path,
        human: &Handle,
        agents: impl IntoIterator<Item = &'a Agent>,
    ) -> Result<Self> {
        let agents: Vec<_> = agents.into_iter().collect();
        check_roster(human, agents.iter().copied())?;
        let id = Uuid::now_v7();
        let dir = session_dir(root, id);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let lock = lease(&dir)?;
        let mut db = connect(&dir)?;
        let tx = db.transaction()?;
        migrate(&tx, 0)?;
        tx.execute(
            "INSERT INTO session(workspace, human) VALUES (?, ?)",
            params![
                workspace.to_str().context("workspace must be UTF-8")?,
                human.to_string()
            ],
        )?;
        for agent in agents {
            tx.execute(
                "INSERT INTO agents(profile) VALUES (?)",
                [serde_json::to_string(agent)?],
            )?;
        }
        tx.commit()?;
        Self::load(db, id, workspace, lock)
    }

    fn load(mut db: Connection, id: Uuid, workspace: &Path, lock: File) -> Result<Self> {
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let version = usize::try_from(version).context("invalid session format")?;
        ensure!(
            (1..=SCHEMA.len()).contains(&version),
            "unsupported session format {version}"
        );
        let human: String = db.query_row(
            "SELECT human FROM session WHERE workspace = ?",
            [workspace.to_str().context("workspace must be UTF-8")?],
            |r| r.get(0),
        )?;
        let mut directory = Directory {
            human: human.parse()?,
            agents: BTreeMap::new(),
            detached: db
                .prepare("SELECT name FROM agents WHERE NOT attached")?
                .query_map([], |row| row.get::<_, String>(0))?
                .map(|name| name?.parse())
                .collect::<Result<_>>()?,
            delegations: BTreeMap::new(),
            groups: BTreeMap::new(),
        };
        for row in db
            .prepare("SELECT profile FROM agents WHERE attached")?
            .query_map([], |r| r.get::<_, String>(0))?
        {
            let agent: Agent = serde_json::from_str(&row?)?;
            directory.agents.insert(agent.name.clone(), agent);
        }
        for row in db
            .prepare("SELECT channel, name FROM members")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        {
            let (channel, member) = row?;
            directory
                .groups
                .entry(channel.parse()?)
                .or_default()
                .insert(member.parse()?);
        }
        // Only migrate after checking the workspace and loading the saved roster.
        let tx = db.transaction()?;
        migrate(&tx, version)?;
        directory.delegations = delegations::load(&tx)?;
        // A dead client cannot tell whether the provider acted before disconnecting.
        tx.execute(
            "UPDATE deliveries SET state = 'uncertain' WHERE state = 'running'",
            [],
        )?;
        tx.commit()?;
        Ok(Self {
            db,
            directory,
            id,
            workspace: workspace.into(),
            _lease: lock,
        })
    }

    pub fn directory(&self) -> &Directory {
        &self.directory
    }

    pub fn create_group(
        &mut self,
        creator: &Handle,
        channel: Channel,
        members: BTreeSet<Handle>,
    ) -> Result<()> {
        let members = self.directory.group_members(creator, &channel, members)?;
        let tx = self.db.transaction()?;
        for member in &members {
            tx.execute(
                "INSERT INTO members VALUES (?, ?)",
                [channel.to_string(), member.to_string()],
            )?;
        }
        tx.commit()?;
        self.directory.groups.insert(channel, members);
        Ok(())
    }

    pub fn add_agent(&mut self, agent: Agent) -> Result<()> {
        agent.check()?;
        ensure!(
            agent.name != self.directory.human,
            "{} is the human",
            agent.name
        );
        let changed = self.db.execute(
            "INSERT INTO agents(profile) VALUES (?) ON CONFLICT(name) DO NOTHING",
            [serde_json::to_string(&agent)?],
        )?;
        ensure!(
            changed == 1,
            "{} already exists, use /attach to restore it",
            agent.name
        );
        self.directory.agents.insert(agent.name.clone(), agent);
        Ok(())
    }

    pub fn detach(&mut self, name: &Handle) -> Result<()> {
        ensure!(
            self.directory.agents.contains_key(name),
            "{name} is not attached"
        );
        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE agents SET attached = 0 WHERE name = ?",
            [name.to_string()],
        )?;
        tx.execute("UPDATE deliveries SET state='cancelled' WHERE recipient=? AND state IN ('pending','running')", [name.to_string()])?;
        tx.commit()?;
        self.directory.agents.remove(name);
        self.directory.detached.insert(name.clone());
        Ok(())
    }

    pub fn attach(&mut self, name: &Handle) -> Result<()> {
        ensure!(!self.directory.attached(name), "{name} already attached");
        let profile: String = self
            .db
            .query_row(
                "UPDATE agents SET attached=1 WHERE name=? RETURNING profile",
                [name.to_string()],
                |r| r.get(0),
            )
            .with_context(|| format!("no saved agent {name}"))?;
        self.directory
            .agents
            .insert(name.clone(), serde_json::from_str(&profile)?);
        self.directory.detached.remove(name);
        Ok(())
    }

    pub fn set_model(
        &mut self,
        name: &Handle,
        model: String,
        effort: Option<String>,
    ) -> Result<()> {
        let agent = self
            .directory
            .agents
            .get_mut(name)
            .context("agent not attached")?;
        let updated = Agent {
            model,
            effort,
            ..agent.clone()
        };
        updated.check()?;
        self.db.execute(
            "UPDATE agents SET profile = ? WHERE name = ?",
            [serde_json::to_string(&updated)?, name.to_string()],
        )?;
        *agent = updated;
        Ok(())
    }

    pub fn native(&self, name: &Handle) -> Result<NativeSession> {
        Ok(self.db.query_row(
            "SELECT native_id, introduced FROM agents WHERE name = ?",
            [name.to_string()],
            |r| {
                Ok(NativeSession {
                    id: r.get(0)?,
                    introduced: r.get(1)?,
                })
            },
        )?)
    }

    /// Keep the old ID for the operator without requiring a deleted or corrupt
    /// provider session to reconnect before starting a new one.
    pub fn fresh_context(&mut self, name: &Handle) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO activity(agent,label,body)
             SELECT name,'Previous native session',native_id FROM agents
             WHERE name=? AND native_id IS NOT NULL",
            [name.to_string()],
        )?;
        tx.execute(
            "UPDATE agents SET native_id=NULL, introduced=0 WHERE name=?",
            [name.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn post(
        &mut self,
        sender: &Handle,
        chat: &Chat,
        body: &str,
        images: &[Image],
    ) -> Result<Posted> {
        ensure!(
            !body.trim().is_empty() || !images.is_empty(),
            "empty message"
        );
        let recipients = self
            .directory
            .recipients(sender, chat)?
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        let tx = self.db.transaction()?;
        let id = insert_message(
            &tx,
            chat,
            sender,
            Content::Message(body, images),
            &recipients,
        )?;
        tx.commit()?;
        Ok(Posted { id, recipients })
    }

    pub fn history(
        &self,
        chat: &Chat,
        before: Option<MessageId>,
        limit: u32,
    ) -> Result<Vec<Message>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT id, sender, body, sent_at, report_for, failure
             FROM messages WHERE chat=? AND id<? ORDER BY id DESC LIMIT ?",
        )?;
        let mut rows = stmt.query(params![
            chat.to_string(),
            before.map_or(i64::MAX, |b| b.0),
            limit
        ])?;
        let mut messages = Vec::new();
        while let Some(row) = rows.next()? {
            messages.push(self.read_message(chat, row)?);
        }
        messages.reverse();
        Ok(messages)
    }

    fn read_message(&self, chat: &Chat, row: &rusqlite::Row<'_>) -> Result<Message> {
        let from: Handle = row.get::<_, String>(1)?.parse()?;
        let id = MessageId(row.get(0)?);
        let images = self
            .db
            .prepare_cached("SELECT name FROM images WHERE message=? ORDER BY rowid")?
            .query_map([id.0], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let failure: bool = row.get(5)?;
        Ok(Message {
            id,
            to: chat.destination(&from).context("sender outside DM")?,
            from,
            message: row.get(2)?,
            sent_at: row.get(3)?,
            report: row.get::<_, Option<i64>>(4)?.map(|task| Report {
                task: MessageId(task),
                kind: if failure {
                    ReportKind::Failure
                } else {
                    ReportKind::Final
                },
            }),
            images,
        })
    }

    pub fn images(&self, id: MessageId) -> Result<Vec<Image>> {
        Ok(self
            .db
            .prepare_cached("SELECT name, mime, data FROM images WHERE message=? ORDER BY rowid")?
            .query_map([id.0], |r| {
                Ok(Image {
                    name: r.get(0)?,
                    mime: r.get(1)?,
                    data: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn direct_chats(&self) -> Result<Vec<Chat>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT DISTINCT chat FROM messages WHERE chat LIKE '@%' ORDER BY chat",
        )?;
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .map(|s| s?.parse())
            .collect()
    }

    pub fn queued_ids(&self, name: &Handle) -> Result<Vec<MessageId>> {
        Ok(self.db.prepare_cached(
            "SELECT message FROM deliveries WHERE recipient=? AND state='pending' ORDER BY message"
        )?.query_map([name.to_string()],|row|Ok(MessageId(row.get(0)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn preview(&self, id: MessageId) -> Result<String> {
        let (chat, from, body): (String, String, String) = self.db.query_row(
            "SELECT chat,sender,substr(body,1,110) FROM messages WHERE id=?",
            [id.0],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let to = chat
            .parse::<Chat>()?
            .destination(&from.parse()?)
            .context("sender outside DM")?;
        let preview = body.lines().next().unwrap_or("[image]");
        Ok(format!("#{}  {from} → {to}  {preview}", id.0))
    }

    pub fn pending(&self, name: &Handle) -> Result<Vec<Message>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT id, sender, body, sent_at, report_for, failure, chat
             FROM messages JOIN deliveries ON messages.id=deliveries.message
             WHERE recipient=? AND state='pending' ORDER BY id",
        )?;
        let mut rows = stmt.query([name.to_string()])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            result.push(self.read_message(&row.get::<_, String>(6)?.parse()?, row)?);
        }
        Ok(result)
    }

    /// Codex allocates an ID for an empty thread but doesn't persist a resumable
    /// conversation until the first input. Bind it atomically with that delivery.
    pub fn dispatch(&mut self, name: &Handle, id: MessageId, native: &str) -> Result<()> {
        let tx = self.db.transaction()?;
        let bound = tx.execute(
            "UPDATE agents SET native_id=?1 WHERE name=?2 AND (native_id IS NULL OR native_id=?1)",
            [native, &name.to_string()],
        )?;
        ensure!(bound == 1, "unexpected native session for {name}");
        let updated = tx.execute(
            "UPDATE deliveries SET state='running' WHERE recipient=? AND message=? AND state='pending'",
            params![name.to_string(),id.0])?;
        ensure!(updated == 1, "message {} not pending for {name}", id.0);
        tx.commit()?;
        Ok(())
    }

    /// Commit the delivery acknowledgements and any resulting report together.
    /// An interrupted or already acknowledged turn cannot publish a late answer.
    pub fn finish(
        &mut self,
        name: &Handle,
        messages: &[MessageId],
        outcome: &Outcome,
    ) -> Result<Option<(Chat, Posted)>> {
        let state = match outcome {
            Outcome::Completed(_) => "done",
            Outcome::Cancelled => "cancelled",
            Outcome::Failed(_) => "uncertain",
        };
        let tx = self.db.transaction()?;
        let mut changed = 0;
        for id in messages {
            changed += tx.execute(
                "UPDATE deliveries SET state=? WHERE recipient=? AND message=? AND state='running'",
                params![state, name.to_string(), id.0],
            )?;
        }
        let report = if changed > 0 {
            if matches!(outcome, Outcome::Completed(_)) {
                tx.execute(
                    "UPDATE agents SET introduced=1 WHERE name=?",
                    [name.to_string()],
                )?;
            }
            match outcome {
                Outcome::Completed(Some(text)) if !text.trim().is_empty() => {
                    delegations::report(&tx, &self.directory, name, WorkerResult::Answer(text))?
                }
                Outcome::Failed(_) => {
                    delegations::report(&tx, &self.directory, name, WorkerResult::TurnFailed)?
                }
                Outcome::Completed(_) | Outcome::Cancelled => None,
            }
        } else {
            None
        };
        tx.commit()?;
        Ok(report)
    }

    pub fn interrupt(&self, name: &Handle) -> Result<()> {
        self.db.execute("UPDATE deliveries SET state='cancelled' WHERE recipient=? AND state IN ('pending','running')", [name.to_string()])?;
        Ok(())
    }

    pub(crate) fn disconnected(
        &mut self,
        name: &Handle,
        reason: Disconnect,
    ) -> Result<Option<(Chat, Posted)>> {
        let tx = self.db.transaction()?;
        let running = tx.execute(
            "UPDATE deliveries SET state='uncertain' WHERE recipient=? AND state='running'",
            [name.to_string()],
        )?;
        let report = match reason {
            Disconnect::Shutdown => None,
            Disconnect::Failed if running > 0 => {
                delegations::report(&tx, &self.directory, name, WorkerResult::TurnFailed)?
            }
            Disconnect::Failed if has_pending(&tx, name)? => {
                delegations::report(&tx, &self.directory, name, WorkerResult::LaunchFailed)?
            }
            Disconnect::Failed => None,
        };
        tx.commit()?;
        Ok(report)
    }

    pub fn uncertain(&self, name: &Handle) -> Result<Vec<MessageId>> {
        Ok(self.db.prepare_cached("SELECT message FROM deliveries WHERE recipient=? AND state='uncertain' ORDER BY message")?
            .query_map([name.to_string()], |row| Ok(MessageId(row.get(0)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn retry(&self, name: &Handle, id: MessageId) -> Result<()> {
        if self.db.execute("UPDATE deliveries SET state='pending' WHERE recipient=? AND message=? AND state IN ('uncertain','cancelled')",
            params![name.to_string(),id.0])? == 0 {
            bail!("no interrupted message {} for {name}", id.0);
        }
        Ok(())
    }

    pub fn record(&self, name: &Handle, label: &str, body: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO activity(agent,label,body) VALUES (?,?,?)",
            params![name.to_string(), label, body],
        )?;
        Ok(())
    }

    pub fn activity(
        &self,
        name: &Handle,
        before: Option<ActivityId>,
        limit: u32,
    ) -> Result<Vec<Activity>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT label, body, created, id FROM activity WHERE agent=? AND id<? ORDER BY id DESC LIMIT ?",
        )?;
        let mut result = stmt
            .query_map(
                params![name.to_string(), before.map_or(i64::MAX, |id| id.0), limit],
                |r| {
                    Ok(Activity {
                        id: ActivityId(r.get(3)?),
                        label: r.get(0)?,
                        body: r.get(1)?,
                        created: r.get(2)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        result.reverse();
        Ok(result)
    }
}

fn has_pending(db: &Connection, agent: &Handle) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM deliveries WHERE recipient=? AND state='pending')",
        [agent.to_string()],
        |row| row.get(0),
    )?)
}

pub(crate) enum Disconnect {
    Shutdown,
    Failed,
}

enum Content<'a> {
    Message(&'a str, &'a [Image]),
    Report(&'a str, Report),
}

fn insert_message(
    tx: &Transaction<'_>,
    chat: &Chat,
    sender: &Handle,
    content: Content<'_>,
    recipients: &[Handle],
) -> Result<MessageId> {
    let (body, images, report) = match content {
        Content::Message(text, images) => (text, images, None),
        Content::Report(text, report) => (text, &[][..], Some(report)),
    };
    let failure = report.is_some_and(|r| r.kind == ReportKind::Failure);
    let id = MessageId(tx.query_row(
        "INSERT INTO messages(chat, sender, body, report_for, failure) VALUES (?, ?, ?, ?, ?) RETURNING id",
        params![chat.to_string(), sender.to_string(), body, report.map(|r| r.task.0), failure],
        |row| row.get(0),
    )?);
    for image in images {
        tx.execute(
            "INSERT INTO images VALUES (?, ?, ?, ?)",
            params![id.0, image.name, image.mime, image.data],
        )?;
    }
    for agent in recipients {
        tx.execute(
            "INSERT INTO deliveries(message, recipient) VALUES (?, ?)",
            params![id.0, agent.to_string()],
        )?;
    }
    Ok(id)
}
