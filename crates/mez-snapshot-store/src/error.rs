//! Failures reported by the snapshot repository and payload codecs.

use std::io;

/// Stable classifications used by snapshot callers to distinguish refusal, absence, and I/O.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotErrorKind {
    InvalidArgs,
    InvalidState,
    Conflict,
    NotFound,
    Forbidden,
    Io,
}

// Kept crate-local during relocation; public consumers use the store name.
pub(crate) use SnapshotErrorKind as MezErrorKind;

/// A snapshot failure with its diagnostic and, for filesystem errors, original I/O kind.
#[derive(Debug, thiserror::Error)]
#[error("{kind:?}: {message}")]
pub struct SnapshotError {
    kind: SnapshotErrorKind,
    message: String,
    io_kind: Option<io::ErrorKind>,
}

/// Result of a snapshot store operation.
pub type Result<T> = std::result::Result<T, SnapshotError>;

impl SnapshotError {
    pub(crate) fn new(kind: SnapshotErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            io_kind: None,
        }
    }

    pub(crate) fn invalid_args(message: impl Into<String>) -> Self {
        Self::new(SnapshotErrorKind::InvalidArgs, message)
    }

    pub(crate) fn invalid_state(message: impl Into<String>) -> Self {
        Self::new(SnapshotErrorKind::InvalidState, message)
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::new(SnapshotErrorKind::Conflict, message)
    }

    pub(crate) fn forbidden(message: impl Into<String>) -> Self {
        Self::new(SnapshotErrorKind::Forbidden, message)
    }

    /// Semantic classification, independent of diagnostic text.
    pub fn kind(&self) -> SnapshotErrorKind {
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

impl From<io::Error> for SnapshotError {
    fn from(error: io::Error) -> Self {
        Self {
            kind: SnapshotErrorKind::Io,
            message: error.to_string(),
            io_kind: Some(error.kind()),
        }
    }
}

impl From<mez_mux::MuxError> for SnapshotError {
    fn from(error: mez_mux::MuxError) -> Self {
        use mez_mux::MuxErrorKind as Mux;
        let kind = match error.kind() {
            Mux::InvalidArgs => SnapshotErrorKind::InvalidArgs,
            Mux::InvalidState => SnapshotErrorKind::InvalidState,
            Mux::Conflict => SnapshotErrorKind::Conflict,
            Mux::NotFound => SnapshotErrorKind::NotFound,
            Mux::Forbidden => SnapshotErrorKind::Forbidden,
            Mux::Io => SnapshotErrorKind::Io,
        };
        Self::new(kind, error.message())
    }
}

impl From<mez_sqlite::MezSqliteError> for SnapshotError {
    fn from(error: mez_sqlite::MezSqliteError) -> Self {
        use mez_sqlite::MezSqliteErrorKind as Sqlite;
        let kind = match error.kind() {
            Sqlite::InvalidArgs => SnapshotErrorKind::InvalidArgs,
            Sqlite::InvalidState => SnapshotErrorKind::InvalidState,
            Sqlite::Conflict => SnapshotErrorKind::Conflict,
            Sqlite::Forbidden => SnapshotErrorKind::Forbidden,
        };
        Self::new(kind, error.message())
    }
}

impl From<mez_terminal::TerminalSizeError> for SnapshotError {
    fn from(error: mez_terminal::TerminalSizeError) -> Self {
        Self::invalid_args(error.message())
    }
}

impl From<mez_agent::messaging::MessageError> for SnapshotError {
    fn from(error: mez_agent::messaging::MessageError) -> Self {
        use mez_agent::messaging::MessageErrorKind as Message;
        let kind = match error.kind() {
            Message::InvalidArgs => SnapshotErrorKind::InvalidArgs,
            Message::InvalidState | Message::Capacity => SnapshotErrorKind::InvalidState,
            Message::Conflict => SnapshotErrorKind::Conflict,
            Message::NotFound => SnapshotErrorKind::NotFound,
            Message::Forbidden => SnapshotErrorKind::Forbidden,
        };
        Self::new(kind, error.message())
    }
}
