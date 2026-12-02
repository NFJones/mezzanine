//! Hit testing for an exact captured draft layout, without client effects.

use std::sync::Arc;

use super::ReadlineSourceProjection;
use crate::copy::{CopyModeKeyAction, CopyPosition};
use crate::presentation::ReadlinePromptRegion;
use crate::render::{PromptSourceSpan, WrappedPromptLayout};

/// Visible editable geometry paired with the entered-source map used to lay it out.
pub struct DraftSelectionView {
    pub region: ReadlinePromptRegion,
    pub layout: WrappedPromptLayout,
    pub projection: Arc<ReadlineSourceProjection>,
}

impl DraftSelectionView {
    /// Tests whether the cell intersects entered text rather than completion shadow.
    pub fn entered_cell(&self, cell: &PromptSourceSpan) -> bool {
        let first = self
            .projection
            .spans
            .partition_point(|span| span.display.end <= cell.input.start);
        self.projection.spans[first..]
            .iter()
            .take_while(|span| span.display.start < cell.input.end)
            .any(|span| span.source.is_some())
    }

    /// Requires an actual entered cell for a gesture start, not padding or shadow.
    pub fn entered_at(&self, position: CopyPosition) -> bool {
        if !self.contains(position) {
            return false;
        }
        let row = position.line - self.region.row;
        let column = position.column - self.region.column;
        self.layout.source_spans.get(row).is_some_and(|spans| {
            spans.iter().any(|cell| {
                column >= cell.start && column < cell.start + cell.length && self.entered_cell(cell)
            })
        })
    }

    /// Maps a visible cell to a whole-grapheme display boundary. Outside drag
    /// positions clamp to this draft's visible extent, not to another domain.
    pub fn endpoint(&self, position: CopyPosition, end: bool) -> Option<usize> {
        let row = position
            .line
            .saturating_sub(self.region.row)
            .min(self.region.rows.saturating_sub(1));
        let column = position.column.saturating_sub(self.region.column);
        let spans = self.layout.source_spans.get(row)?;
        let entered = spans
            .iter()
            .filter(|cell| self.entered_cell(cell))
            .collect::<Vec<_>>();
        let Some(first) = entered.first() else {
            return spans
                .iter()
                .find(|cell| cell.length == 0)
                .map(|cell| cell.input.start);
        };
        for cell in &entered {
            if column < cell.start {
                return Some(cell.input.start);
            }
            if column < cell.start + cell.length {
                return Some(if end {
                    cell.input.end
                } else {
                    cell.input.start
                });
            }
        }
        Some(
            entered
                .last()
                .map_or(first.input.start, |cell| cell.input.end),
        )
    }

    /// Tests membership in the actual editable rectangle, excluding decoration.
    pub fn contains(&self, position: CopyPosition) -> bool {
        position.line >= self.region.row
            && position.line < self.region.row + self.region.rows
            && position.column >= self.region.column
            && position.column < self.region.column + self.region.columns
    }

    /// Returns directional UTF-8 endpoints for a drag from the pressed grapheme.
    pub fn drag_endpoints(
        &self,
        position: CopyPosition,
        anchor_cell: &std::ops::Range<usize>,
    ) -> Option<(usize, usize)> {
        let start = self.endpoint(position, false)?;
        Some(if start < anchor_cell.start {
            (anchor_cell.end, start)
        } else {
            (
                anchor_cell.start,
                self.endpoint(position, true).unwrap_or(start),
            )
        })
    }

    /// Finds the whitespace-delimited display word at a UTF-8 endpoint.
    /// Copying that range still uses the projection's entered-source rules.
    pub fn word_range(&self, anchor: usize) -> Option<std::ops::Range<usize>> {
        let display = &self.projection.display;
        let start = display
            .get(..anchor)?
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
            .map_or(0, |(at, ch)| at + ch.len_utf8());
        let end = display
            .get(anchor..)?
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace())
            .map_or(display.len(), |(at, _)| anchor + at);
        Some(start..end)
    }
}

/// Plans one keyboard endpoint update without changing the draft or clipboard.
/// Draft word-direction keys intentionally move by a grapheme, like arrow keys.
pub fn draft_keyboard_endpoint(
    text: &str,
    anchor: usize,
    end: usize,
    action: CopyModeKeyAction,
) -> usize {
    use CopyModeKeyAction::*;

    let boundaries = || {
        std::iter::once(0).chain(
            mez_terminal::terminal_graphemes(text).scan(0, |at, grapheme| {
                *at += grapheme.len();
                Some(*at)
            }),
        )
    };
    match action {
        MoveLeft | MoveWordLeft => boundaries()
            .take_while(|&at| at < end)
            .last()
            .unwrap_or(anchor),
        MoveRight | MoveWordRight => boundaries().find(|&at| at > end).unwrap_or(text.len()),
        Top | LineStart => anchor,
        Bottom | LineEnd => text.len(),
        _ => end,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readline::ReadlineSourceSpan;
    use crate::render::layout_wrapped_prompt;

    #[test]
    fn draft_drag_uses_whole_wide_cells_and_excludes_shadow() {
        let view = DraftSelectionView {
            region: ReadlinePromptRegion {
                row: 3,
                column: 4,
                columns: 10,
                rows: 1,
            },
            layout: layout_wrapped_prompt("界a tail", 4, None, 10, 1, 0, None),
            projection: Arc::new(ReadlineSourceProjection {
                display: "界a tail".into(),
                source: "界a".into(),
                spans: vec![
                    ReadlineSourceSpan {
                        display: 0..4,
                        source: Some(0..4),
                        collapsed: false,
                    },
                    ReadlineSourceSpan {
                        display: 4..9,
                        source: None,
                        collapsed: false,
                    },
                ],
            }),
        };
        let at = |column| CopyPosition { line: 3, column };
        assert!(view.entered_at(at(5)));
        assert!(!view.entered_at(at(7)));
        assert_eq!(view.drag_endpoints(at(5), &(3..4)), Some((4, 0)));
        assert_eq!(view.drag_endpoints(at(7), &(0..3)), Some((0, 4)));
        assert_eq!(view.word_range(3), Some(0..4));
        assert_eq!(view.word_range(1), None);
    }

    #[test]
    fn draft_keyboard_steps_over_combining_graphemes() {
        let text = "a\u{301}界";
        assert_eq!(
            draft_keyboard_endpoint(text, 0, 6, CopyModeKeyAction::MoveWordLeft),
            3
        );
        assert_eq!(
            draft_keyboard_endpoint(text, 0, 0, CopyModeKeyAction::MoveRight),
            3
        );
        assert_eq!(
            draft_keyboard_endpoint(text, 3, 6, CopyModeKeyAction::LineStart),
            3
        );
    }
}
