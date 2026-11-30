//! Checked harness installation transactions.
//!
//! The leaf owns file preservation, exact-file publication, reconciliation and
//! private state journals. The caller supplies the selected roots and the
//! compiled trust/history/variant policy.

/// Generates a unique fixture identifier without product storage dependencies.
pub fn unique_fixture_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or_default();
    let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:x}-{}-{serial}", std::process::id())
}

pub mod adoption;
pub mod error;
pub mod installer;
pub mod jsonc;
pub mod preservation;
pub mod publication;
pub mod reconciliation;
pub mod root_directory;
pub mod shared_arrays;
pub mod state_directory;
pub mod strict_json;
