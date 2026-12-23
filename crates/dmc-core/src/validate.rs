use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use minijinja::{Environment, UndefinedBehavior, Value};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::manifest::{RegistryValueType, SecretsConfig};
use crate::model::{DesiredResource, MachineFacts, ResourceId, parse_octal_mode};
use crate::resolver::{check_profile_graph, load_repo_manifests, resolve_machine};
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
    pub profiles_checked: usize,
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

/// Offline full-repository validator (`dmc validate [--strict]`).
pub fn validate_repo(repo_dir: &Path, options: &ValidationOptions) -> ValidationReport {
    let mut report = ValidationReport {
        machines_checked: 0,
        profiles_checked: 0,
        issues: Vec::new(),
    };

    let manifests = match load_repo_manifests(repo_dir) {
        Ok(m) => m,
        Err(err) => {
            report.issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "manifest_parse".to_string(),
                message: err.to_string(),
                machine_id: None,
                resource_id: None,
            });
            return report;
        }
    };

    report.profiles_checked = manifests.profiles.len();
    report.machines_checked = manifests.machines.len();

    // 1. Check declared names/ids match directory/file names and manifest-local secret hygiene.
    for (dir_name, (path, pmanifest)) in &manifests.profiles {
        if let Some(declared) = &pmanifest.name
            && declared != dir_name
        {
            report.issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "profile_name_mismatch".to_string(),
                message: format!(
                    "{}: declared name '{declared}' does not match directory '{dir_name}'",
                    path.display()
                ),
                machine_id: None,
                resource_id: None,
            });
        }
        if let Some(helper) = &pmanifest.packages.aur_helper
            && helper != "paru"
            && helper != "yay"
        {
            report.issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "invalid_aur_helper".to_string(),
                message: format!(
                    "{}: unsupported aur_helper '{helper}' (expected 'paru' or 'yay')",
                    path.display()
                ),
                machine_id: None,
                resource_id: None,
            });
        }
        validate_secrets_config(
            &pmanifest.secrets,
            &path.display().to_string(),
            None,
            &mut report.issues,
        );
    }

    for (stem, (path, mmanifest)) in &manifests.machines {
        if let Some(declared) = &mmanifest.id
            && declared != stem
        {
            report.issues.push(ValidationIssue {
                severity: ValidationSeverity::Error,
                code: "machine_id_mismatch".to_string(),
                message: format!(
                    "{}: declared id '{declared}' does not match filename '{stem}.toml'",
                    path.display()
                ),
                machine_id: Some(stem.clone()),
                resource_id: None,
            });
        }
        validate_secrets_config(
            &mmanifest.secrets,
            &path.display().to_string(),
            Some(stem),
            &mut report.issues,
        );
    }

    // 2. Acyclic profile include graph across all profiles.
    if let Err(err) = check_profile_graph(&manifests.profiles) {
        report.issues.push(ValidationIssue {
            severity: ValidationSeverity::Error,
            code: "profile_graph".to_string(),
            message: err.to_string(),
            machine_id: None,
            resource_id: None,
        });
        return report;
    }

    // 3–5. Per-machine resolution, collisions, source existence, dry-render, dangling excludes.
    let placeholder_secrets: Arc<dyn SecretResolver> = Arc::new(PlaceholderSecretResolver);
    for (machine_id, (_, mmanifest)) in &manifests.machines {
        let facts = MachineFacts::for_validation(
            machine_id,
            mmanifest.os.as_deref(),
            mmanifest.distro.as_deref(),
            mmanifest.arch.as_deref(),
            mmanifest.profiles.clone(),
        );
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
