use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::chat::Handle;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub human: Handle,
    #[serde(rename = "agents")]
    pub templates: Vec<Template>,
    #[serde(default = "default_spawn_depth")]
    pub max_spawn_depth: usize,
    #[serde(default)]
    pub expand_tool_results: bool,
    #[serde(default)]
    pub yolo: bool,
    #[serde(default)]
    pub permissions: BTreeMap<Handle, Permissions>,
    #[serde(default)]
    pub acp: BTreeMap<Backend, AcpClient>,
}

fn default_spawn_depth() -> usize {
    1
}

/// Availability for spawning comes from the current configuration. It is
/// never serialized into the agent profile saved with a conversation.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    #[serde(flatten)]
    pub profile: Agent,
    #[serde(default = "enabled")]
    pub spawnable: bool,
}

fn enabled() -> bool {
    true
}

impl Config {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let default_path = dirs::config_dir().map(|dir| dir.join("narwhal/config.toml"));
        let custom = path.or_else(|| default_path.as_deref().filter(|p| p.exists()));
        let config = match custom {
            Some(path) => {
                let contents = fs::read_to_string(path)
                    .with_context(|| format!("reading {}", path.display()))?;
                toml::from_str(&contents).with_context(|| format!("parsing {}", path.display()))?
            }
            None => toml::from_str(include_str!("../config.example.toml"))?,
        };
        Self::check(config)
    }

    pub fn policy(&self, command_line: Option<bool>) -> Policy {
        let default = if command_line.unwrap_or(self.yolo) {
            Permissions::Unrestricted
        } else {
            Permissions::Native
        };
        let overrides = match command_line {
            Some(_) => BTreeMap::new(),
            None => self.permissions.clone(),
        };
        let templates = self
            .templates
            .iter()
            .filter(|t| t.spawnable)
            .map(|t| t.profile.clone())
            .collect();
        Policy {
            default,
            overrides,
            acp: self.acp.clone(),
            templates,
            max_spawn_depth: self.max_spawn_depth,
        }
    }

    pub fn profiles(&self) -> impl Iterator<Item = &Agent> {
        self.templates.iter().map(|t| &t.profile)
    }

    pub fn check(self) -> Result<Self> {
        check_roster(&self.human, self.profiles())?;
        for (name, client) in &self.acp {
            ensure!(
                matches!(name, Backend::Custom(_)),
                "{} is a built-in backend",
                name.id()
            );
            ensure!(
                !client.command.trim().is_empty(),
                "missing command for {}",
                name.id()
            );
        }
        for agent in self.profiles() {
            if let Backend::Custom(name) = &agent.backend {
                ensure!(
                    self.acp.contains_key(&agent.backend),
                    "missing [acp.{name}] configuration"
                );
            }
        }
        Ok(self)
    }
}

pub(crate) fn check_roster<'a>(
    human: &'a Handle,
    profiles: impl IntoIterator<Item = &'a Agent>,
) -> Result<()> {
    let mut names = BTreeSet::from([human]);
    for agent in profiles {
        ensure!(
            names.insert(&agent.name),
            "duplicate participant {}",
            agent.name
        );
        agent.check()?;
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub name: Handle,
    pub backend: Backend,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub instructions: String,
}

impl Agent {
    pub fn check(&self) -> Result<()> {
        ensure!(
            !self.model.trim().is_empty(),
            "missing model for {}",
            self.name
        );
        if let Some(effort) = &self.effort {
            ensure!(!effort.trim().is_empty(), "empty effort for {}", self.name);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpClient {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub steering: bool,
    #[serde(default)]
    pub yolo_args: Vec<String>,
    #[serde(default)]
    pub models: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Backend {
    Codex,
    Agy,
    Claude,
    OpenCode,
    Custom(String),
}

impl Backend {
    const BUILTINS: [Self; 4] = [Self::Codex, Self::Agy, Self::Claude, Self::OpenCode];

    pub fn id(&self) -> &str {
        match self {
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::OpenCode => "opencode",
            Self::Custom(name) => name,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Codex => "Codex",
            Self::Agy => "Antigravity",
            Self::Claude => "Claude Code",
            Self::OpenCode => "OpenCode",
            Self::Custom(name) => name,
        }
    }
}

impl From<Backend> for String {
    fn from(backend: Backend) -> Self {
        backend.id().to_owned()
    }
}

impl TryFrom<String> for Backend {
    type Error = anyhow::Error;
    fn try_from(name: String) -> Result<Self> {
        if let Some(builtin) = Self::BUILTINS.into_iter().find(|b| b.id() == name) {
            return Ok(builtin);
        }
        format!("@{name}")
            .parse::<Handle>()
            .context("invalid backend identifier")?;
        Ok(Self::Custom(name))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Permissions {
    #[default]
    Native,
    Unrestricted,
}

/// Permissions come from the current invocation, never from a session database.
#[derive(Debug, Default)]
pub struct Policy {
    default: Permissions,
    overrides: BTreeMap<Handle, Permissions>,
    templates: Vec<Agent>,
    acp: BTreeMap<Backend, AcpClient>,
    pub max_spawn_depth: usize,
}

impl Policy {
    pub fn backends(&self) -> impl Iterator<Item = &Backend> + Clone {
        Backend::BUILTINS.iter().chain(self.acp.keys())
    }

    pub fn custom(&self, backend: &Backend) -> Option<&AcpClient> {
        self.acp.get(backend)
    }

    pub fn spawn_templates(&self, depth: usize) -> &[Agent] {
        if depth < self.max_spawn_depth {
            &self.templates
        } else {
            &[]
        }
    }

    pub fn for_agent(&self, name: &Handle) -> Permissions {
        self.overrides.get(name).copied().unwrap_or(self.default)
    }
}
