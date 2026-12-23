use std::fmt;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::manifest::DotfileMode;

/// Deterministic execution phase order for every `Sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionPhase {
    /// Phase 1: System & user packages (`pacman` -> AUR, `winget` / `choco` / `scoop`).
    Packages = 1,
    /// Phase 2: Dev toolchains & editor extensions (`mise`, `rustup`/`cargo`, `uv`, `npm`/`pnpm`, VS Code family).
    Toolchains = 2,
    /// Phase 3: Managed directories & clonable git repositories.
    DirectoriesAndRepos = 3,
    /// Phase 4: Dotfiles & rendered configs.
    Dotfiles = 4,
    /// Phase 5: OS settings & services (Registry, Env/PATH, systemd, /etc files).
    OsSettings = 5,
    /// Phase 6: Prune tool-created Orphans in reverse dependency order.
    PruneOrphans = 6,
    /// Phase 7: Deduplicated reactive `on_change` Hooks.
    Hooks = 7,
}

impl ExecutionPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Packages => "packages",
            Self::Toolchains => "toolchains",
            Self::DirectoriesAndRepos => "directories_and_repos",
            Self::Dotfiles => "dotfiles",
            Self::OsSettings => "os_settings",
            Self::PruneOrphans => "prune_orphans",
            Self::Hooks => "hooks",
        }
    }
}

/// Resource management lineage stored in the local State Ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Provenance {
    /// Created/installed by `dmc`; eligible for removal as an Orphan if dropped from config.
    Installed,
    /// Existed on the Machine prior to `dmc` management; never uninstalled or deleted on prune.
    PreExisting,
}

/// Tier-1 package providers implemented in Milestone 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum PackageProviderKind {
    Pacman,
    Aur,
    Winget,
    Scoop,
    Choco,
}

impl PackageProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pacman => "pacman",
            Self::Aur => "aur",
            Self::Winget => "winget",
            Self::Scoop => "scoop",
            Self::Choco => "choco",
        }
    }

    /// Lower number runs earlier within Phase 1.
    pub fn phase_order(self) -> u8 {
        match self {
            // pacman must install before AUR so repo deps and AUR helper are available.
            Self::Pacman => 10,
            Self::Aur => 20,
            Self::Winget => 30,
            Self::Choco => 40,
            Self::Scoop => 50,
        }
    }
}

impl fmt::Display for PackageProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical identifier for a Resource: `<provider>:<id>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct ResourceId(String);

impl ResourceId {
    pub fn new(provider: &str, id: &str) -> Self {
        Self(format!("{provider}:{id}"))
    }

    pub fn parse(raw: &str) -> Result<Self> {
        let Some((provider, id)) = raw.split_once(':') else {
            return Err(CoreError::InvalidResourceId(raw.to_string()));
        };
        if provider.is_empty() || id.is_empty() {
            return Err(CoreError::InvalidResourceId(raw.to_string()));
        }
        if provider == "dotfile" {
            let norm = normalize_target_path(id)?;
            return Ok(Self::new(provider, &norm));
        }
        Ok(Self::new(provider, id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn provider(&self) -> &str {
        self.0.split_once(':').map(|(p, _)| p).unwrap_or("")
    }

    pub fn item_id(&self) -> &str {
        self.0.split_once(':').map(|(_, id)| id).unwrap_or("")
    }
}

impl fmt::Display for ResourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Origin manifest where a Resource was declared (used for conflict messages and `--only`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResourceOrigin {
    Profile(String),
    Machine(String),
}

impl ResourceOrigin {
    pub fn is_machine(&self) -> bool {
        matches!(self, Self::Machine(_))
    }

    pub fn profile_name(&self) -> Option<&str> {
        match self {
            Self::Profile(name) => Some(name),
            Self::Machine(_) => None,
        }
    }
}

impl fmt::Display for ResourceOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Profile(p) => write!(f, "profile '{p}'"),
            Self::Machine(m) => write!(f, "machine '{m}'"),
        }
    }
}

/// Built-in Machine facts used for platform scoping and template variable layering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineFacts {
    pub os: String,
    pub distro: String,
    pub arch: String,
    pub hostname: String,
    pub username: String,
    pub machine_id: String,
    pub profiles: Vec<String>,
}

impl MachineFacts {
    /// Detect live host facts, using `machine_id` and `profiles` from config/selection.
    pub fn detect(machine_id: impl Into<String>, profiles: Vec<String>) -> Self {
        let os = normalize_os(std::env::consts::OS);
        let arch = std::env::consts::ARCH.to_string();
        let distro = detect_distro(&os);
        let hostname = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| read_trimmed("/etc/hostname"))
            .unwrap_or_else(|| "unknown".to_string());
        let username = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "unknown".to_string());

        Self {
            os,
            distro,
            arch,
            hostname,
            username,
            machine_id: machine_id.into(),
            profiles,
        }
    }

    /// Construct synthetic facts for offline cross-platform validation of a Machine manifest.
    pub fn for_validation(
        machine_id: &str,
        declared_os: Option<&str>,
        declared_distro: Option<&str>,
        declared_arch: Option<&str>,
        profiles: Vec<String>,
    ) -> Self {
        let os = declared_os
            .map(normalize_os)
            .unwrap_or_else(|| normalize_os(std::env::consts::OS));
        let distro = declared_distro
            .map(|d| d.to_ascii_lowercase())
            .unwrap_or_else(|| match os.as_str() {
                "linux" => "arch".to_string(),
                "windows" => "windows11".to_string(),
                "macos" => "macos".to_string(),
                _ => "unknown".to_string(),
            });
        let arch = declared_arch
            .map(str::to_string)
            .unwrap_or_else(|| std::env::consts::ARCH.to_string());
        Self {
            os,
            distro,
            arch,
            hostname: machine_id.to_string(),
            username: "user".to_string(),
            machine_id: machine_id.to_string(),
            profiles,
        }
    }

    pub fn to_vars_map(&self) -> std::collections::BTreeMap<String, toml::Value> {
        let mut map = std::collections::BTreeMap::new();
        map.insert("os".into(), toml::Value::String(self.os.clone()));
        map.insert("distro".into(), toml::Value::String(self.distro.clone()));
        map.insert("arch".into(), toml::Value::String(self.arch.clone()));
        map.insert("hostname".into(), toml::Value::String(self.hostname.clone()));
        map.insert("username".into(), toml::Value::String(self.username.clone()));
        map.insert(
            "machine_id".into(),
            toml::Value::String(self.machine_id.clone()),
        );
        map.insert(
            "profiles".into(),
            toml::Value::Array(
                self.profiles
                    .iter()
                    .cloned()
                    .map(toml::Value::String)
                    .collect(),
            ),
        );
        map
    }
}

pub fn normalize_os(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "windows" | "win" | "win32" | "win11" => "windows".to_string(),
        "linux" => "linux".to_string(),
        "macos" | "darwin" | "osx" => "macos".to_string(),
        other => other.to_string(),
    }
}

fn read_trimmed(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn detect_distro(os: &str) -> String {
    if os == "windows" {
        return "windows11".to_string();
    }
    if os == "macos" {
        return "macos".to_string();
    }
    if let Ok(content) = std::fs::read_to_string("/etc/os-release") {
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("ID=") {
                return rest.trim().trim_matches('"').to_ascii_lowercase();
            }
        }
    }
    os.to_string()
}

/// Normalize a dotfile target path cross-platform for collision detection and ResourceId keys.
///
/// Relative paths and `~/`-prefixed paths normalize to forward-slash relative-to-home form
/// (e.g. `~/.config/nvim/init.lua` -> `.config/nvim/init.lua`).
/// Rejects `..` path traversal segments.
pub fn normalize_target_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidPath {
            path: raw.to_string(),
            reason: "path must not be empty".to_string(),
        });
    }

    let slashed = trimmed.replace('\\', "/");
    let without_home = if let Some(rest) = slashed.strip_prefix("~/") {
        rest
    } else if let Some(rest) = slashed.strip_prefix("$HOME/") {
        rest
    } else if let Some(rest) = slashed.strip_prefix("%USERPROFILE%/") {
        rest
    } else {
        slashed.as_str()
    };

    let is_unix_abs = without_home.starts_with('/') && without_home == slashed.as_str();
    let is_win_abs = without_home.len() >= 3
        && without_home.as_bytes()[0].is_ascii_alphabetic()
        && without_home.as_bytes()[1] == b':'
        && without_home.as_bytes()[2] == b'/';

    let mut segments = Vec::new();
    let prefix = if is_unix_abs {
        "/"
    } else if is_win_abs {
        &without_home[..3]
    } else {
        ""
    };
    let rest = if is_unix_abs {
        &without_home[1..]
    } else if is_win_abs {
        &without_home[3..]
    } else {
        without_home
    };

    for seg in rest.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(CoreError::InvalidPath {
                path: raw.to_string(),
                reason: "parent traversal '..' is not allowed".to_string(),
            });
        }
        segments.push(seg);
    }

    if segments.is_empty() {
        return Err(CoreError::InvalidPath {
            path: raw.to_string(),
            reason: "path has no filename component".to_string(),
        });
    }

    Ok(format!("{prefix}{}", segments.join("/")))
}

/// Expand a normalized dotfile target against `home_dir`.
pub fn expand_target_path(normalized_target: &str, home_dir: &Path) -> PathBuf {
    let is_unix_abs = normalized_target.starts_with('/');
    let is_win_abs = normalized_target.len() >= 3
        && normalized_target.as_bytes()[0].is_ascii_alphabetic()
        && normalized_target.as_bytes()[1] == b':'
        && normalized_target.as_bytes()[2] == b'/';

    if is_unix_abs || is_win_abs {
        PathBuf::from(normalized_target)
    } else {
        let mut out = home_dir.to_path_buf();
        for seg in normalized_target.split('/') {
            out.push(seg);
        }
        out
    }
}

/// Validate a relative source path (no absolute path, no `..`).
pub fn validate_relative_source_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidPath {
            path: raw.to_string(),
            reason: "source path must not be empty".to_string(),
        });
    }
    let slashed = trimmed.replace('\\', "/");
    if slashed.starts_with('/')
        || (slashed.len() >= 2
            && slashed.as_bytes()[0].is_ascii_alphabetic()
            && slashed.as_bytes()[1] == b':')
    {
        return Err(CoreError::InvalidPath {
            path: raw.to_string(),
            reason: "source path must be relative to profile files/ or shared files/".to_string(),
        });
    }
    normalize_target_path(&slashed)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredPackage {
    pub provider: PackageProviderKind,
    pub id: String,
    pub interactive: bool,
    pub origins: Vec<ResourceOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredScoopBucket {
    pub name: String,
    pub url: Option<String>,
    pub origins: Vec<ResourceOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredDotfile {
    pub source_rel: String,
    pub source_path: PathBuf,
    pub target_normalized: String,
    pub mode: DotfileMode,
    pub is_template: bool,
    pub override_existing: bool,
    pub executable: Option<bool>,
    pub origin: ResourceOrigin,
}

/// A resolved declarative Resource ready for inspection, planning, and execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DesiredResource {
    ScoopBucket(DesiredScoopBucket),
    Package(DesiredPackage),
    Dotfile(DesiredDotfile),
}

impl DesiredResource {
    pub fn resource_id(&self) -> ResourceId {
        match self {
            Self::ScoopBucket(b) => ResourceId::new("scoop-bucket", &b.name),
            Self::Package(p) => ResourceId::new(p.provider.as_str(), &p.id),
            Self::Dotfile(d) => ResourceId::new("dotfile", &d.target_normalized),
        }
    }

    pub fn provider(&self) -> &'static str {
        match self {
            Self::ScoopBucket(_) => "scoop-bucket",
            Self::Package(p) => p.provider.as_str(),
            Self::Dotfile(_) => "dotfile",
        }
    }

    pub fn phase(&self) -> ExecutionPhase {
        match self {
            Self::ScoopBucket(_) | Self::Package(_) => ExecutionPhase::Packages,
            Self::Dotfile(_) => ExecutionPhase::Dotfiles,
        }
    }

    pub fn sub_order(&self) -> u8 {
        match self {
            // Scoop buckets must be added before scoop packages install.
            Self::ScoopBucket(_) => 45,
            Self::Package(p) => p.provider.phase_order(),
            Self::Dotfile(_) => 0,
        }
    }

    pub fn matches_only_filter(&self, filter: &str) -> bool {
        if self.provider() == filter {
            return true;
        }
        // Let `--only scoop` include both scoop apps and scoop buckets.
        if filter == "scoop" && self.provider() == "scoop-bucket" {
            return true;
        }
        match self {
            Self::ScoopBucket(b) => b
                .origins
                .iter()
                .any(|o| o.profile_name() == Some(filter)),
            Self::Package(p) => p
                .origins
                .iter()
                .any(|o| o.profile_name() == Some(filter)),
            Self::Dotfile(d) => d.origin.profile_name() == Some(filter),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_dotfile_targets_cross_platform() {
        assert_eq!(
            normalize_target_path("~/.config/nvim/init.lua").unwrap(),
            ".config/nvim/init.lua"
        );
        assert_eq!(
            normalize_target_path(r"%USERPROFILE%\.config\wezterm\wezterm.lua").unwrap(),
            ".config/wezterm/wezterm.lua"
        );
        assert_eq!(
            normalize_target_path(".//foo/./bar").unwrap(),
            "foo/bar"
        );
        assert_eq!(
            normalize_target_path("/etc/hosts").unwrap(),
            "/etc/hosts"
        );
        assert!(normalize_target_path("../escape").is_err());
        assert!(normalize_target_path("").is_err());
    }

    #[test]
    fn resource_id_normalizes_dotfile_entries() {
        let a = ResourceId::parse("dotfile:~/.bashrc").unwrap();
        let b = ResourceId::parse("dotfile:.bashrc").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.provider(), "dotfile");
        assert_eq!(a.item_id(), ".bashrc");
    }
}
