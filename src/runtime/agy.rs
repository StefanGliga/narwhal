use std::{collections::BTreeSet, path::Path};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::process::Command;

use super::{
    Event, Input, Usage,
    rpc::{self, Peer, Step, string},
};
use crate::chat::{MessageId, Outcome};
use crate::config::{Agent, Backend, Permissions};

pub(super) fn command(permissions: Permissions) -> Command {
    let mut cmd = Command::new("agy");
    cmd.arg("acp");
    if permissions == Permissions::Unrestricted {
        cmd.arg("--dangerously-skip-permissions");
    }
    cmd
}

pub(super) async fn run(
    peer: &mut Peer,
    agent: &Agent,
    native: Option<String>,
    cwd: &str,
    executable: &Path,
    socket: &Path,
) -> Result<()> {
    let hello = peer
        .call(
            "initialize",
            json!({
                "protocolVersion": 1, "clientCapabilities": {}, "clientInfo": rpc::client_info()
            }),
        )
        .await?;
    ensure!(
        hello["protocolVersion"] == 1,
        "unsupported ACP version {}",
        hello["protocolVersion"]
    );
    let mut params = json!({
        "cwd": cwd,
        "mcpServers": [{
            "name": "narwhal", "command": executable,
            "args": ["mcp-bridge", socket], "env": []
        }],
    });
    let method = if let Some(id) = &native {
        params["sessionId"] = json!(id);
        "session/resume"
    } else {
        "session/new"
    };
    let response = peer.call(method, params).await?;
    let session = match native {
        Some(id) => id,
        None => string(&response, "/sessionId")?,
    };
    let mut config = response["configOptions"].clone();
    for (key, requested) in [
        ("model", Some(&agent.model)),
        ("thought_level", agent.effort.as_ref()),
    ] {
        let Some(value) = requested else { continue };
        if option(&config, key)?["currentValue"] != *value {
            let result = peer
                .call(
                    "session/set_config_option",
                    json!({
                        "sessionId": session, "configId": key, "value": value
                    }),
                )
                .await?;
            config = result["configOptions"].clone();
            ensure!(
                option(&config, key)?["currentValue"] == *value,
                "Antigravity did not select {key}={value}"
            );
        }
    }
    let models = values(&config, "model")?;
    peer.emit(Event::Online {
        native_id: session.clone(),
        models,
    });
    if let Ok(levels) = values(&config, "thought_level") {
        peer.emit(Event::Log("Reasoning levels", levels.join(" ")));
    }

    let mut turn = Turn::default();
    loop {
        match peer.next().await? {
            Step::Input(Input::Deliver(delivery)) => {
                let params =
                    json!({"sessionId": session, "prompt": delivery.content(Backend::Agy)});
                let id = peer.send("session/prompt", params).await?;
                turn.pending.insert(id);
                turn.messages.push(delivery.id);
                turn.answer = LastMessage::default();
            }
            Step::Input(Input::Interrupt) => {
                peer.notify("session/cancel", json!({"sessionId": session}))
                    .await?;
            }
            Step::Notice(method, p) if method == "session/update" && p["sessionId"] == session => {
                update(peer, &p["update"], &mut turn.answer);
            }
            Step::Notice(_, _) => {}
            Step::Reply(id, result) => {
                if let Ok(reply) = &result
                    && let Some(total) = reply["usage"]["totalTokens"].as_u64()
                {
                    peer.emit(Event::Usage(Usage {
                        total: Some(total),
                        ..Usage::default()
                    }));
                }
                if let Some(event) = turn.reply(id, result)? {
                    peer.emit(event);
                }
            }
        }
    }
}

/// On steering, Antigravity can acknowledge an earlier prompt with end_turn
/// while still generating tool calls and output. All overlapping prompts
/// belong to one turn. An error leaves its combined effects uncertain.
#[derive(Default)]
struct Turn {
    pending: BTreeSet<u64>,
    messages: Vec<MessageId>,
    answer: LastMessage,
    failure: Option<String>,
}

impl Turn {
    fn reply(&mut self, id: u64, result: Result<Value, rpc::Failure>) -> Result<Option<Event>> {
        ensure!(self.pending.remove(&id), "unexpected ACP response");
        let cancelled = match result {
            Ok(reply) if reply["stopReason"] == "end_turn" => false,
            Ok(reply) if reply["stopReason"] == "cancelled" => true,
            Ok(reply) => {
                self.failure = Some(format!("Antigravity stopped: {}", reply["stopReason"]));
                false
            }
            Err(error) => {
                self.failure = Some(error.to_string());
                false
            }
        };
        if !self.pending.is_empty() {
            return Ok(None);
        }
        let turn = std::mem::take(self);
        let outcome = match turn.failure {
            Some(error) => Outcome::Failed(error),
            None if cancelled => Outcome::Cancelled,
            None => Outcome::Completed(Some(turn.answer.text)),
        };
        Ok(Some(Event::Finished(turn.messages, outcome)))
    }
}

/// ACP streams text in chunks without a final-answer flag.
#[derive(Default)]
struct LastMessage {
    id: Option<String>,
    text: String,
}

fn option<'a>(config: &'a Value, key: &str) -> Result<&'a Value> {
    config
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| item["id"] == key)
        .with_context(|| format!("Antigravity has no {key} option"))
}

fn values(config: &Value, key: &str) -> Result<Vec<String>> {
    option(config, key)?["options"]
        .as_array()
        .context("missing ACP options")?
        .iter()
        .map(|v| string(v, "/value"))
        .collect()
}

fn update(peer: &Peer, u: &Value, answer: &mut LastMessage) {
    match u["sessionUpdate"].as_str() {
        Some("agent_message_chunk") => {
            let id = u["messageId"].as_str();
            if answer.id.as_deref() != id {
                if !answer.text.is_empty() {
                    peer.emit(Event::Flush);
                }
                answer.id = id.map(str::to_owned);
                answer.text.clear();
            }
            if let Some(text) = u["content"]["text"].as_str() {
                answer.text.push_str(text);
                peer.emit(Event::Delta("Assistant", text.to_owned()));
            }
        }
        Some("agent_thought_chunk") => {
            *answer = LastMessage::default();
            if let Some(text) = u["content"]["text"].as_str() {
                peer.emit(Event::Delta("Summary", text.to_owned()));
            }
        }
        Some("tool_call" | "tool_call_update") => {
            *answer = LastMessage::default();
            if u["sessionUpdate"] == "tool_call"
                && let Some(title) = u["title"].as_str()
            {
                let extra = if u["rawInput"].is_null() {
                    String::new()
                } else {
                    format!("\n{}", u["rawInput"])
                };
                peer.emit(Event::Log("Tool", format!("{title}{extra}")));
            }
            for block in u["content"].as_array().into_iter().flatten() {
                if let Some(text) = block["content"]["text"].as_str() {
                    peer.emit(Event::Log("Output", text.into()));
                }
                if block["type"] == "diff" {
                    let path = block["path"].as_str().unwrap_or("(unknown path)");
                    let before = block["oldText"].as_str().unwrap_or_default();
                    let after = block["newText"].as_str().unwrap_or_default();
                    let changes = super::diff(before, after);
                    peer.emit(Event::Log("Edit", format!("{path}\n{changes}")));
                }
            }
            if u["status"] == "failed" {
                peer.emit(Event::Warning(format!("Tool failed: {}", u["rawOutput"])));
            }
        }
        Some("plan") => {
            *answer = LastMessage::default();
            peer.emit(Event::Log("Plan", u["entries"].to_string()));
        }
        Some("usage_update") => peer.emit(Event::Usage(Usage {
            used: u["used"].as_u64(),
            capacity: u["size"].as_u64(),
            total: None,
        })),
        _ => {}
    }
}
