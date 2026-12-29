//! A Narwhal question is a private exchange with the human. Its ID is the
//! message that asked it, independent of any provider's RPC request IDs.

use std::fmt;

use anyhow::{Result, ensure};
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::chat::{Handle, MessageId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct QuestionId(pub MessageId);

impl fmt::Display for QuestionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(MessageId(id)) = self;
        id.fmt(f)
    }
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Question {
    /// A self-contained question for the human.
    #[schemars(length(min = 1))]
    pub question: String,
    /// Optional suggested answers, recommended choice first. Free text is always available.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(try_from = "Vec<Question>")]
pub struct Batch(Vec<Question>);

impl TryFrom<Vec<Question>> for Batch {
    type Error = anyhow::Error;

    fn try_from(questions: Vec<Question>) -> Result<Self> {
        ensure!(!questions.is_empty(), "ask at least one question");
        for q in &questions {
            ensure!(!q.question.trim().is_empty(), "empty question");
            ensure!(
                q.options.iter().all(|o| !o.trim().is_empty()),
                "empty suggested answer"
            );
        }
        Ok(Self(questions))
    }
}

impl Batch {
    pub fn questions(&self) -> &[Question] {
        &self.0
    }

    pub(crate) fn message(&self) -> String {
        self.0
            .iter()
            .map(|q| {
                let mut text = q.question.clone();
                for option in &q.options {
                    text.push_str("\n- ");
                    text.push_str(option);
                }
                text
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub(crate) fn answer(&self, answers: Vec<String>) -> Result<Response> {
        ensure!(answers.len() == self.0.len(), "answer every question");
        ensure!(answers.iter().all(|a| !a.trim().is_empty()), "empty answer");
        let answers = self
            .0
            .iter()
            .zip(answers)
            .map(|(q, answer)| Answer {
                question: q.question.clone(),
                answer,
            })
            .collect();
        Ok(Response::Answered { answers })
    }
}

#[derive(Debug)]
pub struct PendingQuestion {
    pub id: QuestionId,
    pub agent: Handle,
    pub batch: Batch,
    pub(crate) delivery: Delivery,
}

pub enum Reply {
    Submit(Vec<String>),
    Decline,
}

impl PendingQuestion {
    pub fn blocking(&self) -> bool {
        matches!(self.delivery, Delivery::Tool(_))
    }

    pub(crate) fn resolve(&self, reply: Reply) -> Result<Response> {
        if let Delivery::Tool(channel) = &self.delivery {
            ensure!(!channel.is_closed(), "question expired");
        }
        match reply {
            Reply::Submit(text) => self.batch.answer(text),
            Reply::Decline => Ok(Response::Declined),
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct Answer {
    question: String,
    answer: String,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub(crate) enum Response {
    Answered { answers: Vec<Answer> },
    Declined,
}

impl Response {
    pub(crate) fn message(&self, id: QuestionId) -> String {
        match self {
            Self::Declined => format!("Declined question #{id}."),
            Self::Answered { answers } => {
                let mut body = format!("Reply to question #{id}");
                for answer in answers {
                    body.push_str("\n\n");
                    for line in answer.question.lines() {
                        body.push_str("> ");
                        body.push_str(line);
                        body.push('\n');
                    }
                    body.push('\n');
                    body.push_str(&answer.answer);
                }
                body
            }
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct ToolReply {
    pub question_id: QuestionId,
    pub from: Handle,
    #[serde(flatten)]
    pub response: Response,
}

/// Only deferred questions can outlive their originating RPC.
#[derive(Debug)]
pub(crate) enum Delivery {
    Tool(oneshot::Sender<ToolReply>),
    DirectMessage,
}
