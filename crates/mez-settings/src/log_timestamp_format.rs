//! Bounded log-timestamp format rule.
//!
//! The format grammar and its limits belong to `mez-core`; this wrapper exists
//! so the document leaf can validate the setting without depending on that
//! crate directly.

/// Returns the compile diagnostic for an unsupported timestamp format.
pub fn validate_log_timestamp_format(source: &str) -> Option<String> {
    mez_core::presentation::LogTimestampFormat::compile(source)
        .err()
        .map(|error| error.to_string())
}
