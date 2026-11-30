//! Leaf control wire error boundary.

use std::fmt;

/// Stable error kinds for control wire parsing and encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MezControlWireErrorKind {
    /// Malformed or out-of-bounds control wire input.
    InvalidArgs,
    /// Initialize request refused by the retained role gating contract.
    Forbidden,
    /// A bound resource limit was exceeded.
    ResourceLimit,
}

/// Result type returned by control wire leaf operations.
pub type Result<T> = std::result::Result<T, MezControlWireError>;

/// Typed error carrying a stable kind plus a bounded diagnostic message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MezControlWireError {
    kind: MezControlWireErrorKind,
    message: String,
}

impl MezControlWireError {
    /// Creates an invalid-arguments error with a bounded diagnostic message.
    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self {
            kind: MezControlWireErrorKind::InvalidArgs,
            message: message.into(),
        }
    }

    /// Creates a forbidden error for retained initialize gating refusals.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self {
            kind: MezControlWireErrorKind::Forbidden,
            message: message.into(),
        }
    }

    /// Creates a resource-limit error with a bounded diagnostic message.
    pub fn resource_limit(message: impl Into<String>) -> Self {
        Self {
            kind: MezControlWireErrorKind::ResourceLimit,
            message: message.into(),
        }
    }

    /// Returns the stable error kind for typed matching.
    pub fn kind(&self) -> MezControlWireErrorKind {
        self.kind
    }

    /// Returns the diagnostic message without echoing authored input.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for MezControlWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for MezControlWireError {}

impl From<mez_wire::MezWireError> for MezControlWireError {
    fn from(error: mez_wire::MezWireError) -> Self {
        Self::invalid_args(error.message())
    }
}
