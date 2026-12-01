//! Compose window rows from a captured mux plan and shaped pane/chrome rows.

use mez_mux::presentation::{
    MergedPaneFramePlacement, PresentationRegion, ReadlinePromptRegion, TerminalFramePosition,
    WindowPresentationPlan, merged_pane_frame_placements, place_group_frame, place_window_frame,
};
use mez_mux::render::{
    compose_styled_pane_rows, fit_styled_width, merged_pane_frame_boundary_style_spans,
    overlay_display_lines, write_text_cells_with_width,
};
use mez_terminal::{
    GraphicRendition, TerminalCursorState, TerminalSize, TerminalStyleSpan, TerminalStyledLine,
};

/// A cursor captured in pane-local coordinates. Prompt cursors are placed
/// relative to the bottom-aligned prompt, not clamped like terminal cursors.
pub enum PaneCursor {
    Terminal(TerminalCursorState),
    Prompt {
        position: TerminalCursorState,
        rows: usize,
    },
}

/// Projects a captured cursor into absolute window coordinates. Fully clipped
/// content has no visible cursor, regardless of the captured visibility.
pub fn project_pane_cursor(
    region: PresentationRegion,
    cursor: PaneCursor,
    visible: bool,
) -> (usize, usize, bool) {
    if region.is_empty() {
        return (0, 0, false);
    }
    let height = usize::from(region.rows);
    let width = usize::from(region.columns);
    let (row, column) = match cursor {
        PaneCursor::Terminal(position) => {
            (position.row.min(height - 1), position.column.min(width - 1))
        }
        PaneCursor::Prompt { position, rows } => (
            height.saturating_sub(rows).saturating_add(position.row),
            position.column,
        ),
    };
    (
        usize::from(region.row).saturating_add(row),
        usize::from(region.column).saturating_add(column),
        visible,
    )
}

/// Returns the absolute prompt area when the planned content is visible.
/// The caller decides whether this client owns the interactive prompt.
pub fn prompt_region(region: PresentationRegion) -> Option<ReadlinePromptRegion> {
    (!region.is_empty()).then(|| ReadlinePromptRegion {
        row: usize::from(region.row),
        column: usize::from(region.column),
        columns: usize::from(region.columns),
        rows: usize::from(region.rows),
    })
}

/// Already-shaped pane overlays. Reserved rows come from the prompt layout,
/// not from the number of styled rows the prompt happens to emit.
pub struct PaneLayers {
    pub frame: Option<(TerminalStyledLine, TerminalFramePosition)>,
    pub display: Vec<TerminalStyledLine>,
    pub prompt: Vec<TerminalStyledLine>,
    pub reserved_rows: usize,
}

/// Fits the visible content tail, overlays the captured display, and places
/// the prompt and any separate pane frame within the planned pane size.
pub fn compose_pane_rows(
    size: TerminalSize,
    content: &[TerminalStyledLine],
    layers: PaneLayers,
) -> Vec<TerminalStyledLine> {
    let width = usize::from(size.columns);
    let height = usize::from(size.rows);
    let content_rows = height
        .saturating_sub(usize::from(layers.frame.is_some()))
        .saturating_sub(layers.reserved_rows);
    let mut lines = Vec::with_capacity(height);
    let bottom_frame = match layers.frame {
        Some((frame, TerminalFramePosition::Top)) => {
            lines.push(frame);
            None
        }
        Some((frame, TerminalFramePosition::Bottom)) => Some(frame),
        None => None,
    };
    let content_start = lines.len();
    let start = content.len().saturating_sub(content_rows);
    lines.extend(
        content[start..]
            .iter()
            .map(|line| fit_styled_width(line, width)),
    );
    let content_end = content_start.saturating_add(content_rows);
    lines.resize_with(content_end, || TerminalStyledLine::plain(" ".repeat(width)));
    overlay_display_lines(
        &mut lines,
        content_start,
        content_end,
        &layers.display,
        |line| line.text.trim().is_empty(),
    );
    lines.extend(layers.prompt);
    lines.extend(bottom_frame);
    while lines.len() < height {
        lines.push(TerminalStyledLine::plain(" ".repeat(width)));
    }
    lines
}

/// Resolved styles for the structural dividers, not pane status pills.
pub struct DividerRenditions {
    pub active: GraphicRendition,
    pub idle: GraphicRendition,
}

/// Already-shaped outer chrome; the window position follows caller policy.
pub struct OuterFrames {
    pub window: Option<(TerminalStyledLine, TerminalFramePosition)>,
    pub group: Option<TerminalStyledLine>,
}

/// Shaped chrome for one merged pane frame, with styles in canvas columns.
pub struct MergedPaneFrame {
    /// Fitted text for the complete frame region.
    pub text: String,
    /// Title style applied before semantic status segments replace styles.
    pub title: Option<TerminalStyleSpan>,
    /// Body-local column ranges where status pills replace underlying styles.
    pub status_ranges: Vec<(usize, usize)>,
    /// Resolved styles for the status pills.
    pub status_spans: Vec<TerminalStyleSpan>,
}

/// Composes pane rows in plan order, clips to the plan's regions, then adds
/// window and group chrome. The caller shapes merged chrome for each visible
/// placement; it never borrows or modifies the canvas.
pub fn compose_base_frame(
    plan: &WindowPresentationPlan,
    panes: &[Vec<TerminalStyledLine>],
    active_pane_index: usize,
    dividers: DividerRenditions,
    frames: OuterFrames,
    pane_frame_position: Option<TerminalFramePosition>,
    mut shape_merged_frame: impl FnMut(MergedPaneFramePlacement) -> MergedPaneFrame,
) -> Vec<TerminalStyledLine> {
    let geometries = plan.pane_geometries();
    let mut lines = compose_styled_pane_rows(
        plan.body_size,
        &geometries,
        panes,
        active_pane_index,
        dividers.active,
        dividers.idle,
        |cells, spans| {
            let Some(position) = pane_frame_position else {
                return;
            };
            for placement in merged_pane_frame_placements(&geometries, position) {
                let Some((row, styles)) = cells
                    .get_mut(placement.row)
                    .zip(spans.get_mut(placement.row))
                else {
                    continue;
                };
                let frame = shape_merged_frame(placement);
                write_text_cells_with_width(
                    row,
                    placement.column_start,
                    placement.width,
                    &frame.text,
                );
                styles.extend(frame.title);
                for (start, width) in frame.status_ranges {
                    mask_style_spans_in_range(styles, start, width);
                }
                styles.extend(frame.status_spans);
                styles.extend(merged_pane_frame_boundary_style_spans(
                    &geometries,
                    u16::try_from(placement.row).unwrap_or(u16::MAX),
                    placement.column_start,
                    placement.width,
                    dividers.idle,
                ));
            }
        },
    );
    if let Some((frame, position)) = frames.window {
        place_window_frame(&mut lines, frame, position, plan.display_size.rows);
    }
    if let Some(frame) = frames.group {
        place_group_frame(&mut lines, frame, plan.authoritative_size.rows);
    }
    lines
}

/// Semantic status owns every rendition attribute in its cells. Preserve
/// contributions on either side instead of letting divider emphasis bleed in.
fn mask_style_spans_in_range(spans: &mut Vec<TerminalStyleSpan>, start: usize, length: usize) {
    if length == 0 {
        return;
    }
    let end = start.saturating_add(length);
    let mut masked = Vec::with_capacity(spans.len().saturating_add(1));
    for span in spans.drain(..) {
        let span_end = span.start.saturating_add(span.length);
        if span_end <= start || span.start >= end {
            masked.push(span);
            continue;
        }
        if span.start < start {
            masked.push(TerminalStyleSpan {
                length: start.saturating_sub(span.start),
                ..span
            });
        }
        if span_end > end {
            masked.push(TerminalStyleSpan {
                start: end,
                length: span_end.saturating_sub(end),
                ..span
            });
        }
    }
    *spans = masked;
}

#[cfg(test)]
mod tests {
    use super::*;
    use mez_core::ids::IdFactory;
    use mez_mux::layout::{Size, Window};
    use mez_mux::presentation::{WindowPresentationOptions, plan_window_presentation};

    /// Outer chrome never changes body-local composition or the absolute
    /// content hit row. A wide glyph that cannot fit must not spill.
    #[test]
    fn base_frame_places_chrome_and_clips_wide_pane_content() {
        for position in [TerminalFramePosition::Top, TerminalFramePosition::Bottom] {
            let window = Window::new(
                &mut IdFactory::default(),
                0,
                "main",
                Size::new(5, 4).unwrap(),
            )
            .unwrap();
            let plan = plan_window_presentation(
                &window,
                WindowPresentationOptions {
                    group_frame_visible: true,
                    window_frame_visible: true,
                    window_frame_position: position,
                    pane_frames_visible: false,
                    pane_frame_position: TerminalFramePosition::Top,
                },
            )
            .unwrap();
            let rows = compose_base_frame(
                &plan,
                &[vec![TerminalStyledLine::plain("a界b界")]],
                window.active_pane_index(),
                DividerRenditions {
                    active: GraphicRendition::default(),
                    idle: GraphicRendition::default(),
                },
                OuterFrames {
                    window: Some((TerminalStyledLine::plain("frame"), position)),
                    group: Some(TerminalStyledLine::plain("group")),
                },
                None,
                |_| unreachable!("pane frames are disabled"),
            );
            assert_eq!(rows.len(), 4);
            assert_eq!(rows[0].text, "group");
            let frame_row = usize::from(plan.window_frame_row.unwrap());
            assert_eq!(rows[frame_row].text, "frame");
            let body_row = plan.body_row_offset;
            assert_eq!(rows[usize::from(body_row)].text, "a界b ");
            assert_eq!(plan.pane_content_target_at(body_row, 4).unwrap().row, 0);
            assert!(plan.pane_content_target_at(frame_row as u16, 0).is_none());
        }
    }
}
