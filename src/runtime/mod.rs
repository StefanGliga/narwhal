//! The native agents own model context and coding tools. Each runtime has an
//! independent event stream, including its private MCP connection and approvals.

mod agy;
mod codex;
mod models;
mod request;
mod rpc;

use std::{path::PathBuf, process::Stdio, time::Duration};

use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use tokio_stream::wrappers::UnboundedReceiverStream;

use crate::{
    chat::{MessageId, Outcome},
    config::{Agent, Backend, Permissions},
    mcp::{Bridge, Call, QuestionCall},
    question::QuestionId,
    store::{Image, NativeSession},
};

pub use models::{Model, available_models};
pub use request::{Request, RequestId};

fn diff(before: &str, after: &str) -> String {
    // Bound the search for a minimal diff on large rewrites. The fallback
    // still includes every change, with potentially larger replacement hunks.
    similar::TextDiff::configure()
        .timeout(Duration::from_millis(100))
        .diff_lines(before, after)
        .unified_diff()
        .to_string()
}

pub struct Delivery {
    pub id: MessageId,
    pub text: String,
    pub images: Vec<Image>,
}

impl Delivery {
    fn content(&self, backend: Backend) -> Vec<Value> {
        let mut items = vec![json!({"type": "text", "text": self.text})];
        for image in &self.images {
            let data = STANDARD.encode(&image.data);
            items.push(match backend {
                Backend::Codex => {
                    json!({"type": "image", "url": format!("data:{};base64,{data}", image.mime)})
                }
                Backend::Agy => json!({"type": "image", "mimeType": image.mime, "data": data}),
            });
        }
        items
    }
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub used: Option<u64>,
    pub capacity: Option<u64>,
    pub total: Option<u64>,
}

pub enum Event {
    Tool(Call),
    Ask(QuestionCall),
    QuestionClosed(QuestionId),
    Online {
        native_id: String,
        models: Vec<String>,
    },
    Finished(Vec<MessageId>, Outcome),
    Request(Request),
    Resolved(RequestId),
    Log(&'static str, String),
    Delta(&'static str, String),
    Flush,
    Usage(Usage),
    Warning(String),
    Offline(String),
}

pub enum Input {
    Deliver(Delivery),
    Interrupt,
}

pub struct Runtime {
    pub commands: mpsc::UnboundedSender<Input>,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Runtime {
    pub fn start(launch: Launch) -> (Self, UnboundedReceiverStream<Event>) {
        let (tx, events) = mpsc::unbounded_channel();
        let (commands, rx) = mpsc::unbounded_channel();
        let (shutdown, stop) = oneshot::channel();
        let task = tokio::spawn(async move {
            if let Err(error) = run(launch, tx.clone(), rx, stop).await {
                let _ = tx.send(Event::Offline(format!("{error:#}")));
            }
        });
        (
            Self {
                commands,
                shutdown,
                task,
            },
            UnboundedReceiverStream::new(events),
        )
    }

    pub fn stop(self) -> JoinHandle<()> {
        let _ = self.shutdown.send(());
        self.task
    }
}

pub struct Launch {
    pub agent: Agent,
    pub permissions: Permissions,
    pub native: NativeSession,
    pub workspace: PathBuf,
    pub executable: PathBuf,
}

async fn run(
    launch: Launch,
    tx: mpsc::UnboundedSender<Event>,
    rx: mpsc::UnboundedReceiver<Input>,
    stop: oneshot::Receiver<()>,
) -> Result<()> {
    let bridge = Bridge::bind()?;
    let agent = &launch.agent;
    let workspace = &launch.workspace;
    let native = launch.native;
    let command_path = launch.executable;
    let mut cmd = match agent.backend {
        Backend::Codex => codex::command(&command_path, &bridge.path)?,
        Backend::Agy => agy::command(launch.permissions),
    };
    let mut child = cmd
        .current_dir(workspace)
        .kill_on_drop(true)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {:?}", agent.backend))?;
    let mut errors = BufReader::new(child.stderr.take().context("missing stderr")?).lines();
    // Never let a verbose provider block on a full stderr pipe. Keep just the
    // tail for startup failures, out of the user's terminal and chat.
    let stderr = tokio::spawn(async move {
        let mut tail = std::collections::VecDeque::new();
        while let Ok(Some(line)) = errors.next_line().await {
            if tail.len() == 4 {
                tail.pop_front();
            }
            tail.push_back(line);
        }
        tail.into_iter().collect::<Vec<_>>().join("\n")
    });
    let mut peer = rpc::Peer::new(&mut child, tx.clone(), rx)?;
    let session = async {
        let cwd = workspace.to_str().context("workspace must be UTF-8")?;
        match agent.backend {
            Backend::Codex => {
                codex::run(&mut peer, agent, launch.permissions, native.id, cwd).await
            }
            Backend::Agy => {
                agy::run(
                    &mut peer,
                    agent,
                    native.id,
                    cwd,
                    &command_path,
                    &bridge.path,
                )
                .await
            }
        }
    };
    let outcome = tokio::select! {
        result = session => result,
        result = bridge.serve(tx) => result,
        _ = stop => Ok(()),
    };
    drop(peer);
    if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
        if let Some(pid) = child.id().and_then(|id| i32::try_from(id).ok()) {
            let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
        }
        let _ = child.kill().await;
    }
    if let Err(error) = outcome {
        if let Ok(Ok(tail)) = timeout(Duration::from_millis(200), stderr).await
            && !tail.is_empty()
        {
            return Err(error.context(tail));
        }
        return Err(error);
    }
    stderr.abort();
    Ok(())
}
