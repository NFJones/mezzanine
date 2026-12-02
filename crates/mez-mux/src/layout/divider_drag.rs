//! Mouse divider planning over captured pane rectangles. The caller decides
//! whether the captured layout is still current before applying a candidate.

use super::{MIN_PANE_COLUMNS, MIN_PANE_ROWS, PaneGeometry, range_overlap_u16};

/// A connected divider and the immutable geometry used throughout its drag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DividerDrag {
    axis: Axis,
    baseline: Vec<PaneGeometry>,
    before: Vec<usize>,
    after: Vec<usize>,
    min: u16,
    max: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Axis {
    Vertical,
    Horizontal { row_offset: u16 },
}

impl Axis {
    fn dimensions(self, pane: &PaneGeometry) -> (u16, u16, u16, u16) {
        match self {
            Self::Vertical => (pane.column, pane.columns, pane.row, pane.rows),
            Self::Horizontal { .. } => (pane.row, pane.rows, pane.column, pane.columns),
        }
    }
}

impl DividerDrag {
    /// Finds a divider at the pointer, preferring the vertical edge at a junction.
    /// `body_row` excludes the window chrome; later updates use terminal rows.
    pub fn at(panes: &[PaneGeometry], column: u16, body_row: u16, row_offset: u16) -> Option<Self> {
        Self::capture(panes, Axis::Vertical, column, body_row)
            .or_else(|| Self::capture(panes, Axis::Horizontal { row_offset }, body_row, column))
    }

    fn capture(panes: &[PaneGeometry], axis: Axis, border: u16, seed: u16) -> Option<Self> {
        let edge = border.checked_add(1)?;
        let (mut start, mut end) = (seed, seed.saturating_add(1));
        let mut before = Vec::new();
        let mut after = Vec::new();
        loop {
            let previous = (start, end, before.len(), after.len());
            for pane in panes {
                let (origin, size, cross_start, cross_size) = axis.dimensions(pane);
                let cross_end = cross_start.saturating_add(cross_size);
                if range_overlap_u16(start, end, cross_start, cross_end) == 0 {
                    continue;
                }
                let side = if origin.saturating_add(size) == edge {
                    &mut before
                } else if origin == edge {
                    &mut after
                } else {
                    continue;
                };
                if !side.contains(&pane.index) {
                    side.push(pane.index);
                }
                start = start.min(cross_start);
                end = end.max(cross_end);
            }
            if previous == (start, end, before.len(), after.len()) {
                break;
            }
        }
        let minimum = match axis {
            Axis::Vertical => MIN_PANE_COLUMNS,
            Axis::Horizontal { .. } => MIN_PANE_ROWS,
        };
        let dimensions = |index: &usize| {
            panes
                .iter()
                .find(|pane| pane.index == *index)
                .map(|pane| axis.dimensions(pane))
        };
        let min = before
            .iter()
            .filter_map(dimensions)
            .map(|(origin, _, _, _)| origin.saturating_add(minimum).saturating_sub(1))
            .max()?;
        let max = after
            .iter()
            .filter_map(dimensions)
            .map(|(origin, size, _, _)| {
                origin
                    .saturating_add(size)
                    .saturating_sub(minimum)
                    .saturating_sub(1)
            })
            .min()?;
        (min <= max).then(|| Self {
            axis,
            baseline: panes.to_vec(),
            before,
            after,
            min,
            max,
        })
    }

    /// The original geometry, not a receipt that a live layout can be changed.
    pub fn baseline(&self) -> &[PaneGeometry] {
        &self.baseline
    }

    /// Computes a candidate at the terminal pointer position from the original
    /// rectangles, clamped to the minimum size of every connected neighbor.
    pub fn candidate(&self, column: u16, row: u16) -> Vec<PaneGeometry> {
        let border = match self.axis {
            Axis::Vertical => column,
            Axis::Horizontal { row_offset } => row.saturating_sub(row_offset),
        };
        let edge = border.clamp(self.min, self.max).saturating_add(1);
        let mut panes = self.baseline.clone();
        for pane in &mut panes {
            let (origin, size, _, _) = self.axis.dimensions(pane);
            let (start, length) = if self.before.contains(&pane.index) {
                (origin, edge.saturating_sub(origin))
            } else if self.after.contains(&pane.index) {
                (edge, origin.saturating_add(size).saturating_sub(edge))
            } else {
                continue;
            };
            match self.axis {
                Axis::Vertical => (pane.column, pane.columns) = (start, length),
                Axis::Horizontal { .. } => (pane.row, pane.rows) = (start, length),
            }
        }
        panes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(index: usize, column: u16, row: u16, columns: u16, rows: u16) -> PaneGeometry {
        PaneGeometry {
            index,
            column,
            row,
            columns,
            rows,
        }
    }

    #[test]
    fn vertical_drag_expands_through_junction_and_clamps_all_neighbors() {
        let panes = [
            pane(0, 0, 0, 8, 8),
            pane(1, 8, 0, 6, 4),
            pane(2, 8, 4, 4, 4),
        ];
        let drag = DividerDrag::at(&panes, 7, 3, 0).unwrap();
        assert_eq!(drag.baseline(), &panes);
        assert_eq!(
            drag.candidate(100, 0),
            [
                pane(0, 0, 0, 10, 8),
                pane(1, 10, 0, 4, 4),
                pane(2, 10, 4, 2, 4)
            ]
        );
        assert_eq!(drag.candidate(7, 3), panes);
    }

    #[test]
    fn horizontal_drag_uses_terminal_row_offset_and_leaves_disconnected_panes_alone() {
        let panes = [
            pane(0, 0, 0, 8, 5),
            pane(1, 0, 5, 8, 5),
            pane(2, 8, 0, 8, 10),
        ];
        let drag = DividerDrag::at(&panes, 2, 4, 2).unwrap();
        assert_eq!(drag.candidate(2, 6), panes);
        assert_eq!(
            drag.candidate(2, 0),
            [pane(0, 0, 0, 8, 2), pane(1, 0, 2, 8, 8), panes[2]]
        );
        assert!(DividerDrag::at(&panes, 2, 2, 2).is_none());
    }
}
