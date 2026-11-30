//! Session snapshot codecs, private publication, and derived index recovery.
//!
//! Callers select authorized roots, supply captured state, and apply validated
//! restore inputs. This crate does not select shells or start restored processes.

mod encoding;
mod error;
mod manifest;
mod payload;
mod repository;
mod restore;
mod sqlite;
mod types;

pub use error::{Result, SnapshotError, SnapshotErrorKind};
pub use payload::SnapshotTopology;
pub use restore::{checked_restore_input, session_restore_input};
pub use types::*;

#[cfg(test)]
mod tests;
