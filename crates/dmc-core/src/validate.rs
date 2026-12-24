use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use minijinja::{Environment, UndefinedBehavior, Value};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::manifest::{
    FeatureManifest, OsSettingsConfig, PackagesConfig, RegistryValueType, SecretsConfig,
};
use crate::model::{
    DesiredResource, MachineFacts, PackageProviderKind, ResourceId, distro_family_tokens,
    normalize_os, parse_octal_mode,
};
use crate::resolver::{check_feature_graph, load_repo_manifests, resolve_machine};
use crate::secrets::{
    PlaceholderSecretResolver, RecordingSecretResolver, SecretResolver, validate_pass_uri,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    pub severity: ValidationSeverity,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ValidationOptions {
    pub strict: bool,
    pub local_vars: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationReport {
    pub machines_checked: usize,
    pub features_checked: usize,
    pub issues: Vec<ValidationIssue>,
}

impl ValidationReport {
    pub fn error_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == ValidationSeverity::Error)
            .count()
    }

    pub fn warning_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|i| i.severity == ValidationSeverity::Warning)
            .count()
    }

    pub fn is_ok(&self) -> bool {
        self.error_count() == 0
    }
}

/// Render a MiniJinja template using strict undefined checking and the injected `SecretResolver`.
///
/// Returns `(rendered_output, secret_uris_referenced)`.
pub fn render_template(
    source_name: &str,
    template_source: &str,
    vars: &BTreeMap<String, toml::Value>,
    secrets: Arc<dyn SecretResolver>,
) -> Result<(String, Vec<String>)> {
    let recorder = RecordingSecretResolver::new(secrets);
    let recorder_for_fn = recorder.clone();
    let mut env = Environment::new();
    env.set_keep_trailing_newline(true);
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    env.add_function(
        "secret",
        move |uri: String| -> std::result::Result<String, minijinja::Error> {
            recorder_for_fn.resolve(&uri).map_err(|e| {
                minijinja::Error::new(minijinja::ErrorKind::InvalidOperation, e.to_string())
            })
        },
    );

    env.add_template(source_name, template_source)
        .map_err(|e| CoreError::Template {
            source_path: source_name.into(),
            message: e.to_string(),
        })?;
    let tmpl = env
        .get_template(source_name)
        .map_err(|e| CoreError::Template {
            source_path: source_name.into(),
            message: e.to_string(),
        })?;

    let json_vars = serde_json::to_value(vars)?;
    let ctx = Value::from_serialize(&json_vars);
    let rendered = tmpl.render(ctx).map_err(|e| CoreError::Template {
        source_path: source_name.into(),
        message: e.to_string(),
    })?;

    Ok((rendered, recorder.recorded_uris()))
}

fn validate_secrets_config(
    cfg: &SecretsConfig,
    context_label: &str,
    machine_id: Option<&str>,
    issues: &mut Vec<ValidationIssue>,
) {
    let checks = [
        ("age_identity_file", cfg.age_identity_file.as_deref()),
        ("age_ssh_key", cfg.age_ssh_key.as_deref()),
        ("age_identity_ref", cfg.age_identity_ref.as_deref()),
        ("age_passphrase_ref", cfg.age_passphrase_ref.as_deref()),
        ("age_passphrase_env", cfg.age_passphrase_env.as_deref()),
    ];
    for (field, val) in checks {
        let Some(v) = val else { continue };
        if v.contains("AGE-SECRET-KEY-") {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "plaintext_secret_in_manifest".to_string(),
                message: format!(
                    "{context_label}: secrets.{field} appears to contain a raw age private key; use a file path or pass:// reference instead"
                ),
                machine_id: machine_id.map(str::to_string),
                resource_id: None,
            });
        }
        if matches!(field, "age_identity_ref" | "age_passphrase_ref")
            && let Err(err) = validate_pass_uri(v)
        {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "invalid_secret_ref".to_string(),
                message: format!("{context_label}: secrets.{field}: {err}"),
                machine_id: machine_id.map(str::to_string),
                resource_id: None,
            });
        }
    }
}

fn validate_aur_helper(
    helper: Option<&str>,
    context_label: &str,
    machine_id: Option<&str>,
    issues: &mut Vec<ValidationIssue>,
) {
    if let Some(h) = helper
        && h != "paru"
        && h != "yay"
    {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            code: "invalid_aur_helper".to_string(),
            message: format!(
                "{context_label}: unsupported aur_helper '{h}' (expected 'paru' or 'yay')"
            ),
            machine_id: machine_id.map(str::to_string),
            resource_id: None,
        });
    }
}

/// Check for platform-bound providers declared directly inside a Machine manifest that cannot run on it.
fn validate_machine_providers_for_facts(
    packages: &PackagesConfig,
    os_settings: &OsSettingsConfig,
    facts: &MachineFacts,
    context_label: &str,
    machine_id: &str,
    issues: &mut Vec<ValidationIssue>,
) {
    let mut push_err = |provider: &str, requires: &str| {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            code: "incompatible_machine_provider".to_string(),
            message: format!(
                "{context_label}: provider '{provider}' requires {requires}, which is impossible on machine '{machine_id}' ({}/{})",
                facts.os, facts.distro
            ),
            machine_id: Some(machine_id.to_string()),
            resource_id: None,
        });
    };

    let pkg_checks: &[(PackageProviderKind, bool)] = &[
        (PackageProviderKind::Pacman, !packages.pacman.is_empty()),
        (PackageProviderKind::Aur, !packages.aur.is_empty()),
        (PackageProviderKind::Apt, !packages.apt.is_empty()),
        (PackageProviderKind::Dnf, !packages.dnf.is_empty()),
        (PackageProviderKind::Flatpak, !packages.flatpak.is_empty()),
        (PackageProviderKind::Winget, !packages.winget.is_empty()),
        (PackageProviderKind::Scoop, !packages.scoop.is_empty()),
        (PackageProviderKind::Choco, !packages.choco.is_empty()),
        (PackageProviderKind::Brew, !packages.brew.is_empty()),
    ];
    for &(kind, declared) in pkg_checks {
        if declared && !kind.is_supported_on(facts) {
            push_err(kind.as_str(), kind.platform_requirement_label());
        }
    }
    if packages.aur_helper.is_some() && !facts.is_arch_family() {
        push_err("aur_helper", "Arch-family Linux");
    }
    if !packages.scoop_buckets.is_empty() && facts.os != "windows" {
        push_err("scoop_buckets", "Windows");
    }
    if !os_settings.registry.is_empty() && facts.os != "windows" {
        push_err("os_settings.registry", "Windows");
    }
    if !os_settings.systemd.is_empty() && facts.os != "linux" {
        push_err("os_settings.systemd", "Linux");
    }
    if !os_settings.etc_files.is_empty() && facts.os != "linux" {
        push_err("os_settings.etc_files", "Linux");
    }
}

/// Check for impossible platform-bound providers inside an `[os.<key>]` scope or a top-level `[when]` OS list.
fn validate_providers_against_allowed_oses(
    packages: &PackagesConfig,
    os_settings: &OsSettingsConfig,
    allowed_oses: &[String],
    context_label: &str,
    issues: &mut Vec<ValidationIssue>,
) {
    let allows_os = |target: &str| allowed_oses.iter().any(|o| o == target);
    let mut push_err = |provider: &str, requires_os: &str| {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            code: "impossible_platform_provider".to_string(),
            message: format!(
                "{context_label}: provider '{provider}' requires OS '{requires_os}', which can never match this scope ({})",
                allowed_oses.join(", ")
            ),
            machine_id: None,
            resource_id: None,
        });
    };

    if !allows_os("linux") {
        if !packages.pacman.is_empty() {
            push_err("pacman", "linux");
        }
        if !packages.aur.is_empty() {
            push_err("aur", "linux");
        }
        if packages.aur_helper.is_some() {
            push_err("aur_helper", "linux");
        }
        if !packages.apt.is_empty() {
            push_err("apt", "linux");
        }
        if !packages.dnf.is_empty() {
            push_err("dnf", "linux");
        }
        if !packages.flatpak.is_empty() {
            push_err("flatpak", "linux");
        }
        if !os_settings.systemd.is_empty() {
            push_err("os_settings.systemd", "linux");
        }
        if !os_settings.etc_files.is_empty() {
            push_err("os_settings.etc_files", "linux");
        }
    }
    if !allows_os("windows") {
        if !packages.winget.is_empty() {
            push_err("winget", "windows");
        }
        if !packages.scoop.is_empty() {
            push_err("scoop", "windows");
        }
        if !packages.scoop_buckets.is_empty() {
            push_err("scoop_buckets", "windows");
        }
        if !packages.choco.is_empty() {
            push_err("choco", "windows");
        }
        if !os_settings.registry.is_empty() {
            push_err("os_settings.registry", "windows");
        }
    }
    if !allows_os("macos") && !packages.brew.is_empty() {
        push_err("brew", "macos");
    }
}

/// Check for impossible providers inside a `[distro.<key>]` scope.
fn validate_providers_for_distro_scope(
    packages: &PackagesConfig,
    os_settings: &OsSettingsConfig,
    distro_key: &str,
    context_label: &str,
    issues: &mut Vec<ValidationIssue>,
) {
    let lower = distro_key.trim().to_ascii_lowercase();
    if lower.starts_with("windows") || lower == "win" || lower == "win11" {
        validate_providers_against_allowed_oses(
            packages,
            os_settings,
            &["windows".to_string()],
            context_label,
            issues,
        );
        return;
    }
    if lower == "macos" || lower == "darwin" || lower == "osx" {
        validate_providers_against_allowed_oses(
            packages,
            os_settings,
            &["macos".to_string()],
            context_label,
            issues,
        );
        return;
    }

    // Any other distro key is a Linux distro; Windows and macOS providers can never run there.
    validate_providers_against_allowed_oses(
        packages,
        os_settings,
        &["linux".to_string()],
        context_label,
        issues,
    );

    let family = distro_family_tokens(&lower, &[]);
    let is_known_arch = family.iter().any(|t| t == "arch");
    let is_known_debian = family.iter().any(|t| t == "debian");
    let is_known_fedora = family.iter().any(|t| t == "fedora" || t == "rhel");
    let known_family = is_known_arch || is_known_debian || is_known_fedora;

    if known_family {
        let mut push_err = |provider: &str, requires: &str| {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "impossible_platform_provider".to_string(),
                message: format!(
                    "{context_label}: provider '{provider}' requires {requires}, which is impossible on distro '{distro_key}'"
                ),
                machine_id: None,
                resource_id: None,
            });
        };
        if !is_known_arch {
            if !packages.pacman.is_empty() {
                push_err("pacman", "Arch-family Linux");
            }
            if !packages.aur.is_empty() {
                push_err("aur", "Arch-family Linux");
            }
            if packages.aur_helper.is_some() {
                push_err("aur_helper", "Arch-family Linux");
            }
        }
        if !is_known_debian && !packages.apt.is_empty() {
            push_err("apt", "Debian-family Linux");
        }
        if !is_known_fedora && !packages.dnf.is_empty() {
            push_err("dnf", "Fedora/RHEL-family Linux");
        }
    }
}

fn validate_feature_manifest(
    feature_name: &str,
    path: &Path,
    fmanifest: &FeatureManifest,
    issues: &mut Vec<ValidationIssue>,
) {
    let path_str = path.display().to_string();
    if let Some(declared) = &fmanifest.name
        && declared != feature_name
    {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            code: "feature_name_mismatch".to_string(),
            message: format!(
                "{path_str}: declared name '{declared}' does not match feature '{feature_name}'"
            ),
            machine_id: None,
            resource_id: None,
        });
    }

    validate_aur_helper(
        fmanifest.packages.aur_helper.as_deref(),
        &path_str,
        None,
        issues,
    );
    validate_secrets_config(&fmanifest.secrets, &path_str, None, issues);

    // If the entire Feature has a top-level `[when]`, check that top-level providers aren't impossible.
    if let Some(when) = &fmanifest.when
        && !when.os.is_empty()
    {
        let allowed_oses: Vec<String> = when.os.iter().map(|o| normalize_os(o)).collect();
        validate_providers_against_allowed_oses(
            &fmanifest.packages,
            &fmanifest.os_settings,
            &allowed_oses,
            &path_str,
            issues,
        );
    }

    // Validate `[os.<key>]` scopes.
    let mut seen_norm_os: BTreeMap<String, String> = BTreeMap::new();
    for (os_key, scope) in &fmanifest.os {
        let scope_label = format!("{path_str} [os.{os_key}]");
        let norm_os = normalize_os(os_key);
        if let Some(prev) = seen_norm_os.insert(norm_os.clone(), os_key.clone()) {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "duplicate_platform_scope".to_string(),
                message: format!(
                    "{scope_label}: normalizes to OS '{norm_os}', colliding with [os.{prev}]"
                ),
                machine_id: None,
                resource_id: None,
            });
        }
        if let Some(when) = &fmanifest.when
            && !when.os.is_empty()
            && !when.os.iter().any(|o| normalize_os(o) == norm_os)
        {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "impossible_platform_scope".to_string(),
                message: format!(
                    "{scope_label}: can never match because top-level [when] restricts os to {:?}",
                    when.os
                ),
                machine_id: None,
                resource_id: None,
            });
        }
        validate_aur_helper(
            scope.packages.aur_helper.as_deref(),
            &scope_label,
            None,
            issues,
        );
        validate_secrets_config(&scope.secrets, &scope_label, None, issues);
        validate_providers_against_allowed_oses(
            &scope.packages,
            &scope.os_settings,
            &[norm_os],
            &scope_label,
            issues,
        );
    }

    // Validate `[distro.<key>]` scopes.
    let mut seen_norm_distro: BTreeMap<String, String> = BTreeMap::new();
    for (distro_key, scope) in &fmanifest.distro {
        let scope_label = format!("{path_str} [distro.{distro_key}]");
        let norm_distro = distro_key.trim().to_ascii_lowercase();
        if let Some(prev) = seen_norm_distro.insert(norm_distro.clone(), distro_key.clone()) {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "duplicate_platform_scope".to_string(),
                message: format!("{scope_label}: collides case-insensitively with [distro.{prev}]"),
                machine_id: None,
                resource_id: None,
            });
        }
        if let Some(when) = &fmanifest.when {
            if !when.os.is_empty() {
                let implied_os = if norm_distro.starts_with("windows")
                    || norm_distro == "win"
                    || norm_distro == "win11"
                {
                    "windows"
                } else if norm_distro == "macos" || norm_distro == "darwin" || norm_distro == "osx"
                {
                    "macos"
                } else {
                    "linux"
                };
                if !when.os.iter().any(|o| normalize_os(o) == implied_os) {
                    issues.push(ValidationIssue {
                        severity: ValidationSeverity::Error,
                        code: "impossible_platform_scope".to_string(),
                        message: format!(
                            "{scope_label}: implies OS '{implied_os}', which can never match top-level [when] os {:?}",
                            when.os
                        ),
                        machine_id: None,
                        resource_id: None,
                    });
                }
            }
            if !when.distro.is_empty() {
                let family = distro_family_tokens(&norm_distro, &[]);
                let compatible = when.distro.iter().any(|w| {
                    let wl = w.trim().to_ascii_lowercase();
                    let w_family = distro_family_tokens(&wl, &[]);
                    family.iter().any(|t| w_family.iter().any(|wt| t == wt))
                });
                if !compatible {
                    issues.push(ValidationIssue {
                        severity: ValidationSeverity::Error,
                        code: "impossible_platform_scope".to_string(),
                        message: format!(
                            "{scope_label}: can never match because top-level [when] restricts distro to {:?}",
                            when.distro
                        ),
                        machine_id: None,
                        resource_id: None,
                    });
                }
            }
        }
        validate_aur_helper(
            scope.packages.aur_helper.as_deref(),
            &scope_label,
            None,
            issues,
        );
        validate_secrets_config(&scope.secrets, &scope_label, None, issues);
        validate_providers_for_distro_scope(
            &scope.packages,
            &scope.os_settings,
            distro_key,
            &scope_label,
            issues,
        );
    }

    // Validate `[arch.<key>]` scopes.
    let mut seen_norm_arch: BTreeMap<String, String> = BTreeMap::new();
    for (arch_key, scope) in &fmanifest.arch {
        let scope_label = format!("{path_str} [arch.{arch_key}]");
        let norm_arch = arch_key.trim().to_ascii_lowercase();
        if let Some(prev) = seen_norm_arch.insert(norm_arch.clone(), arch_key.clone()) {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "duplicate_platform_scope".to_string(),
                message: format!("{scope_label}: collides case-insensitively with [arch.{prev}]"),
                machine_id: None,
                resource_id: None,
            });
        }
        if let Some(when) = &fmanifest.when
            && !when.arch.is_empty()
            && !when
                .arch
                .iter()
                .any(|a| a.trim().eq_ignore_ascii_case(&norm_arch))
        {
            issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "impossible_platform_scope".to_string(),
                message: format!(
                    "{scope_label}: can never match because top-level [when] restricts arch to {:?}",
                    when.arch
                ),
                machine_id: None,
                resource_id: None,
            });
        }
        validate_aur_helper(
            scope.packages.aur_helper.as_deref(),
            &scope_label,
            None,
            issues,
        );
        validate_secrets_config(&scope.secrets, &scope_label, None, issues);
    }
}

/// Offline full-repository validator (`dmc validate [--strict]`).
pub fn validate_repo(repo_dir: &Path, options: &ValidationOptions) -> ValidationReport {
    let mut report = ValidationReport {
        machines_checked: 0,
        features_checked: 0,
        issues: Vec::new(),
    };

    let manifests = match load_repo_manifests(repo_dir) {
        Ok(m) => m,
        Err(err) => {
            let code = match &err {
                CoreError::LegacyLayout { .. } => "legacy_layout",
                CoreError::DuplicateFeature { .. } => "duplicate_feature",
                CoreError::IncompleteFeatureDir { .. } => "incomplete_feature_dir",
                _ => "manifest_parse",
            };
            report.issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: code.to_string(),
                message: err.to_string(),
                machine_id: None,
                resource_id: None,
            });
            return report;
        }
    };

    report.features_checked = manifests.features.len();
    report.machines_checked = manifests.machines.len();

    // 1. Validate Feature manifests (names, secrets, aur_helper, impossible platform scopes/providers).
    for (fname, loaded) in &manifests.features {
        validate_feature_manifest(
            fname,
            &loaded.manifest_path,
            &loaded.manifest,
            &mut report.issues,
        );
    }

    // 2. Acyclic feature include graph across all features.
    if let Err(err) = check_feature_graph(&manifests.features) {
        report.issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            code: "feature_graph".to_string(),
            message: err.to_string(),
            machine_id: None,
            resource_id: None,
        });
        return report;
    }

    // 3–6. Per-machine validation: required platform fields, impossibility checks, `always = true`
    //      enforcement, collisions, source existence, dry-render, dangling excludes.
    let placeholder_secrets: Arc<dyn SecretResolver> = Arc::new(PlaceholderSecretResolver);
    for (machine_id, (path, mmanifest)) in &manifests.machines {
        let path_str = path.display().to_string();
        if let Some(declared) = &mmanifest.id
            && declared != machine_id
        {
            report.issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "machine_id_mismatch".to_string(),
                message: format!(
                    "{path_str}: declared id '{declared}' does not match filename '{machine_id}.toml'"
                ),
                machine_id: Some(machine_id.clone()),
                resource_id: None,
            });
        }
        for (field, val) in [
            ("os", mmanifest.os.as_str()),
            ("distro", mmanifest.distro.as_str()),
            ("arch", mmanifest.arch.as_str()),
        ] {
            if val.trim().is_empty() {
                report.issues.push(ValidationIssue {
                    severity: ValidationSeverity::Error,
                    code: "missing_platform_field".to_string(),
                    message: format!("{path_str}: required field '{field}' must not be empty"),
                    machine_id: Some(machine_id.clone()),
                    resource_id: None,
                });
            }
        }
        validate_aur_helper(
            mmanifest.packages.aur_helper.as_deref(),
            &path_str,
            Some(machine_id),
            &mut report.issues,
        );
        validate_secrets_config(
            &mmanifest.secrets,
            &path_str,
            Some(machine_id),
            &mut report.issues,
        );

        let facts = MachineFacts::for_validation_with_distro_like(
            machine_id,
            Some(&mmanifest.os),
            Some(&mmanifest.distro),
            &mmanifest.distro_like,
            Some(&mmanifest.arch),
            mmanifest.features.clone(),
        );

        // Disallow wrong-OS providers declared directly inside `machines/<id>.toml`.
        validate_machine_providers_for_facts(
            &mmanifest.packages,
            &mmanifest.os_settings,
            &facts,
            &path_str,
            machine_id,
            &mut report.issues,
        );

        // Enforce that every compatible `always = true` Feature is explicitly listed on this Machine.
        let declared_features: BTreeSet<&str> =
            mmanifest.features.iter().map(String::as_str).collect();
        for (fname, loaded) in &manifests.features {
            if loaded.manifest.always
                && loaded.manifest.matches_facts(&facts)
                && !declared_features.contains(fname.as_str())
            {
                report.issues.push(ValidationIssue {
                    severity: ValidationSeverity::Error,
                    code: "missing_always_feature".to_string(),
                    message: format!(
                        "{path_str}: machine '{machine_id}' is missing required always-on feature '{fname}'; add \"{fname}\" to `features`"
                    ),
                    machine_id: Some(machine_id.clone()),
                    resource_id: None,
                });
            }
        }

        // Check every explicitly listed feature exists and is compatible with this Machine.
        let mut machine_feature_error = false;
        for fname in &mmanifest.features {
            match manifests.features.get(fname) {
                None => {
                    machine_feature_error = true;
                    report.issues.push(ValidationIssue {
                        severity: ValidationSeverity::Error,
                        code: "missing_feature".to_string(),
                        message: format!(
                            "{path_str}: machine '{machine_id}' references unknown feature '{fname}'"
                        ),
                        machine_id: Some(machine_id.clone()),
                        resource_id: None,
                    });
                }
                Some(loaded) if !loaded.manifest.matches_facts(&facts) => {
                    machine_feature_error = true;
                    report.issues.push(ValidationIssue {
                        severity: ValidationSeverity::Error,
                        code: "incompatible_feature".to_string(),
                        message: format!(
                            "{path_str}: feature '{fname}' is incompatible with machine '{machine_id}' ({}/{}/{})",
                            facts.os, facts.distro, facts.arch
                        ),
                        machine_id: Some(machine_id.clone()),
                        resource_id: None,
                    });
                }
                Some(_) => {}
            }
        }
        if machine_feature_error {
            continue;
        }

        let resolved = match resolve_machine(&manifests, machine_id, &facts, &options.local_vars) {
            Ok(r) => r,
            Err(err) => {
                report.issues.push(ValidationIssue {
                    severity: ValidationSeverity::Error,
                    code: "resolve_error".to_string(),
                    message: err.to_string(),
                    machine_id: Some(machine_id.clone()),
                    resource_id: None,
                });
                continue;
            }
        };

        for dangling in &resolved.dangling_excludes {
            report.issues.push(ValidationIssue {
                severity: if options.strict {
                    ValidationSeverity::Error
                } else {
                    ValidationSeverity::Warning
                },
                code: "dangling_exclude".to_string(),
                message: format!(
                    "exclude entry '{}' on machine '{}' matched no active resource",
                    dangling.raw_entry, dangling.machine_id
                ),
                machine_id: Some(machine_id.clone()),
                resource_id: Some(dangling.normalized_id.clone()),
            });
        }

        for res in &resolved.resources {
            let res_id = res.resource_id().to_string();
            match res {
                DesiredResource::Dotfile(df) => {
                    if let Some(id_ref) = &df.age_identity
                        && id_ref.contains("AGE-SECRET-KEY-")
                    {
                        report.issues.push(ValidationIssue {
                            severity: ValidationSeverity::Error,
                            code: "plaintext_secret_in_manifest".to_string(),
                            message: "dotfile age_identity must not contain a raw private key"
                                .to_string(),
                            machine_id: Some(machine_id.clone()),
                            resource_id: Some(res_id.clone()),
                        });
                    }
                    validate_file_source(
                        &df.source_rel,
                        &df.source_path,
                        df.is_template,
                        df.encrypted,
                        machine_id,
                        &res_id,
                        &resolved.vars,
                        &placeholder_secrets,
                        &mut report.issues,
                    );
                }
                DesiredResource::EtcFile(ef) => {
                    if let Some(mode) = &ef.mode
                        && let Err(err) = parse_octal_mode(mode)
                    {
                        report.issues.push(ValidationIssue {
                            severity: ValidationSeverity::Error,
                            code: "invalid_mode".to_string(),
                            message: err.to_string(),
                            machine_id: Some(machine_id.clone()),
                            resource_id: Some(res_id.clone()),
                        });
                    }
                    if let Some(id_ref) = &ef.age_identity
                        && id_ref.contains("AGE-SECRET-KEY-")
                    {
                        report.issues.push(ValidationIssue {
                            severity: ValidationSeverity::Error,
                            code: "plaintext_secret_in_manifest".to_string(),
                            message: "etc_file age_identity must not contain a raw private key"
                                .to_string(),
                            machine_id: Some(machine_id.clone()),
                            resource_id: Some(res_id.clone()),
                        });
                    }
                    validate_file_source(
                        &ef.source_rel,
                        &ef.source_path,
                        ef.is_template,
                        ef.encrypted,
                        machine_id,
                        &res_id,
                        &resolved.vars,
                        &placeholder_secrets,
                        &mut report.issues,
                    );
                }
                DesiredResource::Directory(dir) => {
                    if let Some(mode) = &dir.mode
                        && let Err(err) = parse_octal_mode(mode)
                    {
                        report.issues.push(ValidationIssue {
                            severity: ValidationSeverity::Error,
                            code: "invalid_mode".to_string(),
                            message: err.to_string(),
                            machine_id: Some(machine_id.clone()),
                            resource_id: Some(res_id),
                        });
                    }
                }
                DesiredResource::GitRepo(repo) => {
                    if repo.url.is_empty() {
                        report.issues.push(ValidationIssue {
                            severity: ValidationSeverity::Error,
                            code: "invalid_git_repo".to_string(),
                            message: format!("git repository '{res_id}' has an empty url"),
                            machine_id: Some(machine_id.clone()),
                            resource_id: Some(res_id),
                        });
                    }
                }
                DesiredResource::RegistryValue(reg) => {
                    let valid = match reg.value_type {
                        RegistryValueType::String | RegistryValueType::ExpandString => {
                            reg.value_json.is_string()
                        }
                        RegistryValueType::Dword => reg
                            .value_json
                            .as_u64()
                            .is_some_and(|n| u32::try_from(n).is_ok()),
                        RegistryValueType::Qword => reg.value_json.as_u64().is_some(),
                        RegistryValueType::MultiString => reg
                            .value_json
                            .as_array()
                            .is_some_and(|a| a.iter().all(|v| v.is_string())),
                    };
                    if !valid {
                        report.issues.push(ValidationIssue {
                            severity: ValidationSeverity::Error,
                            code: "invalid_registry_value".to_string(),
                            message: format!(
                                "registry value '{res_id}' does not match declared value_type {:?}",
                                reg.value_type
                            ),
                            machine_id: Some(machine_id.clone()),
                            resource_id: Some(res_id),
                        });
                    }
                }
                DesiredResource::EnvVar(env) => {
                    if env.name.is_empty() || env.name.contains('=') {
                        report.issues.push(ValidationIssue {
                            severity: ValidationSeverity::Error,
                            code: "invalid_env_var".to_string(),
                            message: format!(
                                "env var name '{}' must be non-empty and must not contain '='",
                                env.name
                            ),
                            machine_id: Some(machine_id.clone()),
                            resource_id: Some(res_id),
                        });
                    }
                }
                DesiredResource::PathEntry(p) => {
                    if p.entry.trim().is_empty() {
                        report.issues.push(ValidationIssue {
                            severity: ValidationSeverity::Error,
                            code: "invalid_path_entry".to_string(),
                            message: "PATH entry must not be empty".to_string(),
                            machine_id: Some(machine_id.clone()),
                            resource_id: Some(res_id),
                        });
                    }
                }
                DesiredResource::Systemd(svc) => {
                    if svc.unit.is_empty() {
                        report.issues.push(ValidationIssue {
                            severity: ValidationSeverity::Error,
                            code: "invalid_systemd_unit".to_string(),
                            message: "systemd unit name must not be empty".to_string(),
                            machine_id: Some(machine_id.clone()),
                            resource_id: Some(res_id),
                        });
                    } else if svc.enabled.is_none() && svc.active.is_none() {
                        report.issues.push(ValidationIssue {
                            severity: ValidationSeverity::Error,
                            code: "invalid_systemd_unit".to_string(),
                            message: format!(
                                "systemd unit '{}' must specify at least one of `enabled` or `active`",
                                svc.unit
                            ),
                            machine_id: Some(machine_id.clone()),
                            resource_id: Some(res_id),
                        });
                    }
                }
                DesiredResource::Task(task) => {
                    if task.name.is_empty()
                        || task.check.trim().is_empty()
                        || task.apply.trim().is_empty()
                    {
                        report.issues.push(ValidationIssue {
                            severity: ValidationSeverity::Error,
                            code: "invalid_task".to_string(),
                            message: format!(
                                "task '{}' must define non-empty `name`, `check`, and `apply`",
                                task.name
                            ),
                            machine_id: Some(machine_id.clone()),
                            resource_id: Some(res_id),
                        });
                    }
                }
                DesiredResource::ScoopBucket(_)
                | DesiredResource::Package(_)
                | DesiredResource::Toolchain(_) => {}
            }
        }

        for hook in &resolved.hooks {
            let res_id = hook.resource_id().to_string();
            if hook.name.is_empty() || hook.command.trim().is_empty() || hook.watch.is_empty() {
                report.issues.push(ValidationIssue {
                    severity: ValidationSeverity::Error,
                    code: "invalid_hook".to_string(),
                    message: format!(
                        "hook '{}' must define non-empty `name`, `command`, and at least one `watch` pattern",
                        hook.name
                    ),
                    machine_id: Some(machine_id.clone()),
                    resource_id: Some(res_id),
                });
                continue;
            }
            for pat in &hook.watch {
                let p = pat.trim();
                let valid = if let Some(prefix) = p.strip_suffix('*') {
                    prefix.contains(':') && !prefix.starts_with(':')
                } else {
                    ResourceId::parse(p).is_ok()
                };
                if !valid {
                    report.issues.push(ValidationIssue {
                        severity: ValidationSeverity::Error,
                        code: "invalid_hook_watch".to_string(),
                        message: format!(
                            "hook '{}' has invalid watch pattern '{pat}' (expected '<provider>:<id>' or '<provider>:<prefix>*')",
                            hook.name
                        ),
                        machine_id: Some(machine_id.clone()),
                        resource_id: Some(res_id.clone()),
                    });
                }
            }
        }
    }

    report
}

#[allow(clippy::too_many_arguments)]
fn validate_file_source(
    source_rel: &str,
    source_path: &Path,
    is_template: bool,
    encrypted: bool,
    machine_id: &str,
    res_id: &str,
    vars: &BTreeMap<String, toml::Value>,
    placeholder_secrets: &Arc<dyn SecretResolver>,
    issues: &mut Vec<ValidationIssue>,
) {
    if !source_path.is_file() {
        issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            code: "missing_source".to_string(),
            message: format!(
                "source '{source_rel}' not found at {}",
                source_path.display()
            ),
            machine_id: Some(machine_id.to_string()),
            resource_id: Some(res_id.to_string()),
        });
        return;
    }

    if encrypted {
        match std::fs::metadata(source_path) {
            Ok(meta) if meta.len() == 0 => {
                issues.push(ValidationIssue {
                    severity: ValidationSeverity::Error,
                    code: "empty_encrypted_source".to_string(),
                    message: format!("encrypted source '{source_rel}' is empty"),
                    machine_id: Some(machine_id.to_string()),
                    resource_id: Some(res_id.to_string()),
                });
            }
            Err(err) => {
                issues.push(ValidationIssue {
                    severity: ValidationSeverity::Error,
                    code: "source_read".to_string(),
                    message: format!("failed to stat '{source_rel}': {err}"),
                    machine_id: Some(machine_id.to_string()),
                    resource_id: Some(res_id.to_string()),
                });
            }
            Ok(_) => {
                // Do not decrypt or dry-render encrypted sources offline in CI.
            }
        }
        return;
    }

    if is_template {
        match std::fs::read_to_string(source_path) {
            Ok(tmpl_src) => {
                if let Err(err) =
                    render_template(source_rel, &tmpl_src, vars, Arc::clone(placeholder_secrets))
                {
                    issues.push(ValidationIssue {
                        severity: ValidationSeverity::Error,
                        code: "template_render".to_string(),
                        message: err.to_string(),
                        machine_id: Some(machine_id.to_string()),
                        resource_id: Some(res_id.to_string()),
                    });
                }
            }
            Err(err) => {
                issues.push(ValidationIssue {
                    severity: ValidationSeverity::Error,
                    code: "template_read".to_string(),
                    message: format!("failed to read template '{}': {err}", source_path.display()),
                    machine_id: Some(machine_id.to_string()),
                    resource_id: Some(res_id.to_string()),
                });
            }
        }
    }
}
