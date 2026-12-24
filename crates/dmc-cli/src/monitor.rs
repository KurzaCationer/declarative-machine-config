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
pub const WINDOWS_SHORTCUT_NAME: &str = "dmc-tray.lnk";
const WINDOWS_SHOW_MIN_NO_ACTIVE: i32 = 7;
const LEGACY_WINDOWS_SCHEDULER_XMLS: [&str; 2] = ["dmc-drift-check.xml", "dmc-tray.xml"];

/// Persistent local state for the read-only background drift monitor (`<state_dir>/monitor.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorState {
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_at: Option<DateTime<Utc>>,
    #[serde(default = "default_interval")]
    pub check_interval_minutes: u32,
    #[serde(default)]
    pub autostart_installed: bool,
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
            autostart_installed: false,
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
                "automatic tray autostart installation is only supported on Arch/Linux (systemd --user + XDG autostart) and Windows 11 (Startup shortcut)"
            )
        }
    }
}

/// Parameters controlling generated login/timer autostart artifacts.
#[derive(Debug, Clone)]
pub struct SchedulerSpec {
    pub exe_path: PathBuf,
    pub repo_dir: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub machine_id: Option<String>,
    pub interval_minutes: u32,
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
    pub tray_desktop: String,
}

/// Rendered Windows Startup-folder shortcut specification (no Task Scheduler or `schtasks.exe`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsAutostartSpec {
    pub shortcut_name: &'static str,
    pub target_exe: PathBuf,
    pub arguments: String,
    pub working_dir: Option<PathBuf>,
    pub description: String,
    pub interval_minutes: u32,
    pub show_cmd: i32,
}

impl WindowsAutostartSpec {
    pub fn format_display(&self) -> String {
        let work_dir = self
            .working_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<none>".to_string());
        format!(
            "shortcut: %APPDATA%\\Microsoft\\Windows\\Start Menu\\Programs\\Startup\\{}\n\
target: {}\n\
arguments: {}\n\
working_dir: {}\n\
show_cmd: SW_SHOWMINNOACTIVE ({})\n\
interval_minutes: {}\n\
description: {}\n",
            self.shortcut_name,
            self.target_exe.display(),
            self.arguments,
            work_dir,
            self.show_cmd,
            self.interval_minutes,
            self.description
        )
    }
}

/// Platform seam for managing the Windows Startup-folder `.lnk` shortcut via COM `IShellLinkW`.
pub trait WindowsStartupBackend {
    fn shortcut_path(&self) -> Result<PathBuf>;
    fn create_shortcut(&self, path: &Path, spec: &WindowsAutostartSpec) -> Result<()>;
    fn remove_shortcut(&self, path: &Path) -> Result<bool>;
}

#[cfg(windows)]
mod win_startup {
    use std::ffi::{OsStr, c_void};
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::ptr;

    use anyhow::{Context, Result, bail};
    use windows_sys::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::{FOLDERID_Startup, SHGetKnownFolderPath, ShellLink};
    use windows_sys::core::{GUID, HRESULT, PCWSTR, PWSTR};

    use super::{WINDOWS_SHORTCUT_NAME, WindowsAutostartSpec, WindowsStartupBackend};

    const IID_ISHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
    const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);

    #[repr(C)]
    struct IShellLinkWVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        get_path: usize,
        get_id_list: usize,
        set_id_list: usize,
        get_description: usize,
        set_description: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
        get_working_directory: usize,
        set_working_directory: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
        get_arguments: usize,
        set_arguments: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
        get_hotkey: usize,
        set_hotkey: usize,
        get_show_cmd: usize,
        set_show_cmd: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
        get_icon_location: usize,
        set_icon_location: usize,
        set_relative_path: usize,
        resolve: usize,
        set_path: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
    }

    #[repr(C)]
    struct IShellLinkWObj {
        lp_vtbl: *const IShellLinkWVtbl,
    }

    #[repr(C)]
    struct IPersistFileVtbl {
        query_interface: usize,
        add_ref: usize,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        get_class_id: usize,
        is_dirty: usize,
        load: usize,
        save: unsafe extern "system" fn(*mut c_void, PCWSTR, i32) -> HRESULT,
        save_completed: usize,
        get_cur_file: usize,
    }

    #[repr(C)]
    struct IPersistFileObj {
        lp_vtbl: *const IPersistFileVtbl,
    }

    struct CoGuard {
        should_uninit: bool,
    }

    impl CoGuard {
        fn init() -> Result<Self> {
            let hr = unsafe { CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32) };
            if hr == S_OK || hr == S_FALSE {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                bail!("CoInitializeEx failed (HRESULT 0x{:08x})", hr as u32);
            }
        }
    }

    impl Drop for CoGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    struct CoTaskStr(PWSTR);
    impl Drop for CoTaskStr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CoTaskMemFree(self.0.cast());
                }
            }
        }
    }

    struct ShellLinkGuard(*mut IShellLinkWObj);
    impl Drop for ShellLinkGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    ((*(*self.0).lp_vtbl).release)(self.0.cast());
                }
            }
        }
    }

    struct PersistFileGuard(*mut IPersistFileObj);
    impl Drop for PersistFileGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    ((*(*self.0).lp_vtbl).release)(self.0.cast());
                }
            }
        }
    }

    fn to_wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn check_hr(hr: HRESULT, context: &str) -> Result<()> {
        if hr < 0 {
            bail!("{context} failed (HRESULT 0x{:08x})", hr as u32);
        }
        Ok(())
    }

    #[derive(Debug, Default)]
    pub struct NativeWindowsStartup;

    impl WindowsStartupBackend for NativeWindowsStartup {
        fn shortcut_path(&self) -> Result<PathBuf> {
            let mut raw_path: PWSTR = ptr::null_mut();
            let hr = unsafe {
                SHGetKnownFolderPath(&FOLDERID_Startup, 0, ptr::null_mut(), &mut raw_path)
            };
            check_hr(hr, "SHGetKnownFolderPath(FOLDERID_Startup)")?;
            let _guard = CoTaskStr(raw_path);
            let mut len = 0usize;
            unsafe {
                while *raw_path.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(raw_path, len);
                Ok(PathBuf::from(String::from_utf16_lossy(slice)).join(WINDOWS_SHORTCUT_NAME))
            }
        }

        fn create_shortcut(&self, path: &Path, spec: &WindowsAutostartSpec) -> Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
            let _co = CoGuard::init()?;

            let mut link_raw: *mut c_void = ptr::null_mut();
            let hr = unsafe {
                CoCreateInstance(
                    &ShellLink,
                    ptr::null_mut(),
                    CLSCTX_INPROC_SERVER,
                    &IID_ISHELL_LINK_W,
                    &mut link_raw,
                )
            };
            check_hr(hr, "CoCreateInstance(CLSID_ShellLink)")?;
            let link = ShellLinkGuard(link_raw.cast());

            let target_w = to_wide(spec.target_exe.as_os_str());
            let args_w = to_wide(OsStr::new(&spec.arguments));
            let desc_w = to_wide(OsStr::new(&spec.description));

            unsafe {
                let vtbl = &*(*link.0).lp_vtbl;
                check_hr(
                    (vtbl.set_path)(link.0.cast(), target_w.as_ptr()),
                    "IShellLinkW::SetPath",
                )?;
                check_hr(
                    (vtbl.set_arguments)(link.0.cast(), args_w.as_ptr()),
                    "IShellLinkW::SetArguments",
                )?;
                check_hr(
                    (vtbl.set_description)(link.0.cast(), desc_w.as_ptr()),
                    "IShellLinkW::SetDescription",
                )?;
                if let Some(work_dir) = &spec.working_dir {
                    let wd_w = to_wide(work_dir.as_os_str());
                    check_hr(
                        (vtbl.set_working_directory)(link.0.cast(), wd_w.as_ptr()),
                        "IShellLinkW::SetWorkingDirectory",
                    )?;
                }
                check_hr(
                    (vtbl.set_show_cmd)(link.0.cast(), spec.show_cmd),
                    "IShellLinkW::SetShowCmd",
                )?;

                let mut pf_raw: *mut c_void = ptr::null_mut();
                check_hr(
                    (vtbl.query_interface)(link.0.cast(), &IID_IPERSIST_FILE, &mut pf_raw),
                    "IShellLinkW::QueryInterface(IPersistFile)",
                )?;
                let pf = PersistFileGuard(pf_raw.cast());
                let path_w = to_wide(path.as_os_str());
                check_hr(
                    ((*(*pf.0).lp_vtbl).save)(pf.0.cast(), path_w.as_ptr(), 1),
                    "IPersistFile::Save",
                )?;
            }
            Ok(())
        }

        fn remove_shortcut(&self, path: &Path) -> Result<bool> {
            if !path.exists() {
                return Ok(false);
            }
            std::fs::remove_file(path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
            Ok(true)
        }
    }
}

#[cfg(not(windows))]
mod win_startup {
    use std::path::{Path, PathBuf};

    use anyhow::{Result, bail};

    use super::{WINDOWS_SHORTCUT_NAME, WindowsAutostartSpec, WindowsStartupBackend};

    #[derive(Debug, Default)]
    pub struct UnavailableWindowsStartup;

    impl WindowsStartupBackend for UnavailableWindowsStartup {
        fn shortcut_path(&self) -> Result<PathBuf> {
            Ok(PathBuf::from(WINDOWS_SHORTCUT_NAME))
        }

        fn create_shortcut(&self, _path: &Path, _spec: &WindowsAutostartSpec) -> Result<()> {
            bail!("Windows Startup shortcut installation is only available on Windows")
        }

        fn remove_shortcut(&self, _path: &Path) -> Result<bool> {
            bail!("Windows Startup shortcut removal is only available on Windows")
        }
    }
}

pub fn default_windows_startup() -> Box<dyn WindowsStartupBackend> {
    #[cfg(windows)]
    {
        Box::new(win_startup::NativeWindowsStartup)
    }
    #[cfg(not(windows))]
    {
        Box::new(win_startup::UnavailableWindowsStartup)
    }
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
        "tray".to_string(),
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

    let mut tray_cmd = vec![spec.exe_path.to_string_lossy().into_owned()];
    tray_cmd.extend(spec.common_args());
    tray_cmd.push("tray".to_string());
    let exec = tray_cmd
        .iter()
        .map(|a| desktop_exec_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let tray_desktop = format!(
        "[Desktop Entry]\n\
Type=Application\n\
Name=dmc Drift Indicator\n\
Comment=Read-only Declarative Machine Config drift tray icon\n\
Exec={exec}\n\
Terminal=false\n\
X-GNOME-Autostart-enabled=true\n"
    );

    Ok(LinuxSchedulerFiles {
        service,
        timer,
        tray_desktop,
    })
}

pub fn render_windows_autostart(spec: &SchedulerSpec) -> Result<WindowsAutostartSpec> {
    spec.validate()?;
    let mut tray_args = spec.common_args();
    tray_args.push("tray".to_string());
    let arguments = tray_args
        .iter()
        .map(|a| quote_win_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let working_dir = spec
        .exe_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);

    Ok(WindowsAutostartSpec {
        shortcut_name: WINDOWS_SHORTCUT_NAME,
        target_exe: spec.exe_path.clone(),
        arguments,
        working_dir,
        description: "dmc read-only drift indicator tray icon".to_string(),
        interval_minutes: spec.interval_minutes,
        show_cmd: WINDOWS_SHOW_MIN_NO_ACTIVE,
    })
}

pub fn install_scheduler(
    runner: &dyn CommandRunner,
    home_dir: &Path,
    state_dir: &Path,
    target: SchedulerTarget,
    spec: &SchedulerSpec,
    dry_run: bool,
) -> Result<Vec<String>> {
    let win_startup = default_windows_startup();
    install_scheduler_with_backend(
        runner,
        home_dir,
        state_dir,
        target,
        spec,
        win_startup.as_ref(),
        dry_run,
    )
}

pub fn install_scheduler_with_backend(
    runner: &dyn CommandRunner,
    home_dir: &Path,
    state_dir: &Path,
    target: SchedulerTarget,
    spec: &SchedulerSpec,
    win_startup: &dyn WindowsStartupBackend,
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
                actions.push(format!("would write {}", autostart_path.display()));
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

            if let Some(parent) = autostart_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&autostart_path, &files.tray_desktop)?;
            actions.push(format!("wrote {}", autostart_path.display()));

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
            let win_spec = render_windows_autostart(spec)?;
            let shortcut_path = win_startup.shortcut_path()?;

            if dry_run {
                actions.push(format!(
                    "would create Startup shortcut {}",
                    shortcut_path.display()
                ));
                actions.push(format!(
                    "would configure check interval: {}m",
                    spec.interval_minutes
                ));
                return Ok(actions);
            }

            win_startup.create_shortcut(&shortcut_path, &win_spec)?;
            actions.push(format!(
                "created Startup shortcut {}",
                shortcut_path.display()
            ));
            actions.push("Run 'dmc tray' to start it now, or sign out and back in.".to_string());
        }
    }

    let mut cfg = LocalConfig::load(state_dir).unwrap_or_default();
    cfg.check_interval_minutes = Some(spec.interval_minutes);
    cfg.save(state_dir)?;

    let mut mstate = MonitorState::load(state_dir, Some(spec.interval_minutes))?;
    mstate.check_interval_minutes = spec.interval_minutes;
    mstate.autostart_installed = true;
    mstate.save_atomic(state_dir)?;

    Ok(actions)
}

/// Returns true if OS tray autostart appears installed for this `dmc` installation.
///
/// When `state_dir_overridden` is true (e.g. isolated tests using `--state-dir` / `DMC_STATE_DIR`),
/// only local markers inside `state_dir` are checked so host-global Startup/systemd entries are
/// never touched unless explicitly installed for that state directory.
pub fn is_autostart_present(home_dir: &Path, state_dir: &Path, state_dir_overridden: bool) -> bool {
    let Ok(target) = SchedulerTarget::host_default() else {
        return false;
    };
    let win_startup = default_windows_startup();
    is_autostart_present_with_backend(
        home_dir,
        state_dir,
        target,
        win_startup.as_ref(),
        state_dir_overridden,
    )
}

pub fn is_autostart_present_with_backend(
    home_dir: &Path,
    state_dir: &Path,
    target: SchedulerTarget,
    win_startup: &dyn WindowsStartupBackend,
    state_dir_overridden: bool,
) -> bool {
    if MonitorState::load(state_dir, None)
        .ok()
        .is_some_and(|m| m.autostart_installed)
    {
        return true;
    }
    let sched_dir = state_dir.join("scheduler");
    if LEGACY_WINDOWS_SCHEDULER_XMLS
        .iter()
        .any(|name| sched_dir.join(name).exists())
    {
        return true;
    }
    if state_dir_overridden {
        return false;
    }
    match target {
        SchedulerTarget::Linux => {
            let systemd_dir = home_dir.join(".config").join("systemd").join("user");
            systemd_dir.join(SYSTEMD_SERVICE_NAME).exists()
                || systemd_dir.join(SYSTEMD_TIMER_NAME).exists()
                || home_dir
                    .join(".config")
                    .join("autostart")
                    .join(XDG_AUTOSTART_NAME)
                    .exists()
        }
        SchedulerTarget::Windows => win_startup
            .shortcut_path()
            .ok()
            .is_some_and(|path| path.exists()),
    }
}

pub fn uninstall_scheduler(
    runner: &dyn CommandRunner,
    home_dir: &Path,
    state_dir: &Path,
    target: SchedulerTarget,
) -> Result<Vec<String>> {
    let win_startup = default_windows_startup();
    uninstall_scheduler_with_backend(runner, home_dir, state_dir, target, win_startup.as_ref())
}

pub fn uninstall_scheduler_with_backend(
    runner: &dyn CommandRunner,
    home_dir: &Path,
    state_dir: &Path,
    target: SchedulerTarget,
    win_startup: &dyn WindowsStartupBackend,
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
            let shortcut_path = win_startup.shortcut_path()?;
            if win_startup.remove_shortcut(&shortcut_path)? {
                actions.push(format!(
                    "removed Startup shortcut {}",
                    shortcut_path.display()
                ));
            } else {
                actions.push(format!(
                    "Startup shortcut {} not present",
                    shortcut_path.display()
                ));
            }

            let sched_dir = state_dir.join("scheduler");
            let mut removed_legacy = false;
            for name in LEGACY_WINDOWS_SCHEDULER_XMLS {
                let path = sched_dir.join(name);
                if path.exists() {
                    std::fs::remove_file(&path)?;
                    actions.push(format!("removed legacy {}", path.display()));
                    removed_legacy = true;
                }
            }
            if sched_dir.is_dir()
                && std::fs::read_dir(&sched_dir).is_ok_and(|mut it| it.next().is_none())
            {
                let _ = std::fs::remove_dir(&sched_dir);
            }
            if removed_legacy {
                actions.push(
                    "note: legacy Task Scheduler XML file(s) were removed; remove any old 'dmc-drift-check' or 'dmc-tray' tasks manually in Task Scheduler (taskschd.msc) if present."
                        .to_string(),
                );
            }
        }
    }
    if MonitorState::path(state_dir).exists()
        && let Ok(mut mstate) = MonitorState::load(state_dir, None)
    {
        mstate.autostart_installed = false;
        let _ = mstate.save_atomic(state_dir);
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use dmc_core::command::CommandOutput;
    use dmc_core::test_support::FakeCommandRunner;
    use tempfile::TempDir;

    use super::*;

    struct FakeWindowsStartup {
        path: PathBuf,
    }

    impl WindowsStartupBackend for FakeWindowsStartup {
        fn shortcut_path(&self) -> Result<PathBuf> {
            Ok(self.path.clone())
        }

        fn create_shortcut(&self, path: &Path, spec: &WindowsAutostartSpec) -> Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, spec.format_display())?;
            Ok(())
        }

        fn remove_shortcut(&self, path: &Path) -> Result<bool> {
            if !path.exists() {
                return Ok(false);
            }
            std::fs::remove_file(path)?;
            Ok(true)
        }
    }

    #[test]
    fn renders_linux_systemd_and_desktop_with_safe_quoting() {
        let spec = SchedulerSpec {
            exe_path: PathBuf::from("/home/alice/my tools/dmc"),
            repo_dir: Some(PathBuf::from("/home/alice/my repo")),
            state_dir: Some(PathBuf::from("/home/alice/.local/share/dmc")),
            machine_id: Some("arch-100%".into()),
            interval_minutes: 20,
        };
        let files = render_linux_scheduler(&spec).unwrap();
        assert!(files.service.contains("Type=oneshot"));
        assert!(files.service.contains("\"/home/alice/my tools/dmc\""));
        assert!(files.service.contains("arch-100%%"));
        assert!(files.service.contains("tray check --if-unpaused"));
        assert!(files.timer.contains("OnBootSec=1m"));
        assert!(files.timer.contains("OnUnitActiveSec=20min"));
        assert!(files.timer.contains("Persistent=true"));
        let desktop = files.tray_desktop;
        assert!(desktop.contains("[Desktop Entry]"));
        assert!(desktop.contains("Exec=\"/home/alice/my tools/dmc\""));
        assert!(desktop.contains("arch-100%%"));
        assert!(desktop.contains(" tray\n"));
    }

    #[test]
    fn renders_windows_startup_shortcut_spec_without_task_scheduler() {
        let spec = SchedulerSpec {
            exe_path: PathBuf::from(r"C:\Program Files\dmc & tools\dmc.exe"),
            repo_dir: Some(PathBuf::from(r"C:\Users\Alice\.dmc\repo")),
            state_dir: None,
            machine_id: Some("win-11".into()),
            interval_minutes: 15,
        };
        let win = render_windows_autostart(&spec).unwrap();
        assert_eq!(win.shortcut_name, WINDOWS_SHORTCUT_NAME);
        assert_eq!(win.show_cmd, WINDOWS_SHOW_MIN_NO_ACTIVE);
        assert_eq!(win.interval_minutes, 15);
        assert!(win.arguments.ends_with("tray"));
        assert!(!win.arguments.contains("schtasks"));
        let rendered = win.format_display();
        assert!(rendered.contains("dmc-tray.lnk"));
        assert!(rendered.contains("SW_SHOWMINNOACTIVE"));
        assert!(!rendered.contains("LogonTrigger"));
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
    fn install_and_uninstall_windows_startup_shortcut_without_schtasks() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let state = tmp.path().join("state");
        let shortcut = tmp.path().join("Startup").join(WINDOWS_SHORTCUT_NAME);
        let startup = FakeWindowsStartup {
            path: shortcut.clone(),
        };
        let runner = FakeCommandRunner::new();

        let spec = SchedulerSpec {
            exe_path: PathBuf::from(r"C:\bin\dmc.exe"),
            repo_dir: None,
            state_dir: Some(state.clone()),
            machine_id: None,
            interval_minutes: 25,
        };
        let actions = install_scheduler_with_backend(
            &runner,
            &home,
            &state,
            SchedulerTarget::Windows,
            &spec,
            &startup,
            false,
        )
        .unwrap();
        assert!(shortcut.is_file());
        assert!(actions.iter().any(|a| a.contains("dmc tray")));
        assert_eq!(
            MonitorState::load(&state, None)
                .unwrap()
                .check_interval_minutes,
            25
        );
        assert!(runner.recorded().is_empty(), "must never invoke schtasks");

        // Simulate legacy Task Scheduler XML left behind from earlier version.
        let sched_dir = state.join("scheduler");
        std::fs::create_dir_all(&sched_dir).unwrap();
        let legacy_xml = sched_dir.join("dmc-drift-check.xml");
        std::fs::write(&legacy_xml, b"legacy").unwrap();

        let rm_actions = uninstall_scheduler_with_backend(
            &runner,
            &home,
            &state,
            SchedulerTarget::Windows,
            &startup,
        )
        .unwrap();
        assert!(!shortcut.exists());
        assert!(!legacy_xml.exists());
        assert!(
            rm_actions.iter().any(|a| a.contains("taskschd.msc")),
            "should print cleanup hint when legacy XML existed"
        );
        assert!(runner.recorded().is_empty(), "must never invoke schtasks");
    }

    #[cfg(windows)]
    #[test]
    fn creates_and_removes_real_windows_shortcut_in_tempdir() {
        let tmp = TempDir::new().unwrap();
        let shortcut = tmp.path().join(WINDOWS_SHORTCUT_NAME);
        let spec = SchedulerSpec {
            exe_path: PathBuf::from(r"C:\Windows\System32\cmd.exe"),
            repo_dir: Some(PathBuf::from(r"C:\Users\Alice\.dmc\repo")),
            state_dir: Some(PathBuf::from(r"C:\Users\Alice\AppData\Local\dmc")),
            machine_id: Some("win-test".into()),
            interval_minutes: 15,
        };
        let win_spec = render_windows_autostart(&spec).unwrap();
        let backend = default_windows_startup();
        backend.create_shortcut(&shortcut, &win_spec).unwrap();
        assert!(shortcut.is_file());
        let bytes = std::fs::read(&shortcut).unwrap();
        // Standard Windows Shell Link binary header magic: 0x0000004C (`L\0\0\0`).
        assert!(bytes.len() > 76 && bytes[..4] == [0x4C, 0x00, 0x00, 0x00]);
        assert!(backend.remove_shortcut(&shortcut).unwrap());
        assert!(!shortcut.exists());
        assert!(!backend.remove_shortcut(&shortcut).unwrap());
    }

    #[test]
    fn autostart_presence_isolates_overridden_state_dirs_and_tracks_install_flag() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let state = tmp.path().join("state");
        let shortcut = tmp.path().join("Startup").join(WINDOWS_SHORTCUT_NAME);
        let startup = FakeWindowsStartup {
            path: shortcut.clone(),
        };
        let runner = FakeCommandRunner::new();

        // Pre-existing host shortcut is detected when state_dir is NOT overridden,
        // but ignored when state_dir IS overridden (e.g. isolated temp state dir in tests).
        std::fs::create_dir_all(shortcut.parent().unwrap()).unwrap();
        std::fs::write(&shortcut, b"lnk").unwrap();
        assert!(is_autostart_present_with_backend(
            &home,
            &state,
            SchedulerTarget::Windows,
            &startup,
            false
        ));
        assert!(!is_autostart_present_with_backend(
            &home,
            &state,
            SchedulerTarget::Windows,
            &startup,
            true
        ));

        // Installing sets `autostart_installed = true`, so even overridden state_dir detects it.
        let spec = SchedulerSpec {
            exe_path: PathBuf::from(r"C:\bin\dmc.exe"),
            repo_dir: None,
            state_dir: Some(state.clone()),
            machine_id: None,
            interval_minutes: 15,
        };
        install_scheduler_with_backend(
            &runner,
            &home,
            &state,
            SchedulerTarget::Windows,
            &spec,
            &startup,
            false,
        )
        .unwrap();
        assert!(is_autostart_present_with_backend(
            &home,
            &state,
            SchedulerTarget::Windows,
            &startup,
            true
        ));

        // Uninstalling clears `autostart_installed` and removes the shortcut.
        uninstall_scheduler_with_backend(
            &runner,
            &home,
            &state,
            SchedulerTarget::Windows,
            &startup,
        )
        .unwrap();
        assert!(!is_autostart_present_with_backend(
            &home,
            &state,
            SchedulerTarget::Windows,
            &startup,
            true
        ));
        assert!(!is_autostart_present_with_backend(
            &home,
            &state,
            SchedulerTarget::Windows,
            &startup,
            false
        ));
    }
}
