use std::collections::VecDeque;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
    sync::mpsc,
};

use super::{
    Event, Input, Request, RequestId,
    request::{Answer, Edits},
};

#[derive(Debug, Deserialize, thiserror::Error)]
#[error("RPC {code}: {message}")]
pub struct Failure {
    pub code: i64,
    pub message: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Frame {
    Method {
        method: String,
        id: Option<RequestId>,
        #[serde(default)]
        params: Value,
    },
    Error {
        id: u64,
        error: Failure,
    },
    Response {
        id: u64,
        result: Value,
    },
}

pub enum Step {
    Input(Input),
    Notice(String, Value),
    Reply(u64, Result<Value, Failure>),
}

pub struct Peer {
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    seq: u64,
    events: mpsc::UnboundedSender<Event>,
    commands: mpsc::UnboundedReceiver<Input>,
    answers: mpsc::UnboundedSender<Answer>,
    replies: mpsc::UnboundedReceiver<Answer>,
    deferred: VecDeque<Step>,
    edits: Edits,
}

impl Peer {
    pub fn new(
        child: &mut Child,
        events: mpsc::UnboundedSender<Event>,
        commands: mpsc::UnboundedReceiver<Input>,
    ) -> Result<Self> {
        let (answers, replies) = mpsc::unbounded_channel();
        Ok(Self {
            stdin: child.stdin.take().context("missing stdin")?,
            lines: BufReader::new(child.stdout.take().context("missing stdout")?).lines(),
            seq: 0,
            events,
            commands,
            answers,
            replies,
            deferred: VecDeque::new(),
            edits: Edits::default(),
        })
    }

    pub fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    async fn write(&mut self, frame: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&frame)?;
        bytes.push(b'\n');
        self.stdin
            .write_all(&bytes)
            .await
            .context("writing to native agent")
    }

    pub async fn send(&mut self, method: &str, params: Value) -> Result<u64> {
        self.seq += 1;
        self.write(json!({"jsonrpc": "2.0", "id": self.seq, "method": method, "params": params}))
            .await?;
        Ok(self.seq)
    }

    pub async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.write(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }

    /// Short requests such as turn/start have an acknowledgement independent of
    /// generation. Keep notifications ordered, and service approvals while waiting.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.send(method, params).await?;
        loop {
            match self.read(false).await? {
                Step::Reply(got, result) if got == id => {
                    return result.with_context(|| method.to_owned());
                }
                other => self.deferred.push_back(other),
            }
        }
    }

    pub async fn next(&mut self) -> Result<Step> {
        if let Some(step) = self.deferred.pop_front() {
            return Ok(step);
        }
        self.read(true).await
    }

    async fn read(&mut self, commands: bool) -> Result<Step> {
        loop {
            let line = tokio::select! {
                line = self.lines.next_line() => line?.context("native agent closed its output")?,
                Some(Answer { id, result }) = self.replies.recv() => {
                    self.write(json!({"jsonrpc": "2.0", "id": id, "result": result})).await?;
                    continue;
                }
                Some(input) = self.commands.recv(), if commands => return Ok(Step::Input(input)),
            };
            let frame: Frame = serde_json::from_str(&line).context("malformed JSON-RPC frame")?;
            match frame {
                Frame::Method {
                    method,
                    id: Some(id),
                    params,
                } => match Request::parse(
                    id.clone(),
                    &method,
                    params,
                    &self.edits,
                    self.answers.clone(),
                ) {
                    Ok(request) => self.emit(Event::Request(request)),
                    Err(error) => {
                        self.emit(Event::Warning(format!(
                            "Unable to handle {method}: {error}"
                        )));
                        self.write(json!({
                            "jsonrpc": "2.0", "id": id,
                            "error": {"code": -32601, "message": error.to_string()}
                        }))
                        .await?;
                    }
                },
                Frame::Method {
                    method,
                    id: None,
                    params,
                } => {
                    self.edits.observe(&method, &params);
                    return Ok(Step::Notice(method, params));
                }
                Frame::Error { id, error } => return Ok(Step::Reply(id, Err(error))),
                Frame::Response { id, result } => return Ok(Step::Reply(id, Ok(result))),
            }
        }
    }
}

pub fn string(value: &Value, path: &str) -> Result<String> {
    match value
        .pointer(path)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(text) => Ok(text.to_owned()),
        None => bail!("native agent did not return {path}"),
    }
}

pub fn client_info() -> Value {
    json!({"name": "narwhal", "title": "Narwhal", "version": env!("CARGO_PKG_VERSION")})
}
