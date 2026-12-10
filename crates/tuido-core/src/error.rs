//! The error type shared by every tuido crate.

use std::path::PathBuf;

use crate::protocol::ErrorBody;

/// Errors produced by `tuido-core`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The feature exists in the skeleton's API but has no implementation yet.
    #[error("not implemented yet: {0}")]
    NotImplemented(&'static str),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid config {}: {source}", path.display())]
    Config {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    /// An invalid `[otel]` value in `config.toml`.
    #[error("invalid [otel] config: {0}")]
    Telemetry(String),
    #[error("cannot determine home directory; set TUIDO_HOME")]
    NoHome,
    /// The service is not running and could not be started.
    #[error("service unavailable: {0}")]
    ServiceUnavailable(String),
    /// A value the caller supplied is unusable (e.g. an unbalanced quote).
    #[error("invalid: {0}")]
    Invalid(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    /// The service answered a request with an error.
    #[error("service error ({:?}): {}", .0.code, .0.message)]
    Service(ErrorBody),
}

pub type Result<T> = std::result::Result<T, Error>;
