use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;

use super::{
    Delivery, Event, Input, Usage,
    rpc::{self, Failure, Peer, Step, string},
};
use crate::{
    chat::{MessageId, Outcome},
    config::{Agent, Permissions},
};

pub(super) fn command(executable: &Path, socket: &Path) -> Result<Command> {
    let mut cmd = Command::new("codex");
    let exe = serde_json::to_string(executable)?;
    let args = serde_json::to_string(&json!(["mcp-bridge", socket]))?;
    // Leave time for a human to answer a blocking question. Scope both the
    // timeout and the tool policy to this process's private Narwhal server.
    cmd.args(["app-server","--stdio","-c"]).arg(format!(
        "mcp_servers.narwhal={{ command={exe}, args={args}, required=true, tool_timeout_sec=3600, default_tools_approval_mode=\"approve\" }}"
    ));
    Ok(cmd)
}

pub(super) async fn run(
    peer: &mut Peer,
    agent: &Agent,
    permissions: Permissions,
    native: Option<String>,
    cwd: &str,
) -> Result<()> {
    peer.call(
        "initialize",
        json!({"clientInfo": rpc::client_info(), "capabilities": {"experimentalApi": true}}),
    )
    .await?;
    peer.notify("initialized", json!({})).await?;
    let models = models(peer).await?;
    let params = json!({"cwd": cwd, "model": agent.model});
    let response = match native {
        None => peer.call("thread/start", params).await?,
        Some(id) => resume(peer, params, id).await?,
    };
    let thread = string(&response, "/thread/id")?;
    ensure!(
        response["model"] == agent.model,
        "Codex selected {} instead of {}",
        response["model"],
        agent.model
    );
    peer.emit(Event::Online {
        steering: true,
        native_id: thread.clone(),
        models,
    });

    if permissions == Permissions::Unrestricted {
        peer.emit(Event::Log(
            "Codex policy",
            "Unrestricted turns · no approvals".into(),
        ));
    } else if let Some(sandbox) = response["sandbox"]["type"].as_str() {
        let approval = &response["approvalPolicy"];
        peer.emit(Event::Log(
            "Codex policy",
            format!("{sandbox} · approvals {approval}"),
        ));
    }
    let mut turns = Turns::default();
    let mut streamed = HashSet::new();
    loop {
        match peer.next().await? {
            Step::Input(Input::Deliver(delivery)) => {
                turns
                    .deliver(peer, &thread, agent, permissions, delivery)
                    .await?;
            }
            Step::Input(Input::Interrupt) => {
                if let Some(id) = turns.active.take() {
                    let params = json!({"threadId": thread, "turnId": id});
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
                    "item/completed" => {
                        if let Some(turn) = p["turnId"]
                            .as_str()
                            .and_then(|id| turns.pending.get_mut(id))
                        {
                            turn.observe(&p["item"]);
                        }
                        item_completed(peer, &p["item"], &mut streamed);
                    }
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

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Policy {
    approval_policy: Value,
    approvals_reviewer: String,
    active_permission_profile: Option<Profile>,
    sandbox: Value,
}

#[derive(Deserialize, PartialEq)]
struct Profile {
    id: String,
}

// A resumed Codex thread otherwise inherits the last turn's permissions,
// including a previous --yolo. config/read can omit trust-derived defaults.
// An ephemeral thread resolves the actual policy without issuing a model call.
async fn resume(peer: &mut Peer, mut params: Value, id: String) -> Result<Value> {
    let mut probe = params.clone();
    probe["ephemeral"] = json!(true);
    let fresh = peer.call("thread/start", probe).await?;
    let temporary = string(&fresh, "/thread/id")?;
    peer.call("thread/unsubscribe", json!({"threadId": temporary}))
        .await?;
    let policy: Policy = serde_json::from_value(fresh).context("reading Codex's current policy")?;
    params["threadId"] = json!(id);
    params["excludeTurns"] = json!(true);
    params["approvalPolicy"] = policy.approval_policy.clone();
    params["approvalsReviewer"] = json!(policy.approvals_reviewer);
    if let Some(profile) = &policy.active_permission_profile {
        params["permissions"] = json!(profile.id);
    } else {
        params["sandbox"] = json!(match policy.sandbox["type"].as_str() {
            Some("readOnly") => "read-only",
            Some("workspaceWrite") => "workspace-write",
            Some("dangerFullAccess") => "danger-full-access",
            _ => anyhow::bail!("Codex did not supply a resumable permission profile"),
        });
    }
    let result = peer.call("thread/resume", params).await?;
    let resumed: Policy =
        serde_json::from_value(result.clone()).context("reading resumed Codex policy")?;
    ensure!(
        resumed == policy,
        "Codex resumed with different permissions than a fresh thread. No input sent."
    );
    Ok(result)
}

async fn models(peer: &mut Peer) -> Result<Vec<String>> {
    let mut models = vec![];
    let mut cursor = Value::Null;
    loop {
        let page = peer.call("model/list", json!({"cursor": cursor})).await?;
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
    pending: HashMap<String, Turn>,
}

#[derive(Default)]
struct Turn {
    messages: Vec<MessageId>,
    answer: Option<String>,
}

impl Turn {
    // Only the trailing answer counts. A provider can omit the phase, so
    // another tool or input must invalidate even an unphased candidate.
    fn observe(&mut self, item: &Value) {
        self.answer = match item["type"].as_str() {
            Some("subAgentActivity" | "contextCompaction") => return,
            Some("agentMessage")
                if item["delivery"].is_null()
                    && item["questions"].as_array().is_none_or(Vec::is_empty)
                    && (item["phase"].is_null() || item["phase"] == "final_answer") =>
            {
                item["text"].as_str().map(str::to_owned)
            }
            _ => None,
        };
    }

    fn finish(self, turn: &Value) -> Event {
        let outcome = match turn["status"].as_str() {
            Some("completed") => Outcome::Completed(self.answer),
            Some("interrupted") => Outcome::Cancelled,
            _ => Outcome::Failed(
                turn["error"]["message"]
                    .as_str()
                    .unwrap_or("Codex turn failed")
                    .into(),
            ),
        };
        Event::Finished(self.messages, outcome)
    }
}

impl Turns {
    async fn deliver(
        &mut self,
        peer: &mut Peer,
        thread: &str,
        agent: &Agent,
        permissions: Permissions,
        delivery: Delivery,
    ) -> Result<()> {
        let mut params =
            json!({"threadId": thread, "input": delivery.content(super::Protocol::Codex)});
        if let Some(id) = &self.active {
            params["expectedTurnId"] = json!(id);
            match peer.call("turn/steer", params.clone()).await {
                Ok(reply) => {
                    let actual = string(&reply, "/turnId")?;
                    ensure!(actual == *id, "steered an unexpected turn");
                    self.pending
                        .entry(actual)
                        .or_default()
                        .messages
                        .push(delivery.id);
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
        // Thread-level sandbox overrides also persist project trust in Codex's
        // global config. Turn-level settings scope this choice to the work.
        if permissions == Permissions::Unrestricted {
            params["sandboxPolicy"] = json!({"type": "dangerFullAccess"});
            params["approvalPolicy"] = json!("never");
        }
        if let Some(effort) = &agent.effort {
            params["effort"] = json!(effort);
        }
        let reply = peer.call("turn/start", params).await?;
        let id = string(&reply, "/turn/id")?;
        self.pending
            .entry(id.clone())
            .or_default()
            .messages
            .push(delivery.id);
        self.active = Some(id);
        Ok(())
    }

    fn finished(&mut self, peer: &Peer, turn: &Value) -> Result<()> {
        let id = string(turn, "/id")?;
        if self.active.as_ref() == Some(&id) {
            self.active = None;
        }
        if let Some(pending) = self.pending.remove(&id) {
            peer.emit(pending.finish(turn));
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

pub(super) fn format_changes(item: &Value) -> String {
    item["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|change| {
            let path = change["path"].as_str().unwrap_or("(unknown path)");
            let diff = change["diff"].as_str().unwrap_or_default();
            match change["kind"]["type"].as_str() {
                Some("add") => format!("Add {path}\n{}", super::diff("", diff)),
                Some("delete") => format!("Delete {path}\n{}", super::diff(diff, "")),
                Some("update") => match change["kind"]["move_path"].as_str() {
                    Some(to) => format!("Move {path} → {to}\n{diff}"),
                    None => format!("Update {path}\n{diff}"),
                },
                _ => change.to_string(),
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_reports_only_the_last_answer_intended_for_its_caller() {
        let completed = json!({"status":"completed"});
        let legacy = json!({"type":"agentMessage", "text":"unphased"});
        for item in [
            json!({"type":"agentMessage", "phase":"commentary", "text":"progress"}),
            json!({"type":"agentMessage", "phase":"partial_answer", "text":"partial"}),
            json!({"type":"agentMessage", "delivery":"async", "text":"private update"}),
            json!({"type":"agentMessage", "questions":[{"question":"Private?"}], "text":"question"}),
            json!({"type":"mcpToolCall", "result":{"content":[{"text":"sensitive"}]}}),
        ] {
            let mut turn = Turn::default();
            turn.observe(&legacy);
            turn.observe(&item);
            assert!(
                matches!(
                    turn.finish(&completed),
                    Event::Finished(_, Outcome::Completed(None))
                ),
                "reported private content after {item}"
            );
        }

        let mut turn = Turn::default();
        turn.observe(&legacy);
        assert!(matches!(
            turn.finish(&completed),
            Event::Finished(_, Outcome::Completed(Some(text))) if text == "unphased"
        ));
        let mut turn = Turn::default();
        let answer = json!({"type":"agentMessage", "phase":"final_answer", "text":"finished"});
        turn.observe(&answer);
        turn.observe(&json!({"type":"subAgentActivity", "kind":"completed"}));
        assert!(matches!(
            turn.finish(&completed),
            Event::Finished(_, Outcome::Completed(Some(text))) if text == "finished"
        ));
        let mut interrupted = Turn::default();
        interrupted.observe(&answer);
        assert!(matches!(
            interrupted.finish(&json!({"status":"interrupted"})),
            Event::Finished(_, Outcome::Cancelled)
        ));
    }
}
