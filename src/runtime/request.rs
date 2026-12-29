//! Translate provider requests into explicit, one-shot human decisions.

use std::collections::HashMap;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Number(i64),
    Text(String),
}

pub(super) struct Answer {
    pub id: RequestId,
    pub result: Value,
}

pub struct Request {
    pub id: RequestId,
    pub title: String,
    pub details: String,
    form: Form,
    decline: Value,
    reply: mpsc::UnboundedSender<Answer>,
}

enum Form {
    Permission(Value),
    Questions(Vec<String>),
    Elicitation,
}

#[derive(Deserialize)]
struct Question {
    id: String,
    question: String,
    options: Option<Vec<OptionText>>,
}

#[derive(Deserialize)]
struct OptionText {
    label: String,
    description: String,
}

fn describe(params: &Value, fields: &[(&str, &str)]) -> Result<String> {
    let mut lines = Vec::new();
    for (key, label) in fields {
        let value = &params[*key];
        if value.is_null() {
            continue;
        }
        let text = match value.as_str() {
            Some(text) => text.to_owned(),
            None => serde_json::to_string_pretty(value)?,
        };
        lines.push(format!("{label}  {text}"));
    }
    if lines.is_empty() {
        return Ok(serde_json::to_string_pretty(params)?);
    }
    Ok(lines.join("\n\n"))
}

#[derive(Hash, PartialEq, Eq)]
struct EditKey {
    thread: String,
    turn: String,
    item: String,
}

impl EditKey {
    fn read(params: &Value, item: &Value) -> Option<Self> {
        Some(Self {
            thread: params["threadId"].as_str()?.to_owned(),
            turn: params["turnId"].as_str()?.to_owned(),
            item: item.as_str()?.to_owned(),
        })
    }
}

/// Codex sends the proposed patch separately from the approval callback.
/// Associate them in wire order, even while a turn acknowledgement is pending.
#[derive(Default)]
pub(super) struct Edits(HashMap<EditKey, String>);

impl Edits {
    pub fn observe(&mut self, method: &str, p: &Value) {
        let item = &p["item"];
        if item["type"] != "fileChange" {
            return;
        }
        let Some(key) = EditKey::read(p, &item["id"]) else {
            return;
        };
        match method {
            "item/started" => {
                self.0.insert(key, super::codex::format_changes(item));
            }
            "item/completed" => {
                self.0.remove(&key);
            }
            _ => {}
        }
    }
}

impl Request {
    pub(super) fn parse(
        id: RequestId,
        method: &str,
        mut p: Value,
        edits: &Edits,
        reply: mpsc::UnboundedSender<Answer>,
    ) -> Result<Self> {
        let mut details = String::new();
        let (title, form, decline) = match method {
            "session/request_permission" => {
                let options = p["options"]
                    .as_array()
                    .context("missing permission options")?;
                let select = |kind| {
                    options
                        .iter()
                        .find(|o| o["kind"] == kind)
                        .and_then(|o| o["optionId"].as_str())
                        .map(|id| json!({"outcome": {"outcome": "selected", "optionId": id}}))
                };
                let allow = select("allow_once").context("no one-time approval option")?;
                let deny = select("reject_once")
                    .unwrap_or_else(|| json!({"outcome": {"outcome": "cancelled"}}));
                details = describe(
                    &p["toolCall"],
                    &[
                        ("title", "Action"),
                        ("rawInput", "Arguments"),
                        ("locations", "Files"),
                        ("content", "Details"),
                    ],
                )?;
                ("Tool permission", Form::Permission(allow), deny)
            }
            "item/commandExecution/requestApproval" => {
                details = describe(
                    &p,
                    &[
                        ("command", "Command"),
                        ("cwd", "Directory"),
                        ("reason", "Reason"),
                        ("networkApprovalContext", "Network access"),
                        ("environmentId", "Environment"),
                    ],
                )?;
                let decisions = p["availableDecisions"].as_array();
                let allowed =
                    |choice: &str| decisions.is_none_or(|list| list.iter().any(|o| o == choice));
                ensure!(allowed("accept"), "one-time approval unavailable");
                let deny = if allowed("decline") {
                    "decline"
                } else {
                    "cancel"
                };
                (
                    "Run command",
                    Form::Permission(json!({"decision": "accept"})),
                    json!({"decision": deny}),
                )
            }
            "item/fileChange/requestApproval" => {
                if let Some(patch) =
                    EditKey::read(&p, &p["itemId"]).and_then(|key| edits.0.get(&key))
                {
                    p["diff"] = json!(patch);
                }
                details = describe(
                    &p,
                    &[
                        ("reason", "Reason"),
                        ("grantRoot", "Write access for the rest of this session"),
                        ("diff", "Proposed changes"),
                    ],
                )?;
                (
                    "Apply file changes",
                    Form::Permission(json!({"decision": "accept"})),
                    json!({"decision": "decline"}),
                )
            }
            "item/permissions/requestApproval" => {
                details = describe(
                    &p,
                    &[
                        ("permissions", "Requested access"),
                        ("cwd", "Directory"),
                        ("reason", "Reason"),
                        ("environmentId", "Environment"),
                    ],
                )?;
                (
                    "Grant permissions for this turn",
                    Form::Permission(json!({"permissions": p["permissions"], "scope": "turn"})),
                    json!({"permissions": {}, "scope": "turn"}),
                )
            }
            "item/tool/requestUserInput" => {
                let questions: Vec<Question> = serde_json::from_value(p["questions"].clone())?;
                let mut ids = Vec::new();
                for question in questions {
                    details.push_str(&format!("{}\n", question.question));
                    for option in question.options.unwrap_or_default() {
                        details.push_str(&format!("  {} — {}\n", option.label, option.description));
                    }
                    ids.push(question.id);
                }
                ensure!(!ids.is_empty(), "empty question list");
                (
                    "Agent question",
                    Form::Questions(ids),
                    json!({"answers": {}}),
                )
            }
            "mcpServer/elicitation/request" => {
                details = serde_json::to_string_pretty(&p)?;
                let kind = if p["requestedSchema"]["properties"]
                    .as_object()
                    .is_some_and(|o| !o.is_empty())
                {
                    Form::Elicitation
                } else {
                    Form::Permission(json!({"action": "accept", "content": {}}))
                };
                ("MCP request", kind, json!({"action": "decline"}))
            }
            _ => bail!("unsupported request {method}"),
        };
        Ok(Self {
            id,
            title: title.into(),
            details,
            form,
            decline,
            reply,
        })
    }

    pub fn is_permission(&self) -> bool {
        matches!(self.form, Form::Permission(_))
    }

    pub fn hint(&self) -> &'static str {
        match &self.form {
            Form::Permission(_) => "Ctrl+Y approve  ·  Ctrl+N deny",
            Form::Questions(ids) if ids.len() == 1 => {
                "Type a reply and press Enter  ·  Ctrl+N deny"
            }
            Form::Questions(_) => "One answer per line  ·  Enter submit  ·  Ctrl+N deny",
            Form::Elicitation => "Enter a JSON object  ·  Enter submit  ·  Ctrl+N deny",
        }
    }

    pub fn allow(&self) -> Result<()> {
        let Form::Permission(value) = &self.form else {
            bail!("this request requires an answer")
        };
        self.finish(value.clone())
    }

    pub fn deny(&self) -> Result<()> {
        self.finish(self.decline.clone())
    }

    pub fn answer(&self, text: &str) -> Result<()> {
        let value = match &self.form {
            Form::Permission(_) => bail!("{}", self.hint()),
            Form::Questions(ids) => {
                ensure!(!text.trim().is_empty(), "empty answer");
                let lines = if ids.len() == 1 {
                    vec![text]
                } else {
                    text.lines().collect()
                };
                ensure!(lines.len() == ids.len(), "expected {} answers", ids.len());
                let mut answers = json!({});
                for (id, line) in ids.iter().zip(lines) {
                    answers[id] = json!({"answers": [line]});
                }
                json!({"answers": answers})
            }
            Form::Elicitation => {
                let content: serde_json::Map<String, Value> = serde_json::from_str(text)?;
                json!({"action": "accept", "content": content})
            }
        };
        self.finish(value)
    }

    fn finish(&self, result: Value) -> Result<()> {
        self.reply
            .send(Answer {
                id: self.id.clone(),
                result,
            })
            .map_err(|_| anyhow::anyhow!("request expired"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_approval_shows_only_the_patch_for_the_requested_edit() -> Result<()> {
        let mut edits = Edits::default();
        for (id, file) in [("one", "a.txt"), ("two", "b.txt")] {
            edits.observe("item/started",&json!({
                "threadId": "thread", "turnId": "turn", "item": {
                    "type": "fileChange", "id": id,
                    "changes": [{"path": file, "kind": {"type": "add"}, "diff": format!("content of {file}")}]
                }
            }));
        }
        let (tx, mut decisions) = mpsc::unbounded_channel();
        let request = Request::parse(
            RequestId::Number(3),
            "item/fileChange/requestApproval",
            json!({"threadId": "thread", "turnId": "turn", "itemId": "one"}),
            &edits,
            tx,
        )?;
        assert!(request.details.contains("content of a.txt"));
        assert!(!request.details.contains("b.txt"));
        request.deny()?;
        let answer = decisions.try_recv()?;
        assert_eq!(answer.id, RequestId::Number(3));
        assert_eq!(answer.result["decision"], "decline");
        Ok(())
    }
}
