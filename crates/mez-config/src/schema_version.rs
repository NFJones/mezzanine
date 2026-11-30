//! Configuration schema-version contract for the document leaf.
//!
//! The version belongs to the document format, so the constant and its parser
//! live here. The migration driver that steps a document forward stays with the
//! product, which owns file reading, writing and recovery.

use crate::{MezConfigError as MezError, Result};

/// Current configuration-document schema version accepted by this build.
pub const CURRENT_CONFIG_SCHEMA_VERSION: u64 = 105;

/// Parses an optional schema-version value from an extracted document.
///
/// An absent value means the baseline version `1`; anything that is not a
/// positive integer is rejected with the documented diagnostic text.
pub fn parse_config_schema_version(value: Option<&str>) -> Result<u64> {
    let Some(value) = value else {
        return Ok(1);
    };
    match value.parse::<u64>() {
        Ok(version) if version > 0 => Ok(version),
        _ => Err(MezError::config(
            "configuration schema version must be a positive integer",
        )),
    }
}
