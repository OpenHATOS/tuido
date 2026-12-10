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
    /// Shown as the message alone: the service's `not found:` and `conflict:`
    /// prefixes carry meaning, `invalid request:` doesn't and is dropped.
    #[error("{}", service_message(.0))]
    Service(ErrorBody),
}

fn service_message(e: &ErrorBody) -> &str {
    e.message
        .strip_prefix("invalid request: ")
        .unwrap_or(&e.message)
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ErrorCode;

    fn svc(code: ErrorCode, message: &str) -> String {
        Error::Service(ErrorBody {
            code,
            message: message.into(),
        })
        .to_string()
    }

    #[test]
    fn service_errors_show_only_the_message() {
        assert_eq!(
            svc(ErrorCode::Invalid, "invalid request: title is empty"),
            "title is empty"
        );
        assert_eq!(
            svc(ErrorCode::Invalid, "ambiguous id \"ab\""),
            "ambiguous id \"ab\""
        );
    }

    #[test]
    fn meaningful_prefixes_stay() {
        assert_eq!(
            svc(ErrorCode::Conflict, "conflict: claimed by x"),
            "conflict: claimed by x"
        );
        assert_eq!(
            svc(ErrorCode::NotFound, "not found: todo 7"),
            "not found: todo 7"
        );
    }
}
