use std::collections::BTreeMap;
use std::path::PathBuf;

use dmc_core::{
    DesiredResource, MachineFacts, ValidationOptions, load_local_overrides,
    resolve_machine_from_repo, validate_repo,
};

fn examples_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("examples")
}

#[test]
fn every_example_repo_passes_strict_validation() {
    let root = examples_root();
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&root)
        .expect("read examples/ directory")
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();

    assert!(
        dirs.len() >= 5,
        "expected at least 5 example repos under {}",
        root.display()
    );

    let opts = ValidationOptions {
        strict: true,
        local_vars: BTreeMap::new(),
    };

    for dir in &dirs {
        let report = validate_repo(dir, &opts);
        assert!(
            report.machines_checked > 0,
            "{}: expected at least one machine manifest",
            dir.display()
        );
        assert!(
            report.features_checked > 0,
            "{}: expected at least one feature manifest",
            dir.display()
        );
        assert!(
            report.issues.is_empty(),
            "{} failed strict validation with {} issues:\n{:#?}",
            dir.display(),
            report.issues.len(),
            report.issues
        );
    }
}

#[test]
fn example_local_toml_parses_cleanly() {
    let local_example = examples_root()
        .join("05-secrets-and-local-overrides")
        .join("local.toml.example");
    let overrides = load_local_overrides(&local_example).expect("parse local.toml.example");
    assert!(overrides.vars.contains_key("api_endpoint"));
    assert!(overrides.secrets.age_identity_file.is_some());
    assert!(overrides.secrets.age_passphrase_env.is_some());
}

#[test]
fn example_flows_resolve_as_documented() {
    let empty_vars = BTreeMap::new();

    // Example 01: Arch filters out Windows package managers; Windows filters out Arch ones.
    let ex01 = examples_root().join("01-minimal-cross-platform");
    let arch_facts = MachineFacts::for_validation(
        "desktop-arch",
        Some("linux"),
        Some("arch"),
        Some("x86_64"),
        vec![],
    );
    let arch_res = resolve_machine_from_repo(&ex01, "desktop-arch", Some(arch_facts), &empty_vars)
        .expect("resolve desktop-arch");
    let arch_providers: Vec<&str> = arch_res.resources.iter().map(|r| r.provider()).collect();
    assert!(arch_providers.contains(&"pacman"));
    assert!(arch_providers.contains(&"aur"));
    assert!(!arch_providers.contains(&"winget"));
    assert!(!arch_providers.contains(&"scoop"));
    assert!(!arch_providers.contains(&"choco"));

    let win_facts = MachineFacts::for_validation(
        "desktop-win",
        Some("windows"),
        Some("windows11"),
        Some("x86_64"),
        vec![],
    );
    let win_res = resolve_machine_from_repo(&ex01, "desktop-win", Some(win_facts), &empty_vars)
        .expect("resolve desktop-win");
    let win_providers: Vec<&str> = win_res.resources.iter().map(|r| r.provider()).collect();
    assert!(win_providers.contains(&"winget"));
    assert!(win_providers.contains(&"scoop-bucket"));
    assert!(win_providers.contains(&"scoop"));
    assert!(win_providers.contains(&"choco"));
    assert!(!win_providers.contains(&"pacman"));
    assert!(!win_providers.contains(&"aur"));

    // Example 02: distro_like inheritance, exact distro precedence, exclude, and overrides.
    let ex02 = examples_root().join("02-composition-and-scoping");
    let cachy_facts = MachineFacts::for_validation_with_distro_like(
        "laptop-cachyos",
        Some("linux"),
        Some("cachyos"),
        &["arch".to_string()],
        Some("x86_64"),
        vec![],
    );
    let cachy_res =
        resolve_machine_from_repo(&ex02, "laptop-cachyos", Some(cachy_facts), &empty_vars)
            .expect("resolve laptop-cachyos");
    assert_eq!(
        cachy_res.vars.get("profile_label").and_then(|v| v.as_str()),
        Some("cachyos")
    );
    assert!(
        !cachy_res
            .resources
            .iter()
            .any(|r| r.resource_id().as_str() == "pacman:nano"),
        "pacman:nano should be excluded on laptop-cachyos"
    );
    let cachy_aliases = cachy_res.resources.iter().find_map(|r| match r {
        DesiredResource::Dotfile(df) if df.target_normalized == ".config/shell/aliases.sh" => {
            Some(df.source_rel.as_str())
        }
        _ => None,
    });
    assert_eq!(cachy_aliases, Some("aliases-hyprland.sh"));

    let ubuntu_facts = MachineFacts::for_validation_with_distro_like(
        "server-ubuntu",
        Some("linux"),
        Some("ubuntu"),
        &["debian".to_string()],
        Some("aarch64"),
        vec![],
    );
    let ubuntu_res =
        resolve_machine_from_repo(&ex02, "server-ubuntu", Some(ubuntu_facts), &empty_vars)
            .expect("resolve server-ubuntu");
    assert_eq!(
        ubuntu_res.vars.get("arch_tag").and_then(|v| v.as_str()),
        Some("arm64")
    );
    let ubuntu_aliases = ubuntu_res.resources.iter().find_map(|r| match r {
        DesiredResource::Dotfile(df) if df.target_normalized == ".config/shell/aliases.sh" => {
            Some(df.source_rel.as_str())
        }
        _ => None,
    });
    assert_eq!(ubuntu_aliases, Some("aliases-ubuntu-server.sh"));
}
