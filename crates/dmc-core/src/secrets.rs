use std::sync::{Arc, Mutex};

use crate::error::{CoreError, Result};

/// Contract for resolving `secret("...")` references in MiniJinja templates
/// and decrypting `.age` secret files.
///
/// Milestone 1 registers `PlaceholderSecretResolver` for offline validation;
/// Milestone 2 plugs in `ProtonPassResolver` (`pass-cli`) and `AgeDecryptor`.
pub trait SecretResolver: Send + Sync {
    fn resolve(&self, uri: &str) -> Result<String>;

    /// Returns true if resolved values are dummy placeholders safe for logs/CI/dry-render.
    fn is_placeholder(&self) -> bool {
        false
    }

    /// Decrypt age-encrypted bytes (`.age` / `.tmpl.age`).
    ///
    /// Default implementation returns an error when no `AgeDecryptor` is wired in.
    fn decrypt_age(
        &self,
        source_name: &str,
        _ciphertext: &[u8],
        _identity_override: Option<&str>,
    ) -> Result<Vec<u8>> {
        Err(CoreError::Secret {
            uri: source_name.to_string(),
            message: "age decryption is not configured for this secret resolver".to_string(),
        })
    }
}

/// Validate a Proton Pass `pass://Vault/Item/Field` URI reference.
pub fn validate_pass_uri(uri: &str) -> Result<()> {
    let trimmed = uri.trim();
    let Some(rest) = trimmed.strip_prefix("pass://") else {
        return Err(CoreError::Secret {
            uri: uri.to_string(),
            message: "expected URI starting with 'pass://'".to_string(),
        });
    };
    // Strip optional query string (e.g. `?totp=uri`).
    let path_part = rest.split('?').next().unwrap_or(rest);
    let segments: Vec<&str> = path_part.split('/').collect();
    if segments.len() < 3 || segments.iter().any(|s| s.trim().is_empty()) {
        return Err(CoreError::Secret {
            uri: uri.to_string(),
            message: "expected 'pass://<vault>/<item>/<field>' with non-empty segments".to_string(),
        });
    }
    Ok(())
}

/// Redact any occurrence of a resolved secret string from diagnostic output.
pub fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    text.replace(secret, "[REDACTED]")
}

/// Dry-render resolver used by `dmc validate` and non-interactive template checks.
#[derive(Debug, Default)]
pub struct PlaceholderSecretResolver;

impl SecretResolver for PlaceholderSecretResolver {
    fn resolve(&self, uri: &str) -> Result<String> {
        Ok(format!("<<SECRET:{uri}>>"))
    }

    fn is_placeholder(&self) -> bool {
        true
    }
}

/// Wrapper that records every secret URI referenced while rendering a template.
#[derive(Clone)]
pub struct RecordingSecretResolver {
    inner: Arc<dyn SecretResolver>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl RecordingSecretResolver {
    pub fn new(inner: Arc<dyn SecretResolver>) -> Self {
        Self {
            inner,
            seen: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn recorded_uris(&self) -> Vec<String> {
        self.seen.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl SecretResolver for RecordingSecretResolver {
    fn resolve(&self, uri: &str) -> Result<String> {
        if let Ok(mut guard) = self.seen.lock() {
            guard.push(uri.to_string());
        }
        self.inner.resolve(uri)
    }

    fn is_placeholder(&self) -> bool {
        self.inner.is_placeholder()
    }

    fn decrypt_age(
        &self,
        source_name: &str,
        ciphertext: &[u8],
        identity_override: Option<&str>,
    ) -> Result<Vec<u8>> {
        self.inner
            .decrypt_age(source_name, ciphertext, identity_override)
    }
}
