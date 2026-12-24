use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

use age::armor::{ArmoredWriter, Format};
use age::secrecy::{ExposeSecret, SecretString};
use dmc_core::command::CommandOutput;
use dmc_core::test_support::FakeCommandRunner;
use dmc_core::{
    ApplyOutcome, DesiredDotfile, DesiredResource, DotfileMode, InspectState, MachineFacts,
    PlaceholderSecretResolver, Provider, ProviderContext, ResourceOrigin, SecretResolver,
    SecretsConfig,
};
use dmc_providers::{
    AgeDecryptor, CompositeSecretResolver, DotfileProvider, ProtonPassResolver, capture_dotfile,
};
use tempfile::TempDir;

fn encrypt_x25519(recipient: &age::x25519::Recipient, plaintext: &[u8], armored: bool) -> Vec<u8> {
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(recipient as &dyn age::Recipient))
            .expect("recipient encryptor");
    let mut out = Vec::new();
    if armored {
        let armor = ArmoredWriter::wrap_output(&mut out, Format::AsciiArmor).unwrap();
        let mut writer = encryptor.wrap_output(armor).unwrap();
        writer.write_all(plaintext).unwrap();
        let armor = writer.finish().unwrap();
        armor.finish().unwrap();
    } else {
        let mut writer = encryptor.wrap_output(&mut out).unwrap();
        writer.write_all(plaintext).unwrap();
        writer.finish().unwrap();
    }
    out
}

fn encrypt_passphrase(passphrase: &str, plaintext: &[u8]) -> Vec<u8> {
    let encryptor = age::Encryptor::with_user_passphrase(SecretString::from(passphrase.to_owned()));
    let mut out = Vec::new();
    let mut writer = encryptor.wrap_output(&mut out).unwrap();
    writer.write_all(plaintext).unwrap();
    writer.finish().unwrap();
    out
}

#[test]
fn proton_pass_resolver_caches_per_sync_and_redacts_errors() {
    let runner = Arc::new(FakeCommandRunner::new().with_binaries(["pass-cli"]));
    runner.stub_exact(
        "pass-cli item view pass://Dev/GitHub/token",
        CommandOutput::ok("ghp_super_secret_token  \r\n"),
    );

    let resolver = ProtonPassResolver::new(Arc::clone(&runner) as _);
    // First call invokes pass-cli and strips only trailing CRLF (preserving internal/trailing spaces).
    assert_eq!(
        resolver.resolve("pass://Dev/GitHub/token").unwrap(),
        "ghp_super_secret_token  "
    );
    // Second call hits in-memory cache without invoking pass-cli again.
    assert_eq!(
        resolver.resolve("pass://Dev/GitHub/token").unwrap(),
        "ghp_super_secret_token  "
    );
    assert_eq!(resolver.cached_len(), 1);
    assert_eq!(runner.recorded_lines().len(), 1);

    // Invalid URI rejected without calling subprocess.
    assert!(resolver.resolve("not-a-pass-uri").is_err());
    assert!(resolver.resolve("pass://Vault/OnlyTwo").is_err());
    assert_eq!(runner.recorded_lines().len(), 1);

    // Failing subprocess redacts any echoed secret from error message.
    runner.stub_exact(
        "pass-cli item view pass://Dev/Broken/secret",
        CommandOutput {
            status_code: 1,
            stdout: "LEAKED_VALUE".into(),
            stderr: "error near LEAKED_VALUE".into(),
        },
    );
    let err = resolver
        .resolve("pass://Dev/Broken/secret")
        .unwrap_err()
        .to_string();
    assert!(!err.contains("LEAKED_VALUE"));
    assert!(err.contains("[REDACTED]"));

    // Non-interactive health check uses `pass-cli info`.
    runner.stub_exact("pass-cli info", CommandOutput::ok("logged in"));
    let health = ProtonPassResolver::health_check(runner.as_ref());
    assert!(health.available);
}

#[test]
fn age_decryptor_supports_key_file_armor_passphrase_and_pass_ref() {
    let tmp = TempDir::new().unwrap();
    let identity = age::x25519::Identity::generate();
    let recipient = identity.to_public();
    let key_str = identity.to_string().expose_secret().to_string();

    let key_file = tmp.path().join("keys.txt");
    std::fs::write(&key_file, format!("# comment\n{key_str}\n")).unwrap();

    let secret_msg = b"api_key=TOP_SECRET_VALUE\n";
    let ct_bin = encrypt_x25519(&recipient, secret_msg, false);
    let ct_armored = encrypt_x25519(&recipient, secret_msg, true);

    // 1. Local X25519 key file (binary + ASCII-armored).
    let dec_file = AgeDecryptor::new(
        SecretsConfig {
            age_identity_file: Some(key_file.display().to_string()),
            ..Default::default()
        },
        tmp.path().to_path_buf(),
        Arc::new(PlaceholderSecretResolver),
    );
    assert_eq!(
        dec_file.decrypt("a.age", &ct_bin, None).unwrap(),
        secret_msg
    );
    assert_eq!(
        dec_file.decrypt("a.age", &ct_armored, None).unwrap(),
        secret_msg
    );

    // 2. X25519 identity resolved from Proton Pass `pass://` ref.
    let runner = Arc::new(FakeCommandRunner::new().with_binaries(["pass-cli"]));
    runner.stub_exact(
        "pass-cli item view pass://Vault/Age/identity",
        CommandOutput::ok(format!("{key_str}\n")),
    );
    let pass_resolver = Arc::new(ProtonPassResolver::new(Arc::clone(&runner) as _));
    let dec_pass_id = AgeDecryptor::new(
        SecretsConfig {
            age_identity_ref: Some("pass://Vault/Age/identity".into()),
            ..Default::default()
        },
        tmp.path().to_path_buf(),
        pass_resolver,
    );
    assert_eq!(
        dec_pass_id.decrypt("b.age", &ct_bin, None).unwrap(),
        secret_msg
    );
    assert_eq!(runner.recorded_lines().len(), 1);

    // 3. Passphrase via `pass://` ref.
    let ct_scrypt = encrypt_passphrase("correct-horse-battery-staple", secret_msg);
    let runner2 = Arc::new(FakeCommandRunner::new().with_binaries(["pass-cli"]));
    runner2.stub_exact(
        "pass-cli item view pass://Vault/Age/passphrase",
        CommandOutput::ok("correct-horse-battery-staple\n"),
    );
    let pass_resolver2 = Arc::new(ProtonPassResolver::new(Arc::clone(&runner2) as _));
    let dec_passphrase = AgeDecryptor::new(
        SecretsConfig {
            age_passphrase_ref: Some("pass://Vault/Age/passphrase".into()),
            ..Default::default()
        },
        tmp.path().to_path_buf(),
        pass_resolver2,
    );
    assert_eq!(
        dec_passphrase.decrypt("c.age", &ct_scrypt, None).unwrap(),
        secret_msg
    );
}

#[test]
fn dotfile_provider_decrypts_age_template_and_keeps_read_only_noninteractive() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();

    let identity = age::x25519::Identity::generate();
    let recipient = identity.to_public();
    let key_file = tmp.path().join("age.key");
    std::fs::write(&key_file, identity.to_string().expose_secret()).unwrap();

    let tmpl_plain = b"user={{ user }}\ntoken={{ secret(\"pass://Vault/App/Token\") }}\n";
    let ct = encrypt_x25519(&recipient, tmpl_plain, true);
    let src = repo.join("secret.conf.tmpl.age");
    std::fs::write(&src, &ct).unwrap();

    let df = DesiredDotfile {
        source_rel: "secret.conf.tmpl.age".into(),
        source_path: src.clone(),
        target_normalized: ".secret.conf".into(),
        mode: DotfileMode::Copy,
        is_template: true,
        encrypted: true,
        age_identity: None,
        override_existing: false,
        executable: None,
        origin: ResourceOrigin::Feature("base".into()),
    };
    assert!(capture_dotfile(&home, &df).is_err());

    let runner = Arc::new(FakeCommandRunner::new().with_binaries(["pass-cli"]));
    runner.stub_exact(
        "pass-cli item view pass://Vault/App/Token",
        CommandOutput::ok("LIVE_SECRET_TOKEN\n"),
    );
    let pass = Arc::new(ProtonPassResolver::new(Arc::clone(&runner) as _));
    let composite: Arc<dyn SecretResolver> = Arc::new(CompositeSecretResolver::new(
        pass,
        SecretsConfig {
            age_identity_file: Some(key_file.display().to_string()),
            ..Default::default()
        },
        home.clone(),
    ));

    let mut vars = BTreeMap::new();
    vars.insert("user".into(), toml::Value::String("alice".into()));
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let provider = DotfileProvider::default();
    let resource = DesiredResource::Dotfile(df);

    let sync_ctx = ProviderContext {
        repo_dir: &repo,
        home_dir: &home,
        state_dir: &state,
        facts: &facts,
        vars: &vars,
        aur_helper: "paru",
        runner: runner.as_ref(),
        secrets: composite,
        yes: true,
        dry_run: false,
        interactive: false,
        read_only: false,
    };

    let obs = provider.inspect(&sync_ctx, &resource, None).unwrap();
    let plan = provider.plan(&sync_ctx, &resource, None, &obs).unwrap();
    let entry = match provider.apply(&sync_ctx, &resource, &plan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected outcome: {other:?}"),
    };
    assert!(entry.contains_secrets);
    assert!(entry.base_snapshot_hash.is_none());
    let local_state_json = serde_json::to_string(&entry).unwrap();
    assert!(!local_state_json.contains("LIVE_SECRET_TOKEN"));
    assert_eq!(
        std::fs::read_to_string(home.join(".secret.conf")).unwrap(),
        "user=alice\ntoken=LIVE_SECRET_TOKEN\n"
    );

    // Read-only drift check MUST NOT invoke pass-cli or decrypt `.age`!
    let ro_runner = FakeCommandRunner::new();
    let ro_ctx = ProviderContext {
        repo_dir: &repo,
        home_dir: &home,
        state_dir: &state,
        facts: &facts,
        vars: &vars,
        aur_helper: "paru",
        runner: &ro_runner,
        secrets: Arc::new(PlaceholderSecretResolver),
        yes: false,
        dry_run: true,
        interactive: false,
        read_only: true,
    };
    let ro_obs = provider.inspect(&ro_ctx, &resource, Some(&entry)).unwrap();
    assert!(matches!(ro_obs, InspectState::PresentMatching { .. }));
    assert!(ro_runner.recorded_lines().is_empty());

    // Changing ciphertext causes read-only check to flag Drift without calling pass-cli.
    let ct2 = encrypt_x25519(&recipient, b"changed", true);
    std::fs::write(&src, ct2).unwrap();
    let ro_obs2 = provider.inspect(&ro_ctx, &resource, Some(&entry)).unwrap();
    assert!(matches!(ro_obs2, InspectState::PresentDrifted { .. }));
    assert!(ro_runner.recorded_lines().is_empty());
}
