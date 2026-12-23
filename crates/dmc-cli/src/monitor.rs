use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use dmc_core::command::{CommandRunner, CommandSpec};
use dmc_core::engine::build_plan;
use dmc_core::provider::ProviderContext;
use dmc_core::resolver::{load_local_vars, resolve_machine_from_repo};
use dmc_core::secrets::PlaceholderSecretResolver;
use dmc_core::state::LocalState;
use dmc_core::status::{SyncHealth, SyncStatus};
use dmc_providers::default_provider_registry;
use serde::{Deserialize, Serialize};

use crate::git_ops;
use crate::paths::LocalConfig;

pub const DEFAULT_CHECK_INTERVAL_MINUTES: u32 = 15;
pub const SYSTEMD_SERVICE_NAME: &str = "dmc-drift-check.service";
pub const SYSTEMD_TIMER_NAME: &str = "dmc-drift-check.timer";
pub const XDG_AUTOSTART_NAME: &str = "dmc-tray.desktop";
pub const WINDOWS_CHECK_TASK_NAME: &str = "dmc-drift-check";
pub const WINDOWS_TRAY_TASK_NAME: &str = "dmc-tray";

/// Persistent local state for the read-only background drift monitor (`<state_dir>/monitor.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorState {
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_at: Option<DateTime<Utc>>,
    #[serde(default = "default_interval")]
    pub check_interval_minutes: u32,
}

fn default_interval() -> u32 {
    DEFAULT_CHECK_INTERVAL_MINUTES
}

impl Default for MonitorState {
    fn default() -> Self {
        Self {
            paused: false,
            paused_at: None,
            check_interval_minutes: DEFAULT_CHECK_INTERVAL_MINUTES,
        }
    }
}

impl MonitorState {
    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join("monitor.json")
    }

    pub fn load(state_dir: &Path, fallback_interval: Option<u32>) -> Result<Self> {
        let path = Self::path(state_dir);
        if !path.exists() {
            return Ok(Self {
                check_interval_minutes: fallback_interval
                    .filter(|m| *m >= 1)
                    .unwrap_or(DEFAULT_CHECK_INTERVAL_MINUTES),
                ..Self::default()
            });
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let mut parsed: Self = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        if parsed.check_interval_minutes == 0 {
            parsed.check_interval_minutes = fallback_interval
                .filter(|m| *m >= 1)
                .unwrap_or(DEFAULT_CHECK_INTERVAL_MINUTES);
        }
        Ok(parsed)
    }

    pub fn save_atomic(&self, state_dir: &Path) -> Result<()> {
        write_json_atomic(&Self::path(state_dir), self)
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        self.paused_at = if paused { Some(Utc::now()) } else { None };
    }
}

pub fn cached_status_path(state_dir: &Path) -> PathBuf {
    state_dir.join("status.json")
}

pub fn load_cached_status(state_dir: &Path) -> Option<SyncStatus> {
    let path = cached_status_path(state_dir);
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_cached_status(state_dir: &Path, status: &SyncStatus) -> Result<()> {
    write_json_atomic(&cached_status_path(state_dir), status)
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;
    let bytes = serde_json::to_vec_pretty(value)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to create temp file in {}", parent.display()))?;
    tmp.write_all(&bytes)
        .and_then(|_| tmp.write_all(b"\n"))
        .and_then(|_| tmp.as_file().sync_all())
        .with_context(|| format!("failed to write {}", tmp.path().display()))?;
    tmp.persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("failed to persist {}", path.display()))?;
    Ok(())
}

/// Strictly read-only, non-interactive SyncStatus computation shared by `status`, `monitor`, and `tray`.
///
/// Guarantees:
/// - Never invokes `sudo`, UAC, `pass-cli`, or `.age` decryption.
/// - Never fetches or pulls git remotes (`git_ops::inspect_git` is local read-only).
pub fn compute_sync_status(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    home_dir: &Path,
    state_dir: &Path,
    configured_machine: Option<&str>,
) -> SyncStatus {
    let git_state = git_ops::inspect_git(runner, repo_dir);
    let local_state = LocalState::load(&state_dir.join("state.json")).unwrap_or_default();
    let mut errors = Vec::new();
    let mut pending_actions = 0;
    let mut orphan_count = 0;
    let mut drifted_dotfiles = 0;

    if let Some(machine_id) = configured_machine {
        match load_local_vars(&state_dir.join("local.toml")).and_then(|local_vars| {
            resolve_machine_from_repo(repo_dir, machine_id, None, &local_vars)
        }) {
            Ok(resolved) => {
                let providers = default_provider_registry(None, None);
                let ctx = ProviderContext {
                    repo_dir,
                    home_dir,
                    state_dir,
                    facts: &resolved.facts,
                    vars: &resolved.vars,
                    aur_helper: &resolved.aur_helper,
                    runner,
                    secrets: Arc::new(PlaceholderSecretResolver),
                    yes: false,
                    dry_run: true,
                    interactive: false,
                    read_only: true,
                };
                match build_plan(&ctx, &resolved, &local_state, &providers, None) {
                    Ok(plan) => {
                        pending_actions = plan.mutating_count();
                        orphan_count = plan.orphan_count();
                        drifted_dotfiles = plan.drifted_dotfile_count();
                    }
                    Err(err) => errors.push(err.to_string()),
                }
            }
            Err(err) => errors.push(err.to_string()),
        }
    }

    let (state, summary) = if !errors.is_empty() {
        (SyncHealth::Error, errors[0].clone())
    } else if configured_machine.is_none() || !repo_dir.exists() {
        (
            SyncHealth::Unknown,
            "not initialized (run `dmc init`)".to_string(),
        )
    } else if pending_actions > 0 {
        (
            SyncHealth::Drift,
            format!("{pending_actions} pending action(s), {orphan_count} orphan(s)"),
        )
    } else if git_state.behind_commits > 0 {
        (
            SyncHealth::Behind,
            format!("behind remote by {} commit(s)", git_state.behind_commits),
        )
    } else if git_state.dirty {
        (
            SyncHealth::Dirty,
            "local state repository has uncommitted edits".to_string(),
        )
    } else {
        (SyncHealth::Converged, "converged".to_string())
    };

    SyncStatus {
        state,
        machine_id: configured_machine.map(str::to_string),
        repo_dir: Some(repo_dir.display().to_string()),
        repo_commit: git_state.commit,
        repo_dirty: git_state.dirty,
        behind_commits: git_state.behind_commits,
        pending_actions,
        orphan_count,
        drifted_dotfiles,
        last_sync_at: local_state.last_sync_at,
        checked_at: Utc::now(),
        summary,
        errors,
    }
}

/// Run a read-only drift check and persist the resulting `SyncStatus` to `<state_dir>/status.json`.
///
/// When `if_unpaused` is true and drift checks are paused, returns `Ok(None)` without running checks.
pub fn run_drift_check(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    home_dir: &Path,
    state_dir: &Path,
    configured_machine: Option<&str>,
    if_unpaused: bool,
) -> Result<Option<SyncStatus>> {
    if if_unpaused {
        let state = MonitorState::load(state_dir, None)?;
        if state.paused {
            return Ok(None);
        }
    }
    let status = compute_sync_status(runner, repo_dir, home_dir, state_dir, configured_machine);
    save_cached_status(state_dir, &status)?;
    Ok(Some(status))
}

/// Best-effort immediate read-only refresh triggered after `sync` or `capture`.
pub fn refresh_status_best_effort(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    home_dir: &Path,
    state_dir: &Path,
    configured_machine: Option<&str>,
) {
    let status = compute_sync_status(runner, repo_dir, home_dir, state_dir, configured_machine);
    if let Err(err) = save_cached_status(state_dir, &status) {
        eprintln!("notice: failed to cache drift status: {err}");
    }
}

/// Target platform format for scheduler configuration generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulerTarget {
    Linux,
    Windows,
}

impl SchedulerTarget {
    pub fn host_default() -> Result<Self> {
        if cfg!(windows) {
            Ok(Self::Windows)
        } else if cfg!(target_os = "linux") {
            Ok(Self::Linux)
        } else {
            bail!(
                "automatic drift scheduler installation is only supported on Arch/Linux (systemd --user) and Windows 11 (Task Scheduler)"
            )
        }
    }
}

/// Parameters controlling generated login/timer scheduler artifacts.
#[derive(Debug, Clone)]
pub struct SchedulerSpec {
    pub exe_path: PathBuf,
    pub repo_dir: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub machine_id: Option<String>,
    pub interval_minutes: u32,
    pub with_tray: bool,
}

impl SchedulerSpec {
    pub fn validate(&self) -> Result<()> {
        if self.interval_minutes == 0 {
            bail!("check interval must be at least 1 minute");
        }
        Ok(())
    }

    pub fn common_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(repo) = &self.repo_dir {
            args.push("--repo-dir".to_string());
            args.push(repo.to_string_lossy().into_owned());
        }
        if let Some(state) = &self.state_dir {
            args.push("--state-dir".to_string());
            args.push(state.to_string_lossy().into_owned());
        }
        if let Some(machine) = &self.machine_id {
            args.push("--machine".to_string());
            args.push(machine.clone());
        }
        args
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxSchedulerFiles {
    pub service: String,
    pub timer: String,
    pub tray_desktop: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsSchedulerFiles {
    pub check_task_xml: String,
    pub tray_task_xml: Option<String>,
}

/// Quote a single argument for systemd `ExecStart=` (escaping `\`, `"`, and `%`).
fn systemd_quote(arg: &str) -> String {
    let escaped = arg
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    if escaped.contains([' ', '\t', ';']) || escaped.is_empty() {
        format!("\"{escaped}\"")
    } else {
        escaped
    }
}

/// Quote a single argument for XDG `.desktop` `Exec=` lines.
fn desktop_exec_quote(arg: &str) -> String {
    let escaped = arg
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('`', "\\`")
        .replace('$', "\\$")
        .replace('%', "%%");
    if escaped.contains([' ', '\t']) || escaped.is_empty() {
        format!("\"{escaped}\"")
    } else {
        escaped
    }
}

fn xml_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn quote_win_arg(arg: &str) -> String {
    if !arg.contains([' ', '\t', '"']) && !arg.is_empty() {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

pub fn render_linux_scheduler(spec: &SchedulerSpec) -> Result<LinuxSchedulerFiles> {
    spec.validate()?;
    let mut check_cmd = vec![spec.exe_path.to_string_lossy().into_owned()];
    check_cmd.extend(spec.common_args());
    check_cmd.extend([
        "monitor".to_string(),
        "check".to_string(),
        "--if-unpaused".to_string(),
    ]);
    let exec_start = check_cmd
        .iter()
        .map(|a| systemd_quote(a))
        .collect::<Vec<_>>()
        .join(" ");

    let service = format!(
        "[Unit]\n\
Description=dmc read-only drift check\n\
\n\
[Service]\n\
Type=oneshot\n\
ExecStart={exec_start}\n"
    );

    let timer = format!(
        "[Unit]\n\
Description=Run dmc read-only drift check on login and periodically\n\
\n\
[Timer]\n\
OnBootSec=1m\n\
OnUnitActiveSec={}min\n\
AccuracySec=1min\n\
Persistent=true\n\
\n\
[Install]\n\
WantedBy=timers.target\n",
        spec.interval_minutes
    );

    let tray_desktop = if spec.with_tray {
        let mut tray_cmd = vec![spec.exe_path.to_string_lossy().into_owned()];
        tray_cmd.extend(spec.common_args());
        tray_cmd.push("tray".to_string());
        let exec = tray_cmd
            .iter()
            .map(|a| desktop_exec_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        Some(format!(
            "[Desktop Entry]\n\
Type=Application\n\
Name=dmc Drift Indicator\n\
Comment=Read-only Declarative Machine Config drift tray icon\n\
Exec={exec}\n\
Terminal=false\n\
X-GNOME-Autostart-enabled=true\n"
        ))
    } else {
        None
    };

    Ok(LinuxSchedulerFiles {
        service,
        timer,
        tray_desktop,
    })
}

pub fn render_windows_scheduler(spec: &SchedulerSpec) -> Result<WindowsSchedulerFiles> {
    spec.validate()?;
    let mut check_args = spec.common_args();
    check_args.extend([
        "monitor".to_string(),
        "check".to_string(),
        "--if-unpaused".to_string(),
    ]);
    let check_args_str = check_args
        .iter()
        .map(|a| quote_win_arg(a))
        .collect::<Vec<_>>()
        .join(" ");

    let exe_xml = xml_escape(&spec.exe_path.to_string_lossy());
    let check_args_xml = xml_escape(&check_args_str);

    let check_task_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>dmc read-only drift check (non-interactive, no elevation)</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
    </LogonTrigger>
    <TimeTrigger>
      <Repetition>
        <Interval>PT{}M</Interval>
        <StopAtDurationEnd>false</StopAtDurationEnd>
      </Repetition>
      <StartBoundary>2026-01-01T00:00:00</StartBoundary>
      <Enabled>true</Enabled>
    </TimeTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <Hidden>true</Hidden>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe_xml}</Command>
      <Arguments>{check_args_xml}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        spec.interval_minutes
    );

    let tray_task_xml = if spec.with_tray {
        let mut tray_args = spec.common_args();
        tray_args.push("tray".to_string());
        let tray_args_str = tray_args
            .iter()
            .map(|a| quote_win_arg(a))
            .collect::<Vec<_>>()
            .join(" ");
        let tray_args_xml = xml_escape(&tray_args_str);
        Some(format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>dmc read-only drift indicator tray icon</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <Hidden>true</Hidden>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe_xml}</Command>
      <Arguments>{tray_args_xml}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
        ))
    } else {
        None
    };

    Ok(WindowsSchedulerFiles {
        check_task_xml,
        tray_task_xml,
    })
}

fn write_utf16le_bom(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let mut bytes = Vec::with_capacity(2 + content.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in content.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(path, bytes).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

pub fn install_scheduler(
    runner: &dyn CommandRunner,
    home_dir: &Path,
    state_dir: &Path,
    target: SchedulerTarget,
    spec: &SchedulerSpec,
    dry_run: bool,
) -> Result<Vec<String>> {
    spec.validate()?;
    let mut actions = Vec::new();

    match target {
        SchedulerTarget::Linux => {
            let files = render_linux_scheduler(spec)?;
            let systemd_dir = home_dir.join(".config").join("systemd").join("user");
            let service_path = systemd_dir.join(SYSTEMD_SERVICE_NAME);
            let timer_path = systemd_dir.join(SYSTEMD_TIMER_NAME);
            let autostart_path = home_dir
                .join(".config")
                .join("autostart")
                .join(XDG_AUTOSTART_NAME);

            if dry_run {
                actions.push(format!("would write {}", service_path.display()));
                actions.push(format!("would write {}", timer_path.display()));
                if files.tray_desktop.is_some() {
                    actions.push(format!("would write {}", autostart_path.display()));
                }
                actions.push(format!(
                    "would run systemctl --user daemon-reload && enable --now {SYSTEMD_TIMER_NAME}"
                ));
                return Ok(actions);
            }

            std::fs::create_dir_all(&systemd_dir)?;
            std::fs::write(&service_path, &files.service)?;
            std::fs::write(&timer_path, &files.timer)?;
            actions.push(format!("wrote {}", service_path.display()));
            actions.push(format!("wrote {}", timer_path.display()));

            if let Some(desktop) = files.tray_desktop {
                if let Some(parent) = autostart_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&autostart_path, desktop)?;
                actions.push(format!("wrote {}", autostart_path.display()));
            }

            let reload = runner.run(&CommandSpec::new("systemctl", ["--user", "daemon-reload"]))?;
            if !reload.success() {
                bail!(
                    "systemctl --user daemon-reload failed: {}",
                    reload.stderr.trim()
                );
            }
            let enable = runner.run(&CommandSpec::new(
                "systemctl",
                ["--user", "enable", "--now", SYSTEMD_TIMER_NAME],
            ))?;
            if !enable.success() {
                bail!(
                    "systemctl --user enable --now {SYSTEMD_TIMER_NAME} failed: {}",
                    enable.stderr.trim()
                );
            }
            actions.push(format!("enabled {SYSTEMD_TIMER_NAME}"));
        }
        SchedulerTarget::Windows => {
            let files = render_windows_scheduler(spec)?;
            let sched_dir = state_dir.join("scheduler");
            let check_xml_path = sched_dir.join("dmc-drift-check.xml");
            let tray_xml_path = sched_dir.join("dmc-tray.xml");

            if dry_run {
                actions.push(format!("would write {}", check_xml_path.display()));
                actions.push(format!(
                    "would register Windows scheduled task '{WINDOWS_CHECK_TASK_NAME}'"
                ));
                if files.tray_task_xml.is_some() {
                    actions.push(format!("would write {}", tray_xml_path.display()));
                    actions.push(format!(
                        "would register Windows scheduled task '{WINDOWS_TRAY_TASK_NAME}'"
                    ));
                }
                return Ok(actions);
            }

            write_utf16le_bom(&check_xml_path, &files.check_task_xml)?;
            actions.push(format!("wrote {}", check_xml_path.display()));
            let check_xml_str = check_xml_path.to_string_lossy().into_owned();
            let reg = runner.run(&CommandSpec::new(
                "schtasks",
                [
                    "/Create",
                    "/TN",
                    WINDOWS_CHECK_TASK_NAME,
                    "/XML",
                    &check_xml_str,
                    "/F",
                ],
            ))?;
            if !reg.success() {
                bail!(
                    "schtasks failed to register {WINDOWS_CHECK_TASK_NAME}: {}",
                    reg.stderr.trim()
                );
            }
            actions.push(format!("registered task '{WINDOWS_CHECK_TASK_NAME}'"));

            if let Some(tray_xml) = files.tray_task_xml {
                write_utf16le_bom(&tray_xml_path, &tray_xml)?;
                actions.push(format!("wrote {}", tray_xml_path.display()));
                let tray_xml_str = tray_xml_path.to_string_lossy().into_owned();
                let reg_tray = runner.run(&CommandSpec::new(
                    "schtasks",
                    [
                        "/Create",
                        "/TN",
                        WINDOWS_TRAY_TASK_NAME,
                        "/XML",
                        &tray_xml_str,
                        "/F",
                    ],
                ))?;
                if !reg_tray.success() {
                    bail!(
                        "schtasks failed to register {WINDOWS_TRAY_TASK_NAME}: {}",
                        reg_tray.stderr.trim()
                    );
                }
                actions.push(format!("registered task '{WINDOWS_TRAY_TASK_NAME}'"));
            }
        }
    }

    let mut cfg = LocalConfig::load(state_dir).unwrap_or_default();
    cfg.check_interval_minutes = Some(spec.interval_minutes);
    cfg.save(state_dir)?;

    let mut mstate = MonitorState::load(state_dir, Some(spec.interval_minutes))?;
    mstate.check_interval_minutes = spec.interval_minutes;
    mstate.save_atomic(state_dir)?;

    Ok(actions)
}

pub fn uninstall_scheduler(
    runner: &dyn CommandRunner,
    home_dir: &Path,
    state_dir: &Path,
    target: SchedulerTarget,
) -> Result<Vec<String>> {
    let mut actions = Vec::new();
    match target {
        SchedulerTarget::Linux => {
            let _ = runner.run(&CommandSpec::new(
                "systemctl",
                ["--user", "disable", "--now", SYSTEMD_TIMER_NAME],
            ));
            let systemd_dir = home_dir.join(".config").join("systemd").join("user");
            for path in [
                systemd_dir.join(SYSTEMD_SERVICE_NAME),
                systemd_dir.join(SYSTEMD_TIMER_NAME),
                home_dir
                    .join(".config")
                    .join("autostart")
                    .join(XDG_AUTOSTART_NAME),
            ] {
                if path.exists() {
                    std::fs::remove_file(&path)?;
                    actions.push(format!("removed {}", path.display()));
                }
            }
            let _ = runner.run(&CommandSpec::new("systemctl", ["--user", "daemon-reload"]));
            actions.push(format!("disabled {SYSTEMD_TIMER_NAME}"));
        }
        SchedulerTarget::Windows => {
            for task in [WINDOWS_CHECK_TASK_NAME, WINDOWS_TRAY_TASK_NAME] {
                let _ = runner.run(&CommandSpec::new(
                    "schtasks",
                    ["/Delete", "/TN", task, "/F"],
                ));
                actions.push(format!("deleted task '{task}'"));
            }
            let sched_dir = state_dir.join("scheduler");
            for name in ["dmc-drift-check.xml", "dmc-tray.xml"] {
                let path = sched_dir.join(name);
                if path.exists() {
                    std::fs::remove_file(&path)?;
                    actions.push(format!("removed {}", path.display()));
                }
            }
        }
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use dmc_core::command::CommandOutput;
    use dmc_core::test_support::FakeCommandRunner;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn renders_linux_systemd_and_desktop_with_safe_quoting() {
        let spec = SchedulerSpec {
            exe_path: PathBuf::from("/home/alice/my tools/dmc"),
            repo_dir: Some(PathBuf::from("/home/alice/my repo")),
            state_dir: Some(PathBuf::from("/home/alice/.local/share/dmc")),
            machine_id: Some("arch-100%".into()),
            interval_minutes: 20,
            with_tray: true,
        };
        let files = render_linux_scheduler(&spec).unwrap();
        assert!(files.service.contains("Type=oneshot"));
        assert!(files.service.contains("\"/home/alice/my tools/dmc\""));
        assert!(files.service.contains("arch-100%%"));
        assert!(files.service.contains("monitor check --if-unpaused"));
        assert!(files.timer.contains("OnBootSec=1m"));
        assert!(files.timer.contains("OnUnitActiveSec=20min"));
        assert!(files.timer.contains("Persistent=true"));
        let desktop = files.tray_desktop.unwrap();
        assert!(desktop.contains("[Desktop Entry]"));
        assert!(desktop.contains("Exec=\"/home/alice/my tools/dmc\""));
        assert!(desktop.contains("arch-100%%"));
        assert!(desktop.contains(" tray\n"));
    }

    #[test]
    fn renders_windows_task_xml_least_privilege_with_escaping() {
        let spec = SchedulerSpec {
            exe_path: PathBuf::from(r"C:\Program Files\dmc & tools\dmc.exe"),
            repo_dir: Some(PathBuf::from(r"C:\Users\Alice\.dmc\repo")),
            state_dir: None,
            machine_id: Some("win-11".into()),
            interval_minutes: 15,
            with_tray: true,
        };
        let files = render_windows_scheduler(&spec).unwrap();
        assert!(files.check_task_xml.contains("<LogonTrigger>"));
        assert!(files.check_task_xml.contains("<Interval>PT15M</Interval>"));
        assert!(
            files
                .check_task_xml
                .contains("<RunLevel>LeastPrivilege</RunLevel>")
        );
        assert!(files.check_task_xml.contains("dmc &amp; tools\\dmc.exe"));
        assert!(files.check_task_xml.contains("monitor check --if-unpaused"));
        let tray_xml = files.tray_task_xml.unwrap();
        assert!(tray_xml.contains("<LogonTrigger>"));
        assert!(tray_xml.contains("tray"));
        assert!(tray_xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
    }

    #[test]
    fn pause_skips_if_unpaused_check_and_install_uses_command_runner() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let state = tmp.path().join("state");
        let repo = tmp.path().join("repo");
        let runner = FakeCommandRunner::new();

        // Pause state skips scheduled --if-unpaused check without creating status.json.
        let mut ms = MonitorState::load(&state, None).unwrap();
        ms.set_paused(true);
        ms.save_atomic(&state).unwrap();
        let skipped = run_drift_check(&runner, &repo, &home, &state, Some("m1"), true).unwrap();
        assert!(skipped.is_none());
        assert!(!cached_status_path(&state).exists());

        // Manual check ignores pause and persists status.json atomically.
        let status = run_drift_check(&runner, &repo, &home, &state, None, false)
            .unwrap()
            .unwrap();
        assert_eq!(status.state, SyncHealth::Unknown);
        assert_eq!(
            load_cached_status(&state).unwrap().state,
            SyncHealth::Unknown
        );

        // Install & uninstall on Linux target via FakeCommandRunner.
        runner.stub_exact("systemctl --user daemon-reload", CommandOutput::ok(""));
        runner.stub_exact(
            "systemctl --user enable --now dmc-drift-check.timer",
            CommandOutput::ok(""),
        );
        runner.stub_exact(
            "systemctl --user disable --now dmc-drift-check.timer",
            CommandOutput::ok(""),
        );
        let spec = SchedulerSpec {
            exe_path: PathBuf::from("/usr/local/bin/dmc"),
            repo_dir: Some(repo.clone()),
            state_dir: Some(state.clone()),
            machine_id: Some("m1".into()),
            interval_minutes: 10,
            with_tray: true,
        };
        install_scheduler(&runner, &home, &state, SchedulerTarget::Linux, &spec, false).unwrap();
        assert!(
            home.join(".config/systemd/user/dmc-drift-check.service")
                .is_file()
        );
        assert!(
            home.join(".config/systemd/user/dmc-drift-check.timer")
                .is_file()
        );
        assert!(home.join(".config/autostart/dmc-tray.desktop").is_file());
        assert_eq!(
            MonitorState::load(&state, None)
                .unwrap()
                .check_interval_minutes,
            10
        );

        uninstall_scheduler(&runner, &home, &state, SchedulerTarget::Linux).unwrap();
        assert!(
            !home
                .join(".config/systemd/user/dmc-drift-check.timer")
                .exists()
        );
        assert!(!home.join(".config/autostart/dmc-tray.desktop").exists());
    }

    #[test]
    fn install_and_uninstall_windows_scheduler_via_command_runner() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let state = tmp.path().join("state");
        let runner = FakeCommandRunner::new();
        let check_xml = state.join("scheduler").join("dmc-drift-check.xml");
        let tray_xml = state.join("scheduler").join("dmc-tray.xml");
        runner.stub_exact(
            format!(
                "schtasks /Create /TN dmc-drift-check /XML {} /F",
                check_xml.display()
            ),
            CommandOutput::ok(""),
        );
        runner.stub_exact(
            format!(
                "schtasks /Create /TN dmc-tray /XML {} /F",
                tray_xml.display()
            ),
            CommandOutput::ok(""),
        );
        runner.stub_exact(
            "schtasks /Delete /TN dmc-drift-check /F",
            CommandOutput::ok(""),
        );
        runner.stub_exact("schtasks /Delete /TN dmc-tray /F", CommandOutput::ok(""));

        let spec = SchedulerSpec {
            exe_path: PathBuf::from(r"C:\bin\dmc.exe"),
            repo_dir: None,
            state_dir: Some(state.clone()),
            machine_id: None,
            interval_minutes: 15,
            with_tray: true,
        };
        install_scheduler(
            &runner,
            &home,
            &state,
            SchedulerTarget::Windows,
            &spec,
            false,
        )
        .unwrap();
        let bytes = std::fs::read(&check_xml).unwrap();
        assert!(bytes.starts_with(&[0xFF, 0xFE]), "must write UTF-16LE BOM");
        uninstall_scheduler(&runner, &home, &state, SchedulerTarget::Windows).unwrap();
        assert!(!check_xml.exists());
        assert!(!tray_xml.exists());
    }
}
