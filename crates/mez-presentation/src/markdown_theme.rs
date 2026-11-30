//! Pure markdown surface and structural-accent theme maths.
//!
//! These helpers read only captured theme colours; no configuration,
//! environment or clock lookup happens here.

use mez_mux::render::{MARKDOWN_DARK_MUTED_FOREGROUND, terminal_color_luminance};
use mez_mux::theme::UiTheme;
use mez_terminal::TerminalColor;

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
