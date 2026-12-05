//! Persistent product adapters for canonical agent memory records.
//!
//! Canonical records, validation, line codecs, and session state live in
//! `mez_agent::memory`. Root owns SQLite/FTS storage, legacy migration,
//! configured paths, private filesystem permissions, and retrieval I/O.

use std::fs;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use crate::error::{MezError, Result};
mod permissions;
mod persistent_store;
mod retrieval;

#[cfg(test)]
pub(crate) use persistent_store::{
    MemoryContentionGate, lose_remember_commit_ack_for_tests, with_memory_contention_gate,
};
#[cfg(test)]
pub use retrieval::retrieve_persistent_memory;

use permissions::{set_private_dir_permissions, set_private_file_permissions};

/// Result of one transactionally fenced persistent-memory content update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareAndSwapMemoryContentResult {
    /// The expected full-record revision matched and content was updated.
    Updated(Box<mez_agent::memory::MemoryRecord>),
    /// The memory still exists but any persisted field changed since inspection.
    Stale {
        /// Current full-record revision for bounded conflict diagnostics.
        current_revision: String,
    },
    /// The memory was deleted before the attempted update.
    Deleted,
}

/// SQLite-backed persistent memory repository configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistentMemoryStore {
    path: PathBuf,
    fts_enabled: bool,
}

/// What the store can prove about publication of a single memory batch.
pub(crate) enum MemoryBatchWrite {
    Committed,
    NotCommitted(MezError),
    Uncertain {
        error: MezError,
        rollback_error: Option<MezError>,
    },
}

#[cfg(test)]
mod tests;
