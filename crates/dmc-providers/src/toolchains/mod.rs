pub mod cargo;
pub mod editor;
pub mod mise;
pub mod node;
pub mod rustup;
pub mod uv;

pub use cargo::CargoProvider;
pub use editor::EditorExtensionProvider;
pub use mise::MiseProvider;
pub use node::{NpmProvider, PnpmProvider};
pub use rustup::{RustupComponentProvider, RustupTargetProvider, RustupToolchainProvider};
pub use uv::UvProvider;

use std::collections::BTreeMap;

use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{InspectState, PlannedAction, PlannedActionKind};
use dmc_core::state::LocalStateEntry;

/// Shared helper to plan standard Phase 2 toolchain/extension actions from an `InspectState`.
pub(crate) fn plan_toolchain_action(
    provider: &str,
    resource: &DesiredResource,
    local_state_entry: Option<&LocalStateEntry>,
    observed: &InspectState,
    verb: &str,
) -> PlannedAction {
    let (kind, reason) = match (observed, local_state_entry) {
        (InspectState::Absent, Some(e)) if e.provenance == Provenance::Installed => (
            PlannedActionKind::Reinstall,
            format!("managed {provider} resource missing; reinstalling"),
        ),
        (InspectState::Absent, _) => (PlannedActionKind::Create, format!("{verb} via {provider}")),
        (InspectState::PresentPreExisting { .. }, None) => (
            PlannedActionKind::RecordPreExisting,
            "already present (recording as pre-existing)".to_string(),
        ),
        _ => (PlannedActionKind::Noop, "already installed".to_string()),
    };
    PlannedAction {
        resource_id: resource.resource_id(),
        provider: provider.to_string(),
        phase: ExecutionPhase::Toolchains,
        kind,
        elevated: false,
        reason,
        diff: None,
        requires_interactive_prompt: false,
    }
}

pub(crate) fn present_state(local_state_entry: Option<&LocalStateEntry>) -> InspectState {
    if local_state_entry.is_some() {
        InspectState::PresentMatching {
            content_hash: None,
            metadata: BTreeMap::new(),
        }
    } else {
        InspectState::PresentPreExisting {
            content_hash: None,
            metadata: BTreeMap::new(),
        }
    }
}

/// Extract package name from an npm/pnpm spec, preserving `@scope/`.
/// Examples: `"typescript@5.4"` -> `"typescript"`, `"@types/node@22"` -> `"@types/node"`.
pub fn parse_scoped_package_name(spec: &str) -> &str {
    let trimmed = spec.trim();
    if let Some(after_at) = trimmed.strip_prefix('@')
        && let Some(slash) = after_at.find('/')
    {
        let rest = &after_at[slash + 1..];
        if let Some(ver_at) = rest.find('@') {
            return &trimmed[..1 + slash + 1 + ver_at];
        }
        return trimmed;
    }
    trimmed.split_once('@').map(|(n, _)| n).unwrap_or(trimmed)
}

/// Split a `name@version` spec into `(name, Option<version>)` for non-scoped tools (`mise`, `cargo`).
pub fn split_name_version(spec: &str) -> (&str, Option<&str>) {
    let trimmed = spec.trim();
    match trimmed.split_once('@') {
        Some((name, ver)) if !ver.is_empty() => (name.trim(), Some(ver.trim())),
        _ => (trimmed, None),
    }
}

/// Normalize Python package names per PEP 503 (`-`, `_`, `.` treated identically, case-insensitive).
pub fn normalize_py_name(raw: &str) -> String {
    let trimmed = raw.trim();
    // Strip version/extras specifiers (e.g. `ruff>=0.4`, `ruff==0.5.0`, `ruff[extra]`).
    let base = trimmed
        .split(['=', '<', '>', '!', '~', '@', '['])
        .next()
        .unwrap_or(trimmed);
    let mut out = String::with_capacity(base.len());
    let mut prev_dash = false;
    for ch in base.chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        }
    }
    out
}
