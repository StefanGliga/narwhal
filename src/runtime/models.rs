//! Read-only model discovery for a new session. Neither command starts a
//! coding thread or requires Narwhal's MCP server to be running.

use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tokio::{process::Command, time::timeout};

use crate::config::Backend;

#[derive(Debug)]
pub struct Model {
    pub id: String,
    pub efforts: Vec<String>,
}

pub async fn available_models(backend: Backend, workspace: &Path) -> Result<Vec<Model>> {
    let (client, args): (_, &[_]) = match backend {
        Backend::Codex => ("codex", &["debug", "models"]),
        Backend::Agy => ("agy", &["models"]),
    };
    let mut command = Command::new(client);
    command
        .args(args)
        .current_dir(workspace)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = timeout(Duration::from_secs(20), command.output())
        .await
        .with_context(|| format!("{client} model lookup timed out"))?
        .with_context(|| format!("starting {client}"))?;
    ensure!(
        output.status.success(),
        "{client} model lookup failed ({})",
        output.status
    );
    let models = match backend {
        Backend::Codex => codex_models(&output.stdout)?,
        Backend::Agy => agy_models(std::str::from_utf8(&output.stdout)?),
    };
    ensure!(!models.is_empty(), "{client} returned no model choices");
    Ok(models)
}

fn codex_models(output: &[u8]) -> Result<Vec<Model>> {
    #[derive(Deserialize)]
    struct Catalog {
        models: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        slug: String,
        visibility: String,
        #[serde(default)]
        supported_reasoning_levels: Vec<Level>,
    }
    #[derive(Deserialize)]
    struct Level {
        effort: String,
    }

    let data: Catalog = serde_json::from_slice(output).context("reading the Codex model list")?;
    Ok(data
        .models
        .into_iter()
        .filter(|model| model.visibility == "list")
        .map(|model| Model {
            id: model.slug,
            efforts: model
                .supported_reasoning_levels
                .into_iter()
                .map(|e| e.effort)
                .collect(),
        })
        .collect())
}

fn agy_models(output: &str) -> Vec<Model> {
    const LEVELS: [&str; 4] = ["low", "medium", "high", "xhigh"];
    let mut models: Vec<Model> = Vec::new();
    for line in output.lines() {
        let Some((id, _)) = line.split_once('\t') else {
            continue;
        };
        // ACP takes a family ID and a separate thought_level. Preserve other
        // suffixes, including the distinct orchestrator and orchestrator-neon.
        let (family, effort) = match id.rsplit_once('-') {
            Some((name, level)) if LEVELS.contains(&level) => (name, Some(level)),
            _ => (id, None),
        };
        if family.is_empty() || family.chars().any(char::is_whitespace) {
            continue;
        }
        let model = match models.iter_mut().find(|m| m.id == family) {
            Some(existing) => existing,
            None => models.push_mut(Model {
                id: family.to_owned(),
                efforts: Vec::new(),
            }),
        };
        if let Some(value) = effort {
            model.efforts.push(value.to_owned());
        }
    }
    for model in &mut models {
        model
            .efforts
            .sort_by_key(|value| LEVELS.iter().position(|&level| level == value));
        model.efforts.dedup();
    }
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_groups_efforts_without_merging_distinct_model_families() {
        let catalog = agy_models(concat!(
            "Fetching available models...\n",
            "gemini-4-neon-high\tGemini Neon (High)\n",
            "gemini-pro-orchestrator-neon\tOrchestrator (Neon)\n",
            "gemini-4-neon-low\tGemini Neon (Low)\n",
            "gemini-pro-orchestrator\tOrchestrator (Carbon)\n"
        ));
        let efforts = |id: &str| &catalog.iter().find(|m| m.id == id).unwrap().efforts;
        assert_eq!(efforts("gemini-4-neon"), &["low", "high"]);
        assert!(efforts("gemini-pro-orchestrator-neon").is_empty());
        assert!(efforts("gemini-pro-orchestrator").is_empty());
    }
}
