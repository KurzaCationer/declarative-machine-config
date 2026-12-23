use std::collections::BTreeMap;

use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};

use crate::status::SyncStatus;

/// Platform/OS scoping condition on a Profile.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WhenCondition {
    #[serde(default)]
    pub os: Vec<String>,
    #[serde(default)]
    pub distro: Vec<String>,
    #[serde(default)]
    pub arch: Vec<String>,
}

impl WhenCondition {
    pub fn matches(&self, os: &str, distro: &str, arch: &str) -> bool {
        if !self.os.is_empty() && !self.os.iter().any(|o| o.eq_ignore_ascii_case(os)) {
            return false;
        }
        if !self.distro.is_empty() && !self.distro.iter().any(|d| d.eq_ignore_ascii_case(distro)) {
            return false;
        }
        if !self.arch.is_empty() && !self.arch.iter().any(|a| a.eq_ignore_ascii_case(arch)) {
            return false;
        }
        true
    }
}

/// Package entry: shorthand string ID or detailed table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PackageEntry {
    Id(String),
    Detailed(DetailedPackageEntry),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DetailedPackageEntry {
    pub id: String,
    #[serde(default)]
    pub interactive: bool,
}

impl PackageEntry {
    pub fn id(&self) -> &str {
        match self {
            Self::Id(id) => id,
            Self::Detailed(d) => &d.id,
        }
    }

    pub fn interactive(&self) -> bool {
        match self {
            Self::Id(_) => false,
            Self::Detailed(d) => d.interactive,
        }
    }
}

/// Scoop bucket entry: shorthand name or `{ name, url }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ScoopBucketEntry {
    Name(String),
    Detailed(DetailedScoopBucketEntry),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DetailedScoopBucketEntry {
    pub name: String,
    pub url: Option<String>,
}

impl ScoopBucketEntry {
    pub fn name(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Detailed(d) => &d.name,
        }
    }

    pub fn url(&self) -> Option<&str> {
        match self {
            Self::Name(_) => None,
            Self::Detailed(d) => d.url.as_deref(),
        }
    }
}

/// Tier-1 system package declarations (Milestone 1).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackagesConfig {
    #[serde(default)]
    pub pacman: Vec<PackageEntry>,
    #[serde(default)]
    pub aur_helper: Option<String>,
    #[serde(default)]
    pub aur: Vec<PackageEntry>,
    #[serde(default)]
    pub winget: Vec<PackageEntry>,
    #[serde(default)]
    pub scoop_buckets: Vec<ScoopBucketEntry>,
    #[serde(default)]
    pub scoop: Vec<PackageEntry>,
    #[serde(default)]
    pub choco: Vec<PackageEntry>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DotfileMode {
    #[default]
    Copy,
    Symlink,
}

/// Declarative dotfile or rendered config entry.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DotfileEntry {
    /// Relative path inside `profiles/<name>/files/` (or shared root `files/`).
    pub source: String,
    /// Target path (e.g. `~/.config/nvim/init.lua`).
    pub target: String,
    /// `copy` (default, supports templates) or `symlink` (static non-templated only).
    #[serde(default)]
    pub mode: DotfileMode,
    /// Explicitly override template detection (defaults to `source.ends_with(".tmpl")`).
    #[serde(default)]
    pub template: Option<bool>,
    /// Allow this definition to win a collision with another Profile's definition.
    #[serde(default, rename = "override")]
    pub override_existing: bool,
    /// Optional executable bit on Unix.
    #[serde(default)]
    pub executable: Option<bool>,
}

/// Declarative Machine manifest stored at `machines/<id>.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MachineManifest {
    /// Machine ID (optional; defaults to filename stem, validated to match if set).
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Optional declared OS (`linux`, `windows`, `macos`) for cross-platform validation.
    #[serde(default)]
    pub os: Option<String>,
    /// Optional declared distro (`arch`, `windows11`, etc.) for cross-platform validation.
    #[serde(default)]
    pub distro: Option<String>,
    /// Optional declared CPU architecture (`x86_64`, `aarch64`) for cross-platform validation.
    #[serde(default)]
    pub arch: Option<String>,
    /// Activated Profile names.
    #[serde(default)]
    pub profiles: Vec<String>,
    /// Canonical resource IDs to opt out of (e.g. `pacman:nano`, `dotfile:.bashrc`).
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Machine-level variable overrides.
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, serde_json::Value>")]
    pub vars: BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub packages: PackagesConfig,
    #[serde(default)]
    pub dotfiles: Vec<DotfileEntry>,
}

/// Declarative Profile manifest stored at `profiles/<name>/profile.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileManifest {
    /// Profile name (optional; defaults to directory name, validated to match if set).
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Child Profiles included before this Profile's own defaults and resources.
    #[serde(default)]
    pub include: Vec<String>,
    /// Optional platform scoping conditions.
    #[serde(default)]
    pub when: Option<WhenCondition>,
    /// Profile default variables.
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, serde_json::Value>")]
    pub vars: BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub packages: PackagesConfig,
    #[serde(default)]
    pub dotfiles: Vec<DotfileEntry>,
}

/// Untracked local-only variable overrides stored outside the Config Repository (`local.toml`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalOverrides {
    #[serde(default)]
    pub vars: BTreeMap<String, toml::Value>,
}

/// Generate a JSON Schema bundle covering MachineManifest, ProfileManifest, and SyncStatus.
pub fn combined_json_schema() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Declarative Machine Config Schemas",
        "definitions": {
            "machine": schema_for!(MachineManifest),
            "profile": schema_for!(ProfileManifest),
            "sync_status": schema_for!(SyncStatus),
        }
    })
}

pub fn machine_json_schema() -> serde_json::Value {
    serde_json::to_value(schema_for!(MachineManifest)).expect("schema serializes")
}

pub fn profile_json_schema() -> serde_json::Value {
    serde_json::to_value(schema_for!(ProfileManifest)).expect("schema serializes")
}
