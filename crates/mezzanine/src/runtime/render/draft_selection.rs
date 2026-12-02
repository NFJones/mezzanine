//! Source-fenced, client-local draft selection independent of transcript copy.
//!
//! Readline owns entered bytes; the existing prompt layout owns visible cells.
//! Pointer gestures stay in their starting domain, never scroll the log, and
//! default copy never expands hidden paste. Exact projection/conversation
//! checks make changed drafts and rebindings inert rather than copying stale
//! offsets. Selection state lives with the client-local prompt, not history.

use super::{CopyPosition, MouseAction, Result, RuntimeSessionService};
use mez_mux::readline::{DraftSelectionView, ReadlineSourceProjection, draft_keyboard_endpoint};
use std::sync::Arc;

/// One exact draft selection using UTF-8 display endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DraftSelection {
    /// Conversation owning the draft when selection began.
    conversation: String,
    /// Immutable display and entered-source evidence.
    projection: Arc<ReadlineSourceProjection>,
    /// Original endpoint retained throughout a drag.
    anchor: usize,
    /// Immutable bounds of the pressed grapheme for directional mouse drags.
    anchor_cell: std::ops::Range<usize>,
    /// Current exclusive endpoint.
    end: usize,
    /// Whether subsequent pointer motion belongs to this selection.
    dragging: bool,
    /// Whether explicit draft-copy mode owns keyboard input.
    keyboard: bool,
    /// Last draft press for domain-local double-click recognition.
    click: Option<(CopyPosition, u64)>,
}

impl RuntimeSessionService {
    /// Captures the exact current editable rectangle and canonical source map.
    fn draft_selection_view(&self, pane_id: &str) -> Option<DraftSelectionView> {
        if self.presentation.primary_display_overlay.is_some()
            || self.presentation.primary_prompt_input.is_some()
            || self.external_editor_session_is_active(pane_id)
            || self.agent_command_is_active(pane_id)
            || self.presented_pane_surface(pane_id) != crate::runtime::PaneSurfaceKind::Agent
        {
            return None;
        }
        let window = self.session.active_window()?;
        let pane = window
            .panes()
            .iter()
            .find(|pane| pane.id.as_str() == pane_id)?;
        let (row, column, size) = self.pane_content_mouse_region(window, pane.index)?;
        let geometry = self.agent_composer_layout_for_pane(
            pane_id,
            usize::from(size.columns),
            usize::from(size.rows),
        );
        let mut region = geometry.editable?;
        region.row += row;
        region.column += column;
        let prompt = &self.presentation.agent_prompt_inputs.get(pane_id)?.prompt;
        let (layout, projection) = crate::host::terminal::agent_draft_selection_layout(
            prompt,
            region.columns,
            region.rows,
        )?;
        Some(DraftSelectionView {
            region,
            layout,
            projection,
        })
    }

    /// Returns selected entered display/source only while exact ownership holds.
    pub(crate) fn copy_draft_selection(&self, pane_id: &str, source: bool) -> Option<String> {
        let state = self
            .presentation
            .agent_prompt_inputs
            .get(pane_id)?
            .draft_selection
            .as_ref()?;
        let view = self.draft_selection_view(pane_id)?;
        if self.agent_shell_store().get(pane_id)?.session_id != state.conversation
            || view.projection != state.projection
        {
            return None;
        }
        state.projection.copy_range(
            state.anchor.min(state.end)..state.anchor.max(state.end),
            source,
        )
    }

    /// Clears only draft selection, leaving retained transcript copying intact.
    pub(crate) fn clear_draft_selection(&mut self, pane_id: &str) {
        if let Some(input) = self.presentation.agent_prompt_inputs.get_mut(pane_id) {
            input.draft_selection = None;
        }
    }

    /// Starts explicit keyboard draft selection over entered display text.
    /// The existing command lane supplies the discoverable keyboard route.
    pub(crate) fn begin_draft_selection(&mut self, pane_id: &str) -> Result<()> {
        let view = self.draft_selection_view(pane_id).ok_or_else(|| {
            super::MezError::invalid_state("draft is not selectable on this surface")
        })?;
        let conversation = self
            .agent_shell_store()
            .get(pane_id)
            .ok_or_else(|| super::MezError::invalid_state("draft conversation disappeared"))?
            .session_id
            .clone();
        let anchor = view
            .projection
            .spans
            .iter()
            .find(|span| span.source.is_some())
            .map_or(view.projection.display.len(), |span| span.display.start);
        let end = view.projection.display.len();
        if let Some(input) = self.presentation.agent_prompt_inputs.get_mut(pane_id) {
            input.draft_selection = Some(DraftSelection {
                conversation,
                projection: view.projection,
                anchor,
                anchor_cell: anchor..anchor,
                end,
                dragging: false,
                keyboard: true,
                click: None,
            });
        }
        Ok(())
    }

    /// Reports valid draft keyboard ownership, never deriving it from visibility.
    pub(super) fn draft_keyboard_selection_active(&self, pane_id: &str) -> bool {
        self.presentation
            .agent_prompt_inputs
            .get(pane_id)
            .and_then(|input| input.draft_selection.as_ref())
            .is_some_and(|state| state.keyboard)
            && self.copy_draft_selection(pane_id, false).is_some()
    }

    /// Applies explicit draft-copy keys without changing readline or log state.
    /// Space copies the current rendered selection; Escape returns ownership to
    /// the preceding interaction. Horizontal endpoints move by grapheme.
    pub(super) fn apply_draft_copy_key(
        &mut self,
        pane_id: &str,
        action: super::CopyModeKeyAction,
        suppress_clipboard: bool,
    ) -> Result<(bool, Option<String>)> {
        use super::CopyModeKeyAction;
        if action == CopyModeKeyAction::Cancel {
            self.clear_draft_selection(pane_id);
            return Ok((true, None));
        }
        if action == CopyModeKeyAction::BeginSelection {
            let copied = self
                .copy_draft_selection(pane_id, false)
                .ok_or_else(|| super::MezError::invalid_state("draft selection is stale"))?;
            self.copy_text_to_buffer_and_host_clipboard(
                "clipboard",
                copied.clone(),
                format!("pane:{pane_id}:draft"),
                suppress_clipboard,
            )?;
            return Ok((true, Some(copied)));
        }
        if let Some(input) = self.presentation.agent_prompt_inputs.get_mut(pane_id)
            && let Some(state) = input.draft_selection.as_mut()
        {
            state.end =
                draft_keyboard_endpoint(&state.projection.display, state.anchor, state.end, action);
        }
        Ok((true, None))
    }

    /// Reports an in-flight draft gesture for pointer routing, including a stale
    /// gesture whose release must be consumed rather than sent to the log.
    pub(super) fn draft_mouse_drag_active(&self) -> bool {
        self.presentation.agent_prompt_inputs.values().any(|input| {
            input
                .draft_selection
                .as_ref()
                .is_some_and(|state| state.dragging)
        })
    }

    /// Adds selection highlights only to entered cells in the editable region.
    /// Reflow changes cell positions, not the retained UTF-8 selection anchors.
    pub(super) fn overlay_draft_selections(&self, view: &mut super::RenderedClientView) {
        for (pane_id, input) in self.presentation.agent_prompt_inputs.iter() {
            let Some(state) = input.draft_selection.as_ref() else {
                continue;
            };
            if self.copy_draft_selection(pane_id, false).is_none() {
                continue;
            }
            let Some(draft) = self.draft_selection_view(pane_id) else {
                continue;
            };
            let selected = state.anchor.min(state.end)..state.anchor.max(state.end);
            for (row, spans) in draft.layout.source_spans.iter().enumerate() {
                let Some(target) = view.line_style_spans.get_mut(draft.region.row + row) else {
                    continue;
                };
                for cell in spans {
                    if cell.input.start < selected.end
                        && cell.input.end > selected.start
                        && draft.entered_cell(cell)
                        && cell.start < draft.region.columns
                    {
                        target.push(mez_terminal::TerminalStyleSpan {
                            start: draft.region.column + cell.start,
                            length: cell.length.min(draft.region.columns - cell.start),
                            rendition: super::client_view::copy_selection_rendition(&view.ui_theme),
                        });
                    }
                }
            }
            if state.keyboard {
                view.cursor_visible = false;
            }
        }
    }

    /// Routes draft gestures before transcript hit testing. A log-started drag
    /// cannot switch domains, and draft-started gestures retain the log snapshot.
    pub(super) fn apply_draft_mouse_action(
        &mut self,
        client: &mez_core::ids::ClientId,
        action: &MouseAction,
        suppress_clipboard: bool,
    ) -> Result<Option<(bool, Option<String>)>> {
        if matches!(action, MouseAction::ScrollHistory { .. }) && self.draft_mouse_drag_active() {
            // Draft-local dragging never scrolls the retained log snapshot.
            return Ok(Some((true, None)));
        }
        let position = match action {
            MouseAction::CopySelectionStart(position)
            | MouseAction::CopySelectionUpdate(position)
            | MouseAction::CopySelectionFinish(position)
            | MouseAction::CopyWord(position)
            | MouseAction::FocusPane(position) => *position,
            _ => return Ok(None),
        };
        let dragging = self
            .presentation
            .agent_prompt_inputs
            .iter()
            .find_map(|(pane, input)| {
                input
                    .draft_selection
                    .as_ref()
                    .filter(|state| state.dragging)
                    .map(|_| pane.clone())
            });
        let update = matches!(
            action,
            MouseAction::CopySelectionUpdate(_) | MouseAction::CopySelectionFinish(_)
        );
        if update && dragging.is_none() {
            return Ok(None);
        }
        if !update
            && matches!(action, MouseAction::FocusPane(_))
            && self.presentation.mouse_selection_drag_state.is_some()
        {
            return Ok(None);
        }
        let pane_id = dragging.or_else(|| {
            self.session
                .active_window()?
                .panes()
                .iter()
                .find_map(|pane| {
                    self.draft_selection_view(pane.id.as_str())
                        .filter(|view| view.contains(position))
                        .map(|_| pane.id.to_string())
                })
        });
        let Some(pane_id) = pane_id else {
            return Ok(None);
        };
        let Some(view) = self.draft_selection_view(&pane_id) else {
            self.clear_draft_selection(&pane_id);
            return Ok(Some((true, None)));
        };
        if !update && !view.entered_at(position) {
            return Ok(Some((true, None)));
        }
        self.session.select_pane_global(client, &pane_id)?;
        if update {
            if self.copy_draft_selection(&pane_id, false).is_none() {
                if let Some(input) = self.presentation.agent_prompt_inputs.get_mut(&pane_id) {
                    input.draft_selection = None;
                }
                return Ok(Some((true, None)));
            }
            let endpoints = self
                .presentation
                .agent_prompt_inputs
                .get(&pane_id)
                .and_then(|input| input.draft_selection.as_ref())
                .and_then(|state| view.drag_endpoints(position, &state.anchor_cell));
            let Some((anchor, end)) = endpoints else {
                if matches!(action, MouseAction::CopySelectionFinish(_)) {
                    self.clear_draft_selection(&pane_id);
                }
                return Ok(Some((true, None)));
            };
            if let Some(input) = self.presentation.agent_prompt_inputs.get_mut(&pane_id)
                && let Some(state) = input.draft_selection.as_mut()
            {
                (state.anchor, state.end) = (anchor, end);
                state.dragging = !matches!(action, MouseAction::CopySelectionFinish(_));
            }
            if matches!(action, MouseAction::CopySelectionFinish(_)) {
                let copied = self
                    .copy_draft_selection(&pane_id, false)
                    .unwrap_or_default();
                self.copy_text_to_buffer_and_host_clipboard(
                    "mouse",
                    copied.clone(),
                    format!("pane:{pane_id}:draft"),
                    suppress_clipboard,
                )?;
                return Ok(Some((true, Some(copied))));
            }
            return Ok(Some((true, None)));
        }
        let Some(anchor) = view.endpoint(position, false) else {
            return Ok(Some((true, None)));
        };
        let anchor_end = view.endpoint(position, true).unwrap_or(anchor);
        let now = super::current_unix_millis();
        let repeated = self
            .presentation
            .agent_prompt_inputs
            .get(&pane_id)
            .and_then(|input| input.draft_selection.as_ref())
            .is_some_and(|state| {
                state.projection == view.projection
                    && state.click.is_some_and(|(previous, at)| {
                        previous == position
                            && now.saturating_sub(at)
                                <= super::DOUBLE_CLICK_WORD_SELECTION_WINDOW_MS
                    })
            });
        let word = matches!(action, MouseAction::CopyWord(_)) || repeated;
        let selected = if word {
            let Some(range) = view.word_range(anchor) else {
                return Ok(Some((true, None)));
            };
            range
        } else {
            anchor..anchor
        };
        let conversation = self
            .agent_shell_store()
            .get(&pane_id)
            .map(|session| session.session_id.clone())
            .unwrap_or_default();
        if let Some(input) = self.presentation.agent_prompt_inputs.get_mut(&pane_id) {
            input.draft_selection = Some(DraftSelection {
                conversation,
                projection: view.projection,
                anchor: selected.start,
                anchor_cell: anchor..anchor_end,
                end: selected.end,
                dragging: !word,
                keyboard: false,
                click: Some((position, now)),
            });
        }
        if word {
            let copied = self
                .copy_draft_selection(&pane_id, false)
                .unwrap_or_default();
            self.copy_text_to_buffer_and_host_clipboard(
                "mouse",
                copied.clone(),
                format!("pane:{pane_id}:draft-word"),
                suppress_clipboard,
            )?;
            return Ok(Some((true, Some(copied))));
        }
        Ok(Some((true, None)))
    }
}
