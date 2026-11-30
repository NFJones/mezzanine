//! Leaf SQLite error boundary.

use std::fmt;

/// Stable error kinds for shared SQLite mechanics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MezSqliteErrorKind {
    /// Malformed or out-of-range input.
    InvalidArgs,
    /// The database or its files are in an unusable state.
    InvalidState,
    /// A concurrent writer holds the database; the caller may retry.
    Conflict,
    /// A private-file authority check refused the operation.
    Forbidden,
}

/// Result type returned by shared SQLite mechanics.
pub type Result<T> = std::result::Result<T, MezSqliteError>;

/// Typed error carrying a stable kind plus a bounded diagnostic message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MezSqliteError {
    kind: MezSqliteErrorKind,
    message: String,
}

impl MezSqliteError {
    /// Creates an invalid-arguments error.
    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self {
            kind: MezSqliteErrorKind::InvalidArgs,
            message: message.into(),
        }
    }

    /// Creates an invalid-state error.
    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self {
            kind: MezSqliteErrorKind::InvalidState,
            message: message.into(),
        }
    }

    /// Creates a retryable contention error.
    pub fn conflict(message: impl Into<String>) -> Self {
        Self {
            kind: MezSqliteErrorKind::Conflict,
            message: message.into(),
        }
    }

    /// Creates a private-file authority refusal.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self {
            kind: MezSqliteErrorKind::Forbidden,
            message: message.into(),
        }
    }

    /// Returns the stable error kind for typed matching.
    pub fn kind(&self) -> MezSqliteErrorKind {
        self.kind
    }

    /// Returns the diagnostic message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for MezSqliteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for MezSqliteError {}
