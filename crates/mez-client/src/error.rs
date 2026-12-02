//! Typed client transport failures, preserving wire and I/O diagnostics.

use std::{fmt, io};

/// Stable error classes at the client transport boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientErrorKind {
    /// Malformed or out-of-bounds input.
    InvalidArgs,
    /// Invalid negotiation or failed transport state transition.
    InvalidState,
    /// Underlying I/O failure.
    Io,
}

/// Result of a client transport operation.
pub type Result<T> = std::result::Result<T, ClientError>;

/// A diagnostic with a stable class and the original I/O kind, when present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientError {
    kind: ClientErrorKind,
    message: String,
    io_kind: Option<io::ErrorKind>,
}

impl ClientError {
    pub(crate) fn invalid_args(message: impl Into<String>) -> Self {
        Self {
            kind: ClientErrorKind::InvalidArgs,
            message: message.into(),
            io_kind: None,
        }
    }

    pub(crate) fn invalid_state(message: impl Into<String>) -> Self {
        Self {
            kind: ClientErrorKind::InvalidState,
            message: message.into(),
            io_kind: None,
        }
    }

    /// Returns the failure class.
    pub fn kind(&self) -> ClientErrorKind {
        self.kind
    }

    /// Returns the diagnostic without its class prefix.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the original I/O kind when known.
    pub fn io_kind(&self) -> Option<io::ErrorKind> {
        self.io_kind
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for ClientError {}

impl From<mez_wire::MezWireError> for ClientError {
    fn from(error: mez_wire::MezWireError) -> Self {
        let kind = match error.kind() {
            mez_wire::MezWireErrorKind::InvalidArgs => ClientErrorKind::InvalidArgs,
            mez_wire::MezWireErrorKind::Io => ClientErrorKind::Io,
        };
        Self {
            kind,
            message: error.message().to_owned(),
            io_kind: error.io_kind(),
        }
    }
}

impl From<io::Error> for ClientError {
    fn from(error: io::Error) -> Self {
        Self {
            kind: ClientErrorKind::Io,
            message: error.to_string(),
            io_kind: Some(error.kind()),
        }
    }
}
