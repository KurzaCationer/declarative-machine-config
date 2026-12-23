use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::BaseDirs;
use serde::{Deserialize, Serialize};

/// Local machine pointer config stored outside the Config Repository (`<state_dir>/config.toml`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalConfig {
    pub machine_id: Option<String>,
    pub repo_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_interval_minutes: Option<u32>,
}

impl LocalConfig {
    pub fn load(state_dir: &Path) -> Result<Self> {
        let path = state_dir.join("config.toml");
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))
    }

    pub fn save(&self, state_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(state_dir)
            .with_context(|| format!("failed to create {}", state_dir.display()))?;
        let path = state_dir.join("config.toml");
        let serialized = toml::to_string_pretty(self)?;
        std::fs::write(&path, serialized)
            .with_context(|| format!("failed to write {}", path.display()))?;
        Ok(())
    }
}

pub fn default_home_dir() -> Result<PathBuf> {
    let base = BaseDirs::new().context("failed to determine user home directory")?;
    Ok(base.home_dir().to_path_buf())
}

pub fn default_repo_dir() -> Result<PathBuf> {
    Ok(default_home_dir()?.join(".dmc").join("repo"))
}

pub fn default_state_dir() -> Result<PathBuf> {
    if cfg!(windows) {
        let base = BaseDirs::new().context("failed to determine %LOCALAPPDATA%")?;
        Ok(base.data_local_dir().join("dmc"))
    } else if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        Ok(PathBuf::from(xdg).join("dmc"))
    } else {
        Ok(default_home_dir()?.join(".local").join("share").join("dmc"))
    }
}

pub fn resolve_paths(
    repo_override: Option<PathBuf>,
    state_override: Option<PathBuf>,
    machine_override: Option<String>,
) -> Result<(PathBuf, PathBuf, PathBuf, Option<String>)> {
    let home_dir = default_home_dir()?;
    let state_dir = match state_override {
        Some(p) => p,
        None => default_state_dir()?,
    };
    let cfg = LocalConfig::load(&state_dir)?;
    let repo_dir = repo_override
        .or(cfg.repo_dir)
        .unwrap_or(default_repo_dir()?);
    let machine_id = machine_override.or(cfg.machine_id);
    Ok((home_dir, state_dir, repo_dir, machine_id))
}
