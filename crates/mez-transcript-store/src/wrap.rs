//! Bounded agent-log wrapping for persisted transcript rows.
//!
//! `mez-mux` owns neutral wrapping and `mez-terminal` owns display-width
//! measurement. This module keeps the frozen column cap used to normalize
//! persisted presentation records so a wider live pane cannot change stored
//! row widths.
//!
//! That cap is a persistence-compatibility constant, not live rendering
//! policy. Mezzanine owns the pane-layout default separately, so changing
//! either value can never silently rewrite the other.

/// Frozen maximum display-cell width for normalized persisted agent log rows.
///
/// Historical rows were stored against this width and must keep replaying at
/// it. It is deliberately independent of the product's live agent-log layout
/// default.
pub const LEGACY_AGENT_ROW_WRAP_COLUMN_CAP: usize = 120;

/// Returns the bounded display width used for persisted agent log rows.
pub fn agent_log_wrap_width(terminal_width: u16) -> usize {
    usize::from(terminal_width).clamp(1, LEGACY_AGENT_ROW_WRAP_COLUMN_CAP)
}

/// Word-wraps one Mezzanine-owned agent log text block for terminal display.
///
/// Explicit newlines are preserved as row breaks. Individual logical rows wrap
/// at the nearest whitespace boundary before the display-cell limit, falling
/// back to hard grapheme boundaries when an unbroken token exceeds the limit.
pub fn wrap_agent_log_text(value: &str, terminal_width: u16) -> Vec<String> {
    mez_mux::render::wrap_text(value, agent_log_wrap_width(terminal_width))
}

/// Word-wraps Mezzanine-owned agent log rows for terminal display.
pub fn wrap_agent_log_lines(lines: &[String], terminal_width: u16) -> Vec<String> {
    let mut wrapped = Vec::new();
    for line in lines {
        wrapped.extend(wrap_agent_log_text(line, terminal_width));
    }
    wrapped
}

#[cfg(test)]
mod tests {
    use super::{LEGACY_AGENT_ROW_WRAP_COLUMN_CAP, agent_log_wrap_width, wrap_agent_log_text};
    use mez_terminal::active_terminal_text_width;

    /// Verifies agent log wrapping uses the pane width until the default cap
    /// applies, so very wide terminals do not create unbounded transcript rows.
    #[test]
    fn agent_log_wrap_width_caps_terminal_width_at_default_columns() {
        assert_eq!(agent_log_wrap_width(0), 1);
        assert_eq!(agent_log_wrap_width(80), 80);
        assert_eq!(agent_log_wrap_width(200), LEGACY_AGENT_ROW_WRAP_COLUMN_CAP);
    }

    /// Verifies the 120-column cap is applied even when the active pane is
    /// wider, protecting persisted replay rows from host-width drift.
    #[test]
    fn wrap_agent_log_text_applies_global_column_cap() {
        let wrapped = wrap_agent_log_text(&"x".repeat(130), 200);

        assert_eq!(active_terminal_text_width(&wrapped[0]), 120);
        assert_eq!(active_terminal_text_width(&wrapped[1]), 10);
    }
}
