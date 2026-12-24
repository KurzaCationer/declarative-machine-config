use std::collections::BTreeMap;
use std::sync::Arc;

use dmc_core::command::CommandOutput;
use dmc_core::model::{
    DesiredResource, DesiredToolchainItem, MachineFacts, ResourceOrigin, ToolchainProviderKind,
};
use dmc_core::test_support::FakeCommandRunner;
use dmc_core::{ApplyOutcome, InspectState, PlaceholderSecretResolver, Provider, ProviderContext};
use dmc_providers::{
    CargoProvider, EditorExtensionProvider, MiseProvider, NpmProvider, PnpmProvider,
    RustupComponentProvider, RustupTargetProvider, RustupToolchainProvider, UvProvider,
};
use tempfile::TempDir;

fn tc(provider: ToolchainProviderKind, id: &str, toolchain: Option<&str>) -> DesiredResource {
    DesiredResource::Toolchain(DesiredToolchainItem {
        provider,
        id: id.into(),
        toolchain: toolchain.map(str::to_string),
        origins: vec![ResourceOrigin::Feature("dev".into())],
    })
}

fn make_ctx<'a>(
    tmp: &'a TempDir,
    facts: &'a MachineFacts,
    vars: &'a BTreeMap<String, toml::Value>,
    runner: &'a FakeCommandRunner,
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
        yes: true,
        dry_run: false,
        interactive: false,
        read_only: false,
    }
}

#[test]
fn mise_inspects_json_installs_globally_and_prunes() {
    let tmp = TempDir::new().unwrap();
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let vars = BTreeMap::new();
    let runner = FakeCommandRunner::new().with_binaries(["mise"]);
    let provider = MiseProvider;
    let ctx = make_ctx(&tmp, &facts, &vars, &runner);

    let res = tc(ToolchainProviderKind::Mise, "node@22", None);
    runner.stub_exact(
        "mise ls --installed --json",
        CommandOutput::ok(r#"{"node":[{"version":"20.15.0","requested_version":"20"}]}"#),
    );
    assert_eq!(
        provider.inspect(&ctx, &res, None).unwrap(),
        InspectState::Absent
    );

    runner.stub_exact(
        "mise use --global --yes node@22",
        CommandOutput::ok("installed"),
    );
    let plan = provider
        .plan(&ctx, &res, None, &InspectState::Absent)
        .unwrap();
    let entry = match provider.apply(&ctx, &res, &plan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };

    runner.stub_exact(
        "mise ls --installed --json",
        CommandOutput::ok(r#"{"node":[{"version":"22.11.0","requested_version":"22"}]}"#),
    );
    assert!(matches!(
        provider.inspect(&ctx, &res, Some(&entry)).unwrap(),
        InspectState::PresentMatching { .. }
    ));

    runner.stub_exact("mise uninstall node@22", CommandOutput::ok(""));
    let _ = provider.prune(&ctx, &entry).unwrap();

    runner.stub_exact("mise upgrade --yes", CommandOutput::ok(""));
    assert!(provider.upgrade(&ctx).unwrap().is_some());
}

#[test]
fn rustup_and_cargo_providers_support_pinned_toolchains_and_exact_names() {
    let tmp = TempDir::new().unwrap();
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let vars = BTreeMap::new();
    let runner = FakeCommandRunner::new().with_binaries(["rustup", "cargo"]);
    let ctx = make_ctx(&tmp, &facts, &vars, &runner);

    // Rustup toolchain.
    let tc_p = RustupToolchainProvider;
    let tc_res = tc(ToolchainProviderKind::RustupToolchain, "nightly", None);
    runner.stub_exact(
        "rustup toolchain list",
        CommandOutput::ok("stable-x86_64-unknown-linux-gnu (default)\n"),
    );
    assert_eq!(
        tc_p.inspect(&ctx, &tc_res, None).unwrap(),
        InspectState::Absent
    );
    runner.stub_exact("rustup toolchain install nightly", CommandOutput::ok(""));
    let plan = tc_p
        .plan(&ctx, &tc_res, None, &InspectState::Absent)
        .unwrap();
    let entry = match tc_p.apply(&ctx, &tc_res, &plan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    runner.stub_exact("rustup toolchain uninstall nightly", CommandOutput::ok(""));
    let _ = tc_p.prune(&ctx, &entry).unwrap();

    // Rustup component pinned to nightly preserves --toolchain on prune.
    let comp_p = RustupComponentProvider;
    let comp_res = tc(
        ToolchainProviderKind::RustupComponent,
        "miri",
        Some("nightly"),
    );
    runner.stub_exact(
        "rustup component list --installed --toolchain nightly",
        CommandOutput::ok("rust-src\n"),
    );
    assert_eq!(
        comp_p.inspect(&ctx, &comp_res, None).unwrap(),
        InspectState::Absent
    );
    runner.stub_exact(
        "rustup component add miri --toolchain nightly",
        CommandOutput::ok(""),
    );
    let comp_plan = comp_p
        .plan(&ctx, &comp_res, None, &InspectState::Absent)
        .unwrap();
    let comp_entry = match comp_p.apply(&ctx, &comp_res, &comp_plan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    runner.stub_exact(
        "rustup component remove miri --toolchain nightly",
        CommandOutput::ok(""),
    );
    let _ = comp_p.prune(&ctx, &comp_entry).unwrap();

    // Rustup target.
    let tgt_p = RustupTargetProvider;
    let tgt_res = tc(
        ToolchainProviderKind::RustupTarget,
        "wasm32-unknown-unknown",
        None,
    );
    runner.stub_exact(
        "rustup target list --installed",
        CommandOutput::ok("x86_64-unknown-linux-gnu\nwasm32-unknown-unknown\n"),
    );
    assert!(matches!(
        tgt_p.inspect(&ctx, &tgt_res, None).unwrap(),
        InspectState::PresentPreExisting { .. }
    ));

    // Cargo install --list ignores indented binary lines.
    let cargo_p = CargoProvider;
    let cargo_res = tc(ToolchainProviderKind::Cargo, "bat", None);
    runner.stub_exact(
        "cargo install --list",
        CommandOutput::ok("ripgrep v14.1.0:\n    bat\n"),
    );
    assert_eq!(
        cargo_p.inspect(&ctx, &cargo_res, None).unwrap(),
        InspectState::Absent
    );
    runner.stub_exact("cargo install bat", CommandOutput::ok(""));
    let cplan = cargo_p
        .plan(&ctx, &cargo_res, None, &InspectState::Absent)
        .unwrap();
    let centry = match cargo_p.apply(&ctx, &cargo_res, &cplan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    runner.stub_exact("cargo uninstall bat", CommandOutput::ok(""));
    let _ = cargo_p.prune(&ctx, &centry).unwrap();
}

#[test]
fn uv_npm_pnpm_and_editor_extensions_match_and_prune_accurately() {
    let tmp = TempDir::new().unwrap();
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let vars = BTreeMap::new();
    let runner =
        FakeCommandRunner::new().with_binaries(["uv", "npm", "pnpm", "code", "codium", "cursor"]);
    let ctx = make_ctx(&tmp, &facts, &vars, &runner);

    // uv PEP 503 normalization.
    let uv_p = UvProvider;
    let uv_res = tc(ToolchainProviderKind::Uv, "my_tool", None);
    runner.stub_exact(
        "uv tool list",
        CommandOutput::ok("my-tool v1.2.3\n- my-tool\n"),
    );
    assert!(matches!(
        uv_p.inspect(&ctx, &uv_res, None).unwrap(),
        InspectState::PresentPreExisting { .. }
    ));

    // npm scoped package name stripping version on prune.
    let npm_p = NpmProvider;
    let npm_res = tc(ToolchainProviderKind::Npm, "@types/node@22.0.0", None);
    runner.stub_exact(
        "npm list -g --depth=0 --json",
        CommandOutput::ok(r#"{"dependencies":{"typescript":{"version":"5.7.0"}}}"#),
    );
    assert_eq!(
        npm_p.inspect(&ctx, &npm_res, None).unwrap(),
        InspectState::Absent
    );
    runner.stub_exact("npm install -g @types/node@22.0.0", CommandOutput::ok(""));
    let nplan = npm_p
        .plan(&ctx, &npm_res, None, &InspectState::Absent)
        .unwrap();
    let nentry = match npm_p.apply(&ctx, &npm_res, &nplan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    runner.stub_exact("npm uninstall -g @types/node", CommandOutput::ok(""));
    let _ = npm_p.prune(&ctx, &nentry).unwrap();

    // pnpm array JSON parsing.
    let pnpm_p = PnpmProvider;
    let pnpm_res = tc(ToolchainProviderKind::Pnpm, "prettier", None);
    runner.stub_exact(
        "pnpm list -g --json",
        CommandOutput::ok(r#"[{"path":"/home/u/.local/share/pnpm/global/5","dependencies":{"prettier":{"version":"3.4.0"}}}]"#),
    );
    assert!(matches!(
        pnpm_p.inspect(&ctx, &pnpm_res, None).unwrap(),
        InspectState::PresentPreExisting { .. }
    ));

    // VS Code-family extensions (case-insensitive match).
    for (prov, kind, bin) in [
        (
            EditorExtensionProvider::vscode(),
            ToolchainProviderKind::Vscode,
            "code",
        ),
        (
            EditorExtensionProvider::vscodium(),
            ToolchainProviderKind::Vscodium,
            "codium",
        ),
        (
            EditorExtensionProvider::cursor(),
            ToolchainProviderKind::Cursor,
            "cursor",
        ),
    ] {
        let ext_res = tc(kind, "Rust-Lang.Rust-Analyzer", None);
        runner.stub_exact(
            format!("{bin} --list-extensions"),
            CommandOutput::ok("rust-lang.rust-analyzer\n"),
        );
        assert!(matches!(
            prov.inspect(&ctx, &ext_res, None).unwrap(),
            InspectState::PresentPreExisting { .. }
        ));
        runner.stub_exact(
            format!("{bin} --install-extension Rust-Lang.Rust-Analyzer"),
            CommandOutput::ok(""),
        );
        let eplan = prov
            .plan(&ctx, &ext_res, None, &InspectState::Absent)
            .unwrap();
        let eentry = match prov.apply(&ctx, &ext_res, &eplan, None).unwrap() {
            ApplyOutcome::Changed { entry: Some(e), .. } => e,
            other => panic!("unexpected: {other:?}"),
        };
        runner.stub_exact(
            format!("{bin} --uninstall-extension Rust-Lang.Rust-Analyzer"),
            CommandOutput::ok(""),
        );
        let _ = prov.prune(&ctx, &eentry).unwrap();
    }
}
