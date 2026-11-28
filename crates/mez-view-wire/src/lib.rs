//! Inert terminal view style, cell, and output-mode codecs.
//!
//! Decodes style spans, rendition fields, cursor coordinates, and output
//! modes for attach transports without validating viewport geometry,
//! sanitizing text, granting presentation authority, or acknowledging
//! receipts. Consumers own those boundaries and their enclosing budgets.

mod error;
mod modes;
mod styles;

pub use error::{MezViewWireError, MezViewWireErrorKind};
pub use modes::{
    bounded_view_output_modes, output_modes_view_value, parse_view_output_modes,
    with_cursor_blink_elapsed, with_cursor_blink_epoch,
};
pub use styles::{
    bounded_style_rows, parse_terminal_graphic_rendition, parse_terminal_style_span_row,
    style_rows_value,
};
