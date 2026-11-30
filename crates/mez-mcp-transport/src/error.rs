//! Bounded MCP transport error vocabulary.
//!
//! The leaf classifies only what it observed on the wire. It never decides
//! whether a caller may retry: that policy stays with the product.

use std::fmt;

/// Classification of one MCP transport failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransportErrorKind {
    /// Invalid caller or provider arguments.
    InvalidArgs,
    /// Invalid transport or protocol state.
    InvalidState,
    /// A transport or operating-system I/O failure.
    Io,
    /// A conflicting operation.
    Conflict,
    /// A missing resource.
    NotFound,
    /// A forbidden operation.
    Forbidden,
    /// A rate-limited attempt.
    RateLimited,
    /// A timed-out or deadline-exceeded operation.
    Timeout,
    /// A configuration failure.
    Config,
    /// Anything the leaf cannot classify more precisely.
    Other,
}

/// One MCP transport failure with its class and message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTransportError {
    kind: McpTransportErrorKind,
    message: String,
}

impl McpTransportError {
    /// Builds one failure from an explicit class and message.
    pub fn new(kind: McpTransportErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// Returns the failure class.
    pub fn kind(&self) -> McpTransportErrorKind {
        self.kind
    }

    /// Returns the human-readable message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Invalid caller or provider arguments.
    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self::new(McpTransportErrorKind::InvalidArgs, message)
    }

    /// Invalid transport or protocol state.
    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self::new(McpTransportErrorKind::InvalidState, message)
    }

    /// A transport or I/O failure.
    pub fn io(message: impl Into<String>) -> Self {
        Self::new(McpTransportErrorKind::Io, message)
    }

    /// A configuration failure.
    pub fn config(message: impl Into<String>) -> Self {
        Self::new(McpTransportErrorKind::Config, message)
    }

    /// A policy or availability refusal observed on the wire.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(McpTransportErrorKind::Forbidden, message)
    }
}

impl From<std::io::Error> for McpTransportError {
    fn from(error: std::io::Error) -> Self {
        Self::io(error.to_string())
    }
}

impl From<mez_agent::mcp::McpError> for McpTransportError {
    fn from(error: mez_agent::mcp::McpError) -> Self {
        use mez_agent::mcp::McpErrorKind as Kind;
        let kind = match error.kind() {
            Kind::InvalidArgs => McpTransportErrorKind::InvalidArgs,
            Kind::InvalidState => McpTransportErrorKind::InvalidState,
            Kind::Forbidden => McpTransportErrorKind::Forbidden,
            Kind::NotFound => McpTransportErrorKind::NotFound,
        };
        Self::new(kind, error.message())
    }
}

impl fmt::Display for McpTransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for McpTransportError {}

/// Result alias for the MCP transport leaf.
pub type Result<T> = std::result::Result<T, McpTransportError>;

/// Relocated modules refer to the product error vocabulary by this name.
pub use self::McpTransportError as MezError;

/// Relocated modules refer to the error classes by this name.
pub use self::McpTransportErrorKind as MezErrorKind;
