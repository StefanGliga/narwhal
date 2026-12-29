use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, params};
use uuid::Uuid;

use crate::{
    chat::{Channel, Chat, Directory, Handle, Message, MessageId, Outcome},
    config::{Agent, Config},
};

pub struct Store {
    db: Connection,
    directory: Directory,
    pub id: Uuid,
    pub workspace: PathBuf,
    _lease: File,
}

#[derive(Debug)]
pub struct Summary {
    pub id: Uuid,
    pub started: i64,
    pub last_message: i64,
    pub subject: String,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    pub fn create(root: &Path, workspace: &Path, config: Config) -> Result<Self> {
        let config = config.check()?;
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
        tx.execute_batch(include_str!("schema.sql"))?;
        tx.execute(
            "INSERT INTO session(workspace, human) VALUES (?, ?)",
            params![
                workspace.to_str().context("workspace must be UTF-8")?,
                config.human.to_string()
            ],
        )?;
        for agent in config.agents {
            tx.execute(
                "INSERT INTO agents(profile) VALUES (?)",
                [serde_json::to_string(&agent)?],
            )?;
        }
        tx.commit()?;
        Self::load(db, id, workspace, lock)
    }

    pub fn list(root: &Path, workspace: &Path) -> Result<Vec<Summary>> {
        let mut sessions = Vec::new();
        if !root.try_exists()? {
            return Ok(sessions);
        }
        for item in fs::read_dir(root)? {
            let entry = item?;
            let Ok(id) = Uuid::parse_str(&entry.file_name().to_string_lossy()) else {
                continue;
            };
            let path = entry.path().join("session.sqlite3");
            if !path.is_file() {
                continue;
            }
            let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let mut stmt = db
                .prepare(
                    "SELECT created,
                        coalesce((SELECT sent_at FROM messages ORDER BY id DESC LIMIT 1),created),
                        coalesce((SELECT substr(body,1,90) FROM messages ORDER BY id LIMIT 1),'')
                 FROM session WHERE workspace = ?",
                )
                .with_context(|| format!("reading {}", path.display()))?;
            if let Some(summary) = stmt
                .query_map(
                    [workspace.to_str().context("workspace must be UTF-8")?],
                    |row| {
                        Ok(Summary {
                            id,
                            started: row.get(0)?,
                            last_message: row.get(1)?,
                            subject: row.get(2)?,
                        })
                    },
                )?
                .next()
            {
                sessions.push(summary?);
            }
        }
        sessions.sort_by_key(|s| std::cmp::Reverse((s.last_message, s.id)));
        Ok(sessions)
    }

    pub fn resume(root: &Path, workspace: &Path, prefix: &str) -> Result<Self> {
        let sessions = Self::list(root, workspace)?;
        let id = if prefix == "latest" {
            sessions.first().context("no saved sessions here")?.id
        } else {
            let mut matches = sessions
                .iter()
                .filter(|s| s.id.simple().to_string().starts_with(prefix));
            let id = matches.next().context("no matching session here")?.id;
            ensure!(matches.next().is_none(), "ambiguous session ID");
            id
        };
        let dir = session_dir(root, id);
        let lock = lease(&dir)?;
        let db = connect(&dir)?;
        Self::load(db, id, workspace, lock)
    }

    fn load(db: Connection, id: Uuid, workspace: &Path, lock: File) -> Result<Self> {
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(version == 1, "unsupported session format {version}");
        let human: String = db.query_row(
            "SELECT human FROM session WHERE workspace = ?",
            [workspace.to_str().context("workspace must be UTF-8")?],
            |r| r.get(0),
        )?;
        let mut directory = Directory {
            human: human.parse()?,
            agents: BTreeMap::new(),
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
        // A dead client cannot tell whether the provider acted before disconnecting.
        db.execute(
            "UPDATE deliveries SET state = 'uncertain' WHERE state = 'running'",
            [],
        )?;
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
        let id = MessageId(tx.query_row(
            "INSERT INTO messages(chat, sender, body) VALUES (?, ?, ?) RETURNING id",
            params![chat.to_string(), sender.to_string(), body],
            |row| row.get(0),
        )?);
        for image in images {
            tx.execute(
                "INSERT INTO images VALUES (?, ?, ?, ?)",
                params![id.0, image.name, image.mime, image.data],
            )?;
        }
        for agent in &recipients {
            tx.execute(
                "INSERT INTO deliveries(message, recipient) VALUES (?, ?)",
                params![id.0, agent.to_string()],
            )?;
        }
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
            "SELECT id, sender, body, sent_at FROM messages WHERE chat=? AND id<? ORDER BY id DESC LIMIT ?"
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
        Ok(Message {
            id,
            to: chat.destination(&from).context("sender outside DM")?,
            from,
            message: row.get(2)?,
            sent_at: row.get(3)?,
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
            "SELECT id,sender,body,sent_at,chat FROM messages JOIN deliveries ON messages.id=deliveries.message
             WHERE recipient=? AND state='pending' ORDER BY id"
        )?;
        let mut rows = stmt.query([name.to_string()])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            result.push(self.read_message(&row.get::<_, String>(4)?.parse()?, row)?);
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

    pub fn finish(&mut self, name: &Handle, id: MessageId, outcome: &Outcome) -> Result<()> {
        let state = match outcome {
            Outcome::Completed => "done",
            Outcome::Cancelled => "cancelled",
            Outcome::Failed(_) => "uncertain",
        };
        let tx = self.db.transaction()?;
        let changed = tx.execute(
            "UPDATE deliveries SET state=? WHERE recipient=? AND message=? AND state='running'",
            params![state, name.to_string(), id.0],
        )?;
        if changed != 0 && matches!(outcome, Outcome::Completed) {
            tx.execute(
                "UPDATE agents SET introduced=1 WHERE name=?",
                [name.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn interrupt(&self, name: &Handle) -> Result<()> {
        self.db.execute("UPDATE deliveries SET state='cancelled' WHERE recipient=? AND state IN ('pending','running')", [name.to_string()])?;
        Ok(())
    }

    pub fn disconnected(&self, name: &Handle) -> Result<()> {
        self.db.execute(
            "UPDATE deliveries SET state='uncertain' WHERE recipient=? AND state='running'",
            [name.to_string()],
        )?;
        Ok(())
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
