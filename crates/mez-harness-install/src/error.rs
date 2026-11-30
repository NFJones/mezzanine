//! Leaf failure type for harness installation transactions.

use std::fmt;

/// Failure class for one installation transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessInstallErrorKind {
    InvalidArgs,
    InvalidState,
    Conflict,
    Forbidden,
    Io,
}

/// One installation failure with its class preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessInstallError {
    kind: HarnessInstallErrorKind,
    message: String,
}

impl HarnessInstallError {
    pub fn new(kind: HarnessInstallErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self::new(HarnessInstallErrorKind::InvalidArgs, message)
    }

    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self::new(HarnessInstallErrorKind::InvalidState, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(HarnessInstallErrorKind::Conflict, message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(HarnessInstallErrorKind::Forbidden, message)
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::new(HarnessInstallErrorKind::Io, message)
    }

    pub fn kind(&self) -> HarnessInstallErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for HarnessInstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for HarnessInstallError {}

impl From<std::io::Error> for HarnessInstallError {
    fn from(error: std::io::Error) -> Self {
        Self::io(error.to_string())
    }
}

/// Leaf result type.
pub type Result<T> = std::result::Result<T, HarnessInstallError>;
