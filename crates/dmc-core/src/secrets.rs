use std::sync::{Arc, Mutex};

use crate::error::Result;

/// Contract for resolving `secret("...")` references in MiniJinja templates.
///
/// Milestone 1 registers `PlaceholderSecretResolver` for offline validation;
/// Milestone 2 plugs in `ProtonPassResolver` (`pass-cli`) and `AgeDecryptor`.
pub trait SecretResolver: Send + Sync {
    fn resolve(&self, uri: &str) -> Result<String>;

    /// Returns true if resolved values are dummy placeholders safe for logs/CI/dry-render.
    fn is_placeholder(&self) -> bool {
        false
    }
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
}
