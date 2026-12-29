use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use uuid::Uuid;

use super::{Store, connect, lease, session_dir};

#[derive(Debug)]
pub struct Summary {
    pub id: Uuid,
    pub last_message: i64,
    pub subject: String,
    pub agents: String,
}

pub struct Catalog<'a> {
    root: &'a Path,
    workspace: &'a Path,
    pub sessions: Vec<Summary>,
    pub errors: Vec<anyhow::Error>,
}

impl<'a> Catalog<'a> {
    pub fn read(root: &'a Path, workspace: &'a Path) -> Result<Self> {
        let mut catalog = Self {
            root,
            workspace,
            sessions: Vec::new(),
            errors: Vec::new(),
        };
        if !root.try_exists()? {
            return Ok(catalog);
        }
        let cwd = workspace.to_str().context("workspace must be UTF-8")?;
        for item in fs::read_dir(root)? {
            let entry = item?;
            let Ok(id) = Uuid::parse_str(&entry.file_name().to_string_lossy()) else {
                continue;
            };
            let path = entry.path().join("session.sqlite3");
            if !path.is_file() {
                continue;
            }
            match summary(&path, cwd, id).with_context(|| format!("reading {}", path.display())) {
                Ok(Some(s)) => catalog.sessions.push(s),
                Ok(None) => {}
                Err(error) => catalog.errors.push(error),
            }
        }
        catalog
            .sessions
            .sort_by_key(|s| std::cmp::Reverse((s.last_message, s.id)));
        Ok(catalog)
    }

    pub fn resume_last(&self) -> Result<Store> {
        self.open(self.sessions.first().context("no saved sessions here")?)
    }

    pub fn resume(&self, prefix: &str) -> Result<Store> {
        ensure!(!prefix.is_empty(), "missing session ID");
        let mut matches = self
            .sessions
            .iter()
            .filter(|s| s.id.simple().to_string().starts_with(prefix));
        let session = matches.next().context("no matching session here")?;
        ensure!(matches.next().is_none(), "ambiguous session ID");
        self.open(session)
    }

    pub fn open(&self, session: &Summary) -> Result<Store> {
        let dir = session_dir(self.root, session.id);
        let lock = lease(&dir)?;
        let db = connect(&dir)?;
        Store::load(db, session.id, self.workspace, lock)
    }
}

fn summary(path: &Path, cwd: &str, id: Uuid) -> Result<Option<Summary>> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    Ok(db
        .query_row(
            "SELECT coalesce((SELECT sent_at FROM messages ORDER BY id DESC LIMIT 1),created),
                coalesce((SELECT substr(body,1,90) FROM messages ORDER BY id LIMIT 1),''),
                coalesce((SELECT group_concat(name, '  ' ORDER BY name) FROM agents WHERE attached),'')
         FROM session WHERE workspace=?",
            [cwd],
            |row| {
                Ok(Summary {
                    id,
                    last_message: row.get(0)?,
                    subject: row.get(1)?,
                    agents: row.get(2)?,
                })
            },
        )
        .optional()?)
}
