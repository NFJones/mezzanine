//! Leaf error boundary for view codec decoding.

/// Independent view codec failure kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MezViewWireErrorKind {
    /// The peer payload violates the established attach interpretation.
    InvalidState,
}

/// A bounded view codec failure carrying the established diagnostic text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MezViewWireError {
    kind: MezViewWireErrorKind,
    message: String,
}

impl MezViewWireError {
    /// Creates an invalid-state failure with the established diagnostic text.
    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self {
            kind: MezViewWireErrorKind::InvalidState,
            message: message.into(),
        }
    }

    /// Returns the failure kind.
    pub fn kind(&self) -> MezViewWireErrorKind {
        self.kind
    }

    /// Returns the established diagnostic message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for MezViewWireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MezViewWireError {}

/// Result alias used across the view codec boundary.
pub type Result<T> = std::result::Result<T, MezViewWireError>;
