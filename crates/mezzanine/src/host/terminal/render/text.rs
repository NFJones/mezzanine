//! Product agent-log wrapping defaults and legacy persistence helpers.
//!
//! `mez-terminal` owns Unicode segmentation and display-width measurement,
//! while `mez-mux` owns neutral wrapping. Live runtime rendering applies each
//! service's configured cap directly. This module owns the product default
//! applied when `terminal.agent_wrap_column_cap` is unset.

/// Default maximum display-cell width for live agent log rows.
///
/// This is product presentation policy, deliberately independent of
/// `mez-transcript-store`'s frozen legacy row-normalization width so that
/// changing one never silently rewrites the other.
pub(crate) const DEFAULT_AGENT_WRAP_COLUMN_CAP: usize = 120;

#[cfg(test)]
mod tests {
    use super::DEFAULT_AGENT_WRAP_COLUMN_CAP;
    use mez_terminal::active_terminal_text_width;
    use mez_transcript_store::agent_log_wrap_width;
    use mez_transcript_store::wrap_agent_log_text;

    /// Verifies agent log wrapping uses the pane width until the default cap
    /// applies, so very wide terminals do not create unbounded transcript rows.
    #[test]
    fn agent_log_wrap_width_caps_terminal_width_at_default_columns() {
        assert_eq!(agent_log_wrap_width(0), 1);
        assert_eq!(agent_log_wrap_width(80), 80);
        assert_eq!(agent_log_wrap_width(200), DEFAULT_AGENT_WRAP_COLUMN_CAP);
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
