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
    pub agents: Vec<Agent>,
    #[serde(default)]
    pub expand_tool_results: bool,
    #[serde(default)]
    pub yolo: bool,
    #[serde(default)]
    pub permissions: BTreeMap<Handle, Permissions>,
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
        Policy { default, overrides }
    }

    pub fn check(self) -> Result<Self> {
        let mut names = BTreeSet::from([&self.human]);
        for agent in &self.agents {
            ensure!(
                names.insert(&agent.name),
                "duplicate participant {}",
                agent.name
            );
            agent.check()?;
        }
        Ok(self)
    }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Codex,
    Agy,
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
}

impl Policy {
    pub fn for_agent(&self, name: &Handle) -> Permissions {
        self.overrides.get(name).copied().unwrap_or(self.default)
    }
}
