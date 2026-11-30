//! Product adapter over the `mez-transcript-store` prompt-history owner.
//!
//! The shared `history.sqlite` schema, legacy TSV import, retention bounds and
//! export shape now live in the transcript store. This module keeps the
//! product call surface and converts store failures into `MezError` so existing
//! error kinds and diagnostics are unchanged.

use std::path::{Path, PathBuf};

use mez_mux::readline::ReadlineHistoryEntry;

use crate::error::{MezError, Result};

pub(super) use mez_transcript_store::{
    HistoryScope, LEGACY_AGENT_HISTORY_FILE_NAME, LEGACY_COMMAND_HISTORY_FILE_NAME,
};

/// Returns the history database path for one transcript store root.
pub(super) fn database_path(root: &Path) -> PathBuf {
    mez_transcript_store::database_path(root)
}

/// Renders both prompt histories in the legacy TSV shape without creating or
/// migrating the store.
pub(super) fn export_tsv_read_only(root: &Path) -> Result<Option<String>> {
    mez_transcript_store::export_tsv_read_only(root).map_err(MezError::from)
}

/// Reads one scope's history without creating, migrating, or importing.
pub(super) fn read(root: &Path, scope: HistoryScope) -> Result<Vec<ReadlineHistoryEntry>> {
    mez_transcript_store::read(root, scope).map_err(MezError::from)
}

/// Appends one accepted entry and reports whether the store changed.
pub(super) fn append(
    root: &Path,
    scope: HistoryScope,
    entry: &ReadlineHistoryEntry,
) -> Result<bool> {
    mez_transcript_store::append(root, scope, entry).map_err(MezError::from)
}
