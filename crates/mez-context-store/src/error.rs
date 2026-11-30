//! Leaf-local failures for the persisted context-document repository.

use std::fmt;

/// Narrow failure vocabulary owned by the context-document store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MezContextStoreError {
    /// The caller supplied invalid document input.
    InvalidArgs(String),
    /// Persisted state or a dependency reported an unusable condition.
    InvalidState(String),
    /// SQLite reported a persistence failure.
    Database(String),
    /// Filesystem persistence failed, keeping the operating-system kind.
    Io {
        /// Original operating-system failure kind.
        kind: std::io::ErrorKind,
        /// Original operating-system diagnostic.
        message: String,
    },
}

impl MezContextStoreError {
    pub(crate) fn invalid_args(message: impl Into<String>) -> Self {
        Self::InvalidArgs(message.into())
    }

    pub(crate) fn invalid_state(message: impl Into<String>) -> Self {
        Self::InvalidState(message.into())
    }
}

impl fmt::Display for MezContextStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgs(message) | Self::InvalidState(message) => {
                formatter.write_str(message)
            }
            Self::Database(message) => formatter.write_str(message),
            Self::Io { message, .. } => formatter.write_str(message),
        }
    }
}

impl std::error::Error for MezContextStoreError {}

impl From<rusqlite::Error> for MezContextStoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error.to_string())
    }
}

impl From<std::io::Error> for MezContextStoreError {
    fn from(error: std::io::Error) -> Self {
        Self::Io {
            kind: error.kind(),
            message: error.to_string(),
        }
    }
}

/// Result alias for the context-document store.
pub type Result<T> = std::result::Result<T, MezContextStoreError>;
