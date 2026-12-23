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
fn query_registry_path(key: &str) -> Option<String> {
    let output = Command::new("reg")
        .args(["query", key, "/v", "Path"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_reg_query_path(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(any(windows, test))]
fn parse_reg_query_path(stdout: &str) -> Option<String> {
    for raw in stdout.lines() {
        let line = raw.trim();
        if line.len() < 4 || !line[..4].eq_ignore_ascii_case("path") {
            continue;
        }
        let rest = line[4..].trim_start();
        let Some(idx) = rest.find(char::is_whitespace) else {
            continue;
        };
        let value = rest[idx..].trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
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
    let machine =
        query_registry_path(r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment")
            .unwrap_or_default();
    let user = query_registry_path(r"HKCU\Environment").unwrap_or_default();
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
    fn parses_reg_query_expands_vars_and_deduplicates_windows_paths() {
        let reg_out = "\r\nHKEY_CURRENT_USER\\Environment\r\n    Path    REG_EXPAND_SZ    %USERPROFILE%\\scoop\\shims;C:\\Tools\\\r\n";
        assert_eq!(
            parse_reg_query_path(reg_out).as_deref(),
            Some("%USERPROFILE%\\scoop\\shims;C:\\Tools\\")
        );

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
