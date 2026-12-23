use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use age::armor::ArmoredReader;
use age::secrecy::SecretString;
use dmc_core::command::{CommandRunner, CommandSpec};
use dmc_core::model::expand_target_path;
use dmc_core::provider::ProviderHealth;
use dmc_core::{
    CoreError, Result, SecretResolver, SecretsConfig, redact_secret, validate_pass_uri,
};

/// Official Proton Pass CLI (`pass-cli`) resolver with per-Sync in-memory caching.
///
/// Security invariants:
/// - Never logs or includes plaintext secrets in error messages.
/// - Never persists resolved secrets to disk or the State Ledger.
/// - Caches resolved `pass://` URIs in memory only for the lifetime of this instance (one Sync).
pub struct ProtonPassResolver {
    runner: Arc<dyn CommandRunner>,
    cache: Mutex<HashMap<String, String>>,
}

impl ProtonPassResolver {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn cached_len(&self) -> usize {
        self.cache.lock().map(|c| c.len()).unwrap_or(0)
    }

    /// Check `pass-cli` availability and session state non-interactively (`pass-cli info`).
    pub fn health_check(runner: &dyn CommandRunner) -> ProviderHealth {
        if runner.which("pass-cli").is_none() {
            return ProviderHealth {
                provider: "pass-cli".to_string(),
                available: false,
                detail: "pass-cli not found on PATH".to_string(),
            };
        }
        match runner.run(&CommandSpec::new("pass-cli", ["info"]).interactive(false)) {
            Ok(out) if out.success() => ProviderHealth {
                provider: "pass-cli".to_string(),
                available: true,
                detail: "authenticated session ready".to_string(),
            },
            Ok(out) => {
                let reason = out.stderr.trim();
                let detail = if reason.is_empty() {
                    "not authenticated (run `pass-cli login`)".to_string()
                } else {
                    format!("not ready: {reason}")
                };
                ProviderHealth {
                    provider: "pass-cli".to_string(),
                    available: false,
                    detail,
                }
            }
            Err(err) => ProviderHealth {
                provider: "pass-cli".to_string(),
                available: false,
                detail: format!("failed to query pass-cli info: {err}"),
            },
        }
    }
}

fn strip_single_trailing_newline(s: &str) -> String {
    let stripped = s.strip_suffix('\n').unwrap_or(s);
    stripped.strip_suffix('\r').unwrap_or(stripped).to_string()
}

impl SecretResolver for ProtonPassResolver {
    fn resolve(&self, uri: &str) -> Result<String> {
        let trimmed = uri.trim();
        validate_pass_uri(trimmed)?;

        if let Some(cached) = self.cache.lock().ok().and_then(|c| c.get(trimmed).cloned()) {
            return Ok(cached);
        }

        if self.runner.which("pass-cli").is_none() {
            return Err(CoreError::Secret {
                uri: trimmed.to_string(),
                message:
                    "pass-cli not found on PATH; install Proton Pass CLI and run `pass-cli login`"
                        .to_string(),
            });
        }

        let out = self
            .runner
            .run(&CommandSpec::new("pass-cli", ["item", "view", trimmed]).interactive(false))
            .map_err(|e| CoreError::Secret {
                uri: trimmed.to_string(),
                message: format!("failed to run pass-cli: {e}"),
            })?;

        if !out.success() {
            let err_msg = redact_secret(out.stderr.trim(), out.stdout.trim());
            let detail = if err_msg.is_empty() {
                format!(
                    "pass-cli exited with status {} (run `pass-cli login` if session expired)",
                    out.status_code
                )
            } else {
                err_msg
            };
            return Err(CoreError::Secret {
                uri: trimmed.to_string(),
                message: detail,
            });
        }

        // Preserve intentional leading/trailing whitespace; strip only the CLI's single trailing newline.
        let secret = strip_single_trailing_newline(&out.stdout);
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(trimmed.to_string(), secret.clone());
        }
        Ok(secret)
    }
}

/// Built-in native `age` decryptor supporting:
/// - Local X25519 identity files (`AGE-SECRET-KEY-1...`)
/// - Passphrases (`scrypt`) sourced from `pass://` or an environment variable
/// - Local OpenSSH private keys (`id_ed25519`, `id_rsa`, including passphrase-protected keys)
/// - Proton Pass `pass://` references returning an X25519 key or SSH private key
pub struct AgeDecryptor {
    config: SecretsConfig,
    home_dir: PathBuf,
    pass_resolver: Arc<dyn SecretResolver>,
}

impl AgeDecryptor {
    pub fn new(
        config: SecretsConfig,
        home_dir: PathBuf,
        pass_resolver: Arc<dyn SecretResolver>,
    ) -> Self {
        Self {
            config,
            home_dir,
            pass_resolver,
        }
    }

    /// Decrypt binary or ASCII-armored `age` ciphertext in memory.
    pub fn decrypt(
        &self,
        source_name: &str,
        ciphertext: &[u8],
        identity_override: Option<&str>,
    ) -> Result<Vec<u8>> {
        let mut identities: Vec<Box<dyn age::Identity>> = Vec::new();
        let passphrase = self.load_passphrase(source_name)?;

        if let Some(override_ref) = identity_override
            && !override_ref.trim().is_empty()
        {
            let trimmed = override_ref.trim();
            if trimmed.starts_with("pass://") {
                let raw = self.pass_resolver.resolve(trimmed)?;
                self.push_identities_from_text(
                    source_name,
                    &raw,
                    passphrase.as_deref(),
                    &mut identities,
                )?;
            } else {
                let path = expand_local_path(trimmed, &self.home_dir);
                self.push_identities_from_file(
                    source_name,
                    &path,
                    passphrase.as_deref(),
                    &mut identities,
                )?;
            }
        } else {
            if let Some(path_str) = &self.config.age_identity_file {
                let path = expand_local_path(path_str, &self.home_dir);
                self.push_identities_from_file(
                    source_name,
                    &path,
                    passphrase.as_deref(),
                    &mut identities,
                )?;
            }
            if let Some(ssh_str) = &self.config.age_ssh_key {
                let path = expand_local_path(ssh_str, &self.home_dir);
                self.push_ssh_identity_from_file(
                    source_name,
                    &path,
                    passphrase.as_deref(),
                    &mut identities,
                )?;
            }
            if let Some(id_ref) = &self.config.age_identity_ref {
                let raw = self.pass_resolver.resolve(id_ref)?;
                self.push_identities_from_text(
                    source_name,
                    &raw,
                    passphrase.as_deref(),
                    &mut identities,
                )?;
            }
        }

        if let Some(pass) = passphrase {
            identities.push(Box::new(age::scrypt::Identity::new(SecretString::from(
                pass,
            ))));
        }

        if identities.is_empty() {
            return Err(CoreError::Secret {
                uri: source_name.to_string(),
                message: "no age identity configured (set [secrets].age_identity_file, age_ssh_key, age_identity_ref, age_passphrase_ref, or age_passphrase_env)".to_string(),
            });
        }

        let armored = ArmoredReader::new(ciphertext);
        let decryptor = age::Decryptor::new(armored).map_err(|e| CoreError::Secret {
            uri: source_name.to_string(),
            message: format!("failed to parse age header: {e}"),
        })?;
        let mut reader = decryptor
            .decrypt(identities.iter().map(|i| i.as_ref()))
            .map_err(|e| CoreError::Secret {
                uri: source_name.to_string(),
                message: format!("age decryption failed: {e}"),
            })?;
        let mut plaintext = Vec::new();
        reader
            .read_to_end(&mut plaintext)
            .map_err(|e| CoreError::Secret {
                uri: source_name.to_string(),
                message: format!("failed reading decrypted age stream: {e}"),
            })?;
        Ok(plaintext)
    }

    fn load_passphrase(&self, source_name: &str) -> Result<Option<String>> {
        if let Some(pass_ref) = &self.config.age_passphrase_ref {
            return Ok(Some(self.pass_resolver.resolve(pass_ref)?));
        }
        if let Some(env_name) = &self.config.age_passphrase_env {
            let trimmed = env_name.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            return match std::env::var(trimmed) {
                Ok(val) if !val.is_empty() => Ok(Some(val)),
                _ => Err(CoreError::Secret {
                    uri: source_name.to_string(),
                    message: format!("environment variable '{trimmed}' is not set or empty"),
                }),
            };
        }
        Ok(None)
    }

    fn push_identities_from_file(
        &self,
        source_name: &str,
        path: &Path,
        passphrase: Option<&str>,
        out: &mut Vec<Box<dyn age::Identity>>,
    ) -> Result<()> {
        let content = std::fs::read_to_string(path).map_err(|e| CoreError::Secret {
            uri: source_name.to_string(),
            message: format!("failed to read age identity file '{}': {e}", path.display()),
        })?;
        self.push_identities_from_text(source_name, &content, passphrase, out)
    }

    fn push_ssh_identity_from_file(
        &self,
        source_name: &str,
        path: &Path,
        passphrase: Option<&str>,
        out: &mut Vec<Box<dyn age::Identity>>,
    ) -> Result<()> {
        let content = std::fs::read_to_string(path).map_err(|e| CoreError::Secret {
            uri: source_name.to_string(),
            message: format!("failed to read SSH key '{}': {e}", path.display()),
        })?;
        let label = path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string);
        push_ssh_identity(source_name, &content, label, passphrase, out)
    }

    fn push_identities_from_text(
        &self,
        source_name: &str,
        content: &str,
        passphrase: Option<&str>,
        out: &mut Vec<Box<dyn age::Identity>>,
    ) -> Result<()> {
        if content.contains("PRIVATE KEY-----") {
            return push_ssh_identity(source_name, content, None, passphrase, out);
        }
        let mut parsed_any = false;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Ok(id) = age::x25519::Identity::from_str(trimmed) {
                out.push(Box::new(id));
                parsed_any = true;
            } else {
                return Err(CoreError::Secret {
                    uri: source_name.to_string(),
                    message: "failed to parse age x25519 identity line".to_string(),
                });
            }
        }
        if !parsed_any {
            return Err(CoreError::Secret {
                uri: source_name.to_string(),
                message: "age identity content contained no usable keys".to_string(),
            });
        }
        Ok(())
    }
}

fn push_ssh_identity(
    source_name: &str,
    pem: &str,
    label: Option<String>,
    passphrase: Option<&str>,
    out: &mut Vec<Box<dyn age::Identity>>,
) -> Result<()> {
    let identity =
        age::ssh::Identity::from_buffer(Cursor::new(pem.as_bytes()), label).map_err(|e| {
            CoreError::Secret {
                uri: source_name.to_string(),
                message: format!("failed to parse SSH identity: {e}"),
            }
        })?;
    match identity {
        age::ssh::Identity::Unencrypted(key) => {
            out.push(Box::new(age::ssh::Identity::Unencrypted(key)));
            Ok(())
        }
        age::ssh::Identity::Encrypted(enc) => {
            let Some(pass) = passphrase else {
                return Err(CoreError::Secret {
                    uri: source_name.to_string(),
                    message: "SSH private key is passphrase-protected; configure age_passphrase_ref or age_passphrase_env".to_string(),
                });
            };
            let decrypted = enc
                .decrypt(SecretString::from(pass.to_string()))
                .map_err(|e| CoreError::Secret {
                    uri: source_name.to_string(),
                    message: format!("failed to unlock SSH private key: {e}"),
                })?;
            out.push(Box::new(age::ssh::Identity::Unencrypted(decrypted)));
            Ok(())
        }
        age::ssh::Identity::Unsupported(_) => Err(CoreError::Secret {
            uri: source_name.to_string(),
            message: "unsupported SSH key type for age decryption (use ssh-ed25519 or ssh-rsa)"
                .to_string(),
        }),
    }
}

fn expand_local_path(raw: &str, home_dir: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let mut out = home_dir.to_path_buf();
        for seg in rest.replace('\\', "/").split('/') {
            if !seg.is_empty() {
                out.push(seg);
            }
        }
        out
    } else {
        expand_target_path(&trimmed.replace('\\', "/"), home_dir)
    }
}

/// Combined `SecretResolver` wiring `ProtonPassResolver` (for `pass://`) and `AgeDecryptor` (for `.age`).
pub struct CompositeSecretResolver {
    pass_resolver: Arc<dyn SecretResolver>,
    age_decryptor: AgeDecryptor,
}

impl CompositeSecretResolver {
    pub fn new(
        pass_resolver: Arc<dyn SecretResolver>,
        config: SecretsConfig,
        home_dir: PathBuf,
    ) -> Self {
        let age_decryptor = AgeDecryptor::new(config, home_dir, Arc::clone(&pass_resolver));
        Self {
            pass_resolver,
            age_decryptor,
        }
    }
}

impl SecretResolver for CompositeSecretResolver {
    fn resolve(&self, uri: &str) -> Result<String> {
        self.pass_resolver.resolve(uri)
    }

    fn is_placeholder(&self) -> bool {
        self.pass_resolver.is_placeholder()
    }

    fn decrypt_age(
        &self,
        source_name: &str,
        ciphertext: &[u8],
        identity_override: Option<&str>,
    ) -> Result<Vec<u8>> {
        self.age_decryptor
            .decrypt(source_name, ciphertext, identity_override)
    }
}
