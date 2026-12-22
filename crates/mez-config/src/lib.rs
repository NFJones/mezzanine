//! Pure configuration documents and value types.

use std::fmt;

pub mod action_lists;
pub mod defaults;
pub mod document;
pub mod extract;
pub mod frames;
pub mod identifiers;
pub mod migration;
pub mod migration_ops;
pub mod mutation;
pub mod parsers;
pub mod platform;
pub mod provider_models;
pub mod schema;
pub mod schema_version;
pub mod search;
pub mod skills;
pub mod types;
pub mod validation_values;
pub mod validators;

#[cfg(test)]
mod tests;

pub use action_lists::*;
pub use defaults::*;
pub use extract::*;
pub use identifiers::*;
pub use mutation::*;
pub use parsers::*;
pub use platform::*;
pub use schema::*;
pub use schema_version::*;
pub use skills::*;
pub use types::*;

/// Configuration-document failure kinds owned by this leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MezConfigError {
    /// One document value violated the documented contract.
    Config(String),
    /// One caller-supplied argument was rejected.
    InvalidArgs(String),
    /// One document value collided with existing state.
    Conflict(String),
}

impl MezConfigError {
    /// Creates one configuration-contract failure.
    pub fn config(message: impl Into<String>) -> Self {
        Self::Config(message.into())
    }

    /// Creates one rejected-argument failure.
    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self::InvalidArgs(message.into())
    }

    /// Creates one failure from an explicit leaf kind.
    pub fn new(kind: MezErrorKind, message: impl Into<String>) -> Self {
        match kind {
            MezErrorKind::Conflict => Self::Conflict(message.into()),
        }
    }

    /// Returns the diagnostic message.
    pub fn message(&self) -> &str {
        match self {
            Self::Config(message) => message,
            Self::InvalidArgs(message) => message,
            Self::Conflict(message) => message,
        }
    }
}

/// Failure kinds a leaf caller can request explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MezErrorKind {
    /// The value collided with existing state.
    Conflict,
}

impl fmt::Display for MezConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for MezConfigError {}

/// Folds a settings-leaf failure into the configuration-document kinds.
///
/// The settings leaf distinguishes more failure kinds than a configuration
/// document can produce; the extra kinds keep their message and degrade to a
/// configuration error so callers still receive the original diagnostic text.
impl From<mez_settings::MezSettingsError> for MezConfigError {
    fn from(error: mez_settings::MezSettingsError) -> Self {
        match error {
            mez_settings::MezSettingsError::Config(message) => Self::Config(message),
            mez_settings::MezSettingsError::InvalidArgs(message) => Self::InvalidArgs(message),
            mez_settings::MezSettingsError::Conflict(message) => Self::Conflict(message),
            other => Self::Config(other.message().to_string()),
        }
    }
}

/// Result alias for the configuration leaf.
pub type Result<T> = std::result::Result<T, MezConfigError>;

/// Alias kept so the relocated migration steps read as they did in product.
pub(crate) use MezConfigError as MezError;
