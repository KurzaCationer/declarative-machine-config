use std::collections::BTreeMap;
use std::path::PathBuf;

use dmc_core::provider::{Provider, ProviderContext};
use dmc_core::worker::{WorkerRequest, WorkerResponse, read_ndjson_line, write_ndjson_line};
use dmc_core::{CoreError, ElevationSession, Result};

/// Arguments passed by the unprivileged parent to spawn a single batched elevated self-worker.
#[derive(Debug, Clone)]
pub struct WorkerClientOptions {
    pub repo_dir: PathBuf,
    pub home_dir: PathBuf,
    pub state_dir: PathBuf,
    pub machine_id: String,
    pub aur_helper: String,
    pub yes: bool,
    pub interactive: bool,
}

/// Arguments received by `dmc __elevated-worker`.
#[derive(Debug, Clone)]
pub struct WorkerServerOptions {
    pub endpoint: String,
    pub token_file: PathBuf,
}

/// Check whether the current process is already running with root / Administrator privileges.
pub fn is_process_elevated() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::Security::{
            GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut size = std::mem::size_of::<TOKEN_ELEVATION>() as u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                size,
                &mut size,
            );
            CloseHandle(token);
            ok != 0 && elevation.TokenIsElevated != 0
        }
    }
}

/// Spawn a single batched elevated `dmc __elevated-worker` session:
/// - Arch/Unix: `sudo` once over a `0600` Unix domain socket inside a `0700` temp directory.
/// - Windows 11: UAC `ShellExecuteExW` (`runas`) once over a restricted-DACL named pipe with `PIPE_REJECT_REMOTE_CLIENTS`.
pub fn open_elevated_session(opts: &WorkerClientOptions) -> Result<Box<dyn ElevationSession>> {
    #[cfg(unix)]
    {
        unix::open_session(opts)
    }
    #[cfg(windows)]
    {
        windows::open_session(opts)
    }
}

/// Execute the server loop inside `dmc __elevated-worker`, streaming incremental results back to parent.
pub fn run_elevated_worker(
    server_opts: &WorkerServerOptions,
    ctx_base: &ProviderContext<'_>,
    providers: &BTreeMap<String, Box<dyn Provider>>,
) -> Result<()> {
    let expected_token = std::fs::read_to_string(&server_opts.token_file)
        .map_err(|e| CoreError::io(&server_opts.token_file, e))?
        .trim()
        .to_string();
    // Delete token file immediately after reading.
    let _ = std::fs::remove_file(&server_opts.token_file);

    #[cfg(unix)]
    let stream = unix::connect(&server_opts.endpoint)?;
    #[cfg(windows)]
    let stream = windows::connect(&server_opts.endpoint)?;

    let mut reader = std::io::BufReader::new(
        stream
            .try_clone()
            .map_err(|e| CoreError::Elevation(format!("failed to clone worker stream: {e}")))?,
    );
    let mut writer = stream;

    let Some(WorkerRequest::Handshake { token }) = read_ndjson_line(&mut reader)? else {
        return Err(CoreError::Elevation("missing worker handshake".to_string()));
    };
    if token != expected_token {
        write_ndjson_line(
            &mut writer,
            &WorkerResponse::Error {
                message: "invalid worker handshake token".to_string(),
            },
        )?;
        return Err(CoreError::Elevation(
            "invalid worker handshake token".to_string(),
        ));
    }
    write_ndjson_line(&mut writer, &WorkerResponse::Ack)?;

    while let Some(req) = read_ndjson_line::<_, WorkerRequest>(&mut reader)? {
        match req {
            WorkerRequest::Handshake { .. } => {
                write_ndjson_line(&mut writer, &WorkerResponse::Ack)?;
            }
            WorkerRequest::Apply {
                resource,
                action,
                local_state_entry,
                yes,
            } => {
                let Some(provider) = providers.get(resource.provider()) else {
                    write_ndjson_line(
                        &mut writer,
                        &WorkerResponse::Error {
                            message: format!("unknown provider '{}'", resource.provider()),
                        },
                    )?;
                    continue;
                };
                let ctx = ProviderContext {
                    repo_dir: ctx_base.repo_dir,
                    home_dir: ctx_base.home_dir,
                    state_dir: ctx_base.state_dir,
                    facts: ctx_base.facts,
                    vars: ctx_base.vars,
                    aur_helper: ctx_base.aur_helper,
                    runner: ctx_base.runner,
                    secrets: ctx_base.secrets.clone(),
                    yes,
                    dry_run: false,
                    interactive: ctx_base.interactive,
                    read_only: false,
                };
                let resp =
                    match provider.apply(&ctx, &resource, &action, local_state_entry.as_deref()) {
                        Ok(outcome) => WorkerResponse::Completed {
                            outcome: Box::new(outcome),
                        },
                        Err(e) => WorkerResponse::Error {
                            message: e.to_string(),
                        },
                    };
                write_ndjson_line(&mut writer, &resp)?;
            }
            WorkerRequest::Prune {
                local_state_entry,
                yes,
            } => {
                let Some(provider) = providers.get(&local_state_entry.provider) else {
                    write_ndjson_line(
                        &mut writer,
                        &WorkerResponse::Error {
                            message: format!("unknown provider '{}'", local_state_entry.provider),
                        },
                    )?;
                    continue;
                };
                let ctx = ProviderContext {
                    repo_dir: ctx_base.repo_dir,
                    home_dir: ctx_base.home_dir,
                    state_dir: ctx_base.state_dir,
                    facts: ctx_base.facts,
                    vars: ctx_base.vars,
                    aur_helper: ctx_base.aur_helper,
                    runner: ctx_base.runner,
                    secrets: ctx_base.secrets.clone(),
                    yes,
                    dry_run: false,
                    interactive: ctx_base.interactive,
                    read_only: false,
                };
                let resp = match provider.prune(&ctx, &local_state_entry) {
                    Ok(outcome) => WorkerResponse::Completed {
                        outcome: Box::new(outcome),
                    },
                    Err(e) => WorkerResponse::Error {
                        message: e.to_string(),
                    },
                };
                write_ndjson_line(&mut writer, &resp)?;
            }
            WorkerRequest::RunHook { hook, yes } => {
                let ctx = ProviderContext {
                    repo_dir: ctx_base.repo_dir,
                    home_dir: ctx_base.home_dir,
                    state_dir: ctx_base.state_dir,
                    facts: ctx_base.facts,
                    vars: ctx_base.vars,
                    aur_helper: ctx_base.aur_helper,
                    runner: ctx_base.runner,
                    secrets: ctx_base.secrets.clone(),
                    yes,
                    dry_run: false,
                    interactive: ctx_base.interactive,
                    read_only: false,
                };
                let resp = match dmc_core::execute_hook_local(&ctx, &hook) {
                    Ok(outcome) => WorkerResponse::Completed {
                        outcome: Box::new(outcome),
                    },
                    Err(e) => WorkerResponse::Error {
                        message: e.to_string(),
                    },
                };
                write_ndjson_line(&mut writer, &resp)?;
            }
            WorkerRequest::Upgrade { provider, yes } => {
                let Some(p) = providers.get(&provider) else {
                    write_ndjson_line(
                        &mut writer,
                        &WorkerResponse::Error {
                            message: format!("unknown provider '{provider}'"),
                        },
                    )?;
                    continue;
                };
                let ctx = ProviderContext {
                    repo_dir: ctx_base.repo_dir,
                    home_dir: ctx_base.home_dir,
                    state_dir: ctx_base.state_dir,
                    facts: ctx_base.facts,
                    vars: ctx_base.vars,
                    aur_helper: ctx_base.aur_helper,
                    runner: ctx_base.runner,
                    secrets: ctx_base.secrets.clone(),
                    yes,
                    dry_run: false,
                    interactive: ctx_base.interactive,
                    read_only: false,
                };
                let resp = match p.upgrade(&ctx) {
                    Ok(msg) => WorkerResponse::Completed {
                        outcome: Box::new(dmc_core::ApplyOutcome::Unchanged {
                            entry: None,
                            message: msg.unwrap_or_else(|| format!("upgraded {provider}")),
                        }),
                    },
                    Err(e) => WorkerResponse::Error {
                        message: e.to_string(),
                    },
                };
                write_ndjson_line(&mut writer, &resp)?;
            }
            WorkerRequest::Shutdown => {
                write_ndjson_line(&mut writer, &WorkerResponse::Ack)?;
                break;
            }
        }
    }

    Ok(())
}

#[cfg(unix)]
mod unix {
    use std::io::BufReader;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::process::{Child, Command, Stdio};

    use super::*;

    pub fn connect(endpoint: &str) -> Result<UnixStream> {
        UnixStream::connect(endpoint)
            .map_err(|e| CoreError::Elevation(format!("failed to connect to {endpoint}: {e}")))
    }

    struct UnixElevationSession {
        _tempdir: tempfile::TempDir,
        child: Child,
        reader: BufReader<UnixStream>,
        writer: UnixStream,
    }

    impl ElevationSession for UnixElevationSession {
        fn execute(&mut self, request: &WorkerRequest) -> Result<WorkerResponse> {
            write_ndjson_line(&mut self.writer, request)?;
            read_ndjson_line(&mut self.reader)?.ok_or_else(|| {
                CoreError::Elevation("elevated worker closed connection".to_string())
            })
        }

        fn shutdown(&mut self) -> Result<()> {
            let _ = write_ndjson_line(&mut self.writer, &WorkerRequest::Shutdown);
            let _ = read_ndjson_line::<_, WorkerResponse>(&mut self.reader);
            let _ = self.child.wait();
            Ok(())
        }
    }

    pub fn open_session(opts: &WorkerClientOptions) -> Result<Box<dyn ElevationSession>> {
        let tempdir = tempfile::Builder::new()
            .prefix("dmc-elev-")
            .tempdir()
            .map_err(|e| CoreError::io("tempdir", e))?;
        std::fs::set_permissions(tempdir.path(), std::fs::Permissions::from_mode(0o700))
            .map_err(|e| CoreError::io(tempdir.path(), e))?;

        let sock_path = tempdir.path().join("worker.sock");
        let token_path = tempdir.path().join("token");
        let token = uuid::Uuid::new_v4().to_string();
        std::fs::write(&token_path, &token).map_err(|e| CoreError::io(&token_path, e))?;
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| CoreError::io(&token_path, e))?;

        let listener = UnixListener::bind(&sock_path)
            .map_err(|e| CoreError::Elevation(format!("failed to bind worker socket: {e}")))?;
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| CoreError::io(&sock_path, e))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| CoreError::Elevation(format!("failed to configure worker socket: {e}")))?;

        let exe = std::env::current_exe()
            .map_err(|e| CoreError::Elevation(format!("failed to locate current exe: {e}")))?;

        // Inherit stdio so `sudo` prompts once and pacman retains its TTY.
        let mut child = Command::new("sudo")
            .arg(exe)
            .arg("__elevated-worker")
            .arg("--endpoint")
            .arg(&sock_path)
            .arg("--token-file")
            .arg(&token_path)
            .arg("--repo-dir")
            .arg(&opts.repo_dir)
            .arg("--home-dir")
            .arg(&opts.home_dir)
            .arg("--state-dir")
            .arg(&opts.state_dir)
            .arg("--machine-id")
            .arg(&opts.machine_id)
            .arg("--aur-helper")
            .arg(&opts.aur_helper)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| CoreError::Elevation(format!("failed to spawn sudo worker: {e}")))?;

        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).map_err(|e| {
                        let _ = child.kill();
                        CoreError::Elevation(format!("failed to configure worker stream: {e}"))
                    })?;
                    break stream;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            return Err(CoreError::Elevation(format!(
                                "elevated worker exited before connecting (status: {status})"
                            )));
                        }
                        Ok(None) => {
                            std::thread::sleep(std::time::Duration::from_millis(25));
                        }
                        Err(wait_err) => {
                            let _ = child.kill();
                            return Err(CoreError::Elevation(format!(
                                "failed waiting for elevated worker: {wait_err}"
                            )));
                        }
                    }
                }
                Err(err) => {
                    let _ = child.kill();
                    return Err(CoreError::Elevation(format!(
                        "elevated worker failed to connect: {err}"
                    )));
                }
            }
        };
        let reader =
            BufReader::new(stream.try_clone().map_err(|e| {
                CoreError::Elevation(format!("failed to clone worker socket: {e}"))
            })?);
        let mut sess = UnixElevationSession {
            _tempdir: tempdir,
            child,
            reader,
            writer: stream,
        };
        let ack = sess.execute(&WorkerRequest::Handshake { token })?;
        if !matches!(ack, WorkerResponse::Ack) {
            return Err(CoreError::Elevation(format!(
                "worker handshake rejected: {ack:?}"
            )));
        }
        Ok(Box::new(sess))
    }
}

#[cfg(windows)]
mod windows {
    use std::fs::{File, OpenOptions};
    use std::io::BufReader;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::ptr;

    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{
        CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    use super::*;

    fn to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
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

    pub fn connect(endpoint: &str) -> Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(endpoint)
            .map_err(|e| CoreError::Elevation(format!("failed to connect to pipe {endpoint}: {e}")))
    }

    struct WindowsElevationSession {
        _tempdir: tempfile::TempDir,
        process: HANDLE,
        reader: BufReader<File>,
        writer: File,
    }

    impl Drop for WindowsElevationSession {
        fn drop(&mut self) {
            if !self.process.is_null() {
                unsafe {
                    CloseHandle(self.process);
                }
                self.process = ptr::null_mut();
            }
        }
    }

    impl ElevationSession for WindowsElevationSession {
        fn execute(&mut self, request: &WorkerRequest) -> Result<WorkerResponse> {
            write_ndjson_line(&mut self.writer, request)?;
            read_ndjson_line(&mut self.reader)?
                .ok_or_else(|| CoreError::Elevation("elevated worker closed pipe".to_string()))
        }

        fn shutdown(&mut self) -> Result<()> {
            let _ = write_ndjson_line(&mut self.writer, &WorkerRequest::Shutdown);
            let _ = read_ndjson_line::<_, WorkerResponse>(&mut self.reader);
            if !self.process.is_null() {
                unsafe {
                    WaitForSingleObject(self.process, INFINITE);
                }
            }
            Ok(())
        }
    }

    pub fn open_session(opts: &WorkerClientOptions) -> Result<Box<dyn ElevationSession>> {
        let id = uuid::Uuid::new_v4();
        let pipe_name = format!(r"\\.\pipe\dmc-elev-{id}");
        let pipe_wide = to_wide(std::ffi::OsStr::new(&pipe_name));

        let tempdir = tempfile::Builder::new()
            .prefix("dmc-elev-")
            .tempdir()
            .map_err(|e| CoreError::io("tempdir", e))?;
        let token_path = tempdir.path().join("token");
        let token = uuid::Uuid::new_v4().to_string();
        std::fs::write(&token_path, &token).map_err(|e| CoreError::io(&token_path, e))?;

        // Restrict pipe DACL to Owner, Builtin Administrators, and SYSTEM; reject remote clients.
        let sddl = to_wide(std::ffi::OsStr::new(
            "D:P(A;;GA;;;OW)(A;;GA;;;BA)(A;;GA;;;SY)",
        ));
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let sd_ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            )
        };
        if sd_ok == 0 {
            return Err(CoreError::Elevation(
                "failed to build named pipe security descriptor".to_string(),
            ));
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };

        let pipe_handle = unsafe {
            CreateNamedPipeW(
                pipe_wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                65536,
                65536,
                0,
                &sa,
            )
        };
        unsafe {
            LocalFree(sd);
        }
        if pipe_handle == INVALID_HANDLE_VALUE {
            return Err(CoreError::Elevation(
                "failed to create elevated worker named pipe".to_string(),
            ));
        }

        let exe = std::env::current_exe()
            .map_err(|e| CoreError::Elevation(format!("failed to locate current exe: {e}")))?;
        let raw_args = [
            "__elevated-worker".to_string(),
            "--endpoint".to_string(),
            pipe_name.clone(),
            "--token-file".to_string(),
            token_path.to_string_lossy().into_owned(),
            "--repo-dir".to_string(),
            opts.repo_dir.to_string_lossy().into_owned(),
            "--home-dir".to_string(),
            opts.home_dir.to_string_lossy().into_owned(),
            "--state-dir".to_string(),
            opts.state_dir.to_string_lossy().into_owned(),
            "--machine-id".to_string(),
            opts.machine_id.clone(),
            "--aur-helper".to_string(),
            opts.aur_helper.clone(),
        ];
        let params = raw_args
            .iter()
            .map(|a| quote_win_arg(a))
            .collect::<Vec<_>>()
            .join(" ");

        let verb_wide = to_wide(std::ffi::OsStr::new("runas"));
        let exe_wide = to_wide(exe.as_os_str());
        let params_wide = to_wide(std::ffi::OsStr::new(&params));

        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            hwnd: ptr::null_mut(),
            lpVerb: verb_wide.as_ptr(),
            lpFile: exe_wide.as_ptr(),
            lpParameters: params_wide.as_ptr(),
            lpDirectory: ptr::null(),
            nShow: SW_SHOWNORMAL,
            hInstApp: ptr::null_mut(),
            lpIDList: ptr::null_mut(),
            lpClass: ptr::null(),
            hkeyClass: ptr::null_mut(),
            dwHotKey: 0,
            Anonymous: unsafe { std::mem::zeroed() },
            hProcess: ptr::null_mut(),
        };

        let launched = unsafe { ShellExecuteExW(&mut sei) };
        if launched == 0 {
            unsafe {
                CloseHandle(pipe_handle);
            }
            return Err(CoreError::Elevation(
                "UAC elevation request was declined or failed to launch".to_string(),
            ));
        }

        let (tx, rx) = mpsc::channel::<std::result::Result<(), std::io::Error>>();
        let raw_pipe = pipe_handle as usize;
        let connect_thread = thread::spawn(move || {
            let handle = raw_pipe as HANDLE;
            let connected = unsafe { ConnectNamedPipe(handle, ptr::null_mut()) };
            if connected == 0 {
                let err = std::io::Error::last_os_error();
                // ERROR_PIPE_CONNECTED (535) means the client connected before ConnectNamedPipe ran.
                if err.raw_os_error() != Some(535) {
                    let _ = tx.send(Err(err));
                    return;
                }
            }
            let _ = tx.send(Ok(()));
        });

        loop {
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(Ok(())) => {
                    let _ = connect_thread.join();
                    break;
                }
                Ok(Err(err)) => {
                    let _ = connect_thread.join();
                    unsafe {
                        CloseHandle(pipe_handle);
                        if !sei.hProcess.is_null() {
                            CloseHandle(sei.hProcess);
                        }
                    }
                    return Err(CoreError::Elevation(format!(
                        "elevated worker failed to connect to pipe: {err}"
                    )));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = connect_thread.join();
                    unsafe {
                        CloseHandle(pipe_handle);
                        if !sei.hProcess.is_null() {
                            CloseHandle(sei.hProcess);
                        }
                    }
                    return Err(CoreError::Elevation(
                        "elevated worker pipe waiter exited unexpectedly".to_string(),
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !sei.hProcess.is_null()
                        && unsafe { WaitForSingleObject(sei.hProcess, 0) } == WAIT_OBJECT_0
                    {
                        let mut exit_code: u32 = 0;
                        unsafe {
                            GetExitCodeProcess(sei.hProcess, &mut exit_code);
                        }
                        // Unblock ConnectNamedPipe by briefly connecting locally so the helper thread exits cleanly.
                        let _ = OpenOptions::new().read(true).write(true).open(&pipe_name);
                        let _ = connect_thread.join();
                        unsafe {
                            CloseHandle(pipe_handle);
                            CloseHandle(sei.hProcess);
                        }
                        return Err(CoreError::Elevation(format!(
                            "elevated worker exited before connecting (exit code {exit_code})"
                        )));
                    }
                }
            }
        }

        // SAFETY: `pipe_handle` is a valid uniquely owned handle.
        let file = unsafe { File::from_raw_handle(pipe_handle.cast()) };
        let reader = BufReader::new(
            file.try_clone()
                .map_err(|e| CoreError::Elevation(format!("failed to clone pipe handle: {e}")))?,
        );
        let mut sess = WindowsElevationSession {
            _tempdir: tempdir,
            process: sei.hProcess,
            reader,
            writer: file,
        };
        let ack = sess.execute(&WorkerRequest::Handshake { token })?;
        if !matches!(ack, WorkerResponse::Ack) {
            return Err(CoreError::Elevation(format!(
                "elevated worker handshake rejected: {ack:?}"
            )));
        }
        Ok(Box::new(sess))
    }
}
