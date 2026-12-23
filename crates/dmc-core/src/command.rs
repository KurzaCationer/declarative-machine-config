use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::RwLock;

use crate::error::{CoreError, Result};

/// Specification for an external command executed via `CommandRunner`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    /// Inherit stdin/stdout/stderr so interactive prompts work cleanly.
    pub interactive: bool,
    /// Whether this command expects elevated privileges.
    pub elevated: bool,
}

impl CommandSpec {
    pub fn new(
        program: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            env: BTreeMap::new(),
            cwd: None,
            interactive: false,
            elevated: false,
        }
    }

    pub fn interactive(mut self, interactive: bool) -> Self {
        self.interactive = interactive;
        self
    }

    pub fn elevated(mut self, elevated: bool) -> Self {
        self.elevated = elevated;
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn display_line(&self) -> String {
        let mut parts = Vec::with_capacity(self.args.len() + 1);
        parts.push(self.program.as_str());
        for arg in &self.args {
            parts.push(arg.as_str());
        }
        parts.join(" ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub status_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.status_code == 0
    }

    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            status_code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub fn fail(status_code: i32, stderr: impl Into<String>) -> Self {
        Self {
            status_code,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }
}

/// Subprocess seam injected into all external-CLI Providers instead of calling `std::process::Command` directly.
pub trait CommandRunner: Send + Sync {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput>;
    fn which(&self, program: &str) -> Option<PathBuf>;

    /// Reload platform search `PATH` (e.g. from Windows Registry after installing git/scoop/packages)
    /// without mutating process-global environment variables.
    fn refresh_path(&self) {}
}

/// Default production runner backed by `std::process::Command`.
#[derive(Debug, Default)]
pub struct SystemCommandRunner {
    refreshed_path: RwLock<Option<OsString>>,
}

impl SystemCommandRunner {
    fn effective_path(&self) -> Option<OsString> {
        self.refreshed_path
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }
}

impl CommandRunner for SystemCommandRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput> {
        let mut cmd = Command::new(&spec.program);
        #[cfg(windows)]
        if matches!(
            spec.program.to_ascii_lowercase().as_str(),
            "cmd" | "cmd.exe"
        ) && spec.args.len() == 2
            && spec.args[0].eq_ignore_ascii_case("/c")
        {
            use std::os::windows::process::CommandExt;
            // Avoid CRT backslash-escaping quotes inside `cmd /C <command>`.
            cmd.arg("/C").raw_arg(&spec.args[1]);
        } else {
            cmd.args(&spec.args);
        }
        #[cfg(not(windows))]
        cmd.args(&spec.args);

        let overrides_path = spec.env.keys().any(|k| k.eq_ignore_ascii_case("PATH"));
        if !overrides_path && let Some(path) = self.effective_path() {
            cmd.env("PATH", path);
        }
        cmd.envs(&spec.env);
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }

        if spec.interactive {
            cmd.stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            let status = cmd.status().map_err(|e| {
                CoreError::Command(format!("failed to spawn '{}': {e}", spec.program))
            })?;
            return Ok(CommandOutput {
                status_code: status.code().unwrap_or(-1),
                stdout: String::new(),
                stderr: String::new(),
            });
        }

        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = cmd.output().map_err(|e| {
            CoreError::Command(format!("failed to execute '{}': {e}", spec.program))
        })?;
        Ok(CommandOutput {
            status_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    fn which(&self, program: &str) -> Option<PathBuf> {
        if let Some(path) = self.effective_path() {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            which::which_in(program, Some(path), cwd).ok()
        } else {
            which::which(program).ok()
        }
    }

    fn refresh_path(&self) {
        #[cfg(windows)]
        {
            if let Some(merged) = read_refreshed_windows_path()
                && let Ok(mut guard) = self.refreshed_path.write()
            {
                *guard = Some(merged);
            }
        }
    }
}

#[cfg(windows)]
fn query_registry_path(
    root: windows_sys::Win32::System::Registry::HKEY,
    subkey: &str,
) -> Option<String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, KEY_QUERY_VALUE, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    struct KeyGuard(HKEY);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    let subkey_wide: Vec<u16> = OsStr::new(subkey)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let value_wide: Vec<u16> = OsStr::new("Path")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut hkey: HKEY = ptr::null_mut();
    let status =
        unsafe { RegOpenKeyExW(root, subkey_wide.as_ptr(), 0, KEY_QUERY_VALUE, &mut hkey) };
    if status != ERROR_SUCCESS {
        return None;
    }
    let _guard = KeyGuard(hkey);

    let mut value_type: REG_VALUE_TYPE = 0;
    let mut size: u32 = 0;
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            value_wide.as_ptr(),
            ptr::null(),
            &mut value_type,
            ptr::null_mut(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS && status != ERROR_MORE_DATA {
        return None;
    }
    if value_type != REG_SZ && value_type != REG_EXPAND_SZ {
        return None;
    }
    if size == 0 {
        return None;
    }

    let mut buf = vec![0u8; size as usize];
    loop {
        let mut out_size = buf.len() as u32;
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                value_wide.as_ptr(),
                ptr::null(),
                &mut value_type,
                buf.as_mut_ptr(),
                &mut out_size,
            )
        };
        if status == ERROR_MORE_DATA {
            buf.resize(out_size as usize, 0);
            continue;
        }
        if status != ERROR_SUCCESS {
            return None;
        }
        buf.truncate(out_size as usize);
        break;
    }
    if value_type != REG_SZ && value_type != REG_EXPAND_SZ {
        return None;
    }

    let mut units: Vec<u16> = buf
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&chunk| u16::from_le_bytes(chunk))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    let value = String::from_utf16_lossy(&units);
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(any(windows, test))]
fn expand_percent_env_vars_with<F>(input: &str, lookup: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '%'
            && let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '%')
        {
            let name: String = chars[i + 1..i + 1 + end_rel].iter().collect();
            if !name.is_empty()
                && let Some(val) = lookup(&name)
            {
                out.push_str(&val);
                i += end_rel + 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

#[cfg(any(windows, test))]
fn merge_windows_path_segments(sources: &[&str]) -> String {
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for src in sources {
        for raw in src.split(';') {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.trim_end_matches(['\\', '/']).to_ascii_lowercase();
            if !seen.contains(&key) {
                seen.push(key);
                out.push(trimmed.to_string());
            }
        }
    }
    out.join(";")
}

#[cfg(windows)]
fn read_refreshed_windows_path() -> Option<OsString> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    let machine = query_registry_path(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
    )
    .unwrap_or_default();
    let user = query_registry_path(HKEY_CURRENT_USER, r"Environment").unwrap_or_default();
    let current = std::env::var("PATH").unwrap_or_default();

    let lookup = |name: &str| {
        std::env::vars()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    };
    let expanded_machine = expand_percent_env_vars_with(&machine, lookup);
    let expanded_user = expand_percent_env_vars_with(&user, lookup);
    let merged = merge_windows_path_segments(&[&expanded_machine, &expanded_user, &current]);
    if merged.is_empty() {
        None
    } else {
        Some(OsString::from(merged))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_vars_and_deduplicates_windows_paths() {
        let expanded = expand_percent_env_vars_with("%USERPROFILE%\\scoop\\shims;%MISSING%", |k| {
            if k.eq_ignore_ascii_case("USERPROFILE") {
                Some("C:\\Users\\Alice".to_string())
            } else {
                None
            }
        });
        assert_eq!(expanded, "C:\\Users\\Alice\\scoop\\shims;%MISSING%");

        let merged = merge_windows_path_segments(&[
            "C:\\Windows\\System32;C:\\Program Files\\Git\\cmd",
            "C:\\Users\\Alice\\scoop\\shims;C:\\Program Files\\Git\\cmd\\",
            "c:\\windows\\system32;C:\\Custom",
        ]);
        assert_eq!(
            merged,
            "C:\\Windows\\System32;C:\\Program Files\\Git\\cmd;C:\\Users\\Alice\\scoop\\shims;C:\\Custom"
        );
    }
}
