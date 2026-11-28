//! Leaf wire error representation.
//!
//! The wire leaf owns a minimal typed error so framing and JSON decoding stay
//! dependency-free. Product code converts this error at its existing boundary,
//! preserving parser diagnostics and kinds without widening the leaf API.

use std::fmt;

/// Stable error kind for tests and callers of the wire leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MezWireErrorKind {
    /// Malformed or out-of-bounds protocol input.
    InvalidArgs,
    /// Transport-level I/O failure surfaced through the codec trait bounds.
    Io,
}

/// Result type returned by wire leaf operations.
pub type Result<T> = std::result::Result<T, MezWireError>;

/// Typed error carrying a stable kind plus a bounded diagnostic message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MezWireError {
    kind: MezWireErrorKind,
    message: String,
    io_kind: Option<std::io::ErrorKind>,
}

impl MezWireError {
    /// Creates an invalid-arguments error with a bounded diagnostic message.
    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self {
            kind: MezWireErrorKind::InvalidArgs,
            message: message.into(),
            io_kind: None,
        }
    }

    /// Creates an I/O error with a bounded diagnostic message.
    pub fn io(message: impl Into<String>) -> Self {
        Self {
            kind: MezWireErrorKind::Io,
            message: message.into(),
            io_kind: None,
        }
    }

    /// Returns the stable error kind for typed matching.
    pub fn kind(&self) -> MezWireErrorKind {
        self.kind
    }

    /// Returns the diagnostic message without echoing authored input.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the original OS I/O error kind when this error came from I/O.
    pub fn io_kind(&self) -> Option<std::io::ErrorKind> {
        self.io_kind
    }
}

impl fmt::Display for MezWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for MezWireError {}

impl From<std::io::Error> for MezWireError {
    fn from(error: std::io::Error) -> Self {
        Self {
            kind: MezWireErrorKind::Io,
            message: error.to_string(),
            io_kind: Some(error.kind()),
        }
    }
}
