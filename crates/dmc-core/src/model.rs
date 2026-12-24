use std::fmt;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::command::CommandSpec;
use crate::error::{CoreError, Result};
use crate::manifest::{DotfileMode, GitUpdateMode, OsScope, RegistryValueType};

/// Deterministic execution phase order for every `Sync`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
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
    /// Phase 5: OS settings, services, `/etc` files & escape-hatch Tasks.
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

/// Resource management lineage stored in the local Local State.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Provenance {
    /// Created/installed by `dmc`; eligible for removal as an Orphan if dropped from config.
    Installed,
    /// Existed on the Machine prior to `dmc` management; never uninstalled or deleted on prune
    /// (unless a reversible OS setting recorded a modified prior state to restore).
    PreExisting,
}

/// System package providers (Tier-1: Milestone 1; Tier-2 best-effort: Milestone 3).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum PackageProviderKind {
    Pacman,
    Aur,
    Winget,
    Scoop,
    Choco,
    Apt,
    Dnf,
    Flatpak,
    Brew,
}

impl PackageProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pacman => "pacman",
            Self::Aur => "aur",
            Self::Winget => "winget",
            Self::Scoop => "scoop",
            Self::Choco => "choco",
            Self::Apt => "apt",
            Self::Dnf => "dnf",
            Self::Flatpak => "flatpak",
            Self::Brew => "brew",
        }
    }

    /// Lower number runs earlier within Phase 1.
    pub fn phase_order(self) -> u8 {
        match self {
            // pacman must install before AUR so repo deps and AUR helper are available.
            Self::Pacman => 10,
            Self::Aur => 20,
            Self::Apt => 22,
            Self::Dnf => 24,
            Self::Flatpak => 26,
            Self::Winget => 30,
            Self::Choco => 40,
            Self::Scoop => 50,
            Self::Brew => 60,
        }
    }

    /// Whether this inherently OS/distro-bound package Provider applies on `facts`.
    pub fn is_supported_on(self, facts: &MachineFacts) -> bool {
        match self {
            Self::Pacman | Self::Aur => facts.is_arch_family(),
            Self::Apt => facts.is_debian_family(),
            Self::Dnf => facts.is_fedora_family(),
            Self::Flatpak => facts.os == "linux",
            Self::Winget | Self::Scoop | Self::Choco => facts.os == "windows",
            Self::Brew => facts.os == "macos",
        }
    }

    /// Human-readable platform requirement label for validation diagnostics.
    pub fn platform_requirement_label(self) -> &'static str {
        match self {
            Self::Pacman | Self::Aur => "Arch-family Linux",
            Self::Apt => "Debian-family Linux",
            Self::Dnf => "Fedora/RHEL-family Linux",
            Self::Flatpak => "Linux",
            Self::Winget | Self::Scoop | Self::Choco => "Windows",
            Self::Brew => "macOS",
        }
    }
}

impl fmt::Display for PackageProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Dev-ecosystem toolchain & editor extension providers (Milestone 2, Phase 2).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum ToolchainProviderKind {
    Mise,
    RustupToolchain,
    RustupComponent,
    RustupTarget,
    Cargo,
    Uv,
    Npm,
    Pnpm,
    Vscode,
    Vscodium,
    Cursor,
}

impl ToolchainProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mise => "mise",
            Self::RustupToolchain => "rustup-toolchain",
            Self::RustupComponent => "rustup-component",
            Self::RustupTarget => "rustup-target",
            Self::Cargo => "cargo",
            Self::Uv => "uv",
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Vscode => "vscode",
            Self::Vscodium => "vscodium",
            Self::Cursor => "cursor",
        }
    }

    /// Lower number runs earlier within Phase 2.
    pub fn phase_order(self) -> u8 {
        match self {
            Self::Mise => 10,
            Self::RustupToolchain => 20,
            Self::RustupComponent => 22,
            Self::RustupTarget => 24,
            Self::Cargo => 30,
            Self::Uv => 40,
            Self::Npm => 50,
            Self::Pnpm => 55,
            Self::Vscode => 60,
            Self::Vscodium => 62,
            Self::Cursor => 64,
        }
    }
}

impl fmt::Display for ToolchainProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical identifier for a Resource: `<provider>:<id>`.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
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
        if matches!(provider, "dotfile" | "directory" | "git-repo" | "etc-file") {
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
    Feature(String),
    Machine(String),
}

impl ResourceOrigin {
    pub fn is_machine(&self) -> bool {
        matches!(self, Self::Machine(_))
    }

    pub fn feature_name(&self) -> Option<&str> {
        match self {
            Self::Feature(name) => Some(name),
            Self::Machine(_) => None,
        }
    }
}

impl fmt::Display for ResourceOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Feature(feat) => write!(f, "feature '{feat}'"),
            Self::Machine(m) => write!(f, "machine '{m}'"),
        }
    }
}

/// Built-in Machine facts used for platform scoping and template variable layering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineFacts {
    pub os: String,
    pub distro: String,
    #[serde(default)]
    pub distro_like: Vec<String>,
    pub arch: String,
    pub hostname: String,
    pub username: String,
    pub machine_id: String,
    pub features: Vec<String>,
}

impl MachineFacts {
    /// Detect live host facts, using `machine_id` and `features` from config/selection.
    pub fn detect(machine_id: impl Into<String>, features: Vec<String>) -> Self {
        let os = normalize_os(std::env::consts::OS);
        let arch = std::env::consts::ARCH.to_string();
        let (distro, distro_like) = detect_distro_and_like(&os);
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
            distro_like,
            arch,
            hostname,
            username,
            machine_id: machine_id.into(),
            features,
        }
    }

    /// Construct synthetic facts for offline cross-platform validation of a Machine manifest.
    pub fn for_validation(
        machine_id: &str,
        declared_os: Option<&str>,
        declared_distro: Option<&str>,
        declared_arch: Option<&str>,
        features: Vec<String>,
    ) -> Self {
        Self::for_validation_with_distro_like(
            machine_id,
            declared_os,
            declared_distro,
            &[],
            declared_arch,
            features,
        )
    }

    /// Construct synthetic facts using explicit `distro_like` tokens from a Machine manifest.
    pub fn for_validation_with_distro_like(
        machine_id: &str,
        declared_os: Option<&str>,
        declared_distro: Option<&str>,
        declared_distro_like: &[String],
        declared_arch: Option<&str>,
        features: Vec<String>,
    ) -> Self {
        let os = declared_os
            .map(normalize_os)
            .unwrap_or_else(|| normalize_os(std::env::consts::OS));
        let distro = declared_distro
            .map(|d| d.trim().to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| match os.as_str() {
                "linux" => "arch".to_string(),
                "windows" => "windows11".to_string(),
                "macos" => "macos".to_string(),
                _ => "unknown".to_string(),
            });
        let mut distro_like: Vec<String> = declared_distro_like
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        for fallback in known_distro_like(&distro) {
            let tok = (*fallback).to_string();
            if !distro_like.contains(&tok) {
                distro_like.push(tok);
            }
        }
        let arch = declared_arch
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| std::env::consts::ARCH.to_string());
        Self {
            os,
            distro,
            distro_like,
            arch,
            hostname: machine_id.to_string(),
            username: "user".to_string(),
            machine_id: machine_id.to_string(),
            features,
        }
    }

    pub fn matches_distro(&self, target: &str) -> bool {
        self.distro.eq_ignore_ascii_case(target)
            || self
                .distro_like
                .iter()
                .any(|like| like.eq_ignore_ascii_case(target))
    }

    pub fn is_arch_family(&self) -> bool {
        self.os == "linux" && self.matches_distro("arch")
    }

    pub fn is_debian_family(&self) -> bool {
        self.os == "linux" && self.matches_distro("debian")
    }

    pub fn is_fedora_family(&self) -> bool {
        self.os == "linux" && (self.matches_distro("fedora") || self.matches_distro("rhel"))
    }

    /// Return all distro family tokens (`distro` + `distro_like` + known parent families), lowercased.
    pub fn distro_family_tokens(&self) -> Vec<String> {
        distro_family_tokens(&self.distro, &self.distro_like)
    }

    /// Whether a Machine manifest targeting `(machine_os, machine_distro, machine_distro_like)`
    /// is compatible with this host's OS and distro family.
    pub fn is_compatible_with_machine(
        &self,
        machine_os: &str,
        machine_distro: &str,
        machine_distro_like: &[String],
    ) -> bool {
        let target_os = normalize_os(machine_os);
        if target_os != self.os {
            return false;
        }
        if self.os != "linux" {
            return true;
        }
        let host_tokens = self.distro_family_tokens();
        let target_tokens = distro_family_tokens(machine_distro, machine_distro_like);
        host_tokens
            .iter()
            .any(|h| target_tokens.iter().any(|t| h == t))
    }

    pub fn to_vars_map(&self) -> std::collections::BTreeMap<String, toml::Value> {
        let mut map = std::collections::BTreeMap::new();
        map.insert("os".into(), toml::Value::String(self.os.clone()));
        map.insert("distro".into(), toml::Value::String(self.distro.clone()));
        map.insert(
            "distro_like".into(),
            toml::Value::Array(
                self.distro_like
                    .iter()
                    .cloned()
                    .map(toml::Value::String)
                    .collect(),
            ),
        );
        map.insert("arch".into(), toml::Value::String(self.arch.clone()));
        map.insert(
            "hostname".into(),
            toml::Value::String(self.hostname.clone()),
        );
        map.insert(
            "username".into(),
            toml::Value::String(self.username.clone()),
        );
        map.insert(
            "machine_id".into(),
            toml::Value::String(self.machine_id.clone()),
        );
        map.insert(
            "features".into(),
            toml::Value::Array(
                self.features
                    .iter()
                    .cloned()
                    .map(toml::Value::String)
                    .collect(),
            ),
        );
        map
    }
}

pub fn distro_family_tokens(distro: &str, distro_like: &[String]) -> Vec<String> {
    let mut tokens = Vec::new();
    let d = distro.trim().to_ascii_lowercase();
    if !d.is_empty() {
        tokens.push(d.clone());
    }
    for like in distro_like {
        let l = like.trim().to_ascii_lowercase();
        if !l.is_empty() && !tokens.contains(&l) {
            tokens.push(l);
        }
    }
    for fallback in known_distro_like(&d) {
        let tok = (*fallback).to_string();
        if !tokens.contains(&tok) {
            tokens.push(tok);
        }
    }
    tokens
}

pub fn normalize_os(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "windows" | "win" | "win32" | "win11" => "windows".to_string(),
        "linux" => "linux".to_string(),
        "macos" | "darwin" | "osx" => "macos".to_string(),
        other => other.to_string(),
    }
}

/// Fallback parent distro family tokens used when `/etc/os-release` is unavailable (e.g. offline validation).
pub fn known_distro_like(distro: &str) -> &'static [&'static str] {
    match distro.trim().to_ascii_lowercase().as_str() {
        "cachyos" | "endeavouros" | "manjaro" | "garuda" | "artix" | "steamos" => &["arch"],
        "ubuntu" | "linuxmint" | "pop" | "kali" | "raspbian" => &["debian"],
        "nobara" | "bazzite" | "bluefin" | "aurora" => &["fedora"],
        "rocky" | "almalinux" | "centos" => &["rhel", "fedora"],
        _ => &[],
    }
}

/// Parse `ID=` and `ID_LIKE=` tokens from `/etc/os-release` content.
pub fn parse_os_release(content: &str) -> (Option<String>, Vec<String>) {
    let mut id: Option<String> = None;
    let mut id_like: Vec<String> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("ID=") {
            let val = rest.trim().trim_matches(['"', '\'']).to_ascii_lowercase();
            if !val.is_empty() {
                id = Some(val);
            }
        } else if let Some(rest) = trimmed.strip_prefix("ID_LIKE=") {
            let val = rest.trim().trim_matches(['"', '\'']);
            for tok in val.split_whitespace() {
                let lower = tok.to_ascii_lowercase();
                if !lower.is_empty() && !id_like.contains(&lower) {
                    id_like.push(lower);
                }
            }
        }
    }
    (id, id_like)
}

fn read_trimmed(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn detect_distro_and_like(os: &str) -> (String, Vec<String>) {
    if os == "windows" {
        return ("windows11".to_string(), Vec::new());
    }
    if os == "macos" {
        return ("macos".to_string(), Vec::new());
    }
    if let Ok(content) = std::fs::read_to_string("/etc/os-release") {
        let (parsed_id, mut like) = parse_os_release(&content);
        let distro = parsed_id.unwrap_or_else(|| os.to_string());
        for fallback in known_distro_like(&distro) {
            let tok = (*fallback).to_string();
            if !like.contains(&tok) {
                like.push(tok);
            }
        }
        return (distro, like);
    }
    (os.to_string(), Vec::new())
}

/// Normalize a dotfile/directory/repo/etc target path cross-platform for collision detection and ResourceId keys.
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

/// Expand a normalized target path against `home_dir`.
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
            reason: "source path must be relative to feature files/ or shared files/".to_string(),
        });
    }
    normalize_target_path(&slashed)
}

/// Validate and normalize a Windows Registry key (`HKCU\...` or `HKLM\...`).
///
/// Returns `(hive_short, subkey, canonical_display_key)`.
pub fn normalize_registry_key(raw: &str) -> Result<(String, String, String)> {
    let trimmed = raw.trim().replace('/', "\\");
    let trimmed = trimmed.trim_end_matches('\\');
    let Some((raw_hive, subkey)) = trimmed.split_once('\\') else {
        return Err(CoreError::InvalidPath {
            path: raw.to_string(),
            reason: "registry key must be '<HKCU|HKLM>\\<subkey>'".to_string(),
        });
    };
    let hive = match raw_hive.to_ascii_uppercase().as_str() {
        "HKCU" | "HKEY_CURRENT_USER" => "HKCU",
        "HKLM" | "HKEY_LOCAL_MACHINE" => "HKLM",
        _ => {
            return Err(CoreError::InvalidPath {
                path: raw.to_string(),
                reason: "only HKCU and HKLM registry hives are supported".to_string(),
            });
        }
    };
    let subkey = subkey.trim_matches('\\');
    if subkey.is_empty() {
        return Err(CoreError::InvalidPath {
            path: raw.to_string(),
            reason: "registry subkey must not be empty".to_string(),
        });
    }
    Ok((
        hive.to_string(),
        subkey.to_string(),
        format!("{hive}\\{subkey}"),
    ))
}

/// Parse an octal Unix permission mode string (e.g. `"0644"`, `"700"`).
pub fn parse_octal_mode(raw: &str) -> Result<u32> {
    let trimmed = raw.trim();
    if trimmed.len() < 3
        || trimmed.len() > 4
        || !trimmed.bytes().all(|b| (b'0'..=b'7').contains(&b))
    {
        return Err(CoreError::InvalidPath {
            path: raw.to_string(),
            reason: "mode must be a 3- or 4-digit octal string (e.g. '0644' or '0700')".to_string(),
        });
    }
    u32::from_str_radix(trimmed, 8).map_err(|_| CoreError::InvalidPath {
        path: raw.to_string(),
        reason: "invalid octal mode".to_string(),
    })
}

/// Build a shell `CommandSpec` for Tasks and Hooks respecting `shell` override and target OS.
pub fn shell_command_spec(
    command: &str,
    shell: Option<&str>,
    target_os: &str,
    elevated: bool,
) -> CommandSpec {
    let chosen = shell.unwrap_or(if target_os == "windows" { "cmd" } else { "sh" });
    let spec = match chosen.to_ascii_lowercase().as_str() {
        "cmd" | "cmd.exe" => CommandSpec::new("cmd", ["/C", command]),
        "pwsh" | "pwsh.exe" => CommandSpec::new("pwsh", ["-NoProfile", "-Command", command]),
        "powershell" | "powershell.exe" => {
            CommandSpec::new("powershell", ["-NoProfile", "-Command", command])
        }
        "bash" => CommandSpec::new("bash", ["-c", command]),
        "zsh" => CommandSpec::new("zsh", ["-c", command]),
        "sh" => CommandSpec::new("sh", ["-c", command]),
        other => CommandSpec::new(other, ["-c", command]),
    };
    spec.elevated(elevated)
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
pub struct DesiredToolchainItem {
    pub provider: ToolchainProviderKind,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolchain: Option<String>,
    pub origins: Vec<ResourceOrigin>,
}

impl DesiredToolchainItem {
    pub fn canonical_item_id(&self) -> String {
        if let Some(tc) = &self.toolchain {
            format!("{tc}:{}", self.id)
        } else {
            self.id.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredDotfile {
    pub source_rel: String,
    pub source_path: PathBuf,
    pub target_normalized: String,
    pub mode: DotfileMode,
    pub is_template: bool,
    #[serde(default)]
    pub encrypted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_identity: Option<String>,
    pub override_existing: bool,
    pub executable: Option<bool>,
    pub origin: ResourceOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredDirectory {
    pub path_normalized: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub origins: Vec<ResourceOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredGitRepo {
    pub url: String,
    pub target_normalized: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default)]
    pub update: GitUpdateMode,
    #[serde(default)]
    pub override_existing: bool,
    pub origin: ResourceOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredRegistryValue {
    pub hive: String,
    pub subkey: String,
    pub key_normalized: String,
    pub name: String,
    pub value_type: RegistryValueType,
    pub value_json: serde_json::Value,
    #[serde(default)]
    pub override_existing: bool,
    pub origin: ResourceOrigin,
}

impl DesiredRegistryValue {
    pub fn canonical_item_id(&self) -> String {
        let name = if self.name.is_empty() {
            "@"
        } else {
            &self.name
        };
        format!("{}\\{}\\{name}", self.hive, self.subkey)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredEnvVar {
    pub name: String,
    pub value: String,
    pub scope: OsScope,
    #[serde(default)]
    pub override_existing: bool,
    pub origin: ResourceOrigin,
}

impl DesiredEnvVar {
    pub fn canonical_item_id(&self) -> String {
        format!("{}:{}", self.scope.canonical_env().as_str(), self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredPathEntry {
    pub entry: String,
    pub entry_normalized: String,
    pub scope: OsScope,
    pub origins: Vec<ResourceOrigin>,
}

impl DesiredPathEntry {
    pub fn canonical_item_id(&self) -> String {
        format!(
            "{}:{}",
            self.scope.canonical_env().as_str(),
            self.entry_normalized
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredSystemdUnit {
    pub unit: String,
    pub scope: OsScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    #[serde(default)]
    pub override_existing: bool,
    pub origin: ResourceOrigin,
}

impl DesiredSystemdUnit {
    pub fn canonical_item_id(&self) -> String {
        format!("{}:{}", self.scope.canonical_systemd().as_str(), self.unit)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredEtcFile {
    pub source_rel: String,
    pub source_path: PathBuf,
    pub target_normalized: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub is_template: bool,
    #[serde(default)]
    pub encrypted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_identity: Option<String>,
    #[serde(default)]
    pub override_existing: bool,
    pub origin: ResourceOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredTask {
    pub name: String,
    pub check: String,
    pub apply: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remove: Option<String>,
    #[serde(default)]
    pub elevated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default)]
    pub override_existing: bool,
    pub origin: ResourceOrigin,
}

/// Deduplicated reactive `on_change` Hook executed in Phase 7.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredHook {
    pub name: String,
    pub watch: Vec<String>,
    pub command: String,
    #[serde(default)]
    pub elevated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default)]
    pub override_existing: bool,
    pub origin: ResourceOrigin,
}

impl DesiredHook {
    pub fn resource_id(&self) -> ResourceId {
        ResourceId::new("hook", &self.name)
    }

    pub fn matches_resource(&self, id: &ResourceId) -> bool {
        let candidate = id.as_str();
        self.watch.iter().any(|pattern| {
            let pat = pattern.trim();
            if let Some(prefix) = pat.strip_suffix('*') {
                if let Some((prov, rest)) = prefix.split_once(':') {
                    if rest.is_empty() {
                        return id.provider() == prov;
                    }
                    let trailing_slash = rest.ends_with('/') || rest.ends_with('\\');
                    if matches!(prov, "dotfile" | "directory" | "git-repo" | "etc-file")
                        && let Ok(norm) = normalize_target_path(rest)
                    {
                        let norm_prefix = if trailing_slash {
                            format!("{prov}:{norm}/")
                        } else {
                            format!("{prov}:{norm}")
                        };
                        return candidate.starts_with(&norm_prefix);
                    }
                }
                candidate.starts_with(prefix)
            } else if let Ok(norm) = ResourceId::parse(pat) {
                &norm == id
            } else {
                pat == candidate
            }
        })
    }

    pub fn matches_only_filter(&self, filter: &str) -> bool {
        filter == "hook" || filter == self.name || self.origin.feature_name() == Some(filter)
    }
}

/// A resolved declarative Resource ready for inspection, planning, and execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DesiredResource {
    ScoopBucket(DesiredScoopBucket),
    Package(DesiredPackage),
    Toolchain(DesiredToolchainItem),
    Directory(DesiredDirectory),
    GitRepo(DesiredGitRepo),
    Dotfile(DesiredDotfile),
    RegistryValue(DesiredRegistryValue),
    EnvVar(DesiredEnvVar),
    PathEntry(DesiredPathEntry),
    Systemd(DesiredSystemdUnit),
    EtcFile(DesiredEtcFile),
    Task(DesiredTask),
}

impl DesiredResource {
    pub fn resource_id(&self) -> ResourceId {
        match self {
            Self::ScoopBucket(b) => ResourceId::new("scoop-bucket", &b.name),
            Self::Package(p) => ResourceId::new(p.provider.as_str(), &p.id),
            Self::Toolchain(t) => ResourceId::new(t.provider.as_str(), &t.canonical_item_id()),
            Self::Directory(d) => ResourceId::new("directory", &d.path_normalized),
            Self::GitRepo(r) => ResourceId::new("git-repo", &r.target_normalized),
            Self::Dotfile(d) => ResourceId::new("dotfile", &d.target_normalized),
            Self::RegistryValue(r) => ResourceId::new("os-registry", &r.canonical_item_id()),
            Self::EnvVar(e) => ResourceId::new("os-env", &e.canonical_item_id()),
            Self::PathEntry(p) => ResourceId::new("os-path", &p.canonical_item_id()),
            Self::Systemd(s) => ResourceId::new("systemd", &s.canonical_item_id()),
            Self::EtcFile(f) => ResourceId::new("etc-file", &f.target_normalized),
            Self::Task(t) => ResourceId::new("task", &t.name),
        }
    }

    pub fn provider(&self) -> &'static str {
        match self {
            Self::ScoopBucket(_) => "scoop-bucket",
            Self::Package(p) => p.provider.as_str(),
            Self::Toolchain(t) => t.provider.as_str(),
            Self::Directory(_) => "directory",
            Self::GitRepo(_) => "git-repo",
            Self::Dotfile(_) => "dotfile",
            Self::RegistryValue(_) => "os-registry",
            Self::EnvVar(_) => "os-env",
            Self::PathEntry(_) => "os-path",
            Self::Systemd(_) => "systemd",
            Self::EtcFile(_) => "etc-file",
            Self::Task(_) => "task",
        }
    }

    pub fn phase(&self) -> ExecutionPhase {
        match self {
            Self::ScoopBucket(_) | Self::Package(_) => ExecutionPhase::Packages,
            Self::Toolchain(_) => ExecutionPhase::Toolchains,
            Self::Directory(_) | Self::GitRepo(_) => ExecutionPhase::DirectoriesAndRepos,
            Self::Dotfile(_) => ExecutionPhase::Dotfiles,
            Self::RegistryValue(_)
            | Self::EnvVar(_)
            | Self::PathEntry(_)
            | Self::Systemd(_)
            | Self::EtcFile(_)
            | Self::Task(_) => ExecutionPhase::OsSettings,
        }
    }

    pub fn sub_order(&self) -> u8 {
        match self {
            // Scoop buckets must be added before scoop packages install.
            Self::ScoopBucket(_) => 45,
            Self::Package(p) => p.provider.phase_order(),
            Self::Toolchain(t) => t.provider.phase_order(),
            Self::Directory(_) => 10,
            Self::GitRepo(_) => 20,
            Self::Dotfile(_) => 0,
            Self::RegistryValue(_) => 10,
            Self::EnvVar(_) => 20,
            Self::PathEntry(_) => 30,
            Self::EtcFile(_) => 40,
            Self::Systemd(_) => 50,
            Self::Task(_) => 90,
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
        // Let `--only rustup` include toolchains, components, and targets.
        if filter == "rustup"
            && matches!(
                self.provider(),
                "rustup-toolchain" | "rustup-component" | "rustup-target"
            )
        {
            return true;
        }
        // Let `--only os` include all OS setting providers.
        if filter == "os"
            && matches!(
                self.provider(),
                "os-registry" | "os-env" | "os-path" | "systemd" | "etc-file"
            )
        {
            return true;
        }
        match self {
            Self::ScoopBucket(b) => b.origins.iter().any(|o| o.feature_name() == Some(filter)),
            Self::Package(p) => p.origins.iter().any(|o| o.feature_name() == Some(filter)),
            Self::Toolchain(t) => t.origins.iter().any(|o| o.feature_name() == Some(filter)),
            Self::Directory(d) => d.origins.iter().any(|o| o.feature_name() == Some(filter)),
            Self::PathEntry(p) => p.origins.iter().any(|o| o.feature_name() == Some(filter)),
            Self::GitRepo(r) => r.origin.feature_name() == Some(filter),
            Self::Dotfile(d) => d.origin.feature_name() == Some(filter),
            Self::RegistryValue(r) => r.origin.feature_name() == Some(filter),
            Self::EnvVar(e) => e.origin.feature_name() == Some(filter),
            Self::Systemd(s) => s.origin.feature_name() == Some(filter),
            Self::EtcFile(f) => f.origin.feature_name() == Some(filter),
            Self::Task(t) => t.origin.feature_name() == Some(filter),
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
        assert_eq!(normalize_target_path(".//foo/./bar").unwrap(), "foo/bar");
        assert_eq!(normalize_target_path("/etc/hosts").unwrap(), "/etc/hosts");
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

    #[test]
    fn normalizes_registry_keys_and_rejects_unsupported_hives() {
        let (hive, subkey, full) =
            normalize_registry_key("HKEY_CURRENT_USER/Software/MyApp/").unwrap();
        assert_eq!(hive, "HKCU");
        assert_eq!(subkey, "Software\\MyApp");
        assert_eq!(full, "HKCU\\Software\\MyApp");

        let (hive2, _, _) = normalize_registry_key("hklm\\SYSTEM\\Test").unwrap();
        assert_eq!(hive2, "HKLM");
        assert!(normalize_registry_key("HKCR\\Something").is_err());
        assert!(normalize_registry_key("HKCU\\").is_err());
    }

    #[test]
    fn hook_matches_exact_and_prefix_patterns() {
        let hook = DesiredHook {
            name: "reload".into(),
            watch: vec!["dotfile:~/.config/hypr/*".into(), "pacman:hyprland".into()],
            command: "hyprctl reload".into(),
            elevated: false,
            shell: None,
            override_existing: false,
            origin: ResourceOrigin::Feature("base".into()),
        };
        assert!(hook.matches_resource(&ResourceId::new("dotfile", ".config/hypr/hyprland.conf")));
        assert!(hook.matches_resource(&ResourceId::new("pacman", "hyprland")));
        assert!(!hook.matches_resource(&ResourceId::new("dotfile", ".bashrc")));
    }

    #[test]
    fn parses_os_release_id_like_and_matches_cachyos_as_arch() {
        let cachy = "NAME=\"CachyOS Linux\"\nID=cachyos\nID_LIKE=arch\n";
        let (id, like) = parse_os_release(cachy);
        assert_eq!(id.as_deref(), Some("cachyos"));
        assert_eq!(like, vec!["arch".to_string()]);

        let when_arch = crate::manifest::WhenCondition {
            os: vec!["linux".into()],
            distro: vec!["arch".into()],
            arch: vec![],
        };
        let facts = MachineFacts::for_validation(
            "laptop-linux",
            Some("linux"),
            Some("cachyos"),
            Some("x86_64"),
            vec!["arch".into()],
        );
        assert_eq!(facts.distro, "cachyos");
        assert!(facts.distro_like.contains(&"arch".to_string()));
        assert!(when_arch.matches(&facts.os, &facts.distro, &facts.distro_like, &facts.arch));

        let multi = "ID=\"rocky\"\nID_LIKE=\"rhel centos fedora\"\n";
        let (rid, rlike) = parse_os_release(multi);
        assert_eq!(rid.as_deref(), Some("rocky"));
        assert_eq!(rlike, vec!["rhel", "centos", "fedora"]);
    }
}
