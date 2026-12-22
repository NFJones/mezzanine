//! Offline preparation of search declarations, not execution authority.

use mez_config::search::SearchRegistry;
use serde_json::Value;

use crate::error::Result;

/// Prepares the registry without resolving a credential or building a request.
pub(in crate::runtime) fn prepare(root: &Value) -> Result<SearchRegistry> {
    Ok(SearchRegistry::from_document(root)?)
}
