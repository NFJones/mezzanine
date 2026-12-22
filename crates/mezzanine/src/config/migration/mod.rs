//! Product-side configuration file migration boundary.
//!
//! Versioned text migration lives in `mez-config`, which owns the schema
//! contract and every version step. This module keeps only the trusted file
//! read, the private write and the product error type around it.

use super::{ConfigFormat, MezError, Path, Result, fs, publish_private_config_file};

pub use mez_config::migration::{CURRENT_CONFIG_SCHEMA_VERSION, ConfigMigrationPlan};

/// Parses an optional config schema version value.
///
/// # Parameters
/// - `value`: The raw extracted version value, if present.
pub(in crate::config) fn parse_config_schema_version(value: Option<&str>) -> Result<u64> {
    mez_config::parse_config_schema_version(value).map_err(MezError::from)
}

/// Migrates one configuration document to the current schema version.
///
/// The version steps and the schema contract belong to `mez-config`; the
/// auth refresh-leeway default is supplied here because it is product policy.
///
/// # Parameters
/// - `format`: The concrete config file format.
/// - `text`: The document text to migrate.
pub fn migrate_config_text(format: ConfigFormat, text: &str) -> Result<ConfigMigrationPlan> {
    mez_config::migration::migrate_config_text(
        format,
        text,
        crate::security::auth::DEFAULT_PROVIDER_AUTH_REFRESH_LEEWAY_SECONDS as i64,
    )
    .map_err(MezError::from)
}

/// Migrates a primary configuration file to the current schema version.
///
/// # Parameters
/// - `path`: The primary config file to inspect and update if needed.
pub fn migrate_config_file(path: &Path) -> Result<ConfigMigrationPlan> {
    let format = ConfigFormat::from_path(path)?;
    let text = fs::read_to_string(path)?;
    let plan = migrate_config_text(format, &text)?;
    if plan.changed {
        publish_private_config_file(path, Some(Some(&text)), Some(&plan.text))?;
    }
    Ok(plan)
}
