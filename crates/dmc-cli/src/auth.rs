use std::io::{self, Write};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(default = "default_interval")]
    interval: u64,
    expires_in: u64,
}

fn default_interval() -> u64 {
    5
}

#[derive(Debug, Deserialize)]
struct TokenPollResponse {
    access_token: Option<String>,
    error: Option<String>,
}

/// Optional GitHub OAuth Device Flow for cloning private Config Repositories during `dmc init`.
///
/// Uses `DMC_GITHUB_CLIENT_ID` when configured, with clean PAT/SSH fallbacks.
pub fn github_device_flow(client_id: &str) -> Result<String> {
    let resp: DeviceCodeResponse = ureq::post("https://github.com/login/device/code")
        .set("Accept", "application/json")
        .send_form(&[("client_id", client_id), ("scope", "repo")])
        .context("failed to start GitHub Device Flow")?
        .into_json()
        .context("failed to parse GitHub Device Flow response")?;

    eprintln!(
        "\nOpen {} and enter code: {}",
        resp.verification_uri, resp.user_code
    );
    let interval = Duration::from_secs(resp.interval.max(5));
    let deadline = std::time::Instant::now() + Duration::from_secs(resp.expires_in);

    while std::time::Instant::now() < deadline {
        std::thread::sleep(interval);
        let poll: TokenPollResponse = ureq::post("https://github.com/login/oauth/access_token")
            .set("Accept", "application/json")
            .send_form(&[
                ("client_id", client_id),
                ("device_code", &resp.device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
            .context("failed while polling GitHub Device Flow")?
            .into_json()
            .context("failed to parse GitHub token response")?;

        if let Some(token) = poll.access_token {
            return Ok(token);
        }
        match poll.error.as_deref() {
            Some("authorization_pending") | Some("slow_down") | None => continue,
            Some(err) => bail!("GitHub Device Flow failed: {err}"),
        }
    }

    bail!("GitHub Device Flow timed out")
}

/// Prompt interactively for auth method when cloning a private HTTPS GitHub repo fails.
pub fn prompt_clone_auth_fallback(repo_url: &str) -> Result<Option<String>> {
    let mut stderr = io::stderr().lock();
    writeln!(stderr, "\nCloning '{repo_url}' requires authentication.")?;
    writeln!(
        stderr,
        "Choose: [D]evice Flow (needs DMC_GITHUB_CLIENT_ID), [P]AT, [S]SH URL, [C]ancel"
    )?;
    write!(stderr, "Selection [D/P/S/C]: ")?;
    stderr.flush()?;

    let mut choice = String::new();
    if io::stdin().read_line(&mut choice)? == 0 {
        return Ok(None);
    }
    match choice.trim().to_ascii_lowercase().as_str() {
        "d" => {
            let client_id = std::env::var("DMC_GITHUB_CLIENT_ID").unwrap_or_default();
            if client_id.is_empty() {
                writeln!(
                    stderr,
                    "DMC_GITHUB_CLIENT_ID is not set. Set it or use PAT/SSH."
                )?;
                return Ok(None);
            }
            let token = github_device_flow(&client_id)?;
            Ok(Some(format!("x-access-token:{token}")))
        }
        "p" => {
            write!(
                stderr,
                "Enter GitHub Personal Access Token (not stored by dmc): "
            )?;
            stderr.flush()?;
            let mut pat = String::new();
            io::stdin().read_line(&mut pat)?;
            let trimmed = pat.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            Ok(Some(format!("x-access-token:{trimmed}")))
        }
        "s" => {
            writeln!(
                stderr,
                "Re-run with your SSH URL, e.g.: dmc init git@github.com:<owner>/<repo>.git"
            )?;
            Ok(None)
        }
        _ => Ok(None),
    }
}
