use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Display},
    str::FromStr,
};

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::config::{Agent, Policy};

pub type Handle = Name<'@'>;
pub type Channel = Name<'#'>;

/// The sigil is part of the canonical spelling, including in storage and on the wire.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct Name<const SIGIL: char>(String);

const MAX_NAME_LEN: usize = 32;

impl<const SIGIL: char> TryFrom<String> for Name<SIGIL> {
    type Error = anyhow::Error;

    fn try_from(value: String) -> Result<Self> {
        let Some(name) = value.strip_prefix(SIGIL) else {
            bail!("expected {SIGIL}name, got {value:?}");
        };
        ensure!(
            (1..=MAX_NAME_LEN).contains(&name.len())
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
            "use {SIGIL} and 1–{MAX_NAME_LEN} ASCII letters, digits, underscores or hyphens"
        );
        Ok(Self(value.to_ascii_lowercase()))
    }
}

impl<const SIGIL: char> FromStr for Name<SIGIL> {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        Self::try_from(value.to_owned())
    }
}

impl<const SIGIL: char> Display for Name<SIGIL> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Handle {
    /// Repeating a template and duplicating a numbered copy both use the
    /// next available suffix. Handles are ASCII, so byte boundaries are safe.
    pub fn available(&self, taken: impl Fn(&Self) -> bool) -> Self {
        if !taken(self) {
            return self.clone();
        }
        let stem = self
            .0
            .rsplit_once('-')
            .filter(|(stem, number)| stem.len() > 1 && number.parse::<usize>().is_ok())
            .map_or(self.0.as_str(), |(stem, _)| stem);
        let mut number = 2usize;
        loop {
            let suffix = format!("-{number}");
            let end = stem.len().min(1 + MAX_NAME_LEN - suffix.len());
            let candidate = Self(format!("{}{suffix}", &stem[..end]));
            if !taken(&candidate) {
                return candidate;
            }
            number += 1;
        }
    }
}

impl Channel {
    pub fn common() -> Self {
        Self("#common".into())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Chat {
    Channel(Channel),
    Direct(Pair),
}

/// Both directions of a DM share a history. Only its participants can address it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pair([Handle; 2]);

impl Pair {
    fn new(a: Handle, b: Handle) -> Result<Self> {
        ensure!(a != b, "cannot message yourself");
        let mut handles = [a, b];
        handles.sort();
        Ok(Self(handles))
    }

    pub fn other(&self, member: &Handle) -> Option<&Handle> {
        match &self.0 {
            [a, b] if member == a => Some(b),
            [a, b] if member == b => Some(a),
            _ => None,
        }
    }

    pub fn members(&self) -> &[Handle; 2] {
        &self.0
    }
}

impl Chat {
    pub fn common() -> Self {
        Self::Channel(Channel::common())
    }

    pub fn direct(a: Handle, b: Handle) -> Result<Self> {
        Ok(Self::Direct(Pair::new(a, b)?))
    }

    pub fn destination(&self, from: &Handle) -> Option<String> {
        match self {
            Chat::Channel(channel) => Some(channel.to_string()),
            Chat::Direct(pair) => pair.other(from).map(ToString::to_string),
        }
    }
}

impl Display for Chat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Chat::Channel(channel) => write!(f, "{channel}"),
            Chat::Direct(Pair([a, b])) => write!(f, "{a}+{b}"),
        }
    }
}

impl FromStr for Chat {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.split_once('+') {
            Some((a, b)) => Self::direct(a.parse()?, b.parse()?),
            None => Ok(Self::Channel(value.parse()?)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Delegation {
    pub parent: Handle,
    pub template: Handle,
    pub task: MessageId,
    pub depth: usize,
}

/// The public part of a participant's runtime state. Native thread IDs and
/// offline diagnostics are private to the operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Presence {
    Connecting,
    Idle,
    Working,
    Stopping,
    Offline,
}

#[derive(Debug, Clone)]
pub struct Directory {
    pub human: Handle,
    pub agents: BTreeMap<Handle, Agent>,
    /// A permanent record of origin, including currently detached workers.
    pub delegations: BTreeMap<Handle, Delegation>,
    pub groups: BTreeMap<Channel, BTreeSet<Handle>>,
}

impl Directory {
    pub fn depth(&self, agent: &Handle) -> usize {
        self.delegations.get(agent).map_or(0, |task| task.depth)
    }

    pub fn participants(&self) -> impl Iterator<Item = &Handle> {
        std::iter::once(&self.human).chain(self.agents.keys())
    }

    pub fn attached(&self, handle: &Handle) -> bool {
        handle == &self.human || self.agents.contains_key(handle)
    }

    pub fn group_members(
        &self,
        creator: &Handle,
        channel: &Channel,
        mut members: BTreeSet<Handle>,
    ) -> Result<BTreeSet<Handle>> {
        ensure!(
            channel != &Channel::common() && !self.groups.contains_key(channel),
            "{channel} already exists"
        );
        members.insert(creator.clone());
        ensure!(members.len() > 1, "add at least one other participant");
        for member in &members {
            ensure!(self.attached(member), "{member} is not attached");
        }
        Ok(members)
    }

    pub fn address(&self, from: &Handle, target: &str) -> Result<Chat> {
        let chat = if target.starts_with('@') {
            Chat::direct(from.clone(), target.parse()?)?
        } else {
            Chat::Channel(target.parse()?)
        };
        ensure!(
            self.subscribed(from, &chat),
            "unknown or inaccessible chat {target}"
        );
        Ok(chat)
    }

    pub fn subscribed(&self, who: &Handle, chat: &Chat) -> bool {
        self.attached(who)
            && match chat {
                Chat::Direct(pair) => pair.other(who).is_some(),
                Chat::Channel(channel) if channel == &Channel::common() => {
                    !self.delegations.contains_key(who)
                }
                Chat::Channel(channel) => self.groups.get(channel).is_some_and(|m| m.contains(who)),
            }
    }

    pub fn recipients(&self, sender: &Handle, chat: &Chat) -> Result<Vec<&Handle>> {
        ensure!(
            self.subscribed(sender, chat),
            "{sender} is not subscribed to {chat}"
        );
        if let Chat::Direct(pair) = chat {
            for handle in pair.members() {
                ensure!(self.attached(handle), "{handle} is not attached");
            }
        }
        Ok(self
            .agents
            .keys()
            .filter(|agent| *agent != sender && self.subscribed(agent, chat))
            .collect())
    }

    pub fn introduction(&self, agent: &Agent, policy: &Policy) -> String {
        let mut prompt = format!(
            "You are {} in Narwhal, a shared coding workspace. The human is {}.\nAttached agents at session start:\n",
            agent.name, self.human
        );
        for peer in self.agents.values() {
            let role = self
                .delegations
                .get(&peer.name)
                .map_or_else(String::new, |d| format!(", worker of {}", d.parent));
            prompt.push_str(&format!("- {} ({}{role})\n", peer.name, peer.model));
        }
        if let Some(task) = self.delegations.get(&agent.name) {
            prompt.push_str(&format!(
                "\nYou are a temporary worker spawned by {} for task #{}. You have no access to #common. \
                You can use DMs and groups you belong to. When you stop responding, Narwhal automatically \
                forwards your final assistant text to {} as a DM, including on later turns. Use that final \
                answer to report your results. Avoid also sending the same report through send_message. \
                Keep private information from other conversations out of that answer.\n",
                task.parent, task.task.0, task.parent,
            ));
        } else {
            prompt.push_str(
                "\nNobody is reading this chat. Talk through send_message instead. \
                Your ordinary replies stay private.\n",
            );
        }
        prompt.push_str(include_str!("introduction.txt"));
        let templates = policy
            .spawn_templates(self.depth(&agent.name))
            .iter()
            .map(|t| format!("{} ({})", t.name, t.model))
            .collect::<Vec<_>>();
        if !templates.is_empty() {
            prompt.push_str(&format!(
                "\nTo delegate across models, use spawn_agent(template, task, name?) on the narwhal \
                MCP server. Choose a configured template from {}. Give a self-contained task. \
                The worker shares the checkout and starts without your history. The call returns \
                immediately. Continue independent work or finish silently. Final answers and failure \
                notices arrive by DM with report_for set to the task ID. Send follow-ups by DM. \
                Use dismiss_agent(agent) on the narwhal server to retire an idle or offline worker \
                you no longer need.\n",
                templates.join(", ")
            ));
        } else {
            prompt.push_str(
                "\nYou cannot spawn Narwhal workers. You may coordinate with existing agents.\n",
            );
        }
        if !agent.instructions.trim().is_empty() {
            prompt.push_str("\nYour additional instructions:\n");
            prompt.push_str(&agent.instructions);
        }
        prompt
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MessageId(pub i64);

#[derive(Debug)]
pub enum Outcome {
    Completed(Option<String>),
    Cancelled,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReportKind {
    Final,
    Failure,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Report {
    #[serde(rename = "report_for")]
    pub task: MessageId,
    #[serde(rename = "report_kind")]
    pub kind: ReportKind,
}

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub id: MessageId,
    pub from: Handle,
    pub to: String,
    pub message: String,
    pub sent_at: i64,
    #[serde(flatten)]
    pub report: Option<Report>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
}

impl Message {
    pub fn input(&self, introduction: Option<&str>) -> Result<String> {
        let envelope = serde_json::to_string(self)?;
        Ok(match introduction {
            Some(prefix) => format!("{prefix}\n\nIncoming message:\n{envelope}"),
            None => format!("Incoming message:\n{envelope}"),
        })
    }
}
