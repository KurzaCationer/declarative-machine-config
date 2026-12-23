use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

pub const DEFAULT_RELEASE_REPO: &str = "KurzaCationer/declarative-machine-config";

/// Release channel for `dmc self-update`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseChannel {
    Stable,
    Nightly,
}

impl ReleaseChannel {
    /// Infer channel from an installed version string so nightly installs stay on nightly
    /// and stable installs stay on stable unless explicitly overridden.
    pub fn from_version(version: &str) -> Self {
        if normalize_version(version).contains("-nightly") {
            Self::Nightly
        } else {
            Self::Stable
        }
    }
}

/// Abstraction for fetching release metadata and assets (real `ureq` HTTP in prod, fake in tests).
pub trait ReleaseFetcher {
    fn fetch_latest_tag(&self, release_repo: &str, channel: ReleaseChannel) -> Result<String>;
    fn download_bytes(&self, url: &str) -> Result<Vec<u8>>;
}

/// Production HTTP fetcher backed by `ureq`.
#[derive(Debug, Default)]
pub struct UreqReleaseFetcher;

impl ReleaseFetcher for UreqReleaseFetcher {
    fn fetch_latest_tag(&self, release_repo: &str, channel: ReleaseChannel) -> Result<String> {
        match channel {
            ReleaseChannel::Stable => {
                let url = format!("https://api.github.com/repos/{release_repo}/releases/latest");
                let resp = ureq::get(&url)
                    .set("User-Agent", "dmc-self-update")
                    .set("Accept", "application/vnd.github+json")
                    .call()
                    .with_context(|| {
                        format!(
                            "failed to query latest stable release from {url} (pass --nightly to update from nightly prereleases)"
                        )
                    })?;
                let body: serde_json::Value = resp
                    .into_json()
                    .context("failed to parse GitHub releases JSON")?;
                let tag = body
                    .get("tag_name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .context("release JSON missing tag_name")?;
                Ok(tag.trim().to_string())
            }
            ReleaseChannel::Nightly => {
                let url =
                    format!("https://api.github.com/repos/{release_repo}/releases?per_page=30");
                let resp = ureq::get(&url)
                    .set("User-Agent", "dmc-self-update")
                    .set("Accept", "application/vnd.github+json")
                    .call()
                    .with_context(|| format!("failed to query nightly releases from {url}"))?;
                let body: serde_json::Value = resp
                    .into_json()
                    .context("failed to parse GitHub releases JSON")?;
                parse_latest_nightly_tag(&body)
            }
        }
    }

    fn download_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let resp = ureq::get(url)
            .set("User-Agent", "dmc-self-update")
            .call()
            .with_context(|| format!("failed to download {url}"))?;
        let mut buf = Vec::new();
        resp.into_reader()
            .read_to_end(&mut buf)
            .with_context(|| format!("failed reading response body from {url}"))?;
        Ok(buf)
    }
}

/// Extract the newest published nightly prerelease tag from GitHub's `/releases` array.
pub fn parse_latest_nightly_tag(body: &serde_json::Value) -> Result<String> {
    let releases = body
        .as_array()
        .context("expected JSON array from GitHub releases list")?;
    for release in releases {
        let is_draft = release
            .get("draft")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let is_prerelease = release
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if is_draft || !is_prerelease {
            continue;
        }
        if let Some(tag) = release
            .get("tag_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.contains("-nightly"))
        {
            return Ok(tag.to_string());
        }
    }
    bail!("no published nightly prerelease found on GitHub")
}

/// Options for `dmc self-update`.
#[derive(Debug, Clone)]
pub struct UpdateOptions {
    pub release_repo: String,
    pub requested_version: Option<String>,
    pub channel: ReleaseChannel,
    pub base_url: Option<String>,
    pub current_version: String,
    pub target_exe: PathBuf,
    pub check_only: bool,
    pub os: String,
    pub arch: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    AlreadyUpToDate { version: String },
    UpdateAvailable { current: String, target: String },
    Updated { from: String, to: String },
}

pub fn normalize_version(raw: &str) -> &str {
    let trimmed = raw.trim();
    let no_prefix = trimmed.strip_prefix("dmc ").unwrap_or(trimmed).trim();
    no_prefix.strip_prefix('v').unwrap_or(no_prefix)
}

pub fn normalize_tag(version: &str) -> String {
    let trimmed = version.trim();
    if trimmed.starts_with('v') {
        trimmed.to_string()
    } else {
        format!("v{trimmed}")
    }
}

/// Map `(os, arch)` to release asset filenames published by `.github/workflows/release.yml`.
pub fn release_asset_name(os: &str, arch: &str) -> Result<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Ok("dmc-x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Ok("dmc-aarch64-unknown-linux-gnu"),
        ("windows", "x86_64") => Ok("dmc-x86_64-pc-windows-msvc.exe"),
        ("windows", "aarch64") => Ok("dmc-aarch64-pc-windows-msvc.exe"),
        ("macos", "x86_64") => Ok("dmc-x86_64-apple-darwin"),
        ("macos", "aarch64") => Ok("dmc-aarch64-apple-darwin"),
        _ => bail!("no prebuilt release binary for {os}/{arch}"),
    }
}

/// Parse a `SHA256SUMS.txt` file and return the lowercase hex digest for `asset_name`.
pub fn parse_sha256sums(contents: &str, asset_name: &str) -> Result<String> {
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(raw_name) = parts.next() else {
            continue;
        };
        let name = raw_name.trim_start_matches('*');
        let name = name.strip_prefix("./").unwrap_or(name);
        if name == asset_name {
            let lower = hash.to_ascii_lowercase();
            if lower.len() != 64 || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
                bail!("invalid SHA-256 digest format for {asset_name}");
            }
            return Ok(lower);
        }
    }
    bail!("checksum entry for '{asset_name}' not found in SHA256SUMS.txt")
}

/// Verify SHA-256 digest of downloaded binary bytes against `expected_hex`.
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<()> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let actual = hex::encode(hasher.finalize());
    if actual != expected {
        bail!("SHA-256 checksum mismatch (expected {expected}, got {actual})");
    }
    Ok(())
}

/// Atomically replace `target_exe` with `new_bytes`.
///
/// On Windows, running executables cannot be overwritten directly, so this performs a
/// rename-and-replace via `<exe>.old` with automatic rollback if placing the new file fails.
pub fn atomic_replace_binary(target_exe: &Path, new_bytes: &[u8]) -> Result<()> {
    let parent = target_exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;

    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to create temp file in {}", parent.display()))?;
    tmp.write_all(new_bytes)
        .and_then(|_| tmp.as_file().sync_all())
        .with_context(|| format!("failed to write staged binary in {}", parent.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("failed to mark {} executable", tmp.path().display()))?;
        tmp.persist(target_exe)
            .map_err(|e| e.error)
            .with_context(|| format!("failed to replace {}", target_exe.display()))?;
        Ok(())
    }

    #[cfg(windows)]
    {
        let backup = backup_exe_path(target_exe);
        // Best-effort cleanup of a stale `.old` left behind by a previous self-update.
        if backup.exists() {
            let _ = std::fs::remove_file(&backup);
        }
        if target_exe.exists() {
            std::fs::rename(target_exe, &backup).with_context(|| {
                format!(
                    "failed to move existing {} to {}",
                    target_exe.display(),
                    backup.display()
                )
            })?;
            if let Err(err) = tmp.persist(target_exe) {
                let _ = std::fs::rename(&backup, target_exe);
                return Err(err.error)
                    .with_context(|| format!("failed to install {}", target_exe.display()));
            }
            // Deleting the renamed running image may fail until process exit; ignore cleanly.
            let _ = std::fs::remove_file(&backup);
        } else {
            tmp.persist(target_exe)
                .map_err(|e| e.error)
                .with_context(|| format!("failed to install {}", target_exe.display()))?;
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    {
        tmp.persist(target_exe)
            .map_err(|e| e.error)
            .with_context(|| format!("failed to replace {}", target_exe.display()))?;
        Ok(())
    }
}

#[cfg(windows)]
fn backup_exe_path(target_exe: &Path) -> PathBuf {
    let mut name = target_exe
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".old");
    target_exe.with_file_name(name)
}

/// Check version, download checksum-verified release binary, and atomically swap into place.
pub fn perform_self_update(
    opts: &UpdateOptions,
    fetcher: &dyn ReleaseFetcher,
) -> Result<UpdateOutcome> {
    let asset = release_asset_name(&opts.os, &opts.arch)?;
    let target_tag = match &opts.requested_version {
        Some(v) => normalize_tag(v),
        None => {
            if opts.base_url.is_some() {
                bail!("--version must be specified when using --base-url");
            }
            fetcher.fetch_latest_tag(&opts.release_repo, opts.channel)?
        }
    };
    let current = normalize_version(&opts.current_version).to_string();
    let target = normalize_version(&target_tag).to_string();

    if current == target {
        return Ok(UpdateOutcome::AlreadyUpToDate { version: current });
    }
    if opts.check_only {
        return Ok(UpdateOutcome::UpdateAvailable { current, target });
    }

    let base_url = match &opts.base_url {
        Some(u) => u.trim_end_matches('/').to_string(),
        None => format!(
            "https://github.com/{}/releases/download/{target_tag}",
            opts.release_repo
        ),
    };

    let sums_url = format!("{base_url}/SHA256SUMS.txt");
    let sums_bytes = fetcher.download_bytes(&sums_url)?;
    let sums_text =
        std::str::from_utf8(&sums_bytes).context("SHA256SUMS.txt is not valid UTF-8")?;
    let expected_hash = parse_sha256sums(sums_text, asset)?;

    let asset_url = format!("{base_url}/{asset}");
    let bin_bytes = fetcher.download_bytes(&asset_url)?;
    verify_sha256(&bin_bytes, &expected_hash)?;
    atomic_replace_binary(&opts.target_exe, &bin_bytes)?;

    Ok(UpdateOutcome::Updated {
        from: current,
        to: target,
    })
}

#[cfg(test)]
mod tests {
    use std::io::BufRead;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use tempfile::TempDir;

    use super::*;

    struct FakeFetcher {
        stable_tag: String,
        nightly_tag: String,
        sums: String,
        binary: Vec<u8>,
        downloads: AtomicUsize,
    }

    impl ReleaseFetcher for FakeFetcher {
        fn fetch_latest_tag(&self, _release_repo: &str, channel: ReleaseChannel) -> Result<String> {
            Ok(match channel {
                ReleaseChannel::Stable => self.stable_tag.clone(),
                ReleaseChannel::Nightly => self.nightly_tag.clone(),
            })
        }

        fn download_bytes(&self, url: &str) -> Result<Vec<u8>> {
            self.downloads.fetch_add(1, Ordering::SeqCst);
            if url.ends_with("/SHA256SUMS.txt") {
                Ok(self.sums.as_bytes().to_vec())
            } else {
                Ok(self.binary.clone())
            }
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        hex::encode(h.finalize())
    }

    #[test]
    fn infers_release_channel_and_parses_nightly_list() {
        assert_eq!(
            ReleaseChannel::from_version("0.1.0"),
            ReleaseChannel::Stable
        );
        assert_eq!(
            ReleaseChannel::from_version("v0.1.0-nightly.20"),
            ReleaseChannel::Nightly
        );
        assert_eq!(
            ReleaseChannel::from_version("dmc 0.2.0-nightly.3"),
            ReleaseChannel::Nightly
        );

        let payload = serde_json::json!([
            { "tag_name": "v0.1.0-nightly.25", "draft": true, "prerelease": true },
            { "tag_name": "v0.1.0", "draft": false, "prerelease": false },
            { "tag_name": "v0.1.0-nightly.21", "draft": false, "prerelease": true },
            { "tag_name": "v0.1.0-nightly.20", "draft": false, "prerelease": true }
        ]);
        assert_eq!(
            parse_latest_nightly_tag(&payload).unwrap(),
            "v0.1.0-nightly.21"
        );
    }

    #[test]
    fn maps_release_assets_and_parses_sha256sums() {
        assert_eq!(
            release_asset_name("linux", "x86_64").unwrap(),
            "dmc-x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            release_asset_name("windows", "x86_64").unwrap(),
            "dmc-x86_64-pc-windows-msvc.exe"
        );
        let h1 = "a".repeat(64);
        let h2 = "b".repeat(64);
        let sums =
            format!("{h1}  dmc-x86_64-unknown-linux-gnu\n{h2} *./dmc-x86_64-pc-windows-msvc.exe\n");
        assert_eq!(
            parse_sha256sums(&sums, "dmc-x86_64-unknown-linux-gnu").unwrap(),
            h1
        );
        assert_eq!(
            parse_sha256sums(&sums, "dmc-x86_64-pc-windows-msvc.exe").unwrap(),
            h2
        );
        assert!(parse_sha256sums(&sums, "missing").is_err());
    }

    #[test]
    fn skips_download_when_up_to_date_and_preserves_channel_and_rejects_bad_checksum() {
        let tmp = TempDir::new().unwrap();
        let exe = tmp.path().join("dmc.exe");
        std::fs::write(&exe, b"original-binary").unwrap();

        let good_payload = b"new-binary-v0.2.0";
        let fetcher = FakeFetcher {
            stable_tag: "v0.1.0".into(),
            nightly_tag: "v0.1.0-nightly.21".into(),
            sums: format!(
                "{}  dmc-x86_64-pc-windows-msvc.exe\n",
                sha256_hex(good_payload)
            ),
            binary: good_payload.to_vec(),
            downloads: AtomicUsize::new(0),
        };
        let opts = UpdateOptions {
            release_repo: DEFAULT_RELEASE_REPO.into(),
            requested_version: None,
            channel: ReleaseChannel::from_version("0.1.0"),
            base_url: None,
            current_version: "0.1.0".into(),
            target_exe: exe.clone(),
            check_only: false,
            os: "windows".into(),
            arch: "x86_64".into(),
        };
        assert_eq!(
            perform_self_update(&opts, &fetcher).unwrap(),
            UpdateOutcome::AlreadyUpToDate {
                version: "0.1.0".into()
            }
        );
        assert_eq!(fetcher.downloads.load(Ordering::SeqCst), 0);

        // Nightly binary stays on nightly channel without switching to stable.
        let nightly_opts = UpdateOptions {
            release_repo: DEFAULT_RELEASE_REPO.into(),
            requested_version: None,
            channel: ReleaseChannel::from_version("0.1.0-nightly.20"),
            base_url: None,
            current_version: "0.1.0-nightly.20".into(),
            target_exe: exe.clone(),
            check_only: true,
            os: "windows".into(),
            arch: "x86_64".into(),
        };
        assert_eq!(
            perform_self_update(&nightly_opts, &fetcher).unwrap(),
            UpdateOutcome::UpdateAvailable {
                current: "0.1.0-nightly.20".into(),
                target: "0.1.0-nightly.21".into(),
            }
        );

        // Bad checksum must fail without overwriting target binary.
        let bad_fetcher = FakeFetcher {
            stable_tag: "v0.2.0".into(),
            nightly_tag: "v0.2.0-nightly.1".into(),
            sums: format!("{}  dmc-x86_64-pc-windows-msvc.exe\n", "0".repeat(64)),
            binary: good_payload.to_vec(),
            downloads: AtomicUsize::new(0),
        };
        assert!(perform_self_update(&opts, &bad_fetcher).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"original-binary");
    }

    #[test]
    fn self_update_downloads_verifies_and_swaps_over_local_http() {
        let tmp = TempDir::new().unwrap();
        let exe = tmp
            .path()
            .join(if cfg!(windows) { "dmc.exe" } else { "dmc" });
        std::fs::write(&exe, b"old-binary").unwrap();
        let asset = release_asset_name(std::env::consts::OS, std::env::consts::ARCH).unwrap();
        let new_bytes = b"verified-new-binary".to_vec();
        let sums = format!("{}  {asset}\n", sha256_hex(&new_bytes));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let asset_name = asset.to_string();
        let payload = new_bytes.clone();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                // Drain remaining request headers.
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap() == 0 || h == "\r\n" || h == "\n" {
                        break;
                    }
                }
                let body: &[u8] = if req_line.contains("/SHA256SUMS.txt ") {
                    sums.as_bytes()
                } else if req_line.contains(&format!("/{asset_name} ")) {
                    &payload
                } else {
                    b""
                };
                let status = if body.is_empty() {
                    "404 Not Found"
                } else {
                    "200 OK"
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(body).unwrap();
            }
        });

        let opts = UpdateOptions {
            release_repo: DEFAULT_RELEASE_REPO.into(),
            requested_version: Some("0.2.0".into()),
            channel: ReleaseChannel::Stable,
            base_url: Some(format!("http://{addr}")),
            current_version: "0.1.0".into(),
            target_exe: exe.clone(),
            check_only: false,
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        };
        let outcome = perform_self_update(&opts, &UreqReleaseFetcher).unwrap();
        server.join().unwrap();
        assert_eq!(
            outcome,
            UpdateOutcome::Updated {
                from: "0.1.0".into(),
                to: "0.2.0".into()
            }
        );
        assert_eq!(std::fs::read(&exe).unwrap(), new_bytes);
    }
}
