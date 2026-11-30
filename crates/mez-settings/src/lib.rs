//! Pure editor, frame and theme settings rules.
//!
//! These modules turn already-discovered, schema-validated configuration
//! values into typed runtime settings. Trusted discovery, private writing,
//! materialisation and reload/rollback stay with the product.

use std::fmt;

pub mod external_editor;

pub use external_editor::*;

/// Settings-domain failure kinds owned by this leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MezSettingsError {
    /// One setting value violated the documented contract.
    Config(String),
    /// Invalid arguments from a settings-owned parser.
    InvalidArgs(String),
    /// Dependency state or persisted state is unusable.
    InvalidState(String),
    /// Retryable contention.
    Conflict(String),
    /// A referenced item does not exist.
    NotFound(String),
    /// A private-file or policy refusal.
    Forbidden(String),
    /// Filesystem or dependency I/O failure.
    Io(String),
}

impl MezSettingsError {
    /// Creates one configuration-contract failure.
    pub fn config(message: impl Into<String>) -> Self {
        Self::Config(message.into())
    }

    /// Returns the diagnostic message.
    pub fn message(&self) -> &str {
        match self {
            Self::Config(message)
            | Self::InvalidArgs(message)
            | Self::InvalidState(message)
            | Self::Conflict(message)
            | Self::NotFound(message)
            | Self::Forbidden(message)
            | Self::Io(message) => message,
        }
    }
}

impl fmt::Display for MezSettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(_)
            | Self::InvalidArgs(_)
            | Self::InvalidState(_)
            | Self::Conflict(_)
            | Self::NotFound(_)
            | Self::Forbidden(_)
            | Self::Io(_) => formatter.write_str(self.message()),
        }
    }
}

impl From<mez_mux::MuxError> for MezSettingsError {
    fn from(error: mez_mux::MuxError) -> Self {
        match error.kind() {
            mez_mux::MuxErrorKind::InvalidArgs => Self::InvalidArgs(error.message().into()),
            mez_mux::MuxErrorKind::InvalidState => Self::InvalidState(error.message().into()),
            mez_mux::MuxErrorKind::Conflict => Self::Conflict(error.message().into()),
            mez_mux::MuxErrorKind::NotFound => Self::NotFound(error.message().into()),
            mez_mux::MuxErrorKind::Forbidden => Self::Forbidden(error.message().into()),
            mez_mux::MuxErrorKind::Io => Self::Io(error.message().into()),
        }
    }
}
impl std::error::Error for MezSettingsError {}

/// Result alias for the settings leaf.
pub type Result<T> = std::result::Result<T, MezSettingsError>;
pub mod frames;
pub mod key_preset;
pub mod log_timestamp_format;
pub mod pane_status;
pub mod theme;
pub use frames::*;
pub use key_preset::*;
pub use log_timestamp_format::*;
pub use pane_status::*;
pub use theme::*;
