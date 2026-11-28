//! Product adapter for the `mez-view-wire` output-mode codecs.
//!
//! Cursor and output-mode decoding lives in the dependency-limited
//! `mez-view-wire` leaf. This module preserves the historical `MezError`
//! boundary and module paths so transport callers keep their exact
//! signatures and diagnostics.

use mez_mux::presentation::AttachedTerminalOutputModes;

use crate::error::{MezError, Result};

/// Decodes an optional cursor-bearing view using established attach defaults.
pub(crate) fn parse_view_output_modes(
    view: &serde_json::Value,
) -> Result<Option<AttachedTerminalOutputModes>> {
    mez_view_wire::parse_view_output_modes(view).map_err(MezError::from)
}

/// Requires cursor evidence within a finite snapshot viewport.
pub(crate) fn bounded_view_output_modes(
    view: &serde_json::Value,
    columns: u16,
    rows: u16,
) -> Result<AttachedTerminalOutputModes> {
    mez_view_wire::bounded_view_output_modes(view, columns, rows).map_err(MezError::from)
}

/// Projects only decoded cursor and output-mode fields into the view shape.
pub(crate) fn output_modes_view_value(modes: AttachedTerminalOutputModes) -> serde_json::Value {
    mez_view_wire::output_modes_view_value(modes)
}

/// Applies the established client-local blink phase to a copied mode snapshot.
pub(crate) fn with_cursor_blink_epoch(
    modes: AttachedTerminalOutputModes,
    epoch: std::time::Instant,
) -> AttachedTerminalOutputModes {
    mez_view_wire::with_cursor_blink_epoch(modes, epoch)
}

/// Copies presentation modes with a caller-owned monotonic elapsed duration.
pub(crate) fn with_cursor_blink_elapsed(
    modes: AttachedTerminalOutputModes,
    elapsed: std::time::Duration,
) -> AttachedTerminalOutputModes {
    mez_view_wire::with_cursor_blink_elapsed(modes, elapsed)
}
