//! Translate provider requests into explicit, one-shot human decisions.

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

impl Request {
    pub(super) fn parse(
        id: RequestId,
        method: &str,
        p: Value,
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
                        .map(|id| json!({"outcome":{"outcome":"selected","optionId":id}}))
                };
                let allow = select("allow_once").context("no one-time approval option")?;
                let deny = select("reject_once")
                    .unwrap_or_else(|| json!({"outcome":{"outcome":"cancelled"}}));
                details = serde_json::to_string_pretty(&p["toolCall"])?;
                ("Tool permission", Form::Permission(allow), deny)
            }
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                details = serde_json::to_string_pretty(&p)?;
                (
                    "Approve action",
                    Form::Permission(json!({"decision":"accept"})),
                    json!({"decision":"decline"}),
                )
            }
            "item/permissions/requestApproval" => {
                details = serde_json::to_string_pretty(&p)?;
                (
                    "Grant permissions for this turn",
                    Form::Permission(json!({"permissions":p["permissions"],"scope":"turn"})),
                    json!({"permissions":{},"scope":"turn"}),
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
                    json!({"answers":{}}),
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
                    Form::Permission(json!({"action":"accept","content":{}}))
                };
                ("MCP request", kind, json!({"action":"decline"}))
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

    pub fn hint(&self) -> &'static str {
        match &self.form {
            Form::Permission(_) => "/allow once or /deny",
            Form::Questions(ids) if ids.len() == 1 => "/answer TEXT or /deny",
            Form::Questions(_) => "/answer with one line per question or /deny",
            Form::Elicitation => "/answer JSON or /deny",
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
        ensure!(!text.trim().is_empty(), "empty answer");
        let value = match &self.form {
            Form::Permission(_) => bail!("use /allow or /deny"),
            Form::Questions(ids) => {
                let lines = if ids.len() == 1 {
                    vec![text]
                } else {
                    text.lines().collect()
                };
                ensure!(lines.len() == ids.len(), "expected {} answers", ids.len());
                let mut answers = json!({});
                for (id, line) in ids.iter().zip(lines) {
                    answers[id] = json!({"answers":[line]});
                }
                json!({"answers":answers})
            }
            Form::Elicitation => {
                let content: serde_json::Map<String, Value> = serde_json::from_str(text)?;
                json!({"action":"accept","content":content})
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
