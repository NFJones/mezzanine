//! Assembly of a private screen from shaped, ordered producer rows.
//!
//! The screen is never installed here. Capture, source freshness, and client
//! acceptance remain the caller's responsibility.

use std::sync::Arc;

use mez_core::presentation::PresentationEntry;
use mez_mux::{copy::COPY_SKIP_LINE, render::RichTextLine, theme::UiTheme};
use mez_terminal::{TerminalCopySource, TerminalScreen, width::TerminalEmojiWidth};

use crate::source_copy::{CopySourceError, projected_source_associations};
use crate::style::{AGENT_TERMINAL_MESSAGE_PREFIX, AgentTerminalPresentationStyle};
use crate::terminal_feed::{OwnedSourceRange, PresentationFeedError, feed_source_ranges};

/// One shaped component of a captured response. Variant order is display order
/// within an action; the action index orders components across the response.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ComponentKind {
    Say,
    Outbound,
    Summary,
    Header,
    Command { truncated: bool },
}

/// Geometry-dependent rows supplied by the product's existing media renderers.
pub struct ComponentRows<'a> {
    pub action_index: usize,
    pub kind: ComponentKind,
    pub entry: Option<&'a PresentationEntry>,
    pub style: AgentTerminalPresentationStyle,
    pub lines: Vec<RichTextLine>,
    pub copies: Vec<String>,
    pub raw_blocks: Vec<Arc<TerminalCopySource>>,
    pub markdown: Option<(&'a PresentationEntry, &'a str)>,
}

/// Projected action metadata, not evidence of installation or persistence.
#[derive(Debug, Clone)]
pub struct ProjectedAction {
    pub action_index: usize,
    pub kind: ProjectedActionKind,
    pub style: String,
    pub rendered_lines: Vec<String>,
    pub copy_lines: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectedActionKind {
    Say,
    ShellCommand { truncated: bool },
}

#[derive(Debug, Clone)]
pub struct ProjectedRationale {
    pub style: String,
    pub rendered_lines: Vec<String>,
    pub copy_lines: Vec<String>,
}

pub struct Candidate {
    pub screen: TerminalScreen,
    pub actions: Vec<ProjectedAction>,
    pub rationale: Option<ProjectedRationale>,
}

#[derive(Debug)]
pub enum CandidateError {
    Copy(CopySourceError),
    Feed(PresentationFeedError),
}

/// Builds the private screen and matching action metadata from shaped values.
/// The baseline geometry is retained; the caller alone may install the result.
pub fn build_candidate(
    baseline: &TerminalScreen,
    rationale: Option<(&[RichTextLine], Option<&PresentationEntry>)>,
    mut components: Vec<ComponentRows<'_>>,
    theme: &UiTheme,
    emoji_width: TerminalEmojiWidth,
    revision: u64,
) -> Result<Candidate, CandidateError> {
    let mut candidate = DetachedProjection::new(baseline);
    let rationale = rationale.map(|(lines, entry)| {
        candidate.append_rationale(lines, entry.cloned(), theme, emoji_width);
        ProjectedRationale {
            style: AgentTerminalPresentationStyle::Status
                .persistence_name()
                .to_owned(),
            rendered_lines: lines.iter().map(|line| line.display.clone()).collect(),
            copy_lines: Vec::new(),
        }
    });
    components.sort_by_key(|rows| (rows.action_index, rows.kind));
    let mut actions = Vec::new();
    for rows in components {
        let sources = projected_source_associations(
            rows.entry,
            &rows.lines,
            &rows.copies,
            &rows.raw_blocks,
            rows.markdown,
            revision,
        )
        .map_err(CandidateError::Copy)?;
        candidate
            .append_action(
                DetachedActionRows {
                    style: rows.style,
                    lines: &rows.lines,
                    entry: rows.entry,
                    sources: &sources,
                    copies: &rows.copies,
                },
                theme,
                emoji_width,
            )
            .map_err(CandidateError::Feed)?;
        let kind = match rows.kind {
            ComponentKind::Say => ProjectedActionKind::Say,
            ComponentKind::Command { truncated } => ProjectedActionKind::ShellCommand { truncated },
            _ => continue,
        };
        actions.push(ProjectedAction {
            action_index: rows.action_index,
            kind,
            style: rows.style.persistence_name().to_owned(),
            rendered_lines: rows.lines.into_iter().map(|line| line.display).collect(),
            copy_lines: rows.copies,
        });
    }
    Ok(Candidate {
        screen: candidate.finish().map_err(CandidateError::Feed)?,
        actions,
        rationale,
    })
}

/// One detached candidate, accumulating bytes before a single validated feed.
struct DetachedProjection {
    bytes: String,
    first_line: bool,
    ranges: Vec<OwnedSourceRange>,
    copies: Vec<String>,
    has_copies: bool,
    screen: TerminalScreen,
}

impl DetachedProjection {
    /// Starts from the captured screen, leaving the original untouched.
    pub fn new(baseline: &TerminalScreen) -> Self {
        let cursor = baseline.cursor_state();
        let current_line_has_content = baseline
            .visible_lines()
            .get(cursor.row)
            .is_some_and(|line| !line.trim().is_empty());
        let separator = if cursor.column == 0 && !current_line_has_content {
            "\r"
        } else {
            "\r\n"
        };
        Self {
            bytes: separator.into(),
            first_line: true,
            ranges: Vec::new(),
            copies: Vec::new(),
            has_copies: false,
            screen: baseline.clone(),
        }
    }

    fn append_row(
        &mut self,
        style: AgentTerminalPresentationStyle,
        line: &RichTextLine,
        theme: &UiTheme,
        emoji_width: TerminalEmojiWidth,
    ) -> std::ops::Range<usize> {
        if !self.first_line {
            self.bytes.push_str("\r\n");
        }
        let start = self.bytes.len();
        crate::style::append_styled_agent_terminal_rendered_line(
            &mut self.bytes,
            style,
            line,
            theme,
            emoji_width,
        );
        self.bytes.push_str("\x1b[0m");
        self.first_line = false;
        start..self.bytes.len()
    }

    /// Appends the leading rationale as one occurrence, outside the action copy tail.
    pub fn append_rationale(
        &mut self,
        lines: &[RichTextLine],
        entry: Option<PresentationEntry>,
        theme: &UiTheme,
        emoji_width: TerminalEmojiWidth,
    ) {
        debug_assert!(self.first_line);
        let start = self.bytes.len();
        for line in lines {
            self.append_row(
                AgentTerminalPresentationStyle::Status,
                line,
                theme,
                emoji_width,
            );
        }
        if let Some(entry) = entry {
            self.ranges.push((start..self.bytes.len(), entry, None));
        }
    }

    /// Appends action rows with aligned per-row source associations and legacy copy overrides.
    pub fn append_action(
        &mut self,
        rows: DetachedActionRows<'_>,
        theme: &UiTheme,
        emoji_width: TerminalEmojiWidth,
    ) -> Result<(), PresentationFeedError> {
        // Copy overrides are applied backward from the candidate tail, so an
        // extra override could otherwise reach into the committed prefix.
        if rows.sources.len() != rows.lines.len()
            || (!rows.copies.is_empty() && rows.copies.len() != rows.lines.len())
        {
            return Err(PresentationFeedError::InvalidSourcePlan);
        }
        for (index, (line, source)) in rows.lines.iter().zip(rows.sources).enumerate() {
            let range = self.append_row(rows.style, line, theme, emoji_width);
            if let Some(entry) = rows.entry {
                let mut row_entry = entry.clone();
                row_entry.first_row = entry.first_row && index == 0;
                self.ranges.push((range, row_entry, source.clone()));
            }
        }
        if rows.copies.is_empty() {
            self.copies.extend(std::iter::repeat_n(
                COPY_SKIP_LINE.to_owned(),
                rows.lines.len(),
            ));
        } else {
            self.has_copies = true;
            self.copies.extend(rows.copies.iter().cloned());
        }
        Ok(())
    }

    /// Feeds all bytes on the private baseline and returns the resulting screen.
    pub fn finish(mut self) -> Result<TerminalScreen, PresentationFeedError> {
        feed_source_ranges(
            &mut self.screen,
            self.bytes.as_bytes(),
            &self.ranges,
            AGENT_TERMINAL_MESSAGE_PREFIX,
            "projecting streaming say output",
        )?;
        if self.has_copies {
            self.screen
                .set_recent_normal_copy_texts(&self.copies, COPY_SKIP_LINE);
        }
        Ok(self.screen)
    }
}

/// Shaped action rows and their original occurrence/copy values, not live state.
struct DetachedActionRows<'a> {
    pub style: AgentTerminalPresentationStyle,
    pub lines: &'a [RichTextLine],
    pub entry: Option<&'a PresentationEntry>,
    pub sources: &'a [Option<Arc<TerminalCopySource>>],
    pub copies: &'a [String],
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_copy::projected_source_associations;
    use mez_core::presentation::{PresentationOccurrence, PresentationOccurrenceBasis};
    use mez_mux::render::RichTextLineKind;
    use mez_terminal::{TerminalCopySourceGeneration, TerminalCopySourceGroup, TerminalSize};

    fn entry(id: &str, millis: i64, first_row: bool) -> PresentationEntry {
        PresentationEntry {
            id: id.to_owned(),
            occurrence: PresentationOccurrence::new(
                Some(millis),
                PresentationOccurrenceBasis::LocalObservation,
            ),
            first_row,
        }
    }

    fn line(display: &str) -> RichTextLine {
        RichTextLine {
            display: display.to_owned(),
            style_spans: Vec::new(),
            copy_text: None,
            kind: RichTextLineKind::Normal,
        }
    }

    #[test]
    fn candidate_rejects_misaligned_copy_overrides_before_returning_a_screen() {
        let mut baseline = TerminalScreen::new(TerminalSize::new(40, 6).unwrap(), 16).unwrap();
        let committed = entry("committed", 11, true);
        baseline.feed_presentation(b"committed row", committed);
        baseline.set_recent_normal_copy_texts(&["original raw".into()], COPY_SKIP_LINE);
        let before = baseline.visible_styled_lines();
        let owner = entry("outbound", 12, true);
        for (entry, markdown) in [(None, None), (Some(&owner), Some((&owner, "raw")))] {
            for (lines, copies) in [
                (
                    vec![line("new row")],
                    vec!["foreign raw".into(), "new raw".into()],
                ),
                (vec![line("first"), line("second")], vec!["short".into()]),
            ] {
                let result = build_candidate(
                    &baseline,
                    None,
                    vec![ComponentRows {
                        action_index: 0,
                        kind: ComponentKind::Outbound,
                        entry,
                        style: AgentTerminalPresentationStyle::UserPrompt,
                        lines,
                        copies,
                        raw_blocks: Vec::new(),
                        markdown,
                    }],
                    &UiTheme::default(),
                    TerminalEmojiWidth::Narrow,
                    42,
                );
                if let Ok(candidate) = &result {
                    panic!(
                        "misaligned copy plan returned a screen; prefix copy: {:?}",
                        candidate.screen.visible_styled_lines()[0].copy_text
                    );
                }
                assert!(matches!(
                    result,
                    Err(CandidateError::Feed(
                        PresentationFeedError::InvalidSourcePlan
                    ))
                ));
            }
        }
        assert_eq!(baseline.visible_styled_lines(), before);
    }

    #[test]
    fn candidate_orders_components_and_returns_only_settleable_action_rows() {
        let baseline = TerminalScreen::new(TerminalSize::new(40, 10).unwrap(), 16).unwrap();
        let rationale = [line("thinking: first")];
        let component = |action_index, kind, text: &str| ComponentRows {
            action_index,
            kind,
            entry: None,
            style: AgentTerminalPresentationStyle::Status,
            lines: vec![line(text)],
            copies: Vec::new(),
            raw_blocks: Vec::new(),
            markdown: None,
        };
        let candidate = build_candidate(
            &baseline,
            Some((&rationale, None)),
            vec![
                component(7, ComponentKind::Say, "later"),
                component(2, ComponentKind::Command { truncated: true }, "$ preview"),
                component(2, ComponentKind::Header, "header"),
                component(2, ComponentKind::Summary, "summary"),
                component(2, ComponentKind::Outbound, "outbound"),
                component(2, ComponentKind::Say, "say"),
            ],
            &UiTheme::default(),
            TerminalEmojiWidth::Narrow,
            42,
        )
        .unwrap();
        assert_eq!(
            &candidate.screen.visible_lines()[..7],
            [
                "│ thinking: first",
                "│ say",
                "│ outbound",
                "│ summary",
                "│ header",
                "│ $ preview",
                "│ later"
            ],
        );
        assert_eq!(
            candidate.rationale.unwrap().rendered_lines,
            ["thinking: first"]
        );
        assert_eq!(
            candidate
                .actions
                .iter()
                .map(|action| (action.action_index, action.kind))
                .collect::<Vec<_>>(),
            [
                (2, ProjectedActionKind::Say),
                (2, ProjectedActionKind::ShellCommand { truncated: true }),
                (7, ProjectedActionKind::Say)
            ],
        );
        assert_eq!(candidate.actions[1].rendered_lines, ["$ preview"]);
    }

    #[test]
    fn detached_projection_preserves_prefix_geometry_occurrences_and_raw_copy() {
        let size = TerminalSize::new(24, 8).unwrap();
        let mut baseline = TerminalScreen::new(size, 16).unwrap();
        let prefix = entry("committed", 11, true);
        baseline.feed_presentation(b"committed prefix", prefix.clone());
        let before = baseline.visible_styled_lines();
        let theme = UiTheme::default();
        let rationale = entry("rationale", 12, true);
        let action = entry("outbound", 13, true);
        let rows = [line("first 雪"), line("second")];
        let raw = "**first 雪**\r\nsecond\r\n";
        let copies = [
            "**first 雪**\r\nsecond".to_owned(),
            COPY_SKIP_LINE.to_owned(),
        ];
        let sources = projected_source_associations(
            Some(&action),
            &rows,
            &copies,
            &[],
            Some((&action, raw)),
            19,
        )
        .unwrap();
        let mut projection = DetachedProjection::new(&baseline);
        projection.append_rationale(
            &[line("thinking: detail")],
            Some(rationale.clone()),
            &theme,
            TerminalEmojiWidth::Narrow,
        );
        projection
            .append_action(
                DetachedActionRows {
                    style: AgentTerminalPresentationStyle::UserPrompt,
                    lines: &rows,
                    entry: Some(&action),
                    sources: &sources,
                    copies: &copies,
                },
                &theme,
                TerminalEmojiWidth::Narrow,
            )
            .unwrap();
        let screen = projection.finish().unwrap();
        assert_eq!(screen.size(), size);
        assert_eq!(baseline.visible_styled_lines(), before);
        let painted = screen.visible_styled_lines();
        assert_eq!(painted[0], before[0]);
        assert_eq!(painted[1].text, "│ thinking: detail");
        assert_eq!(painted[1].presentation.as_ref(), Some(&rationale));
        assert_eq!(painted[2].text, "│ first 雪");
        assert_eq!(painted[2].presentation.as_ref(), Some(&action));
        assert_eq!(painted[2].copy_text.as_deref(), Some(copies[0].as_str()));
        assert_eq!(painted[3].copy_text.as_deref(), Some(COPY_SKIP_LINE));
        assert_eq!(
            painted[3].presentation.as_ref(),
            Some(&entry("outbound", 13, false))
        );
        for row in &painted[2..4] {
            let source = row.copy_source.as_ref().unwrap();
            assert_eq!(source.id.owner(), "outbound");
            assert_eq!(source.id.group(), TerminalCopySourceGroup::WholeEntry);
            assert_eq!(
                source.generation,
                TerminalCopySourceGeneration::Revision(19)
            );
            assert_eq!(source.text.as_ref(), copies[0]);
        }
    }

    #[test]
    fn a_blank_baseline_uses_its_cursor_row_and_same_id_cannot_borrow_other_occurrence() {
        let baseline = TerminalScreen::new(TerminalSize::new(24, 4).unwrap(), 16).unwrap();
        let owner = entry("action", 31, false);
        let other = entry("action", 30, true);
        let lines = [line("visible")];
        let sources = projected_source_associations(
            Some(&owner),
            &lines,
            &[],
            &[],
            Some((&other, "foreign raw")),
            9,
        )
        .unwrap();
        let mut projection = DetachedProjection::new(&baseline);
        projection
            .append_action(
                DetachedActionRows {
                    style: AgentTerminalPresentationStyle::Assistant,
                    lines: &lines,
                    entry: Some(&owner),
                    sources: &sources,
                    copies: &[],
                },
                &UiTheme::default(),
                TerminalEmojiWidth::Narrow,
            )
            .unwrap();
        let row = projection
            .finish()
            .unwrap()
            .visible_styled_lines()
            .remove(0);
        assert_eq!(row.text, "│ visible");
        assert_eq!(row.presentation.as_ref(), Some(&owner));
        assert!(row.copy_source.is_none());
        assert!(row.copy_text.is_none());
    }
}
