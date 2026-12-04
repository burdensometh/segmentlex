//! Errors raised by resumable search cursors.

use std::fmt;
use std::io;

use crate::catalog::CatalogError;
use crate::model::Generation;

/// Every cursor failure is rejecting the *current* cursor state; callers may
/// retry with the original token because a failed advance never persists a new
/// position.
#[derive(Debug)]
pub enum CursorError {
    /// Underlying filesystem failure while reading/writing cursor state.
    Io(io::Error),
    /// The token is malformed, uses an unsupported version or fails decoding.
    InvalidToken(String),
    /// The MAC does not verify: the token was forged or tampered with.
    Authenticity(String),
    /// The supplied query/sort/options do not match the bound contract.
    ContractMismatch {
        component: &'static str,
        expected: String,
        actual: String,
    },
    /// The cursor past its absolute validity window.
    Expired { expires_at_ms: u64, now_ms: u64 },
    /// The cursor was explicitly closed and its durable lease removed.
    Closed,
    /// No durable cursor record exists for the token's cursor id.
    UnknownCursor(String),
    /// The pinned generation's manifest or segment files are missing/corrupt.
    GenerationUnrecoverable {
        generation: Generation,
        detail: String,
    },
    /// Invalid cursor configuration (e.g. zero page size).
    InvalidConfig(String),
    /// The underlying catalog rejected the operation.
    Catalog(CatalogError),
}

impl fmt::Display for CursorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "cursor I/O error: {e}"),
            Self::InvalidToken(e) => write!(f, "invalid cursor token: {e}"),
            Self::Authenticity(e) => write!(f, "cursor token authentication failed: {e}"),
            Self::ContractMismatch {
                component,
                expected,
                actual,
            } => write!(
                f,
                "cursor contract mismatch on {component}: bound={expected:?} requested={actual:?}"
            ),
            Self::Expired {
                expires_at_ms,
                now_ms,
            } => write!(f, "cursor expired at {expires_at_ms}ms (now {now_ms}ms)"),
            Self::Closed => write!(f, "cursor has been closed"),
            Self::UnknownCursor(id) => write!(f, "unknown cursor record: {id}"),
            Self::GenerationUnrecoverable { generation, detail } => write!(
                f,
                "pinned generation {generation} is unrecoverable: {detail}"
            ),
            Self::InvalidConfig(e) => write!(f, "invalid cursor configuration: {e}"),
            Self::Catalog(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CursorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Catalog(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for CursorError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<CatalogError> for CursorError {
    fn from(value: CatalogError) -> Self {
        Self::Catalog(value)
    }
}
