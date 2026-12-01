//! Filesystem permission helpers for transcript persistence.
//!
//! Transcript files may contain conversation content, so Unix platforms keep
//! the store directory private to the user and files readable only by the user.

use std::path::Path;

use crate::error::{MezError, Result};

/// Runs the set private dir permissions operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn set_private_dir_permissions(path: &Path) -> Result<()> {
    mez_transcript_store::set_private_dir_permissions(path).map_err(MezError::from)
}

/// Runs the set private file permissions operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn set_private_file_permissions(path: &Path) -> Result<()> {
    mez_transcript_store::set_private_file_permissions(path).map_err(MezError::from)
}
