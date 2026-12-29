use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::process::Command;

use super::{
    Delivery, Event, Input, Usage,
    rpc::{self, Failure, Peer, Step, string},
};
use crate::{
    chat::{MessageId, Outcome},
    config::{Agent, Backend, Permissions},
};

pub(super) fn command(executable: &Path, socket: &Path) -> Result<Command> {
    let mut cmd = Command::new("codex");
    let exe = serde_json::to_string(executable)?;
    let args = serde_json::to_string(&json!(["mcp-bridge", socket]))?;
    // Apply the chat tool policy only to the server started by this process.
    cmd.args(["app-server","--stdio","-c"]).arg(format!(
        "mcp_servers.narwhal={{ command={exe}, args={args}, required=true, default_tools_approval_mode=\"approve\" }}"
    ));
    Ok(cmd)
}

pub(super) async fn run(
    peer: &mut Peer,
    agent: &Agent,
    native: Option<String>,
    cwd: &str,
) -> Result<()> {
    peer.call("initialize", json!({"clientInfo":rpc::client_info()}))
        .await?;
    peer.notify("initialized", json!({})).await?;
    let models = models(peer).await?;
    let mut params = json!({"cwd":cwd, "model":agent.model});
    if agent.permissions == Permissions::Unrestricted {
        params["sandbox"] = json!("danger-full-access");
        params["approvalPolicy"] = json!("never");
    }
    let method = if let Some(id) = native {
        params["threadId"] = json!(id);
        params["excludeTurns"] = json!(true);
        "thread/resume"
    } else {
        "thread/start"
    };
    let response = peer.call(method, params).await?;
    let thread = string(&response, "/thread/id")?;
    ensure!(
        response["model"] == agent.model,
        "Codex selected {} instead of {}",
        response["model"],
        agent.model
    );
    peer.emit(Event::Online {
        native_id: thread.clone(),
        models,
    });

    let mut turns = Turns::default();
    let mut streamed = HashSet::new();
    loop {
        match peer.next().await? {
            Step::Input(Input::Deliver(delivery)) => {
                turns.deliver(peer, &thread, agent, delivery).await?;
            }
            Step::Input(Input::Interrupt) => {
                if let Some(id) = turns.active.take() {
                    let params = json!({"threadId":thread,"turnId":id});
                    if let Err(e) = peer.call("turn/interrupt", params).await {
                        peer.emit(Event::Warning(format!("{e:#}")));
                    }
                }
            }
            Step::Notice(method, p) => {
                if p["threadId"].as_str().is_some_and(|id| id != thread) {
                    continue;
                }
                match method.as_str() {
                    "turn/completed" => turns.finished(peer, &p["turn"])?,
                    "item/agentMessage/delta"
                    | "item/plan/delta"
                    | "item/reasoning/summaryTextDelta" => {
                        let label = match method.as_str() {
                            "item/plan/delta" => "Plan",
                            "item/reasoning/summaryTextDelta" => "Summary",
                            _ => "Assistant",
                        };
                        if let Some(delta) = p["delta"].as_str() {
                            streamed.insert(string(&p, "/itemId")?);
                            peer.emit(Event::Delta(label, delta.to_owned()));
                        }
                    }
                    "item/started" => item_started(peer, &p["item"]),
                    "item/completed" => item_completed(peer, &p["item"], &mut streamed),
                    "thread/tokenUsage/updated" => {
                        let usage = &p["tokenUsage"];
                        peer.emit(Event::Usage(Usage {
                            used: usage["last"]["totalTokens"].as_u64(),
                            capacity: usage["modelContextWindow"].as_u64(),
                            total: usage["total"]["totalTokens"].as_u64(),
                        }));
                    }
                    "serverRequest/resolved" => {
                        peer.emit(Event::Resolved(serde_json::from_value(
                            p["requestId"].clone(),
                        )?));
                    }
                    "mcpServer/startupStatus/updated" if p["status"] == "failed" => {
                        let message = format!("MCP {} failed: {}", p["name"], p["error"]);
                        ensure!(p["name"] != "narwhal", "{message}");
                        peer.emit(Event::Warning(message));
                    }
                    "error" => {
                        if let Some(message) = p["error"]["message"].as_str() {
                            peer.emit(Event::Warning(message.to_owned()));
                        }
                    }
                    _ => {}
                }
            }
            Step::Reply(id, _) => anyhow::bail!("unexpected Codex response {id}"),
        }
    }
}

async fn models(peer: &mut Peer) -> Result<Vec<String>> {
    let mut models = vec![];
    let mut cursor = Value::Null;
    loop {
        let page = peer.call("model/list", json!({"cursor":cursor})).await?;
        for model in page["data"]
            .as_array()
            .context("missing Codex model list")?
        {
            let efforts = model["supportedReasoningEfforts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e["reasoningEffort"].as_str())
                .collect::<Vec<_>>();
            models.push(format!("{}  {}", string(model, "/id")?, efforts.join(" ")));
        }
        cursor = page["nextCursor"].clone();
        if cursor.is_null() {
            return Ok(models);
        }
    }
}

/// A completion for the previous turn may still be in the pipe when the
/// server tells us it has already ended. Track acknowledgements by turn ID.
#[derive(Default)]
struct Turns {
    active: Option<String>,
    messages: HashMap<String, Vec<MessageId>>,
}

impl Turns {
    async fn deliver(
        &mut self,
        peer: &mut Peer,
        thread: &str,
        agent: &Agent,
        delivery: Delivery,
    ) -> Result<()> {
        let mut params = json!({"threadId":thread,"input":delivery.content(Backend::Codex)});
        if let Some(id) = &self.active {
            params["expectedTurnId"] = json!(id);
            match peer.call("turn/steer", params.clone()).await {
                Ok(reply) => {
                    let actual = string(&reply, "/turnId")?;
                    ensure!(actual == *id, "steered an unexpected turn");
                    self.messages.entry(actual).or_default().push(delivery.id);
                    return Ok(());
                }
                Err(e)
                    if e.downcast_ref::<Failure>().is_some_and(|f| {
                        f.code == -32600 && f.message == "no active turn to steer"
                    }) =>
                {
                    self.active = None;
                    params
                        .as_object_mut()
                        .context("invalid turn parameters")?
                        .remove("expectedTurnId");
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(effort) = &agent.effort {
            params["effort"] = json!(effort);
        }
        let reply = peer.call("turn/start", params).await?;
        let id = string(&reply, "/turn/id")?;
        self.messages
            .entry(id.clone())
            .or_default()
            .push(delivery.id);
        self.active = Some(id);
        Ok(())
    }

    fn finished(&mut self, peer: &Peer, turn: &Value) -> Result<()> {
        let id = string(turn, "/id")?;
        if self.active.as_ref() == Some(&id) {
            self.active = None;
        }
        for message in self.messages.remove(&id).unwrap_or_default() {
            let outcome = match turn["status"].as_str() {
                Some("completed") => Outcome::Completed,
                Some("interrupted") => Outcome::Cancelled,
                _ => Outcome::Failed(
                    turn["error"]["message"]
                        .as_str()
                        .unwrap_or("Codex turn failed")
                        .into(),
                ),
            };
            peer.emit(Event::Finished(message, outcome));
        }
        Ok(())
    }
}

fn item_started(peer: &Peer, item: &Value) {
    let event = match item["type"].as_str() {
        Some("commandExecution") => Event::Log(
            "Command",
            item["command"].as_str().unwrap_or_default().into(),
        ),
        Some("mcpToolCall") => Event::Log(
            "Tool",
            format!(
                "{}.{} {}",
                item["server"].as_str().unwrap_or("MCP"),
                item["tool"].as_str().unwrap_or("tool"),
                item["arguments"]
            ),
        ),
        Some("fileChange") => Event::Log("Edit", format_changes(item)),
        Some("webSearch") => {
            Event::Log("Search", item["query"].as_str().unwrap_or_default().into())
        }
        Some("contextCompaction") => Event::Log("Context", "Compacting conversation".into()),
        _ => return,
    };
    peer.emit(event);
}

fn format_changes(item: &Value) -> String {
    item["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|change| {
            format!(
                "{}\n{}",
                change["path"].as_str().unwrap_or_default(),
                change["diff"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn item_completed(peer: &Peer, item: &Value, streamed: &mut HashSet<String>) {
    if item["id"].as_str().is_some_and(|id| streamed.remove(id)) {
        peer.emit(Event::Flush);
        return;
    }
    let event = match item["type"].as_str() {
        Some("agentMessage") => Event::Log(
            "Assistant",
            item["text"].as_str().unwrap_or_default().into(),
        ),
        Some("plan") => Event::Log("Plan", item["text"].as_str().unwrap_or_default().into()),
        Some("commandExecution") => Event::Log(
            "Output",
            format!(
                "{} · exit {}\n{}",
                item["status"].as_str().unwrap_or("done"),
                item["exitCode"],
                item["aggregatedOutput"].as_str().unwrap_or_default()
            ),
        ),
        Some("mcpToolCall") => {
            let result = if !item["error"].is_null() {
                &item["error"]
            } else {
                &item["result"]["content"]
            };
            let body = match result.as_array() {
                Some(items) => items
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                None => result.to_string(),
            };
            Event::Log("Result", body)
        }
        Some("fileChange") => Event::Log(
            "Edit result",
            item["status"].as_str().unwrap_or("finished").into(),
        ),
        _ => return,
    };
    peer.emit(event);
}
