use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use minijinja::{Environment, UndefinedBehavior, Value};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::model::{DesiredResource, MachineFacts};
use crate::resolver::{check_profile_graph, load_repo_manifests, resolve_machine};
use crate::secrets::{PlaceholderSecretResolver, RecordingSecretResolver, SecretResolver};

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

    // 1. Check declared names/ids match directory/file names.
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
            if let DesiredResource::Dotfile(df) = res {
                let res_id = res.resource_id().to_string();
                if !df.source_path.is_file() {
                    report.issues.push(ValidationIssue {
                        severity: ValidationSeverity::Error,
                        code: "missing_source".to_string(),
                        message: format!(
                            "dotfile source '{}' not found at {}",
                            df.source_rel,
                            df.source_path.display()
                        ),
                        machine_id: Some(machine_id.clone()),
                        resource_id: Some(res_id),
                    });
                    continue;
                }

                if df.is_template {
                    match std::fs::read_to_string(&df.source_path) {
                        Ok(tmpl_src) => {
                            if let Err(err) = render_template(
                                &df.source_rel,
                                &tmpl_src,
                                &resolved.vars,
                                Arc::clone(&placeholder_secrets),
                            ) {
                                report.issues.push(ValidationIssue {
                                    severity: ValidationSeverity::Error,
                                    code: "template_render".to_string(),
                                    message: err.to_string(),
                                    machine_id: Some(machine_id.clone()),
                                    resource_id: Some(res_id),
                                });
                            }
                        }
                        Err(err) => {
                            report.issues.push(ValidationIssue {
                                severity: ValidationSeverity::Error,
                                code: "template_read".to_string(),
                                message: format!(
                                    "failed to read template '{}': {err}",
                                    df.source_path.display()
                                ),
                                machine_id: Some(machine_id.clone()),
                                resource_id: Some(res_id),
                            });
                        }
                    }
                }
            }
        }
    }

    report
}
