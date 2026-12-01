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

    /// Verifies the product live default stays at the documented 120 columns
    /// that the generated configuration also emits.
    ///
    /// This deliberately does not compare against the transcript store: the
    /// live default and the frozen legacy row width must stay free to evolve
    /// independently.
    #[test]
    fn default_agent_wrap_column_cap_matches_generated_config_default() {
        assert_eq!(DEFAULT_AGENT_WRAP_COLUMN_CAP, 120);
    }

    /// Verifies persisted-row wrapping follows the pane width below the cap,
    /// so narrow panes do not produce oversized rows.
    #[test]
    fn agent_log_wrap_width_uses_pane_width_below_cap() {
        assert_eq!(agent_log_wrap_width(0), 1);
        assert_eq!(agent_log_wrap_width(80), 80);
    }

    /// Verifies the frozen 120-column cap is applied even when the active pane
    /// is wider, protecting persisted replay rows from host-width drift.
    #[test]
    fn wrap_agent_log_text_applies_global_column_cap() {
        let wrapped = wrap_agent_log_text(&"x".repeat(130), 200);

        assert_eq!(active_terminal_text_width(&wrapped[0]), 120);
        assert_eq!(active_terminal_text_width(&wrapped[1]), 10);
    }
}
