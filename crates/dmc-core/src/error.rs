use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, CoreError>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("TOML parse error in {path}: {source}")]
    TomlParse {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("missing manifest: {0}")]
    ManifestNotFound(PathBuf),

    #[error("missing feature '{feature}' referenced by '{from}'")]
    MissingFeature { feature: String, from: String },

    #[error("circular feature include detected: {cycle}")]
    FeatureCycle { cycle: String },

    #[error("{message} (found legacy path {path})")]
    LegacyLayout { path: PathBuf, message: String },

    #[error("duplicate feature '{name}': found both {flat_path} and {dir_path}; keep only one")]
    DuplicateFeature {
        name: String,
        flat_path: PathBuf,
        dir_path: PathBuf,
    },

    #[error("feature directory '{name}' at {dir} is missing feature.toml")]
    IncompleteFeatureDir { name: String, dir: PathBuf },

    #[error("incompatible platform for machine '{machine_id}': {detail}")]
    IncompatiblePlatform { machine_id: String, detail: String },

    #[error("manifest validation failed with {0} error(s)")]
    ValidationFailed(usize),

    #[error("resource collision for '{resource_id}' on machine '{machine_id}': {detail}")]
    ResourceCollision {
        machine_id: String,
        resource_id: String,
        detail: String,
    },

    #[error("template error in {source_path}: {message}")]
    Template {
        source_path: PathBuf,
        message: String,
    },

    #[error("secret resolution failed for '{uri}': {message}")]
    Secret { uri: String, message: String },

    #[error("command execution failed: {0}")]
    Command(String),

    #[error("provider '{provider}' failed for '{resource_id}': {message}")]
    Provider {
        provider: String,
        resource_id: String,
        message: String,
    },

    #[error("elevation error: {0}")]
    Elevation(String),

    #[error("invalid path '{path}': {reason}")]
    InvalidPath { path: String, reason: String },

    #[error("invalid resource id '{0}'")]
    InvalidResourceId(String),

    #[error("user cancelled operation")]
    Cancelled,
}

impl CoreError {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
