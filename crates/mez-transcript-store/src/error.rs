//! Failures reported by the transcript repository.

use std::io;

/// Stable classifications used by transcript callers to distinguish refusal,
/// absence, contention, and I/O.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptStoreErrorKind {
    InvalidArgs,
    InvalidState,
    Conflict,
    NotFound,
    Forbidden,
    Io,
}

/// A transcript failure with its diagnostic and, for filesystem errors, the
/// original I/O kind.
#[derive(Debug, thiserror::Error)]
#[error("{kind:?}: {message}")]
pub struct TranscriptStoreError {
    kind: TranscriptStoreErrorKind,
    message: String,
    io_kind: Option<io::ErrorKind>,
}

/// Result of a transcript store operation.
pub type Result<T> = std::result::Result<T, TranscriptStoreError>;

impl TranscriptStoreError {
    pub(crate) fn new(kind: TranscriptStoreErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            io_kind: None,
        }
    }

    pub(crate) fn invalid_args(message: impl Into<String>) -> Self {
        Self::new(TranscriptStoreErrorKind::InvalidArgs, message)
    }

    pub(crate) fn invalid_state(message: impl Into<String>) -> Self {
        Self::new(TranscriptStoreErrorKind::InvalidState, message)
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::new(TranscriptStoreErrorKind::Conflict, message)
    }

    /// Semantic classification, independent of diagnostic text.
    pub fn kind(&self) -> TranscriptStoreErrorKind {
        self.kind
    }

    /// Diagnostic message without the classification prefix.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Original I/O kind, when the underlying operation provided one.
    pub fn io_kind(&self) -> Option<io::ErrorKind> {
        self.io_kind
    }
}

impl From<io::Error> for TranscriptStoreError {
    fn from(error: io::Error) -> Self {
        Self {
            kind: TranscriptStoreErrorKind::Io,
            message: error.to_string(),
            io_kind: Some(error.kind()),
        }
    }
}

impl From<mez_sqlite::MezSqliteError> for TranscriptStoreError {
    fn from(error: mez_sqlite::MezSqliteError) -> Self {
        use mez_sqlite::MezSqliteErrorKind as Sqlite;
        let kind = match error.kind() {
            Sqlite::InvalidArgs => TranscriptStoreErrorKind::InvalidArgs,
            Sqlite::InvalidState => TranscriptStoreErrorKind::InvalidState,
            Sqlite::Conflict => TranscriptStoreErrorKind::Conflict,
            Sqlite::Forbidden => TranscriptStoreErrorKind::Forbidden,
        };
        Self::new(kind, error.message())
    }
}

impl From<mez_agent::TranscriptContractError> for TranscriptStoreError {
    fn from(error: mez_agent::TranscriptContractError) -> Self {
        Self::invalid_args(error.to_string())
    }
}
