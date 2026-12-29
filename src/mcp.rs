//! One private socket per native runtime. The stdio child is just a byte relay.
//! Its connection to the owner determines the sender, including after a reconnect.

use std::{
    collections::BTreeSet,
    fs::Permissions,
    io,
    net::Shutdown,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rmcp::{
    ServiceExt, handler::server::wrapper::Parameters, model::MetaObject, schemars, tool,
    tool_router,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::UnixListener,
    sync::{mpsc, oneshot},
    task::JoinSet,
};

use crate::{
    chat::{Channel, Chat, Handle, MessageId},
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
}

impl Call {
    /// The receipt depends only on the local transaction, never on a peer's response.
    pub fn resolve(self, from: &Handle, store: &mut Store) -> Option<Change> {
        let result = self.action.run(from, store);
        let (reply, change) = match result {
            Ok((response, change)) => (Ok(response.to_string()), change),
            Err(error) => (Err(format!("{error:#}")), None),
        };
        let _ = self.reply.send(reply);
        change
    }
}

impl Action {
    fn run(self, from: &Handle, store: &mut Store) -> Result<(Value, Option<Change>)> {
        let directory = store.directory();
        ensure!(
            directory.agents.contains_key(from),
            "agent no longer attached"
        );
        match self {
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
                    .map(|a| json!({"name": a.name, "model": a.model}))
                    .collect::<Vec<_>>();
                Ok((
                    json!({
                        "you": from, "human": directory.human, "agents": agents,
                        "common": "#common", "groups": groups,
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
struct Tools(mpsc::UnboundedSender<Event>);

impl Tools {
    async fn request(&self, action: Action) -> Result<String, String> {
        let (reply, result) = oneshot::channel();
        self.0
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
    /// Publish a message in Narwhal. This is the only way to talk to the human or other agents.
    #[tool(meta = always_load(), annotations(destructive_hint = false, open_world_hint = false))]
    async fn send_message(
        &self,
        Parameters(request): Parameters<SendMessage>,
    ) -> Result<String, String> {
        self.request(Action::Send(request)).await
    }

    /// Create a group chat with selected participants. No message is sent until you post.
    #[tool(meta = always_load(), annotations(destructive_hint = false, open_world_hint = false))]
    async fn create_chat(
        &self,
        Parameters(request): Parameters<CreateChat>,
    ) -> Result<String, String> {
        self.request(Action::Create(request)).await
    }

    /// List the current roster, your identity and your accessible chats.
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
                    let tools = Tools(tx.clone());
                    clients.spawn(async move {
                        tools.serve(stream).await?.waiting().await?;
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
