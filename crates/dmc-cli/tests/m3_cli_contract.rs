use std::io::{BufRead, Write};
use std::net::TcpListener;
use std::thread;

use assert_cmd::Command;
use predicates::prelude::*;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn dmc_cmd(repo: &std::path::Path, state: &std::path::Path) -> Command {
    let mut cmd = Command::cargo_bin("dmc").unwrap();
    cmd.env("DMC_REPO_DIR", repo).env("DMC_STATE_DIR", state);
    cmd
}

#[test]
fn validates_tier2_schema_captures_and_reports_doctor_providers() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(repo.join("machines")).unwrap();
    std::fs::create_dir_all(repo.join("features")).unwrap();
    std::fs::write(
        repo.join("features/tier2.toml"),
        r#"
[packages]
apt = ["ripgrep"]
dnf = ["fd-find"]
flatpak = ["org.mozilla.firefox"]
brew = ["jq"]
"#,
    )
    .unwrap();
    std::fs::write(
        repo.join("machines/t2.toml"),
        "id = \"t2\"\nos = \"linux\"\ndistro = \"ubuntu\"\narch = \"x86_64\"\nfeatures = [\"tier2\"]\n",
    )
    .unwrap();

    dmc_cmd(&repo, &state)
        .args(["validate", "--strict"])
        .assert()
        .success()
        .stdout(predicate::str::contains("0 error(s), 0 warning(s)"));

    let schema_out = dmc_cmd(&repo, &state)
        .arg("schema")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let schema: serde_json::Value = serde_json::from_slice(&schema_out).unwrap();
    let pkg_props =
        &schema["definitions"]["machine"]["definitions"]["PackagesConfig"]["properties"];
    for key in ["apt", "dnf", "flatpak", "brew"] {
        assert!(
            pkg_props[key].is_object(),
            "missing PackagesConfig schema key '{key}'"
        );
    }

    dmc_cmd(&repo, &state)
        .args([
            "--machine",
            "t2",
            "capture",
            "apt:curl",
            "--feature",
            "tier2",
        ])
        .assert()
        .success();
    let updated = std::fs::read_to_string(repo.join("features/tier2.toml")).unwrap();
    assert!(updated.contains("\"curl\""));

    let empty_bin = tmp.path().join("empty-bin");
    std::fs::create_dir_all(&empty_bin).unwrap();
    let doctor_out = dmc_cmd(&repo, &state)
        .env("PATH", &empty_bin)
        .args(["--machine", "t2", "doctor"])
        .assert()
        .success()
        .stdout(predicate::str::contains("provider apt:"))
        .stdout(predicate::str::contains("provider dnf:"))
        .stdout(predicate::str::contains("provider flatpak:"))
        .stdout(predicate::str::contains("provider brew:"))
        .get_output()
        .stdout
        .clone();
    // Without scoop/choco installed or declared, doctor must omit them completely.
    let doctor_text = String::from_utf8_lossy(&doctor_out);
    assert!(!doctor_text.contains("provider scoop:"));
    assert!(!doctor_text.contains("provider scoop-bucket:"));
    assert!(!doctor_text.contains("provider choco:"));

    // Declaring scoop/choco makes them visible in doctor even when not installed.
    std::fs::write(
        repo.join("machines/t2.toml"),
        "id = \"t2\"\nos = \"windows\"\ndistro = \"windows11\"\narch = \"x86_64\"\nfeatures = [\"tier2\"]\n[packages]\nscoop = [\"ripgrep\"]\nchoco = [\"7zip\"]\n",
    )
    .unwrap();
    dmc_cmd(&repo, &state)
        .env("PATH", &empty_bin)
        .args(["--machine", "t2", "doctor"])
        .assert()
        .success()
        .stdout(predicate::str::contains("provider scoop:"))
        .stdout(predicate::str::contains("provider choco:"));
}

#[test]
fn tray_check_pause_resume_render_and_once_contract() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");

    dmc_cmd(&repo, &state)
        .args(["--machine", "mon1", "init", "--yes"])
        .assert()
        .success();

    // Old top-level `dmc monitor` command is removed.
    dmc_cmd(&repo, &state)
        .args(["monitor", "status"])
        .assert()
        .failure();

    // Render Linux & Windows autostart configs on any host OS.
    dmc_cmd(&repo, &state)
        .args([
            "tray",
            "render",
            "--target",
            "linux",
            "--interval-minutes",
            "15",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("OnUnitActiveSec=15min"))
        .stdout(predicate::str::contains("tray check --if-unpaused"))
        .stdout(predicate::str::contains("dmc-drift-check.timer"))
        .stdout(predicate::str::contains("dmc-tray.desktop"));

    dmc_cmd(&repo, &state)
        .args([
            "tray",
            "render",
            "--target",
            "windows",
            "--interval-minutes",
            "15",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("dmc-tray.lnk"))
        .stdout(predicate::str::contains("SW_SHOWMINNOACTIVE"))
        .stdout(predicate::str::contains("LogonTrigger").not());

    // Read-only check persists status.json conforming to SyncStatus.
    let check_out = dmc_cmd(&repo, &state)
        .args(["tray", "check", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed: serde_json::Value = serde_json::from_slice(&check_out).unwrap();
    // Freshly scaffolded `dmc init` files are uncommitted in git, so repo_dirty is true.
    assert_eq!(parsed["state"], "dirty");
    assert_eq!(parsed["repo_dirty"], true);
    assert!(state.join("status.json").is_file());

    // Pause causes --if-unpaused check to skip; resume re-enables.
    dmc_cmd(&repo, &state)
        .args(["tray", "pause"])
        .assert()
        .success();
    dmc_cmd(&repo, &state)
        .args(["tray", "check", "--if-unpaused"])
        .assert()
        .success()
        .stdout(predicate::str::contains("paused"));

    // tray --once prints valid JSON with paused label.
    let tray_out = dmc_cmd(&repo, &state)
        .args(["tray", "--once"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let tray_json: serde_json::Value = serde_json::from_slice(&tray_out).unwrap();
    assert_eq!(tray_json["paused"], true);
    let actions = tray_json["actions"].as_array().unwrap();
    assert!(actions.iter().any(|v| v == "Resume Checks"));

    // --once cannot be combined with a subcommand.
    dmc_cmd(&repo, &state)
        .args(["tray", "--once", "pause"])
        .assert()
        .failure();

    dmc_cmd(&repo, &state)
        .args(["tray", "resume"])
        .assert()
        .success();
}

#[test]
fn self_update_cli_skips_matching_version_and_updates_over_http() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let target_exe = tmp
        .path()
        .join(if cfg!(windows) { "dmc.exe" } else { "dmc" });
    std::fs::write(&target_exe, b"old-bin").unwrap();

    // Matching current version (0.1.0) skips download even against unreachable port.
    dmc_cmd(&repo, &state)
        .args([
            "self-update",
            "--version",
            "0.1.0",
            "--base-url",
            "http://127.0.0.1:9",
            "--target-exe",
        ])
        .arg(&target_exe)
        .assert()
        .success()
        .stdout(predicate::str::contains("already up to date"));
    assert_eq!(std::fs::read(&target_exe).unwrap(), b"old-bin");

    // Newer version downloads, verifies SHA-256, and swaps atomically.
    let asset = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "dmc-x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "dmc-aarch64-unknown-linux-gnu",
        ("windows", "x86_64") => "dmc-x86_64-pc-windows-msvc.exe",
        ("windows", "aarch64") => "dmc-aarch64-pc-windows-msvc.exe",
        ("macos", "x86_64") => "dmc-x86_64-apple-darwin",
        ("macos", "aarch64") => "dmc-aarch64-apple-darwin",
        other => panic!("unsupported test platform: {other:?}"),
    };
    let payload = b"updated-cli-binary".to_vec();
    let mut hasher = Sha256::new();
    hasher.update(&payload);
    let sums = format!("{}  {asset}\n", hex::encode(hasher.finalize()));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
            }
            let body: &[u8] = if req_line.contains("/SHA256SUMS.txt ") {
                sums.as_bytes()
            } else {
                &payload
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
        }
    });

    dmc_cmd(&repo, &state)
        .args([
            "self-update",
            "--version",
            "0.2.0",
            "--base-url",
            &format!("http://{addr}"),
            "--target-exe",
        ])
        .arg(&target_exe)
        .assert()
        .success()
        .stdout(predicate::str::contains("0.1.0 -> 0.2.0"));
    server.join().unwrap();
    assert_eq!(std::fs::read(&target_exe).unwrap(), b"updated-cli-binary");
}
