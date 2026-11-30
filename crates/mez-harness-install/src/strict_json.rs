//! Duplicate-safe JSON decoding adapter over the `mez-wire` leaf.

use serde_json::Value;

use crate::error::{HarnessInstallError, Result};

/// Rejects invalid/duplicate JSON before keys can select installation effects.
pub fn decode(bytes: &[u8]) -> Result<Value> {
    mez_wire::strict_json::decode(bytes)
        .map_err(|error| HarnessInstallError::invalid_args(error.message()))
}
