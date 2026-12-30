use std::{
    collections::{BTreeSet, VecDeque},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::{
    Event, Input, Usage,
    rpc::{self, Peer, Step, string},
};
use crate::chat::{MessageId, Outcome};
use crate::config::{Backend, Permissions};

pub(super) struct Session {
    id: String,
    inject: bool,
}

pub(super) async fn connect(
    peer: &mut Peer,
    launch: &super::Launch,
    cwd: &str,
    socket: &Path,
) -> Result<Session> {
    let agent = &launch.agent;
    let native = launch.native.id.clone();
    let permissions = launch.permissions;
    let executable = &launch.executable;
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
    if agent.backend == Backend::Claude {
        // Scope pre-approval to the private MCP server Narwhal supplies.
        params["_meta"] = json!({"claudeCode":{"options":{"allowedTools":["mcp__narwhal__*"]}}});
    }
    let method = if let Some(id) = &native {
        params["sessionId"] = json!(id);
        let caps = &hello["agentCapabilities"];
        if caps["sessionCapabilities"]["resume"].is_null() && caps["loadSession"] == true {
            "session/load"
        } else {
            "session/resume"
        }
    } else {
        "session/new"
    };
    let response = peer.call(method, params).await?;
    let session = match native {
        Some(id) => id,
        None => string(&response, "/sessionId")?,
    };
    let mut config = response["configOptions"].clone();
    let bypass = agent.backend == Backend::Claude && permissions == Permissions::Unrestricted;
    // Some ACP agents expose no model selector. "default" leaves their choice intact.
    let use_default =
        agent.model == "default" && !values(&config, "model").iter().any(|m| m == "default");
    if !use_default && option(&config, "model").is_none() {
        ensure!(
            response["models"].is_object(),
            "client has no model selector, use default"
        );
        if response["models"]["currentModelId"] != agent.model {
            peer.call(
                "session/set_model",
                json!({"sessionId":session,"modelId":agent.model}),
            )
            .await?;
        }
    }
    let select_model = !use_default && option(&config, "model").is_some();
    for (key, requested) in [
        ("model", select_model.then_some(agent.model.as_str())),
        ("effort", agent.effort.as_deref()),
        ("mode", bypass.then_some("bypassPermissions")),
    ] {
        let Some(value) = requested else { continue };
        // The selected model can change which effort control is offered.
        let key = if key == "effort" {
            effort_key(&config)
        } else {
            key
        };
        let current = option(&config, key)
            .with_context(|| format!("{} has no {key} option", agent.backend.label()))?;
        if current["currentValue"] != value {
            let result = peer
                .call(
                    "session/set_config_option",
                    json!({"sessionId":session, "configId":key,"value":value}),
                )
                .await?;
            config = result["configOptions"].clone();
            ensure!(
                option(&config, key).is_some_and(|o| o["currentValue"] == value),
                "{} did not select {key}={value}",
                agent.backend.label()
            );
        }
    }
    let mut models = values(&config, "model");
    if models.is_empty() {
        models = response["models"]["availableModels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["modelId"].as_str().map(str::to_owned))
            .collect();
    }
    let inject = hello["_meta"]["steering"]["supported"] == true;
    let steering = inject
        || agent.backend == Backend::Agy
        || hello["agentCapabilities"]["_meta"]["claudeCode"]["promptQueueing"] == true
        || launch.custom.as_ref().is_some_and(|c| c.steering);
    peer.emit(Event::Online {
        steering,
        native_id: session.clone(),
        models,
    });
    if let Some(current) = option(&config, "model").and_then(|o| o["currentValue"].as_str()) {
        peer.emit(Event::Log("Model", current.to_owned()));
    }
    let levels = values(&config, effort_key(&config));
    if !levels.is_empty() {
        peer.emit(Event::Log("Reasoning levels", levels.join(" ")));
    }

    Ok(Session {
        id: session,
        inject,
    })
}

pub(super) async fn run(
    peer: &mut Peer,
    Session {
        id: session,
        inject,
    }: Session,
) -> Result<()> {
    let mut turn = Turn::default();
    let mut waiting = VecDeque::new();
    loop {
        let step = if turn.pending.is_empty()
            && let Some(delivery) = waiting.pop_front()
        {
            Step::Input(Input::Deliver(delivery))
        } else {
            peer.next().await?
        };
        match step {
            Step::Input(Input::Deliver(delivery)) => {
                let params =
                    json!({"sessionId": session, "prompt": delivery.content(super::Protocol::Acp)});
                if inject && !turn.pending.is_empty() {
                    // OpenCode rejects overlapping prompts. If it has already
                    // finished, wait for the original acknowledgement before
                    // starting the next prompt, keeping later inputs in order.
                    if !waiting.is_empty() {
                        waiting.push_back(delivery);
                        continue;
                    }
                    let reply = peer.call("_session/steering", params).await?;
                    match reply["outcome"].as_str() {
                        Some("injected") => {}
                        Some("promptRequired") => {
                            waiting.push_back(delivery);
                            continue;
                        }
                        _ => anyhow::bail!("unexpected ACP steering outcome"),
                    }
                } else {
                    let id = peer.send("session/prompt", params).await?;
                    turn.pending.insert(id);
                }
                turn.messages.push(delivery.id);
                turn.answer = LastMessage::default();
            }
            Step::Input(Input::Interrupt) => {
                if !waiting.is_empty() {
                    peer.emit(Event::Finished(
                        waiting.drain(..).map(|d| d.id).collect(),
                        Outcome::Cancelled,
                    ));
                }
                peer.notify("session/cancel", json!({"sessionId": session}))
                    .await?;
            }
            Step::Notice(method, p) if method == "session/update" && p["sessionId"] == session => {
                // session/load replays the transcript before its response.
                if turn.pending.is_empty() {
                    continue;
                }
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
                self.failure = Some(format!("ACP client stopped: {}", reply["stopReason"]));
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

fn effort_key(config: &Value) -> &'static str {
    if option(config, "thought_level").is_some() {
        "thought_level"
    } else {
        "effort"
    }
}

fn option<'a>(config: &'a Value, key: &str) -> Option<&'a Value> {
    config.as_array()?.iter().find(|item| item["id"] == key)
}

fn values(config: &Value, key: &str) -> Vec<String> {
    let mut result = vec![];
    if let Some(entry) = option(config, key) {
        for item in entry["options"].as_array().into_iter().flatten() {
            let entries = item["options"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_else(|| std::slice::from_ref(item));
            result.extend(
                entries
                    .iter()
                    .filter_map(|v| v["value"].as_str().map(str::to_owned)),
            );
        }
    }
    result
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
