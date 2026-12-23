use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// High-level read-only Sync Status state consumed by CLI formatters and the M3 tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SyncHealth {
    Converged,
    Drift,
    Behind,
    Dirty,
    Error,
    Unknown,
}

impl SyncHealth {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Converged => "converged",
            Self::Drift => "drift",
            Self::Behind => "behind",
            Self::Dirty => "dirty",
            Self::Error => "error",
            Self::Unknown => "unknown",
        }
    }
}

/// Stable JSON contract emitted by `dmc status --format=json` and consumed by the M3 drift monitor/tray.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SyncStatus {
    pub state: SyncHealth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_commit: Option<String>,
    pub repo_dirty: bool,
    pub behind_commits: u32,
    pub pending_actions: usize,
    pub orphan_count: usize,
    pub drifted_dotfiles: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<DateTime<Utc>>,
    pub checked_at: DateTime<Utc>,
    pub summary: String,
    #[serde(default)]
    pub errors: Vec<String>,
}

impl SyncStatus {
    pub fn format_human(&self) -> String {
        let mut lines = vec![format!(
            "status: {} ({})",
            self.state.as_str(),
            self.summary
        )];
        if let Some(m) = &self.machine_id {
            lines.push(format!("machine: {m}"));
        }
        if let Some(dir) = &self.repo_dir {
            lines.push(format!("repo: {dir}"));
        }
        if let Some(commit) = &self.repo_commit {
            let dirty_suffix = if self.repo_dirty { " (dirty)" } else { "" };
            lines.push(format!("commit: {commit}{dirty_suffix}"));
        }
        if self.behind_commits > 0 {
            lines.push(format!("behind remote: {} commit(s)", self.behind_commits));
        }
        if self.pending_actions > 0 || self.orphan_count > 0 || self.drifted_dotfiles > 0 {
            lines.push(format!(
                "pending: {} action(s), {} orphan(s), {} drifted dotfile(s)",
                self.pending_actions, self.orphan_count, self.drifted_dotfiles
            ));
        }
        if let Some(ts) = &self.last_sync_at {
            lines.push(format!("last sync: {}", ts.to_rfc3339()));
        }
        for err in &self.errors {
            lines.push(format!("error: {err}"));
        }
        lines.join("\n")
    }

    pub fn format_waybar(&self) -> String {
        let (text, class) = match self.state {
            SyncHealth::Converged => ("dmc ok", "converged"),
            SyncHealth::Behind => ("dmc ↓", "behind"),
            SyncHealth::Dirty => ("dmc *", "dirty"),
            SyncHealth::Drift => ("dmc !", "drift"),
            SyncHealth::Error => ("dmc ✗", "error"),
            SyncHealth::Unknown => ("dmc ?", "unknown"),
        };
        serde_json::json!({
            "text": text,
            "tooltip": self.summary,
            "class": class,
        })
        .to_string()
    }

    pub fn format_prompt(&self) -> String {
        match self.state {
            SyncHealth::Converged => String::new(),
            SyncHealth::Behind => format!("[dmc:↓{}]", self.behind_commits),
            SyncHealth::Dirty => "[dmc:*]".to_string(),
            SyncHealth::Drift => format!("[dmc:!{}]", self.pending_actions),
            SyncHealth::Error => "[dmc:✗]".to_string(),
            SyncHealth::Unknown => "[dmc:?]".to_string(),
        }
    }
}
