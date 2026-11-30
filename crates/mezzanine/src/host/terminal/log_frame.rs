//! Product re-export of the pure occurrence-time log-frame projection.
//!
//! The projection itself now lives in `mez-presentation`: captured presentation
//! metadata becomes styled rows plus explicit geometry with no clock, theme or
//! configuration lookup. This module keeps the existing product paths so
//! copy/search snapshots and frame consumers are unchanged.

pub(crate) use mez_presentation::log_frame::project_log_rows;

#[cfg(test)]
pub(crate) use mez_presentation::log_frame::occurrence_clock_cells;
