//! Pure Markdown colour selection over captured theme values.
//!
//! Callers pass the already-resolved UI theme; this module performs no
//! configuration, diff or syntax work. Markdown body and table rendering stay
//! in the product because the multiplexer table geometry still reads the
//! process-wide emoji-width policy.

use mez_mux::render::{
    MARKDOWN_DARK_MUTED_FOREGROUND, MARKDOWN_DARK_NEUTRAL_FOREGROUND,
    MARKDOWN_LIGHT_NEUTRAL_FOREGROUND, terminal_color_luminance,
};
use mez_mux::theme::UiTheme;
use mez_terminal::style::TerminalColor;

/// Returns the foreground used for inline markdown code on the active theme.
pub fn markdown_inline_code_foreground(ui_theme: &UiTheme) -> TerminalColor {
    if markdown_surface_is_light(ui_theme) {
        MARKDOWN_DARK_NEUTRAL_FOREGROUND
    } else {
        MARKDOWN_LIGHT_NEUTRAL_FOREGROUND
    }
}

/// Returns the foreground used to distinguish alternating markdown table rows.
pub fn markdown_table_alternate_row_foreground(ui_theme: &UiTheme) -> TerminalColor {
    if markdown_surface_is_light(ui_theme) {
        MARKDOWN_DARK_MUTED_FOREGROUND
    } else {
        MARKDOWN_LIGHT_NEUTRAL_FOREGROUND
    }
}

/// Returns the foreground used for subdued markdown structural accents.
pub fn markdown_structural_foreground(ui_theme: &UiTheme) -> TerminalColor {
    if markdown_surface_is_light(ui_theme) {
        MARKDOWN_DARK_MUTED_FOREGROUND
    } else {
        ui_theme.colors.agent_transcript_status.foreground
    }
}

/// Returns whether markdown should use dark neutral text accents.
pub fn markdown_surface_is_light(ui_theme: &UiTheme) -> bool {
    terminal_color_luminance(ui_theme.colors.agent_transcript_assistant.background)
        .or_else(|| terminal_color_luminance(ui_theme.colors.frame_fill.background))
        .is_some_and(|luminance| luminance >= 140)
}
