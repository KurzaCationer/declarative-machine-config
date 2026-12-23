use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use dmc_core::model::{DesiredRegistryValue, DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, RegistryValueType, Result};

/// Typed Windows Registry value read from or written to a `WindowsRegistryBackend`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryData {
    String(String),
    ExpandString(String),
    Dword(u32),
    Qword(u64),
    MultiString(Vec<String>),
}

impl RegistryData {
    pub fn reg_type_name(&self) -> &'static str {
        match self {
            Self::String(_) => "REG_SZ",
            Self::ExpandString(_) => "REG_EXPAND_SZ",
            Self::Dword(_) => "REG_DWORD",
            Self::Qword(_) => "REG_QWORD",
            Self::MultiString(_) => "REG_MULTI_SZ",
        }
    }

    pub fn display_value(&self) -> String {
        match self {
            Self::String(s) | Self::ExpandString(s) => s.clone(),
            Self::Dword(n) => n.to_string(),
            Self::Qword(n) => n.to_string(),
            Self::MultiString(items) => items.join(r"\0"),
        }
    }
}

/// Platform seam for reading/writing Windows Registry values without spawning `reg.exe`.
pub trait WindowsRegistryBackend: Send + Sync {
    fn is_available(&self) -> bool;
    fn read_value(&self, key: &str, name: &str) -> Result<Option<RegistryData>>;
    fn write_value(&self, key: &str, name: &str, data: &RegistryData) -> Result<()>;
    fn delete_value(&self, key: &str, name: &str) -> Result<()>;
}

/// Production backend used on Windows, calling native `advapi32.dll` Registry APIs directly.
#[cfg(windows)]
#[derive(Debug, Default)]
pub struct NativeWindowsRegistry;

#[cfg(windows)]
mod native {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_CONFIG, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
        HKEY_USERS, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ,
        REG_OPTION_NON_VOLATILE, REG_QWORD, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW,
        RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };

    use super::*;

    struct KeyGuard(HKEY);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn value_name_wide(name: &str) -> Option<Vec<u16>> {
        if name == "@" {
            None
        } else {
            Some(to_wide(name))
        }
    }

    fn parse_hive_and_subkey(key: &str) -> Result<(HKEY, &str)> {
        let trimmed = key.trim();
        let (hive_raw, subkey_raw) = trimmed.split_once('\\').unwrap_or((trimmed, ""));
        let subkey = subkey_raw.trim_start_matches('\\');
        let root = match hive_raw.to_ascii_uppercase().as_str() {
            "HKCU" | "HKEY_CURRENT_USER" => HKEY_CURRENT_USER,
            "HKLM" | "HKEY_LOCAL_MACHINE" => HKEY_LOCAL_MACHINE,
            "HKU" | "HKEY_USERS" => HKEY_USERS,
            "HKCR" | "HKEY_CLASSES_ROOT" => HKEY_CLASSES_ROOT,
            "HKCC" | "HKEY_CURRENT_CONFIG" => HKEY_CURRENT_CONFIG,
            other => {
                return Err(CoreError::Provider {
                    provider: "os-registry".into(),
                    resource_id: key.to_string(),
                    message: format!("unsupported registry hive '{other}'"),
                });
            }
        };
        Ok((root, subkey))
    }

    fn decode_utf16_bytes(buf: &[u8]) -> Vec<u16> {
        buf.as_chunks::<2>()
            .0
            .iter()
            .map(|&chunk| u16::from_le_bytes(chunk))
            .collect()
    }

    fn decode_registry_data(
        key: &str,
        name: &str,
        value_type: REG_VALUE_TYPE,
        buf: &[u8],
    ) -> Result<RegistryData> {
        match value_type {
            REG_SZ => {
                let mut units = decode_utf16_bytes(buf);
                while units.last() == Some(&0) {
                    units.pop();
                }
                Ok(RegistryData::String(String::from_utf16_lossy(&units)))
            }
            REG_EXPAND_SZ => {
                let mut units = decode_utf16_bytes(buf);
                while units.last() == Some(&0) {
                    units.pop();
                }
                Ok(RegistryData::ExpandString(String::from_utf16_lossy(&units)))
            }
            REG_DWORD => {
                if buf.len() < 4 {
                    return Err(CoreError::Provider {
                        provider: "os-registry".into(),
                        resource_id: format!("{key}\\{name}"),
                        message: format!("invalid REG_DWORD byte length {}", buf.len()),
                    });
                }
                Ok(RegistryData::Dword(u32::from_le_bytes([
                    buf[0], buf[1], buf[2], buf[3],
                ])))
            }
            REG_QWORD => {
                if buf.len() < 8 {
                    return Err(CoreError::Provider {
                        provider: "os-registry".into(),
                        resource_id: format!("{key}\\{name}"),
                        message: format!("invalid REG_QWORD byte length {}", buf.len()),
                    });
                }
                Ok(RegistryData::Qword(u64::from_le_bytes([
                    buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
                ])))
            }
            REG_MULTI_SZ => {
                let mut units = decode_utf16_bytes(buf);
                while units.last() == Some(&0) {
                    units.pop();
                }
                if units.is_empty() {
                    return Ok(RegistryData::MultiString(Vec::new()));
                }
                let items = units
                    .split(|&u| u == 0)
                    .map(String::from_utf16_lossy)
                    .collect();
                Ok(RegistryData::MultiString(items))
            }
            other => Err(CoreError::Provider {
                provider: "os-registry".into(),
                resource_id: format!("{key}\\{name}"),
                message: format!("unsupported Windows registry value type code {other}"),
            }),
        }
    }

    fn encode_registry_data(data: &RegistryData) -> (REG_VALUE_TYPE, Vec<u8>) {
        match data {
            RegistryData::String(s) => {
                let bytes = to_wide(s).into_iter().flat_map(u16::to_le_bytes).collect();
                (REG_SZ, bytes)
            }
            RegistryData::ExpandString(s) => {
                let bytes = to_wide(s).into_iter().flat_map(u16::to_le_bytes).collect();
                (REG_EXPAND_SZ, bytes)
            }
            RegistryData::Dword(v) => (REG_DWORD, v.to_le_bytes().to_vec()),
            RegistryData::Qword(v) => (REG_QWORD, v.to_le_bytes().to_vec()),
            RegistryData::MultiString(items) => {
                let mut units = Vec::new();
                for item in items {
                    units.extend(OsStr::new(item).encode_wide());
                    units.push(0);
                }
                if units.is_empty() {
                    units.push(0);
                }
                units.push(0);
                let bytes = units.into_iter().flat_map(u16::to_le_bytes).collect();
                (REG_MULTI_SZ, bytes)
            }
        }
    }

    impl WindowsRegistryBackend for NativeWindowsRegistry {
        fn is_available(&self) -> bool {
            true
        }

        fn read_value(&self, key: &str, name: &str) -> Result<Option<RegistryData>> {
            let (root, subkey) = parse_hive_and_subkey(key)?;
            let subkey_w = to_wide(subkey);
            let name_w = value_name_wide(name);
            let name_ptr = name_w.as_ref().map_or(ptr::null(), |v| v.as_ptr());

            let mut hkey: HKEY = ptr::null_mut();
            let status =
                unsafe { RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_QUERY_VALUE, &mut hkey) };
            if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
                return Ok(None);
            }
            if status != ERROR_SUCCESS {
                return Err(CoreError::Provider {
                    provider: "os-registry".into(),
                    resource_id: format!("{key}\\{name}"),
                    message: format!("RegOpenKeyExW failed with Win32 error {status}"),
                });
            }
            let _guard = KeyGuard(hkey);

            let mut value_type: REG_VALUE_TYPE = 0;
            let mut size: u32 = 0;
            let status = unsafe {
                RegQueryValueExW(
                    hkey,
                    name_ptr,
                    ptr::null(),
                    &mut value_type,
                    ptr::null_mut(),
                    &mut size,
                )
            };
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if status != ERROR_SUCCESS && status != ERROR_MORE_DATA {
                return Err(CoreError::Provider {
                    provider: "os-registry".into(),
                    resource_id: format!("{key}\\{name}"),
                    message: format!("RegQueryValueExW failed with Win32 error {status}"),
                });
            }

            let mut buf = vec![0u8; size as usize];
            loop {
                let mut out_size = buf.len() as u32;
                let status = unsafe {
                    RegQueryValueExW(
                        hkey,
                        name_ptr,
                        ptr::null(),
                        &mut value_type,
                        if buf.is_empty() {
                            ptr::null_mut()
                        } else {
                            buf.as_mut_ptr()
                        },
                        &mut out_size,
                    )
                };
                if status == ERROR_MORE_DATA {
                    buf.resize(out_size as usize, 0);
                    continue;
                }
                if status == ERROR_FILE_NOT_FOUND {
                    return Ok(None);
                }
                if status != ERROR_SUCCESS {
                    return Err(CoreError::Provider {
                        provider: "os-registry".into(),
                        resource_id: format!("{key}\\{name}"),
                        message: format!("RegQueryValueExW failed with Win32 error {status}"),
                    });
                }
                buf.truncate(out_size as usize);
                break;
            }

            decode_registry_data(key, name, value_type, &buf).map(Some)
        }

        fn write_value(&self, key: &str, name: &str, data: &RegistryData) -> Result<()> {
            let (root, subkey) = parse_hive_and_subkey(key)?;
            let subkey_w = to_wide(subkey);
            let name_w = value_name_wide(name);
            let name_ptr = name_w.as_ref().map_or(ptr::null(), |v| v.as_ptr());

            let mut hkey: HKEY = ptr::null_mut();
            let status = unsafe {
                RegCreateKeyExW(
                    root,
                    subkey_w.as_ptr(),
                    0,
                    ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    ptr::null(),
                    &mut hkey,
                    ptr::null_mut(),
                )
            };
            if status != ERROR_SUCCESS {
                return Err(CoreError::Provider {
                    provider: "os-registry".into(),
                    resource_id: format!("{key}\\{name}"),
                    message: format!("RegCreateKeyExW failed with Win32 error {status}"),
                });
            }
            let _guard = KeyGuard(hkey);

            let (reg_type, bytes) = encode_registry_data(data);
            let status = unsafe {
                RegSetValueExW(
                    hkey,
                    name_ptr,
                    0,
                    reg_type,
                    bytes.as_ptr(),
                    bytes.len() as u32,
                )
            };
            if status != ERROR_SUCCESS {
                return Err(CoreError::Provider {
                    provider: "os-registry".into(),
                    resource_id: format!("{key}\\{name}"),
                    message: format!("RegSetValueExW failed with Win32 error {status}"),
                });
            }
            Ok(())
        }

        fn delete_value(&self, key: &str, name: &str) -> Result<()> {
            let (root, subkey) = parse_hive_and_subkey(key)?;
            let subkey_w = to_wide(subkey);
            let name_w = value_name_wide(name);
            let name_ptr = name_w.as_ref().map_or(ptr::null(), |v| v.as_ptr());

            let mut hkey: HKEY = ptr::null_mut();
            let status =
                unsafe { RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_SET_VALUE, &mut hkey) };
            if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
                return Ok(());
            }
            if status != ERROR_SUCCESS {
                return Err(CoreError::Provider {
                    provider: "os-registry".into(),
                    resource_id: format!("{key}\\{name}"),
                    message: format!("RegOpenKeyExW failed with Win32 error {status}"),
                });
            }
            let _guard = KeyGuard(hkey);

            let status = unsafe { RegDeleteValueW(hkey, name_ptr) };
            if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                Err(CoreError::Provider {
                    provider: "os-registry".into(),
                    resource_id: format!("{key}\\{name}"),
                    message: format!("RegDeleteValueW failed with Win32 error {status}"),
                })
            }
        }
    }
}

/// Stub backend used on non-Windows hosts where the native Win32 Registry API does not exist.
#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct UnavailableWindowsRegistry;

#[cfg(not(windows))]
impl WindowsRegistryBackend for UnavailableWindowsRegistry {
    fn is_available(&self) -> bool {
        false
    }

    fn read_value(&self, _key: &str, _name: &str) -> Result<Option<RegistryData>> {
        Ok(None)
    }

    fn write_value(&self, key: &str, name: &str, _data: &RegistryData) -> Result<()> {
        Err(CoreError::Provider {
            provider: "os-registry".into(),
            resource_id: format!("{key}\\{name}"),
            message: "Windows Registry is only available on Windows".into(),
        })
    }

    fn delete_value(&self, key: &str, name: &str) -> Result<()> {
        Err(CoreError::Provider {
            provider: "os-registry".into(),
            resource_id: format!("{key}\\{name}"),
            message: "Windows Registry is only available on Windows".into(),
        })
    }
}

pub fn default_registry_backend() -> Arc<dyn WindowsRegistryBackend> {
    #[cfg(windows)]
    {
        Arc::new(NativeWindowsRegistry)
    }
    #[cfg(not(windows))]
    {
        Arc::new(UnavailableWindowsRegistry)
    }
}

/// In-memory `WindowsRegistryBackend` for cross-platform Layer 2 unit tests.
#[derive(Debug, Default)]
pub struct InMemoryWindowsRegistry {
    values: Mutex<BTreeMap<(String, String), RegistryData>>,
}

impl InMemoryWindowsRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn map_key(key: &str, name: &str) -> (String, String) {
        (
            key.trim().trim_end_matches('\\').to_ascii_lowercase(),
            name.trim().to_ascii_lowercase(),
        )
    }

    pub fn set(&self, key: &str, name: &str, data: RegistryData) {
        self.values
            .lock()
            .unwrap()
            .insert(Self::map_key(key, name), data);
    }

    pub fn get(&self, key: &str, name: &str) -> Option<RegistryData> {
        self.values
            .lock()
            .unwrap()
            .get(&Self::map_key(key, name))
            .cloned()
    }
}

impl WindowsRegistryBackend for InMemoryWindowsRegistry {
    fn is_available(&self) -> bool {
        true
    }

    fn read_value(&self, key: &str, name: &str) -> Result<Option<RegistryData>> {
        Ok(self.get(key, name))
    }

    fn write_value(&self, key: &str, name: &str, data: &RegistryData) -> Result<()> {
        self.set(key, name, data.clone());
        Ok(())
    }

    fn delete_value(&self, key: &str, name: &str) -> Result<()> {
        self.values
            .lock()
            .unwrap()
            .remove(&Self::map_key(key, name));
        Ok(())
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

pub(crate) fn parse_registry_data(reg_type: &str, raw_data: &str) -> Result<RegistryData> {
    match reg_type.trim().to_ascii_uppercase().as_str() {
        "REG_SZ" => Ok(RegistryData::String(raw_data.to_string())),
        "REG_EXPAND_SZ" => Ok(RegistryData::ExpandString(raw_data.to_string())),
        "REG_DWORD" => {
            let v = parse_reg_int(raw_data)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| CoreError::Provider {
                    provider: "os-registry".into(),
                    resource_id: raw_data.to_string(),
                    message: format!("invalid REG_DWORD value '{raw_data}'"),
                })?;
            Ok(RegistryData::Dword(v))
        }
        "REG_QWORD" => {
            let v = parse_reg_int(raw_data).ok_or_else(|| CoreError::Provider {
                provider: "os-registry".into(),
                resource_id: raw_data.to_string(),
                message: format!("invalid REG_QWORD value '{raw_data}'"),
            })?;
            Ok(RegistryData::Qword(v))
        }
        "REG_MULTI_SZ" => {
            let items = if raw_data.is_empty() {
                Vec::new()
            } else {
                raw_data.split(r"\0").map(str::to_string).collect()
            };
            Ok(RegistryData::MultiString(items))
        }
        other => Err(CoreError::Provider {
            provider: "os-registry".into(),
            resource_id: raw_data.to_string(),
            message: format!("unsupported registry value type '{other}'"),
        }),
    }
}

pub(crate) fn desired_to_registry_data(reg: &DesiredRegistryValue) -> Result<RegistryData> {
    match reg.value_type {
        RegistryValueType::String => reg
            .value_json
            .as_str()
            .map(|s| RegistryData::String(s.to_string()))
            .ok_or_else(|| CoreError::Provider {
                provider: "os-registry".into(),
                resource_id: reg.canonical_item_id(),
                message: "expected string registry value".into(),
            }),
        RegistryValueType::ExpandString => reg
            .value_json
            .as_str()
            .map(|s| RegistryData::ExpandString(s.to_string()))
            .ok_or_else(|| CoreError::Provider {
                provider: "os-registry".into(),
                resource_id: reg.canonical_item_id(),
                message: "expected string registry value".into(),
            }),
        RegistryValueType::Dword => reg
            .value_json
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(RegistryData::Dword)
            .ok_or_else(|| CoreError::Provider {
                provider: "os-registry".into(),
                resource_id: reg.canonical_item_id(),
                message: "expected 32-bit unsigned integer registry value".into(),
            }),
        RegistryValueType::Qword => {
            reg.value_json
                .as_u64()
                .map(RegistryData::Qword)
                .ok_or_else(|| CoreError::Provider {
                    provider: "os-registry".into(),
                    resource_id: reg.canonical_item_id(),
                    message: "expected unsigned integer registry value".into(),
                })
        }
        RegistryValueType::MultiString => {
            let arr = reg
                .value_json
                .as_array()
                .ok_or_else(|| CoreError::Provider {
                    provider: "os-registry".into(),
                    resource_id: reg.canonical_item_id(),
                    message: "expected array of strings for multi_string registry value".into(),
                })?;
            let items = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            Ok(RegistryData::MultiString(items))
        }
    }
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
pub struct WindowsRegistryProvider {
    backend: Arc<dyn WindowsRegistryBackend>,
}

impl Default for WindowsRegistryProvider {
    fn default() -> Self {
        Self::with_backend(default_registry_backend())
    }
}

impl WindowsRegistryProvider {
    pub fn with_backend(backend: Arc<dyn WindowsRegistryBackend>) -> Self {
        Self { backend }
    }
}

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
        _ctx: &ProviderContext<'_>,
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
        if !self.backend.is_available() {
            return Ok(InspectState::Absent);
        }
        let desired = desired_to_registry_data(reg)?;
        match self.backend.read_value(&reg.key_normalized, &reg.name)? {
            None => Ok(InspectState::Absent),
            Some(live) if live == desired => {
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
                    live.display_value(),
                    live.reg_type_name(),
                    desired.display_value(),
                    desired.reg_type_name()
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
        _ctx: &ProviderContext<'_>,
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
        let live_before = self.backend.read_value(&reg.key_normalized, &reg.name)?;
        let desired_data = desired_to_registry_data(reg)?;
        self.backend
            .write_value(&reg.key_normalized, &reg.name, &desired_data)?;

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
                    "reg_type": before.reg_type_name(),
                    "raw_data": before.display_value(),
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

    fn prune(&self, _ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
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
            let data = parse_registry_data(reg_type, raw_data)?;
            self.backend.write_value(key, name, &data)?;
            Ok(ApplyOutcome::Pruned {
                message: format!("restored prior os-registry:{}", entry.id),
            })
        } else {
            self.backend.delete_value(key, name)?;
            Ok(ApplyOutcome::Pruned {
                message: format!("removed tool-created os-registry:{}", entry.id),
            })
        }
    }

    fn health_check(&self, _ctx: &ProviderContext<'_>) -> ProviderHealth {
        let available = self.backend.is_available();
        ProviderHealth {
            provider: "os-registry".to_string(),
            available,
            detail: if available {
                "native Win32 Registry API ready".to_string()
            } else {
                "native Win32 Registry API unavailable (Windows only)".to_string()
            },
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteKeyW};

    use super::*;

    struct TestKeyCleanup {
        subkey: String,
    }

    impl Drop for TestKeyCleanup {
        fn drop(&mut self) {
            let wide: Vec<u16> = OsStr::new(&self.subkey)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            unsafe {
                RegDeleteKeyW(HKEY_CURRENT_USER, wide.as_ptr());
            }
        }
    }

    #[test]
    fn native_windows_registry_round_trips_all_value_types_in_guid_key() {
        let subkey = format!(r"Software\dmc-test-{}", uuid::Uuid::new_v4());
        let key = format!(r"HKCU\{subkey}");
        let _cleanup = TestKeyCleanup { subkey };
        let backend = NativeWindowsRegistry;

        let cases = [
            ("@", RegistryData::String("default-val".into())),
            ("Str", RegistryData::String("hello".into())),
            (
                "Exp",
                RegistryData::ExpandString(r"%USERPROFILE%\bin".into()),
            ),
            ("Dw", RegistryData::Dword(42)),
            ("Qw", RegistryData::Qword(0x0102_0304_0506_0708)),
            (
                "Multi",
                RegistryData::MultiString(vec!["alpha".into(), "beta".into()]),
            ),
            ("MultiEmpty", RegistryData::MultiString(Vec::new())),
        ];

        for (name, expected) in &cases {
            assert_eq!(backend.read_value(&key, name).unwrap(), None);
            backend.write_value(&key, name, expected).unwrap();
            assert_eq!(
                backend.read_value(&key, name).unwrap().as_ref(),
                Some(expected)
            );
            backend.delete_value(&key, name).unwrap();
            assert_eq!(backend.read_value(&key, name).unwrap(), None);
        }
        // Idempotent delete on missing value/key.
        backend.delete_value(&key, "DoesNotExist").unwrap();
    }
}
