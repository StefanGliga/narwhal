//! Read-only model discovery for a new session. Discovery never starts a
//! coding thread or requires Narwhal's MCP server to be running.

use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tokio::{process::Command, time::timeout};

use crate::config::{Backend, Policy};

#[derive(Debug)]
pub struct Model {
    pub id: String,
    pub efforts: Vec<String>,
}

pub async fn available_models(
    backend: &Backend,
    policy: &Policy,
    workspace: &Path,
) -> Result<Vec<Model>> {
    let mut models = match backend {
        Backend::Codex => codex_models(&query("codex", &["debug", "models"], workspace).await?)?,
        Backend::Agy => agy_models(std::str::from_utf8(
            &query("agy", &["models"], workspace).await?,
        )?),
        Backend::OpenCode => {
            std::str::from_utf8(&query("opencode", &["--standalone", "models"], workspace).await?)?
                .lines()
                .map(str::trim)
                .filter(|id| id.contains('/') && !id.contains(char::is_whitespace))
                .map(|id| Model {
                    id: id.into(),
                    efforts: vec![],
                })
                .collect()
        }
        Backend::Claude => ["default", "opus", "sonnet", "haiku"]
            .into_iter()
            .map(|id| Model {
                id: id.into(),
                efforts: ["low", "medium", "high", "xhigh", "max"]
                    .map(String::from)
                    .to_vec(),
            })
            .collect(),
        Backend::Custom(_) => policy
            .custom(backend)
            .context("unconfigured client")?
            .models
            .iter()
            .map(|id| Model {
                id: id.clone(),
                efforts: vec![],
            })
            .collect(),
    };
    if matches!(backend, Backend::OpenCode | Backend::Custom(_))
        && !models.iter().any(|m| m.id == "default")
    {
        models.insert(
            0,
            Model {
                id: "default".into(),
                efforts: vec![],
            },
        );
    }
    ensure!(
        !models.is_empty(),
        "{} returned no model choices",
        backend.label()
    );
    Ok(models)
}

async fn query(client: &str, args: &[&str], workspace: &Path) -> Result<Vec<u8>> {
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
    Ok(output.stdout)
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
