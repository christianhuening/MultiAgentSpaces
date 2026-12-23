use serde::{Deserialize, Serialize};

use crate::Verb;

/// Result of a space operation.
pub type Result<T, E = SpaceError> = std::result::Result<T, E>;

/// Why a space operation failed. Serializable so that a client on the other side of a
/// transport sees the same error; the JSON form carries the variant in `code`.
///
/// Running out of time is not an error: blocking operations return `None`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum SpaceError {
    /// No rule grants the principal this verb.
    #[error("{principal} may not {verb} {space}/{kind}")]
    Denied {
        principal: String,
        verb: Verb,
        space: String,
        kind: String,
    },
    /// The caller does not hold a lease on the tuple with this fence. Permanent:
    /// fences never become valid again.
    #[error("lease on tuple {id} with fence {fence} is not held")]
    LeaseLost { id: u64, fence: u64 },
    /// The request is malformed.
    #[error("invalid request: {message}")]
    Invalid { message: String },
    /// A quota or size limit refused the request.
    #[error("limit exceeded: {message}")]
    Limit { message: String },
    /// The idempotency key was already used for a different kind of operation.
    #[error("idempotency key \"{key}\" was used for a different operation")]
    IdemConflict { key: String },
    /// The principal is not configured.
    #[error("unknown principal \"{name}\"")]
    UnknownPrincipal { name: String },
    /// The space cannot be reached or was shut down. Whether the operation took effect
    /// is unknown.
    #[error("space unavailable: {message}")]
    Unavailable { message: String },
    /// The space failed internally, for example in storage. Nothing was applied.
    #[error("internal error: {message}")]
    Internal { message: String },
}

impl SpaceError {
    pub fn invalid(message: impl Into<String>) -> Self {
        SpaceError::Invalid {
            message: message.into(),
        }
    }

    pub fn limit(message: impl Into<String>) -> Self {
        SpaceError::Limit {
            message: message.into(),
        }
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        SpaceError::Unavailable {
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        SpaceError::Internal {
            message: message.into(),
        }
    }
}
