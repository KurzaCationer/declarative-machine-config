use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(windows)]
use anyhow::Context;
use anyhow::Result;
use dmc_core::command::CommandRunner;
use dmc_core::status::{SyncHealth, SyncStatus};

use crate::monitor::{self, MonitorState};
use crate::paths::LocalConfig;

pub const ICON_SIZE: u32 = 16;

/// Actions exposed by the native desktop tray menu on Windows 11 and Arch Linux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    OpenTerminalAndSync,
    ShowDiff,
    CheckNow,
    TogglePause,
    Quit,
}

impl TrayAction {
    pub fn label(self, paused: bool) -> &'static str {
        match self {
            Self::OpenTerminalAndSync => "Open Terminal & Sync",
            Self::ShowDiff => "Show Diff",
            Self::CheckNow => "Check Now",
            Self::TogglePause => {
                if paused {
                    "Resume Checks"
                } else {
                    "Pause Checks"
                }
            }
            Self::Quit => "Quit",
        }
    }
}

/// Platform-independent snapshot rendered by both the Win32 and D-Bus SNI tray backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayView {
    pub health: SyncHealth,
    pub paused: bool,
    pub tooltip: String,
    pub description: String,
    pub menu_labels: Vec<&'static str>,
}

impl TrayView {
    pub fn from_status(status: &SyncStatus, paused: bool) -> Self {
        let pause_suffix = if paused { " [paused]" } else { "" };
        let tooltip = format!("dmc: {}{pause_suffix}", status.state.as_str());
        let description = match status.state {
            SyncHealth::Converged => format!("Converged{pause_suffix}"),
            SyncHealth::Behind => {
                format!(
                    "Behind remote by {} commit(s){pause_suffix}",
                    status.behind_commits
                )
            }
            SyncHealth::Dirty => format!("Local state repo has uncommitted edits{pause_suffix}"),
            SyncHealth::Drift => format!(
                "{} pending action(s), {} orphan(s){pause_suffix}",
                status.pending_actions, status.orphan_count
            ),
            SyncHealth::Error => format!("{}{pause_suffix}", status.summary),
            SyncHealth::Unknown => format!("{}{pause_suffix}", status.summary),
        };
        let menu_labels = vec![
            TrayAction::OpenTerminalAndSync.label(paused),
            TrayAction::ShowDiff.label(paused),
            TrayAction::CheckNow.label(paused),
            TrayAction::TogglePause.label(paused),
            TrayAction::Quit.label(paused),
        ];
        Self {
            health: status.state,
            paused,
            tooltip,
            description,
            menu_labels,
        }
    }

    pub fn full_tooltip(&self) -> String {
        format!("{} — {}", self.tooltip, self.description)
    }
}

/// RGB fill color for each `SyncHealth` state (muted gray when checks are paused).
pub fn badge_color(health: SyncHealth, paused: bool) -> (u8, u8, u8) {
    if paused {
        return (149, 165, 166); // muted gray
    }
    match health {
        SyncHealth::Converged => (46, 204, 113), // green
        SyncHealth::Behind => (52, 152, 219),    // blue
        SyncHealth::Dirty => (241, 196, 15),     // amber
        SyncHealth::Drift => (230, 126, 34),     // orange
        SyncHealth::Error => (231, 76, 60),      // red
        SyncHealth::Unknown => (149, 165, 166),  // gray
    }
}

/// Generate a crisp 16x16 circular badge icon as RGBA pixels (zero image-crate dependencies).
pub fn icon_rgba(health: SyncHealth, paused: bool) -> (u32, u32, Vec<u8>) {
    let (r, g, b) = badge_color(health, paused);
    let size = ICON_SIZE as usize;
    let mut pixels = vec![0u8; size * size * 4];
    let center = (ICON_SIZE as f32 - 1.0) / 2.0;
    let outer_radius = 6.8_f32;
    let inner_radius = 5.6_f32;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * size + x) * 4;
            if dist <= inner_radius {
                pixels[idx] = r;
                pixels[idx + 1] = g;
                pixels[idx + 2] = b;
                pixels[idx + 3] = 255;
            } else if dist <= outer_radius {
                // Dark border ring for contrast on light and dark panels.
                pixels[idx] = 30;
                pixels[idx + 1] = 34;
                pixels[idx + 2] = 40;
                pixels[idx + 3] = 255;
            }
        }
    }
    (ICON_SIZE, ICON_SIZE, pixels)
}

/// Context passed to the platform tray backend and its detached actions.
#[derive(Debug, Clone)]
pub struct TrayContext {
    pub exe_path: PathBuf,
    pub repo_dir: PathBuf,
    pub home_dir: PathBuf,
    pub state_dir: PathBuf,
    pub machine_id: Option<String>,
    pub interval_minutes: u32,
}

impl TrayContext {
    pub fn from_paths(
        repo_dir: &Path,
        home_dir: &Path,
        state_dir: &Path,
        machine_id: Option<&str>,
    ) -> Result<Self> {
        let cfg = LocalConfig::load(state_dir).unwrap_or_default();
        let mstate = MonitorState::load(state_dir, cfg.check_interval_minutes)?;
        let exe_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("dmc"));
        Ok(Self {
            exe_path,
            repo_dir: repo_dir.to_path_buf(),
            home_dir: home_dir.to_path_buf(),
            state_dir: state_dir.to_path_buf(),
            machine_id: machine_id.map(str::to_string),
            interval_minutes: mstate.check_interval_minutes.max(1),
        })
    }

    pub fn common_cli_args(&self) -> Vec<String> {
        let mut args = vec![
            "--repo-dir".to_string(),
            self.repo_dir.to_string_lossy().into_owned(),
            "--state-dir".to_string(),
            self.state_dir.to_string_lossy().into_owned(),
        ];
        if let Some(m) = &self.machine_id {
            args.push("--machine".to_string());
            args.push(m.clone());
        }
        args
    }

    pub fn is_paused(&self) -> bool {
        MonitorState::load(&self.state_dir, Some(self.interval_minutes))
            .map(|s| s.paused)
            .unwrap_or(false)
    }

    pub fn toggle_pause(&self) -> Result<bool> {
        let mut mstate = MonitorState::load(&self.state_dir, Some(self.interval_minutes))?;
        let next = !mstate.paused;
        mstate.set_paused(next);
        mstate.save_atomic(&self.state_dir)?;
        Ok(next)
    }

    pub fn refresh_view(&self, runner: &dyn CommandRunner, if_unpaused: bool) -> Result<TrayView> {
        let paused = self.is_paused();
        let status_opt = monitor::run_drift_check(
            runner,
            &self.repo_dir,
            &self.home_dir,
            &self.state_dir,
            self.machine_id.as_deref(),
            if_unpaused,
        )?;
        let status = status_opt
            .or_else(|| monitor::load_cached_status(&self.state_dir))
            .unwrap_or_else(|| {
                monitor::compute_sync_status(
                    runner,
                    &self.repo_dir,
                    &self.home_dir,
                    &self.state_dir,
                    self.machine_id.as_deref(),
                )
            });
        Ok(TrayView::from_status(&status, paused))
    }

    pub fn current_view(&self, runner: &dyn CommandRunner) -> TrayView {
        let paused = self.is_paused();
        let status = monitor::load_cached_status(&self.state_dir).unwrap_or_else(|| {
            monitor::compute_sync_status(
                runner,
                &self.repo_dir,
                &self.home_dir,
                &self.state_dir,
                self.machine_id.as_deref(),
            )
        });
        TrayView::from_status(&status, paused)
    }
}

pub fn spawn_terminal_action(ctx: &TrayContext, subcommand: &str) -> Result<()> {
    let mut dmc_args = ctx.common_cli_args();
    dmc_args.push(subcommand.to_string());

    #[cfg(windows)]
    {
        spawn_windows_terminal(&ctx.exe_path, &dmc_args)
    }
    #[cfg(not(windows))]
    {
        spawn_unix_terminal(&ctx.exe_path, &dmc_args)
    }
}

#[cfg(windows)]
fn quote_cmd_arg(arg: &str) -> String {
    if !arg.contains([' ', '\t', '"', '&', '|', '^', '<', '>']) && !arg.is_empty() {
        arg.to_string()
    } else {
        format!("\"{}\"", arg.replace('"', "\"\""))
    }
}

#[cfg(windows)]
fn spawn_windows_terminal(exe_path: &Path, dmc_args: &[String]) -> Result<()> {
    let has_wt = Command::new("where")
        .arg("wt.exe")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if has_wt {
        Command::new("wt.exe")
            .arg("new-tab")
            .arg("cmd.exe")
            .arg("/K")
            .arg(exe_path)
            .args(dmc_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to launch Windows Terminal")?;
        return Ok(());
    }

    let mut inner = vec![quote_cmd_arg(&exe_path.to_string_lossy())];
    inner.extend(dmc_args.iter().map(|a| quote_cmd_arg(a)));
    let cmd_line = inner.join(" ");
    Command::new("cmd.exe")
        .args(["/C", "start", "dmc", "cmd.exe", "/K", &cmd_line])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to launch cmd.exe")?;
    Ok(())
}

#[cfg(not(windows))]
fn sh_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

#[cfg(not(windows))]
fn spawn_unix_terminal(exe_path: &Path, dmc_args: &[String]) -> Result<()> {
    let mut parts = vec![sh_quote(&exe_path.to_string_lossy())];
    parts.extend(dmc_args.iter().map(|a| sh_quote(a)));
    let script = format!(
        "{}; echo; printf 'Press Enter to close...'; read -r _",
        parts.join(" ")
    );

    let env_term = std::env::var("TERMINAL").ok().filter(|s| !s.is_empty());
    let mut candidates: Vec<String> = Vec::new();
    if let Some(t) = env_term {
        candidates.push(t);
    }
    for term in [
        "kitty",
        "alacritty",
        "foot",
        "wezterm",
        "ghostty",
        "gnome-terminal",
        "konsole",
        "xterm",
    ] {
        if !candidates.iter().any(|c| c == term) {
            candidates.push(term.to_string());
        }
    }

    for term in candidates {
        let mut cmd = Command::new(&term);
        if term.ends_with("gnome-terminal") {
            cmd.args(["--", "sh", "-c", &script]);
        } else if term.ends_with("wezterm") {
            cmd.args(["start", "--", "sh", "-c", &script]);
        } else {
            cmd.args(["-e", "sh", "-c", &script]);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if cmd.spawn().is_ok() {
            return Ok(());
        }
    }
    anyhow::bail!("no supported terminal emulator found (set $TERMINAL)")
}

/// Emit current tray state without starting a GUI/D-Bus event loop (`dmc tray --once`).
pub fn print_once(ctx: &TrayContext, runner: &dyn CommandRunner) -> Result<()> {
    let view = ctx.refresh_view(runner, false)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "state": view.health,
            "paused": view.paused,
            "tooltip": view.full_tooltip(),
            "actions": view.menu_labels,
            "interval_minutes": ctx.interval_minutes,
        }))?
    );
    Ok(())
}

/// Run the native desktop tray icon until the user selects `Quit`.
pub fn run_tray(ctx: TrayContext) -> Result<()> {
    #[cfg(windows)]
    {
        windows_tray::run(ctx)
    }
    #[cfg(target_os = "linux")]
    {
        linux_tray::run(ctx)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = ctx;
        anyhow::bail!(
            "native tray icon is currently supported on Windows 11 and Linux (StatusNotifierItem); use `dmc status` or `dmc tray check`"
        )
    }
}

#[cfg(target_os = "linux")]
mod linux_tray {
    use std::sync::mpsc;
    use std::time::Duration;

    use anyhow::{Context, Result};
    use dmc_core::command::SystemCommandRunner;
    use ksni::blocking::TrayMethods;
    use ksni::menu::StandardItem;
    use ksni::{Category, Icon, MenuItem, Status, ToolTip, Tray};

    use super::{TrayAction, TrayContext, TrayView, icon_rgba, spawn_terminal_action};

    enum TrayEvent {
        CheckNow,
        TogglePause,
        Quit,
    }

    struct DmcSniTray {
        ctx: TrayContext,
        view: TrayView,
        events: mpsc::Sender<TrayEvent>,
    }

    impl DmcSniTray {
        fn argb_icon(&self) -> Icon {
            let (width, height, mut data) = icon_rgba(self.view.health, self.view.paused);
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.rotate_right(1); // RGBA -> ARGB32 network byte order
            }
            Icon {
                width: width as i32,
                height: height as i32,
                data,
            }
        }
    }

    impl Tray for DmcSniTray {
        const MENU_ON_ACTIVATE: bool = true;

        fn id(&self) -> String {
            "dmc".to_string()
        }

        fn category(&self) -> Category {
            Category::ApplicationStatus
        }

        fn title(&self) -> String {
            self.view.tooltip.clone()
        }

        fn status(&self) -> Status {
            if self.view.paused {
                Status::Active
            } else {
                match self.view.health {
                    dmc_core::status::SyncHealth::Drift | dmc_core::status::SyncHealth::Error => {
                        Status::NeedsAttention
                    }
                    _ => Status::Active,
                }
            }
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            vec![self.argb_icon()]
        }

        fn tool_tip(&self) -> ToolTip {
            ToolTip {
                title: self.view.tooltip.clone(),
                description: self.view.description.clone(),
                ..Default::default()
            }
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            let paused = self.view.paused;
            vec![
                StandardItem {
                    label: TrayAction::OpenTerminalAndSync.label(paused).to_string(),
                    activate: Box::new(|this: &mut Self| {
                        if let Err(err) = spawn_terminal_action(&this.ctx, "sync") {
                            eprintln!("error launching sync terminal: {err:#}");
                        }
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: TrayAction::ShowDiff.label(paused).to_string(),
                    activate: Box::new(|this: &mut Self| {
                        if let Err(err) = spawn_terminal_action(&this.ctx, "diff") {
                            eprintln!("error launching diff terminal: {err:#}");
                        }
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: TrayAction::CheckNow.label(paused).to_string(),
                    activate: Box::new(|this: &mut Self| {
                        let _ = this.events.send(TrayEvent::CheckNow);
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: TrayAction::TogglePause.label(paused).to_string(),
                    activate: Box::new(|this: &mut Self| {
                        let _ = this.events.send(TrayEvent::TogglePause);
                    }),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: TrayAction::Quit.label(paused).to_string(),
                    activate: Box::new(|this: &mut Self| {
                        let _ = this.events.send(TrayEvent::Quit);
                    }),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    pub fn run(ctx: TrayContext) -> Result<()> {
        let runner = SystemCommandRunner::default();
        let initial_view = ctx.refresh_view(&runner, false)?;
        let (tx, rx) = mpsc::channel();
        let tray = DmcSniTray {
            ctx: ctx.clone(),
            view: initial_view,
            events: tx,
        };
        let handle = tray
            .spawn()
            .context("failed to register StatusNotifierItem on D-Bus session bus")?;

        let interval = Duration::from_secs(u64::from(ctx.interval_minutes.max(1)) * 60);
        loop {
            match rx.recv_timeout(interval) {
                Ok(TrayEvent::CheckNow) => {
                    if let Ok(view) = ctx.refresh_view(&runner, false) {
                        handle.update(|t| t.view = view);
                    }
                }
                Ok(TrayEvent::TogglePause) => {
                    if ctx.toggle_pause().is_ok() {
                        let view = ctx.current_view(&runner);
                        handle.update(|t| t.view = view);
                    }
                }
                Ok(TrayEvent::Quit) => {
                    handle.shutdown().wait();
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Ok(view) = ctx.refresh_view(&runner, true) {
                        handle.update(|t| t.view = view);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
mod windows_tray {
    use std::cell::RefCell;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    use anyhow::{Result, bail};
    use dmc_core::command::SystemCommandRunner;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HBITMAP};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
        HICON, ICONINFO, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
        RegisterClassExW, RegisterWindowMessageW, SW_HIDE, SetForegroundWindow, TPM_NONOTIFY,
        TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_CONTEXTMENU,
        WM_DESTROY, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
    };

    use super::{ICON_SIZE, TrayAction, TrayContext, TrayView, icon_rgba, spawn_terminal_action};

    const TRAY_ICON_ID: u32 = 1;
    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    const WM_STATE_UPDATED: u32 = WM_APP + 2;

    const CMD_SYNC: usize = 1001;
    const CMD_DIFF: usize = 1002;
    const CMD_CHECK_NOW: usize = 1003;
    const CMD_TOGGLE_PAUSE: usize = 1004;
    const CMD_QUIT: usize = 1005;

    enum WorkerSignal {
        CheckNow,
        Stop,
    }

    struct WindowState {
        ctx: TrayContext,
        shared_view: Arc<Mutex<TrayView>>,
        worker_tx: mpsc::Sender<WorkerSignal>,
        current_icon: HICON,
        taskbar_created_msg: u32,
    }

    impl Drop for WindowState {
        fn drop(&mut self) {
            if !self.current_icon.is_null() {
                unsafe {
                    DestroyIcon(self.current_icon);
                }
                self.current_icon = ptr::null_mut();
            }
        }
    }

    thread_local! {
        static WINDOW_STATE: RefCell<Option<WindowState>> = const { RefCell::new(None) };
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn fill_tip(buf: &mut [u16; 128], text: &str) {
        buf.fill(0);
        let wide: Vec<u16> = OsStr::new(text).encode_wide().take(127).collect();
        buf[..wide.len()].copy_from_slice(&wide);
    }

    fn create_badge_icon(view: &TrayView) -> HICON {
        let (_, _, rgba) = icon_rgba(view.health, view.paused);
        let mut bgra = vec![0u8; rgba.len()];
        for (src, dst) in rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(bgra.as_chunks_mut::<4>().0.iter_mut())
        {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = src[3];
        }
        let mask_bytes = vec![0u8; (ICON_SIZE * ICON_SIZE / 8) as usize];
        unsafe {
            let color_bmp: HBITMAP = CreateBitmap(
                ICON_SIZE as i32,
                ICON_SIZE as i32,
                1,
                32,
                bgra.as_ptr().cast(),
            );
            let mask_bmp: HBITMAP = CreateBitmap(
                ICON_SIZE as i32,
                ICON_SIZE as i32,
                1,
                1,
                mask_bytes.as_ptr().cast(),
            );
            let info = ICONINFO {
                fIcon: 1,
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: mask_bmp,
                hbmColor: color_bmp,
            };
            let icon = CreateIconIndirect(&info);
            if !color_bmp.is_null() {
                DeleteObject(color_bmp);
            }
            if !mask_bmp.is_null() {
                DeleteObject(mask_bmp);
            }
            icon
        }
    }

    fn notify_icon(hwnd: HWND, action: u32, icon: HICON, tip: &str) {
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_ID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_CALLBACK;
        nid.hIcon = icon;
        fill_tip(&mut nid.szTip, tip);
        unsafe {
            Shell_NotifyIconW(action, &nid);
        }
    }

    fn show_context_menu(hwnd: HWND) {
        let Some((ctx, paused, worker_tx)) = WINDOW_STATE.with(|slot| {
            let guard = slot.borrow();
            let st = guard.as_ref()?;
            let view = st.shared_view.lock().ok()?.clone();
            Some((st.ctx.clone(), view.paused, st.worker_tx.clone()))
        }) else {
            return;
        };

        let selected = unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            let sync_lbl = to_wide(TrayAction::OpenTerminalAndSync.label(paused));
            let diff_lbl = to_wide(TrayAction::ShowDiff.label(paused));
            let check_lbl = to_wide(TrayAction::CheckNow.label(paused));
            let pause_lbl = to_wide(TrayAction::TogglePause.label(paused));
            let quit_lbl = to_wide(TrayAction::Quit.label(paused));

            AppendMenuW(menu, MF_STRING, CMD_SYNC, sync_lbl.as_ptr());
            AppendMenuW(menu, MF_STRING, CMD_DIFF, diff_lbl.as_ptr());
            AppendMenuW(menu, MF_STRING, CMD_CHECK_NOW, check_lbl.as_ptr());
            AppendMenuW(menu, MF_STRING, CMD_TOGGLE_PAUSE, pause_lbl.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
            AppendMenuW(menu, MF_STRING, CMD_QUIT, quit_lbl.as_ptr());

            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                0,
                hwnd,
                ptr::null(),
            );
            DestroyMenu(menu);
            cmd as usize
        };

        match selected {
            CMD_SYNC => {
                if let Err(err) = spawn_terminal_action(&ctx, "sync") {
                    eprintln!("error launching sync terminal: {err:#}");
                }
            }
            CMD_DIFF => {
                if let Err(err) = spawn_terminal_action(&ctx, "diff") {
                    eprintln!("error launching diff terminal: {err:#}");
                }
            }
            CMD_CHECK_NOW => {
                let _ = worker_tx.send(WorkerSignal::CheckNow);
            }
            CMD_TOGGLE_PAUSE => {
                if ctx.toggle_pause().is_ok() {
                    let runner = SystemCommandRunner::default();
                    let view = ctx.current_view(&runner);
                    WINDOW_STATE.with(|slot| {
                        if let Some(st) = slot.borrow().as_ref()
                            && let Ok(mut guard) = st.shared_view.lock()
                        {
                            *guard = view;
                        }
                    });
                    unsafe {
                        PostMessageW(hwnd, WM_STATE_UPDATED, 0, 0);
                    }
                }
            }
            CMD_QUIT => unsafe {
                DestroyWindow(hwnd);
            },
            _ => {}
        }
    }

    fn apply_state_update(hwnd: HWND, action: u32) {
        WINDOW_STATE.with(|slot| {
            let mut guard = slot.borrow_mut();
            let Some(st) = guard.as_mut() else {
                return;
            };
            let Ok(view) = st.shared_view.lock() else {
                return;
            };
            let new_icon = create_badge_icon(&view);
            let tip = view.full_tooltip();
            drop(view);
            notify_icon(hwnd, action, new_icon, &tip);
            if !st.current_icon.is_null() {
                unsafe {
                    DestroyIcon(st.current_icon);
                }
            }
            st.current_icon = new_icon;
        });
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let taskbar_msg = WINDOW_STATE.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|s| s.taskbar_created_msg)
                .unwrap_or(0)
        });
        if taskbar_msg != 0 && msg == taskbar_msg {
            apply_state_update(hwnd, NIM_ADD);
            return 0;
        }
        match msg {
            WM_TRAY_CALLBACK => {
                let event = lparam as u32;
                if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                    show_context_menu(hwnd);
                    return 0;
                }
                if event == WM_LBUTTONDBLCLK {
                    WINDOW_STATE.with(|slot| {
                        if let Some(st) = slot.borrow().as_ref() {
                            let _ = st.worker_tx.send(WorkerSignal::CheckNow);
                        }
                    });
                    return 0;
                }
            }
            WM_STATE_UPDATED => {
                apply_state_update(hwnd, NIM_MODIFY);
                return 0;
            }
            WM_DESTROY => {
                let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
                nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                nid.hWnd = hwnd;
                nid.uID = TRAY_ICON_ID;
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &nid);
                    PostQuitMessage(0);
                }
                return 0;
            }
            _ => {}
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    pub fn run(ctx: TrayContext) -> Result<()> {
        // Detach the console window when launched from the Windows Startup shortcut
        // so the tray runs cleanly in the background without leaving a visible terminal open.
        unsafe {
            windows_sys::Win32::System::Console::FreeConsole();
        }
        let runner = SystemCommandRunner::default();
        let initial_view = ctx.refresh_view(&runner, false)?;
        let shared_view = Arc::new(Mutex::new(initial_view));

        let class_name = to_wide("DmcDriftTrayWindow");
        let title = to_wide("dmc");
        let taskbar_msg_name = to_wide("TaskbarCreated");

        let hwnd = unsafe {
            let hinstance = GetModuleHandleW(ptr::null());
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: ptr::null_mut(),
            };
            RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            );
            if hwnd.is_null() {
                bail!("failed to create Win32 tray message window");
            }
            windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(hwnd, SW_HIDE);
            hwnd
        };

        let (worker_tx, worker_rx) = mpsc::channel();
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };

        WINDOW_STATE.with(|slot| {
            *slot.borrow_mut() = Some(WindowState {
                ctx: ctx.clone(),
                shared_view: Arc::clone(&shared_view),
                worker_tx: worker_tx.clone(),
                current_icon: ptr::null_mut(),
                taskbar_created_msg,
            });
        });
        apply_state_update(hwnd, NIM_ADD);

        let hwnd_addr = hwnd as usize;
        let worker_ctx = ctx.clone();
        let worker_shared = Arc::clone(&shared_view);
        let interval = Duration::from_secs(u64::from(ctx.interval_minutes.max(1)) * 60);
        let worker = thread::spawn(move || {
            let runner = SystemCommandRunner::default();
            loop {
                match worker_rx.recv_timeout(interval) {
                    Ok(WorkerSignal::CheckNow) => {
                        if let Ok(view) = worker_ctx.refresh_view(&runner, false)
                            && let Ok(mut guard) = worker_shared.lock()
                        {
                            *guard = view;
                            drop(guard);
                            unsafe {
                                PostMessageW(hwnd_addr as HWND, WM_STATE_UPDATED, 0, 0);
                            }
                        }
                    }
                    Ok(WorkerSignal::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Ok(view) = worker_ctx.refresh_view(&runner, true)
                            && let Ok(mut guard) = worker_shared.lock()
                        {
                            *guard = view;
                            drop(guard);
                            unsafe {
                                PostMessageW(hwnd_addr as HWND, WM_STATE_UPDATED, 0, 0);
                            }
                        }
                    }
                }
            }
        });

        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        let _ = worker_tx.send(WorkerSignal::Stop);
        let _ = worker.join();
        WINDOW_STATE.with(|slot| {
            *slot.borrow_mut() = None;
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;

    fn sample_status(state: SyncHealth) -> SyncStatus {
        SyncStatus {
            state,
            machine_id: Some("dev".into()),
            repo_dir: Some("/repo".into()),
            repo_commit: Some("abc1234".into()),
            repo_dirty: state == SyncHealth::Dirty,
            behind_commits: if state == SyncHealth::Behind { 2 } else { 0 },
            pending_actions: if state == SyncHealth::Drift { 3 } else { 0 },
            orphan_count: if state == SyncHealth::Drift { 1 } else { 0 },
            drifted_dotfiles: 0,
            last_sync_at: None,
            checked_at: Utc::now(),
            summary: format!("summary-{state:?}"),
            errors: if state == SyncHealth::Error {
                vec!["broken".into()]
            } else {
                vec![]
            },
        }
    }

    #[test]
    fn builds_tray_views_and_badges_for_all_states() {
        for state in [
            SyncHealth::Converged,
            SyncHealth::Behind,
            SyncHealth::Dirty,
            SyncHealth::Drift,
            SyncHealth::Error,
            SyncHealth::Unknown,
        ] {
            let view = TrayView::from_status(&sample_status(state), false);
            assert!(view.tooltip.contains(state.as_str()));
            assert_eq!(
                view.menu_labels,
                vec![
                    "Open Terminal & Sync",
                    "Show Diff",
                    "Check Now",
                    "Pause Checks",
                    "Quit",
                ]
            );
            let (w, h, rgba) = icon_rgba(state, false);
            assert_eq!((w, h), (16, 16));
            assert_eq!(rgba.len(), 16 * 16 * 4);
        }

        let paused_view = TrayView::from_status(&sample_status(SyncHealth::Converged), true);
        assert!(paused_view.tooltip.contains("[paused]"));
        assert!(paused_view.menu_labels.contains(&"Resume Checks"));
        assert_eq!(
            badge_color(SyncHealth::Converged, true),
            badge_color(SyncHealth::Error, true)
        );
    }
}
