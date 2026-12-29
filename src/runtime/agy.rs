use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::process::Command;

use super::{
    Event, Input, Usage,
    rpc::{self, Peer, Step, string},
};
use crate::chat::Outcome;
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
                "protocolVersion":1, "clientCapabilities":{}, "clientInfo":rpc::client_info()
            }),
        )
        .await?;
    ensure!(
        hello["protocolVersion"] == 1,
        "unsupported ACP version {}",
        hello["protocolVersion"]
    );
    let mut params = json!({
        "cwd":cwd,
        "mcpServers":[{"name":"narwhal","command":executable,"args":["mcp-bridge",socket],"env":[]}],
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
                        "sessionId":session,"configId":key,"value":value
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

    // ACP completes session/prompt only after generation. Sending a second
    // request while one is pending is how Antigravity steers the active turn.
    let mut prompts = BTreeMap::new();
    loop {
        match peer.next().await? {
            Step::Input(Input::Deliver(delivery)) => {
                let params = json!({"sessionId":session,"prompt":delivery.content(Backend::Agy)});
                let id = peer.send("session/prompt", params).await?;
                prompts.insert(id, delivery.id);
            }
            Step::Input(Input::Interrupt) => {
                peer.notify("session/cancel", json!({"sessionId":session}))
                    .await?;
            }
            Step::Notice(method, p) if method == "session/update" && p["sessionId"] == session => {
                update(peer, &p["update"]);
            }
            Step::Notice(_, _) => {}
            Step::Reply(id, result) => {
                let message = prompts.remove(&id).context("unexpected ACP response")?;
                match result {
                    Ok(reply) => {
                        if let Some(total) = reply["usage"]["totalTokens"].as_u64() {
                            peer.emit(Event::Usage(Usage {
                                total: Some(total),
                                ..Usage::default()
                            }));
                        }
                        let outcome = match reply["stopReason"].as_str() {
                            Some("end_turn") => Outcome::Completed,
                            Some("cancelled") => Outcome::Cancelled,
                            _ => Outcome::Failed(format!(
                                "Antigravity stopped: {}",
                                reply["stopReason"]
                            )),
                        };
                        peer.emit(Event::Finished(message, outcome));
                    }
                    Err(e) => peer.emit(Event::Finished(message, Outcome::Failed(e.to_string()))),
                }
            }
        }
    }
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

fn update(peer: &Peer, u: &Value) {
    match u["sessionUpdate"].as_str() {
        Some("agent_message_chunk" | "agent_thought_chunk") => {
            let label = if u["sessionUpdate"] == "agent_message_chunk" {
                "Assistant"
            } else {
                "Summary"
            };
            if let Some(text) = u["content"]["text"].as_str() {
                peer.emit(Event::Delta(label, text.to_owned()));
            }
        }
        Some("tool_call" | "tool_call_update") => {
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
                    peer.emit(Event::Log(
                        "Edit",
                        format!(
                            "{}\n- {}\n+ {}",
                            block["path"].as_str().unwrap_or_default(),
                            block["oldText"]
                                .as_str()
                                .unwrap_or_default()
                                .replace('\n', "\n- "),
                            block["newText"]
                                .as_str()
                                .unwrap_or_default()
                                .replace('\n', "\n+ ")
                        ),
                    ));
                }
            }
            if u["status"] == "failed" {
                peer.emit(Event::Warning(format!("Tool failed: {}", u["rawOutput"])));
            }
        }
        Some("plan") => peer.emit(Event::Log("Plan", u["entries"].to_string())),
        Some("usage_update") => peer.emit(Event::Usage(Usage {
            used: u["used"].as_u64(),
            capacity: u["size"].as_u64(),
            total: None,
        })),
        _ => {}
    }
}
