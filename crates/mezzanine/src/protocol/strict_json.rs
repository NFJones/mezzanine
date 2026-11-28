//! Duplicate-safe JSON decoding adapter over the `mez-wire` leaf.
//!
//! The generic duplicate-rejecting decoder lives in `mez_wire::strict_json`.
//! Product callers keep their `crate::Result`/`MezError` boundary and exact
//! diagnostics through this thin conversion; no parsing policy changes.

use serde_json::Value;

/// Rejects invalid/duplicate JSON before keys can select protocol or edit effects.
pub(crate) fn decode(bytes: &[u8]) -> crate::Result<Value> {
    mez_wire::strict_json::decode(bytes)
        .map_err(|error| crate::MezError::invalid_args(error.message()))
}
