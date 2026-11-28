//! Product adapter for the `mez-view-wire` style codecs.
//!
//! Style and rendition decoding lives in the dependency-limited
//! `mez-view-wire` leaf. This module preserves the historical `MezError`
//! boundary and module paths so transport callers keep their exact
//! signatures and diagnostics.

use mez_terminal::{GraphicRendition, TerminalStyleSpan};

use crate::error::{MezError, Result};

/// Decodes aligned viewport style rows with finite cell and span budgets.
pub(crate) fn bounded_style_rows(
    value: &serde_json::Value,
    line_count: usize,
    columns: u16,
) -> Result<Vec<Vec<TerminalStyleSpan>>> {
    mez_view_wire::bounded_style_rows(value, line_count, columns).map_err(MezError::from)
}

/// Projects only decoded rendition fields into the attach view shape.
pub(crate) fn style_rows_value(rows: &[Vec<TerminalStyleSpan>]) -> serde_json::Value {
    mez_view_wire::style_rows_value(rows)
}

/// Decodes one style row, preserving source order and existing error semantics.
pub(crate) fn parse_terminal_style_span_row(
    value: &serde_json::Value,
) -> Result<Vec<TerminalStyleSpan>> {
    mez_view_wire::parse_terminal_style_span_row(value).map_err(MezError::from)
}

/// Decodes the existing optional rendition flags and explicit color variants.
pub(crate) fn parse_terminal_graphic_rendition(
    value: &serde_json::Value,
) -> Result<GraphicRendition> {
    mez_view_wire::parse_terminal_graphic_rendition(value).map_err(MezError::from)
}
