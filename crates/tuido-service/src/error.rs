//! Service-side errors and their mapping onto protocol error codes.

use tuido_core::protocol::{ErrorBody, ErrorCode};

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error(transparent)]
    Core(#[from] tuido_core::Error),
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("already running")]
    AlreadyRunning,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid request: {0}")]
    Invalid(String),
    #[error("conflict: {0}")]
    Conflict(String),
}

impl ServiceError {
    pub fn code(&self) -> ErrorCode {
        match self {
            ServiceError::NotFound(_) => ErrorCode::NotFound,
            ServiceError::Invalid(_) => ErrorCode::Invalid,
            ServiceError::Conflict(_) => ErrorCode::Conflict,
            ServiceError::AlreadyRunning => ErrorCode::AlreadyRunning,
            ServiceError::Core(tuido_core::Error::NotImplemented(_)) => ErrorCode::NotImplemented,
            _ => ErrorCode::Internal,
        }
    }

    pub fn to_body(&self) -> ErrorBody {
        ErrorBody {
            code: self.code(),
            message: self.to_string(),
        }
    }
}
