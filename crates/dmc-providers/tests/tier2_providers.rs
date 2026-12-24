use std::collections::BTreeMap;
use std::sync::Arc;

use dmc_core::command::CommandOutput;
use dmc_core::model::{
    DesiredPackage, DesiredResource, MachineFacts, PackageProviderKind, Provenance, ResourceOrigin,
};
use dmc_core::test_support::FakeCommandRunner;
use dmc_core::{
    ApplyOutcome, InspectState, PlaceholderSecretResolver, PlannedActionKind, Provider,
    ProviderContext,
};
use dmc_providers::{
    AptProvider, BrewProvider, DnfProvider, FlatpakProvider, default_provider_registry,
};
use tempfile::TempDir;

fn pkg(provider: PackageProviderKind, id: &str) -> DesiredResource {
    DesiredResource::Package(DesiredPackage {
        provider,
        id: id.into(),
        interactive: false,
        origins: vec![ResourceOrigin::Feature("base".into())],
    })
}

fn make_ctx<'a>(
    tmp: &'a TempDir,
    facts: &'a MachineFacts,
    vars: &'a BTreeMap<String, toml::Value>,
    runner: &'a FakeCommandRunner,
    yes: bool,
) -> ProviderContext<'a> {
    ProviderContext {
        repo_dir: tmp.path(),
        home_dir: tmp.path(),
        state_dir: tmp.path(),
        facts,
        vars,
        aur_helper: "paru",
        runner,
        secrets: Arc::new(PlaceholderSecretResolver),
        yes,
        dry_run: false,
        interactive: false,
        read_only: false,
    }
}

#[test]
fn apt_exact_dpkg_status_index_refresh_elevation_and_upgrade() {
    let tmp = TempDir::new().unwrap();
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("ubuntu"), Some("x86_64"), vec![]);
    let vars = BTreeMap::new();
    let runner = FakeCommandRunner::new().with_binaries(["apt-get", "dpkg-query"]);
    let provider = AptProvider;
    let res = pkg(PackageProviderKind::Apt, "ripgrep");
    let ctx = make_ctx(&tmp, &facts, &vars, &runner, true);

    assert!(provider.requires_elevation(&PlannedActionKind::Create, &res));

    // Removed-config-only package MUST NOT count as installed.
    runner.stub_exact(
        "dpkg-query -W -f=${Status} ripgrep",
        CommandOutput::ok("deinstall ok config-files"),
    );
    assert_eq!(
        provider.inspect(&ctx, &res, None).unwrap(),
        InspectState::Absent
    );

    // Missing index triggers `apt-get update` then retries install.
    runner.stub_exact(
        "apt-get install -y ripgrep",
        CommandOutput::fail(100, "E: Unable to locate package ripgrep"),
    );
    runner.stub_exact("apt-get update", CommandOutput::ok(""));
    runner.stub_exact("apt-get install -y ripgrep", CommandOutput::ok(""));
    let plan = provider
        .plan(&ctx, &res, None, &InspectState::Absent)
        .unwrap();
    assert!(plan.elevated);
    let out = provider.apply(&ctx, &res, &plan, None).unwrap();
    let entry = match out {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(entry.provenance, Provenance::Installed);

    // Prune and upgrade run elevated.
    assert!(provider.prune_requires_elevation(&entry));
    runner.stub_exact("apt-get remove -y ripgrep", CommandOutput::ok(""));
    let _ = provider.prune(&ctx, &entry).unwrap();

    runner.stub_exact("apt-get update", CommandOutput::ok(""));
    runner.stub_exact("apt-get upgrade -y", CommandOutput::ok(""));
    assert!(provider.upgrade(&ctx).unwrap().is_some());

    assert_eq!(
        runner.recorded_lines(),
        vec![
            "dpkg-query -W -f=${Status} ripgrep",
            "apt-get install -y ripgrep",
            "apt-get update",
            "apt-get install -y ripgrep",
            "apt-get remove -y ripgrep",
            "apt-get update",
            "apt-get upgrade -y",
        ]
    );
    assert!(runner.recorded().iter().skip(1).all(|spec| spec.elevated));
}

#[test]
fn dnf_rpm_inspect_elevation_prune_and_upgrade() {
    let tmp = TempDir::new().unwrap();
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("fedora"), Some("x86_64"), vec![]);
    let vars = BTreeMap::new();
    let runner = FakeCommandRunner::new().with_binaries(["dnf", "rpm"]);
    let provider = DnfProvider;
    let res = pkg(PackageProviderKind::Dnf, "fd-find");
    let ctx = make_ctx(&tmp, &facts, &vars, &runner, true);

    assert!(provider.requires_elevation(&PlannedActionKind::Create, &res));
    runner.stub_exact("rpm -q fd-find", CommandOutput::fail(1, "not installed"));
    let obs = provider.inspect(&ctx, &res, None).unwrap();
    assert_eq!(obs, InspectState::Absent);

    runner.stub_exact("dnf install -y fd-find", CommandOutput::ok(""));
    let plan = provider.plan(&ctx, &res, None, &obs).unwrap();
    assert!(plan.elevated);
    let out = provider.apply(&ctx, &res, &plan, None).unwrap();
    let entry = match out {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(provider.prune_requires_elevation(&entry));
    runner.stub_exact("dnf remove -y fd-find", CommandOutput::ok(""));
    let _ = provider.prune(&ctx, &entry).unwrap();

    runner.stub_exact("dnf upgrade -y", CommandOutput::ok(""));
    assert!(provider.upgrade(&ctx).unwrap().is_some());

    // Pre-existing check
    runner.stub_exact("rpm -q fd-find", CommandOutput::ok("fd-find-10.0-1.fc41"));
    assert!(matches!(
        provider.inspect(&ctx, &res, None).unwrap(),
        InspectState::PresentPreExisting { .. }
    ));

    assert!(
        runner
            .recorded()
            .iter()
            .filter(|s| s.program == "dnf")
            .all(|s| s.elevated)
    );
}

#[test]
fn flatpak_runs_unprivileged_in_user_scope() {
    let tmp = TempDir::new().unwrap();
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let vars = BTreeMap::new();
    let runner = FakeCommandRunner::new().with_binaries(["flatpak"]);
    let provider = FlatpakProvider;
    let res = pkg(PackageProviderKind::Flatpak, "org.mozilla.firefox");
    let ctx = make_ctx(&tmp, &facts, &vars, &runner, true);

    assert!(!provider.requires_elevation(&PlannedActionKind::Create, &res));
    runner.stub_exact(
        "flatpak info --user org.mozilla.firefox",
        CommandOutput::fail(1, "not installed"),
    );
    let obs = provider.inspect(&ctx, &res, None).unwrap();
    assert_eq!(obs, InspectState::Absent);

    runner.stub_exact(
        "flatpak install --user -y org.mozilla.firefox",
        CommandOutput::ok(""),
    );
    let plan = provider.plan(&ctx, &res, None, &obs).unwrap();
    assert!(!plan.elevated);
    let out = provider.apply(&ctx, &res, &plan, None).unwrap();
    let entry = match out {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(!provider.prune_requires_elevation(&entry));
    runner.stub_exact(
        "flatpak uninstall --user -y org.mozilla.firefox",
        CommandOutput::ok(""),
    );
    let _ = provider.prune(&ctx, &entry).unwrap();

    runner.stub_exact("flatpak update --user -y", CommandOutput::ok(""));
    assert!(provider.upgrade(&ctx).unwrap().is_some());

    assert!(runner.recorded().iter().all(|s| !s.elevated));
}

#[test]
fn brew_runs_unprivileged_and_matches_exact_formula_name() {
    let tmp = TempDir::new().unwrap();
    let facts =
        MachineFacts::for_validation("m1", Some("macos"), Some("macos"), Some("aarch64"), vec![]);
    let vars = BTreeMap::new();
    let runner = FakeCommandRunner::new().with_binaries(["brew"]);
    let provider = BrewProvider;
    let res = pkg(PackageProviderKind::Brew, "git");
    let ctx = make_ctx(&tmp, &facts, &vars, &runner, true);

    assert!(!provider.requires_elevation(&PlannedActionKind::Create, &res));

    // Must not falsely match `git-delta` as `git`.
    runner.stub_exact(
        "brew list --versions git",
        CommandOutput::ok("git-delta 0.18.2\n"),
    );
    assert_eq!(
        provider.inspect(&ctx, &res, None).unwrap(),
        InspectState::Absent
    );

    runner.stub_exact("brew install git", CommandOutput::ok(""));
    let plan = provider
        .plan(&ctx, &res, None, &InspectState::Absent)
        .unwrap();
    let out = provider.apply(&ctx, &res, &plan, None).unwrap();
    let entry = match out {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(entry.provider, "brew");
    assert_eq!(entry.id, "git");
    assert_eq!(entry.provenance, Provenance::Installed);
    runner.stub_exact("brew uninstall git", CommandOutput::ok(""));
    let _ = provider.prune(&ctx, &entry).unwrap();

    runner.stub_exact("brew update", CommandOutput::ok(""));
    runner.stub_exact("brew upgrade", CommandOutput::ok(""));
    assert!(provider.upgrade(&ctx).unwrap().is_some());

    assert!(runner.recorded().iter().all(|s| !s.elevated));
}

#[test]
fn tier2_providers_are_registered_and_resolved_from_manifest() {
    let registry = default_provider_registry(None, None);
    for key in ["apt", "dnf", "flatpak", "brew"] {
        assert!(registry.contains_key(key), "missing provider '{key}'");
    }

    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("machines")).unwrap();
    std::fs::create_dir_all(tmp.path().join("features")).unwrap();
    std::fs::write(
        tmp.path().join("features/tier2.toml"),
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
        tmp.path().join("machines/ubuntu.toml"),
        "id = \"ubuntu\"\nos = \"linux\"\ndistro = \"ubuntu\"\narch = \"x86_64\"\nfeatures = [\"tier2\"]\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("machines/fedora.toml"),
        "id = \"fedora\"\nos = \"linux\"\ndistro = \"fedora\"\narch = \"x86_64\"\nfeatures = [\"tier2\"]\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("machines/mac.toml"),
        "id = \"mac\"\nos = \"macos\"\ndistro = \"macos\"\narch = \"aarch64\"\nfeatures = [\"tier2\"]\n",
    )
    .unwrap();

    let ubuntu =
        dmc_core::resolve_machine_from_repo(tmp.path(), "ubuntu", None, &BTreeMap::new()).unwrap();
    let ubuntu_ids: Vec<String> = ubuntu
        .resources
        .iter()
        .map(|r| r.resource_id().to_string())
        .collect();
    assert!(ubuntu_ids.contains(&"apt:ripgrep".to_string()));
    assert!(ubuntu_ids.contains(&"flatpak:org.mozilla.firefox".to_string()));
    assert!(!ubuntu_ids.contains(&"dnf:fd-find".to_string()));
    assert!(!ubuntu_ids.contains(&"brew:jq".to_string()));

    let fedora =
        dmc_core::resolve_machine_from_repo(tmp.path(), "fedora", None, &BTreeMap::new()).unwrap();
    let fedora_ids: Vec<String> = fedora
        .resources
        .iter()
        .map(|r| r.resource_id().to_string())
        .collect();
    assert!(fedora_ids.contains(&"dnf:fd-find".to_string()));
    assert!(fedora_ids.contains(&"flatpak:org.mozilla.firefox".to_string()));
    assert!(!fedora_ids.contains(&"apt:ripgrep".to_string()));
    assert!(!fedora_ids.contains(&"brew:jq".to_string()));

    let mac =
        dmc_core::resolve_machine_from_repo(tmp.path(), "mac", None, &BTreeMap::new()).unwrap();
    let mac_ids: Vec<String> = mac
        .resources
        .iter()
        .map(|r| r.resource_id().to_string())
        .collect();
    assert!(mac_ids.contains(&"brew:jq".to_string()));
    assert!(!mac_ids.contains(&"apt:ripgrep".to_string()));
    assert!(!mac_ids.contains(&"dnf:fd-find".to_string()));
    assert!(!mac_ids.contains(&"flatpak:org.mozilla.firefox".to_string()));
}
