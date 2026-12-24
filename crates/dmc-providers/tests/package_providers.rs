use std::collections::BTreeMap;
use std::sync::Arc;

use dmc_core::command::CommandOutput;
use dmc_core::model::{
    DesiredPackage, DesiredResource, DesiredScoopBucket, MachineFacts, PackageProviderKind,
    Provenance, ResourceOrigin,
};
use dmc_core::test_support::FakeCommandRunner;
use dmc_core::{
    ApplyOutcome, InspectState, LocalStateEntry, PlaceholderSecretResolver, PlannedActionKind,
    Provider, ProviderContext,
};
use dmc_providers::{
    AurProvider, BootstrapPrompter, ChocoProvider, PacmanProvider, ScoopBucketProvider,
    ScoopProvider, WingetProvider,
};
use tempfile::TempDir;

struct FixedBootstrap(bool);
impl BootstrapPrompter for FixedBootstrap {
    fn confirm_bootstrap(&self, _tool: &str, _command_preview: &str) -> dmc_core::Result<bool> {
        Ok(self.0)
    }
}

fn pkg(provider: PackageProviderKind, id: &str, interactive: bool) -> DesiredResource {
    DesiredResource::Package(DesiredPackage {
        provider,
        id: id.into(),
        interactive,
        origins: vec![ResourceOrigin::Feature("base".into())],
    })
}

fn make_ctx<'a>(
    tmp: &'a TempDir,
    facts: &'a MachineFacts,
    vars: &'a BTreeMap<String, toml::Value>,
    runner: &'a FakeCommandRunner,
    yes: bool,
    interactive: bool,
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
        interactive,
        read_only: false,
    }
}

#[test]
fn pacman_avoids_partial_upgrades_and_prunes_with_rs_only() {
    let tmp = TempDir::new().unwrap();
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let vars = BTreeMap::new();
    let runner = FakeCommandRunner::new().with_binaries(["pacman"]);
    let provider = PacmanProvider;
    let res = pkg(PackageProviderKind::Pacman, "ripgrep", false);
    let ctx = make_ctx(&tmp, &facts, &vars, &runner, true, false);

    // Not installed -> first install fails with stale DB 404 -> MUST run full -Syu, never -Sy <pkg>.
    runner.stub_exact("pacman -Q ripgrep", CommandOutput::fail(1, "not found"));
    runner.stub_exact(
        "pacman -S --needed --noconfirm ripgrep",
        CommandOutput::fail(1, "error: failed retrieving file 'extra.db' : 404"),
    );
    runner.stub_exact("pacman -Syu --noconfirm", CommandOutput::ok(""));
    runner.stub_exact(
        "pacman -S --needed --noconfirm ripgrep",
        CommandOutput::ok(""),
    );

    let obs = provider.inspect(&ctx, &res, None).unwrap();
    assert_eq!(obs, InspectState::Absent);
    let plan = provider.plan(&ctx, &res, None, &obs).unwrap();
    assert!(plan.elevated);
    let out = provider.apply(&ctx, &res, &plan, None).unwrap();
    let entry = match out {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(entry.provenance, Provenance::Installed);

    // Prune MUST use -Rs, never -Rsc.
    runner.stub_exact("pacman -Rs --noconfirm ripgrep", CommandOutput::ok(""));
    let _ = provider.prune(&ctx, &entry).unwrap();

    let lines = runner.recorded_lines();
    assert_eq!(
        lines,
        vec![
            "pacman -Q ripgrep",
            "pacman -S --needed --noconfirm ripgrep",
            "pacman -Syu --noconfirm",
            "pacman -S --needed --noconfirm ripgrep",
            "pacman -Rs --noconfirm ripgrep",
        ]
    );
    assert!(!lines.iter().any(|l| l.contains("-Sy ")));
    assert!(!lines.iter().any(|l| l.contains("-Rsc")));
}

#[test]
fn aur_runs_unprivileged_interactive_by_default_and_respects_declined_bootstrap() {
    let tmp = TempDir::new().unwrap();
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let vars = BTreeMap::new();
    let runner = FakeCommandRunner::new().with_binaries(["pacman"]);
    let provider = AurProvider::new(Arc::new(FixedBootstrap(false)));
    let res = pkg(PackageProviderKind::Aur, "spotify", false);
    let ctx = make_ctx(&tmp, &facts, &vars, &runner, false, true);

    assert!(!provider.requires_elevation(&PlannedActionKind::Create, &res));
    runner.stub_exact("pacman -Q spotify", CommandOutput::fail(1, ""));
    let obs = provider.inspect(&ctx, &res, None).unwrap();
    let plan = provider.plan(&ctx, &res, None, &obs).unwrap();
    // Missing paru + declined bootstrap -> clear error.
    let err = provider.apply(&ctx, &res, &plan, None).unwrap_err();
    assert!(err.to_string().contains("bootstrap of 'paru' was declined"));

    // Once paru is installed, build runs interactively without --noconfirm when yes = false.
    runner.set_available("paru", true);
    runner.stub_exact("paru -S --needed spotify", CommandOutput::ok(""));
    let _ = provider.apply(&ctx, &res, &plan, None).unwrap();
    let spec = runner.recorded().pop().unwrap();
    assert!(spec.interactive);
    assert!(!spec.elevated);
    assert!(!spec.args.contains(&"--noconfirm".to_string()));
}

#[test]
fn winget_matches_exact_id_and_honors_interactive_flag() {
    let tmp = TempDir::new().unwrap();
    let facts = MachineFacts::for_validation(
        "m1",
        Some("windows"),
        Some("windows11"),
        Some("x86_64"),
        vec![],
    );
    let vars = BTreeMap::new();
    let runner = FakeCommandRunner::new().with_binaries(["winget"]);
    let provider = WingetProvider;
    let ctx = make_ctx(&tmp, &facts, &vars, &runner, true, true);

    // Partial match must NOT count as installed.
    runner.stub_exact(
        "winget list --exact --id Git.Git --accept-source-agreements",
        CommandOutput::ok("GitHub CLI  GitHub.cli  2.50.0  winget\n"),
    );
    let git_res = pkg(PackageProviderKind::Winget, "Git.Git", false);
    assert_eq!(
        provider.inspect(&ctx, &git_res, None).unwrap(),
        InspectState::Absent
    );

    // Silent install by default.
    runner.stub_exact(
        "winget install --exact --id Git.Git --accept-package-agreements --accept-source-agreements --silent",
        CommandOutput::ok(""),
    );
    let plan = provider
        .plan(&ctx, &git_res, None, &InspectState::Absent)
        .unwrap();
    let _ = provider.apply(&ctx, &git_res, &plan, None).unwrap();

    // Opt-in interactive = true omits --silent.
    let steam_res = pkg(PackageProviderKind::Winget, "Valve.Steam", true);
    runner.stub_exact(
        "winget install --exact --id Valve.Steam --accept-package-agreements --accept-source-agreements",
        CommandOutput::ok(""),
    );
    let plan_steam = provider
        .plan(&ctx, &steam_res, None, &InspectState::Absent)
        .unwrap();
    let _ = provider.apply(&ctx, &steam_res, &plan_steam, None).unwrap();
    let last_spec = runner.recorded().pop().unwrap();
    assert!(last_spec.interactive);
    assert!(!last_spec.args.contains(&"--silent".to_string()));
}

#[test]
fn scoop_buckets_apps_and_choco_exact_matching_and_elevation() {
    let tmp = TempDir::new().unwrap();
    let facts = MachineFacts::for_validation(
        "m1",
        Some("windows"),
        Some("windows11"),
        Some("x86_64"),
        vec![],
    );
    let vars = BTreeMap::new();
    let runner = FakeCommandRunner::new().with_binaries(["scoop", "choco"]);
    let ctx = make_ctx(&tmp, &facts, &vars, &runner, true, false);

    let bucket_provider = ScoopBucketProvider;
    let bucket_res = DesiredResource::ScoopBucket(DesiredScoopBucket {
        name: "extras".into(),
        url: None,
        origins: vec![ResourceOrigin::Feature("win".into())],
    });
    runner.stub_exact(
        "scoop bucket list",
        CommandOutput::ok("Name  Source  Updated\n----  ------  -------\nmain  https://github.com/ScoopInstaller/Main  2026-01-01\n"),
    );
    assert_eq!(
        bucket_provider.inspect(&ctx, &bucket_res, None).unwrap(),
        InspectState::Absent
    );
    runner.stub_exact("scoop bucket add extras", CommandOutput::ok(""));
    let bp = bucket_provider
        .plan(&ctx, &bucket_res, None, &InspectState::Absent)
        .unwrap();
    assert!(!bp.elevated);
    let _ = bucket_provider.apply(&ctx, &bucket_res, &bp, None).unwrap();

    let scoop_provider = ScoopProvider;
    let scoop_res = pkg(PackageProviderKind::Scoop, "git", false);
    runner.stub_exact(
        "scoop list",
        CommandOutput::ok("Installed apps:\nName     Version  Source\n----     -------  ------\ngit-lfs  3.5.1    main\n"),
    );
    // Must not falsely match `git-lfs` as `git`.
    assert_eq!(
        scoop_provider.inspect(&ctx, &scoop_res, None).unwrap(),
        InspectState::Absent
    );

    let choco_provider = ChocoProvider;
    let choco_res = pkg(PackageProviderKind::Choco, "7zip", false);
    assert!(choco_provider.requires_elevation(&PlannedActionKind::Create, &choco_res));
    runner.stub_exact(
        "choco list --exact 7zip --limit-output",
        CommandOutput::ok("7zip|24.09\n"),
    );
    assert!(matches!(
        choco_provider.inspect(&ctx, &choco_res, None).unwrap(),
        InspectState::PresentPreExisting { .. }
    ));
    let choco_entry = LocalStateEntry::new("choco", "7zip", Provenance::Installed);
    assert!(choco_provider.prune_requires_elevation(&choco_entry));
    runner.stub_exact("choco uninstall 7zip -y", CommandOutput::ok(""));
    let _ = choco_provider.prune(&ctx, &choco_entry).unwrap();

    // Missing scoop/choco must fail neutrally without auto-bootstrapping or invoking PowerShell.
    let empty_runner = FakeCommandRunner::new();
    let empty_ctx = make_ctx(&tmp, &facts, &vars, &empty_runner, true, false);
    let sp_plan = scoop_provider
        .plan(&empty_ctx, &scoop_res, None, &InspectState::Absent)
        .unwrap();
    let sp_err = scoop_provider
        .apply(&empty_ctx, &scoop_res, &sp_plan, None)
        .unwrap_err();
    assert!(
        sp_err
            .to_string()
            .contains("scoop is declared in your config but not installed on PATH")
    );
    let bp_plan = bucket_provider
        .plan(&empty_ctx, &bucket_res, None, &InspectState::Absent)
        .unwrap();
    let bp_err = bucket_provider
        .apply(&empty_ctx, &bucket_res, &bp_plan, None)
        .unwrap_err();
    assert!(
        bp_err
            .to_string()
            .contains("scoop is declared in your config but not installed on PATH")
    );
    let cp_plan = choco_provider
        .plan(&empty_ctx, &choco_res, None, &InspectState::Absent)
        .unwrap();
    let cp_err = choco_provider
        .apply(&empty_ctx, &choco_res, &cp_plan, None)
        .unwrap_err();
    assert!(
        cp_err
            .to_string()
            .contains("choco is declared in your config but not installed on PATH")
    );
    assert!(empty_runner.recorded().is_empty());
}
