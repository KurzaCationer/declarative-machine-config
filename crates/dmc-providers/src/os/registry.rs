use std::collections::BTreeMap;

use dmc_core::command::{CommandRunner, CommandSpec};
use dmc_core::model::{DesiredRegistryValue, DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, RegistryValueType, Result};

/// Observed raw Windows Registry value parsed from `reg.exe query`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawRegValue {
    pub reg_type: String,
    pub raw_data: String,
}

pub(crate) fn query_reg_value(
    runner: &dyn CommandRunner,
    key: &str,
    name: &str,
) -> Result<Option<RawRegValue>> {
    let args = if name == "@" {
        vec!["query", key, "/ve"]
    } else {
        vec!["query", key, "/v", name]
    };
    let out = runner.run(&CommandSpec::new("reg", args))?;
    if !out.success() {
        return Ok(None);
    }
    Ok(parse_reg_query_output(&out.stdout, name))
}

pub(crate) fn parse_reg_query_output(stdout: &str, name: &str) -> Option<RawRegValue> {
    let expected = if name == "@" { "(Default)" } else { name };
    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || !raw_line.starts_with(char::is_whitespace) {
            continue;
        }
        // `reg query` separates columns with 4 spaces.
        let mut parts = trimmed.splitn(3, "    ");
        let Some(col_name) = parts.next().map(str::trim) else {
            continue;
        };
        let Some(col_type) = parts.next().map(str::trim) else {
            continue;
        };
        let raw_data = parts.next().unwrap_or("").to_string();
        if col_name.eq_ignore_ascii_case(expected) {
            return Some(RawRegValue {
                reg_type: col_type.to_string(),
                raw_data,
            });
        }
    }
    None
}

pub(crate) fn format_desired_reg_data(reg: &DesiredRegistryValue) -> Result<String> {
    match reg.value_type {
        RegistryValueType::String | RegistryValueType::ExpandString => reg
            .value_json
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| CoreError::Provider {
                provider: "os-registry".into(),
                resource_id: reg.canonical_item_id(),
                message: "expected string registry value".into(),
            }),
        RegistryValueType::Dword | RegistryValueType::Qword => reg
            .value_json
            .as_u64()
            .map(|n| n.to_string())
            .ok_or_else(|| CoreError::Provider {
                provider: "os-registry".into(),
                resource_id: reg.canonical_item_id(),
                message: "expected unsigned integer registry value".into(),
            }),
        RegistryValueType::MultiString => {
            let arr = reg
                .value_json
                .as_array()
                .ok_or_else(|| CoreError::Provider {
                    provider: "os-registry".into(),
                    resource_id: reg.canonical_item_id(),
                    message: "expected array of strings for multi_string registry value".into(),
                })?;
            let items: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
            Ok(items.join(r"\0"))
        }
    }
}

fn parse_reg_int(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).ok()
    } else {
        trimmed.parse::<u64>().ok()
    }
}

fn values_match(reg: &DesiredRegistryValue, live: &RawRegValue) -> bool {
    let expected_type = reg.value_type.reg_type_name();
    if !live.reg_type.eq_ignore_ascii_case(expected_type) {
        return false;
    }
    match reg.value_type {
        RegistryValueType::String | RegistryValueType::ExpandString => {
            reg.value_json.as_str() == Some(live.raw_data.as_str())
        }
        RegistryValueType::Dword | RegistryValueType::Qword => {
            reg.value_json.as_u64() == parse_reg_int(&live.raw_data)
        }
        RegistryValueType::MultiString => {
            let desired = reg
                .value_json
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(r"\0")
                })
                .unwrap_or_default();
            desired == live.raw_data
        }
    }
}

pub(crate) fn add_reg_value(
    runner: &dyn CommandRunner,
    key: &str,
    name: &str,
    reg_type: &str,
    data: &str,
    elevated: bool,
) -> Result<()> {
    let mut args = vec!["add", key];
    if name == "@" {
        args.push("/ve");
    } else {
        args.push("/v");
        args.push(name);
    }
    args.extend(["/t", reg_type, "/d", data, "/f"]);
    let out = runner.run(&CommandSpec::new("reg", args).elevated(elevated))?;
    if !out.success() {
        return Err(CoreError::Provider {
            provider: "os-registry".into(),
            resource_id: format!("{key}\\{name}"),
            message: format!("reg add failed: {}", out.stderr.trim()),
        });
    }
    Ok(())
}

pub(crate) fn delete_reg_value(
    runner: &dyn CommandRunner,
    key: &str,
    name: &str,
    elevated: bool,
) -> Result<()> {
    let mut args = vec!["delete", key];
    if name == "@" {
        args.push("/ve");
    } else {
        args.push("/v");
        args.push(name);
    }
    args.push("/f");
    let out = runner.run(&CommandSpec::new("reg", args).elevated(elevated))?;
    if !out.success() {
        return Err(CoreError::Provider {
            provider: "os-registry".into(),
            resource_id: format!("{key}\\{name}"),
            message: format!("reg delete failed: {}", out.stderr.trim()),
        });
    }
    Ok(())
}

fn entry_is_hklm(entry: &LocalStateEntry) -> bool {
    entry
        .metadata
        .get("hive")
        .and_then(|v| v.as_str())
        .map(|h| h.eq_ignore_ascii_case("HKLM"))
        .unwrap_or_else(|| entry.id.to_ascii_uppercase().starts_with("HKLM\\"))
}

/// Reversible Windows Registry Provider (`HKCU` unprivileged, `HKLM` elevated).
#[derive(Debug, Default)]
pub struct WindowsRegistryProvider;

impl Provider for WindowsRegistryProvider {
    fn id(&self) -> &'static str {
        "os-registry"
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::OsSettings
    }

    fn requires_elevation(&self, action: &PlannedActionKind, resource: &DesiredResource) -> bool {
        match resource {
            DesiredResource::RegistryValue(r) => r.hive == "HKLM" && action.is_mutating(),
            _ => false,
        }
    }

    fn prune_requires_elevation(&self, entry: &LocalStateEntry) -> bool {
        entry_is_hklm(entry)
    }

    fn can_prune_pre_existing(&self, entry: &LocalStateEntry) -> bool {
        entry
            .metadata
            .get("prior_modified")
            .and_then(|v| v.as_bool())
            == Some(true)
    }

    fn inspect(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<InspectState> {
        let DesiredResource::RegistryValue(reg) = resource else {
            return Err(CoreError::Provider {
                provider: "os-registry".into(),
                resource_id: resource.resource_id().to_string(),
                message: "expected registry_value resource".into(),
            });
        };
        if ctx.runner.which("reg").is_none() {
            return Ok(InspectState::Absent);
        }
        match query_reg_value(ctx.runner, &reg.key_normalized, &reg.name)? {
            None => Ok(InspectState::Absent),
            Some(live) if values_match(reg, &live) => {
                if local_state_entry.is_some() {
                    Ok(InspectState::PresentMatching {
                        content_hash: None,
                        metadata: BTreeMap::new(),
                    })
                } else {
                    Ok(InspectState::PresentPreExisting {
                        content_hash: None,
                        metadata: BTreeMap::new(),
                    })
                }
            }
            Some(live) => Ok(InspectState::PresentDrifted {
                content_hash: None,
                diff: Some(format!(
                    "{} ({}) -> {} ({})",
                    live.raw_data,
                    live.reg_type,
                    format_desired_reg_data(reg)?,
                    reg.value_type.reg_type_name()
                )),
                reason: "registry value differs from desired state".to_string(),
                metadata: BTreeMap::new(),
            }),
        }
    }

    fn plan(
        &self,
        _ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
        observed: &InspectState,
    ) -> Result<PlannedAction> {
        let elevated = match resource {
            DesiredResource::RegistryValue(r) => r.hive == "HKLM",
            _ => false,
        };
        let (kind, reason, diff) = match (observed, local_state_entry) {
            (InspectState::Absent, Some(e)) if e.provenance == Provenance::Installed => (
                PlannedActionKind::Reinstall,
                "managed registry value missing; recreating".to_string(),
                None,
            ),
            (InspectState::Absent, _) => (
                PlannedActionKind::Create,
                "create registry value".to_string(),
                None,
            ),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "registry value already matches (recording as pre-existing)".to_string(),
                None,
            ),
            (InspectState::PresentDrifted { diff, reason, .. }, _) => {
                (PlannedActionKind::Update, reason.clone(), diff.clone())
            }
            _ => (PlannedActionKind::Noop, "up to date".to_string(), None),
        };
        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "os-registry".to_string(),
            phase: ExecutionPhase::OsSettings,
            kind,
            elevated: elevated && kind.is_mutating(),
            reason,
            diff,
            requires_interactive_prompt: false,
        })
    }

    fn apply(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        _action: &PlannedAction,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<ApplyOutcome> {
        let DesiredResource::RegistryValue(reg) = resource else {
            return Err(CoreError::Provider {
                provider: "os-registry".into(),
                resource_id: resource.resource_id().to_string(),
                message: "expected registry_value resource".into(),
            });
        };
        let elevated = reg.hive == "HKLM";
        let live_before = query_reg_value(ctx.runner, &reg.key_normalized, &reg.name)?;
        let desired_data = format_desired_reg_data(reg)?;
        add_reg_value(
            ctx.runner,
            &reg.key_normalized,
            &reg.name,
            reg.value_type.reg_type_name(),
            &desired_data,
            elevated,
        )?;

        // Preserve original pre-dmc state across repeated updates so prune restores cleanly.
        let (provenance, prior, prior_modified) = if let Some(prev) = local_state_entry
            && let Some(saved_prior) = prev.metadata.get("prior").cloned()
        {
            let pm = prev
                .metadata
                .get("prior_modified")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            (prev.provenance, saved_prior, pm)
        } else if let Some(before) = live_before {
            (
                Provenance::PreExisting,
                serde_json::json!({
                    "existed": true,
                    "reg_type": before.reg_type,
                    "raw_data": before.raw_data,
                }),
                true,
            )
        } else {
            (
                Provenance::Installed,
                serde_json::json!({ "existed": false }),
                false,
            )
        };

        let mut entry = LocalStateEntry::new("os-registry", reg.canonical_item_id(), provenance);
        entry
            .metadata
            .insert("hive".into(), serde_json::Value::String(reg.hive.clone()));
        entry.metadata.insert(
            "key".into(),
            serde_json::Value::String(reg.key_normalized.clone()),
        );
        entry
            .metadata
            .insert("name".into(), serde_json::Value::String(reg.name.clone()));
        entry.metadata.insert("prior".into(), prior);
        entry.metadata.insert(
            "prior_modified".into(),
            serde_json::Value::Bool(prior_modified),
        );

        Ok(ApplyOutcome::Changed {
            entry: Some(entry),
            message: format!("set os-registry:{}", reg.canonical_item_id()),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let elevated = entry_is_hklm(entry);
        let key = entry
            .metadata
            .get("key")
            .and_then(|v| v.as_str())
            .ok_or_else(|| CoreError::Provider {
                provider: "os-registry".into(),
                resource_id: entry.resource_id().to_string(),
                message: "missing registry key metadata in local state".into(),
            })?;
        let name = entry
            .metadata
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("@");

        let prior = entry.metadata.get("prior");
        let existed = prior
            .and_then(|p| p.get("existed"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if existed {
            let p = prior.unwrap();
            let reg_type = p
                .get("reg_type")
                .and_then(|v| v.as_str())
                .unwrap_or("REG_SZ");
            let raw_data = p.get("raw_data").and_then(|v| v.as_str()).unwrap_or("");
            add_reg_value(ctx.runner, key, name, reg_type, raw_data, elevated)?;
            Ok(ApplyOutcome::Pruned {
                message: format!("restored prior os-registry:{}", entry.id),
            })
        } else {
            delete_reg_value(ctx.runner, key, name, elevated)?;
            Ok(ApplyOutcome::Pruned {
                message: format!("removed tool-created os-registry:{}", entry.id),
            })
        }
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        let available = ctx.runner.which("reg").is_some();
        ProviderHealth {
            provider: "os-registry".to_string(),
            available,
            detail: if available {
                "reg.exe found on PATH".to_string()
            } else {
                "reg.exe not available (Windows only)".to_string()
            },
        }
    }
}
