//! Client view and terminal frame-context rendering helpers.
//!
//! This module owns rendering a session into a client-facing view, applying
//! primary overlays, copy-mode overlays, mouse hit regions, animation metadata,
//! and terminal frame context. Keeping this large frame-assembly path separate
//! from input mutation helpers makes the runtime render facade easier to scan.

use super::{
    AgentShellVisibility, AgentTurnRecord, AgentTurnState, ClientViewRole, CopyMode, CopyPosition,
    MezError, MouseBorderCell, MousePaneAgentSelectorCell, MousePaneAgentStatusCell,
    MousePaneRegion, MouseWindowActionFrameCell, MouseWindowFrameCell, ROOT_AGENT_DISPLAY_NAME,
    ReadlinePrompt, ReadlinePromptKind, RenderedClientView, Result, RunningShellTransactionKind,
    RuntimeDisplayOverlay, RuntimePaneAgentStatusSelector, RuntimePrimaryPromptInput,
    RuntimeSessionService, Size, TerminalClientLoopConfig, TerminalFrameContext,
    TerminalPaneFrameContext, TerminalScreen, TerminalStyleSpan, TerminalStyledLine,
    TerminalWindowFrameContext, TerminalWindowGroupFrameContext, TerminalWindowStatusContext,
    WindowPresentationOptions, WindowPresentationPlan, compose_modal_display_overlay_lines,
    compose_prompt_overlay_presentation_with_styles, current_unix_millis, current_unix_seconds,
    mouse_border_cells_for_geometries, overlay_footer, overlay_render_lines,
    overlay_rendered_line_style_spans, overlay_styled_lines, overlay_text_at,
    overlay_visible_line_indices, pane_frame_agent_status_pillbox_cells, plan_window_presentation,
    render_attached_client_view_with_screen_and_row_resolvers, runtime_agent_turn_duration_display,
    runtime_agent_turn_state_name, runtime_fit_status_line, runtime_human_system_uptime,
    runtime_local_datetime_seconds_string, runtime_pane_agent_selector_rendition,
    runtime_pane_agent_status_selector_layout, runtime_selector_line, terminal_text_width,
    window_frame_action_pillbox_cells, window_frame_pillbox_cells,
    window_group_frame_pillbox_cells,
};
use crate::host::terminal::{
    BaseViewConfig, project_provisional_pane_resize, render_captured_base_view,
};

/// Formats only proven agent rows from the screen's captured policy. The
/// synchronized-output getter remains canonical; process/editor screens have
/// disabled policy, and snapshots never mix actor settings with captured rows.
fn agent_log_visual_rows(screen: &TerminalScreen) -> Vec<TerminalStyledLine> {
    let (policy, rendition) = screen.log_frame_settings();
    crate::host::terminal::log_frame::project_log_rows(
        screen.presentation_visible_styled_lines(),
        policy,
        usize::from(screen.size().columns),
        rendition,
    )
    .rows
}

/// Formats composer-only key hints in lowercase. An uppercase ASCII character
/// retains an explicit shift marker; canonical bindings and shared notation
/// remain unchanged.
fn composer_key_chord_notation(mut chord: mez_mux::input::KeyChord) -> String {
    if let mez_mux::input::KeyCode::Char(character) = chord.code
        && character.is_ascii_uppercase()
    {
        chord.code = mez_mux::input::KeyCode::Char(character.to_ascii_lowercase());
        if !chord.modifiers.ctrl {
            chord.modifiers.shift = true;
        }
    }
    crate::ui::command::key_chord_notation(chord).to_lowercase()
}

/// Immutable inputs required to compose the base window view for one client.
///
/// The actor captures this value after selecting the exact client state. Frame
/// composition can then run without borrowing the mutable runtime service;
/// callers must still fence and apply transient receipts under actor ownership.
#[derive(Debug, Clone)]
pub(crate) enum RuntimeClientRenderSnapshot {
    /// Normal window composition from owned pane terminal snapshots.
    Window {
        window: mez_mux::layout::Window,
        screens: std::collections::BTreeMap<String, std::sync::Arc<TerminalScreen>>,
        presentation_plan: std::sync::Arc<WindowPresentationPlan>,
        role: ClientViewRole,
        client_size: Size,
        config: Box<BaseViewConfig<'static>>,
    },
    /// Full-terminal projection while an external editor owns the active pane.
    ExternalEditor {
        role: ClientViewRole,
        client_size: Size,
        config: Box<TerminalClientLoopConfig>,
        screen: std::sync::Arc<TerminalScreen>,
    },
    /// Retained outer chrome with live provisional divider geometry during a drag.
    ProvisionalResize {
        view: Box<RenderedClientView>,
        geometries: Vec<crate::runtime::PaneGeometry>,
        body_row_offset: u16,
        body_size: Size,
        active_pane_index: usize,
        ui_theme: mez_mux::theme::UiTheme,
    },
}

impl RuntimeClientRenderSnapshot {
    /// Returns whether actor-owned overlays and presentation receipts apply.
    pub(crate) const fn requires_actor_overlays(&self) -> bool {
        matches!(self, Self::Window { .. })
    }
}

/// Composes the immutable base window view captured by the runtime actor.
pub(crate) fn compose_client_render_snapshot(
    snapshot: RuntimeClientRenderSnapshot,
) -> Result<Option<RenderedClientView>> {
    match snapshot {
        RuntimeClientRenderSnapshot::Window {
            window,
            screens,
            presentation_plan,
            role,
            client_size,
            config,
        } => render_captured_base_view(
            role,
            &window,
            |pane_id| screens.get(pane_id).map(|screen| screen.as_ref()),
            |_pane_id, screen| std::sync::Arc::from(agent_log_visual_rows(screen)),
            presentation_plan.as_ref(),
            *config,
            client_size,
        ),
        RuntimeClientRenderSnapshot::ExternalEditor {
            role,
            client_size,
            config,
            screen,
        } => Ok(Some(external_editor_takeover_snapshot_view(
            role,
            client_size,
            &config,
            screen.as_ref(),
        ))),
        RuntimeClientRenderSnapshot::ProvisionalResize {
            mut view,
            geometries,
            body_row_offset,
            body_size,
            active_pane_index,
            ui_theme,
        } => {
            project_provisional_pane_resize(
                &mut view,
                &geometries,
                body_row_offset,
                body_size,
                active_pane_index,
                &ui_theme,
            );
            Ok(Some(*view))
        }
    }
}

/// Builds the full-terminal external-editor projection from an owned screen.
fn external_editor_takeover_snapshot_view(
    role: ClientViewRole,
    client_size: Size,
    config: &TerminalClientLoopConfig,
    screen: &TerminalScreen,
) -> RenderedClientView {
    let styled_lines = screen.presentation_visible_styled_lines();
    let cursor = screen.presentation_cursor_state();
    RenderedClientView {
        role,
        authoritative_size: client_size,
        client_size,
        lines: styled_lines.iter().map(|line| line.text.clone()).collect(),
        line_style_spans: styled_lines
            .into_iter()
            .map(|line| line.style_spans)
            .collect(),
        selection: None,
        requires_client_scroll: false,
        viewport_row: 0,
        viewport_column: 0,
        cursor_row: cursor.row,
        cursor_column: cursor.column,
        cursor_visible: screen.presentation_cursor_visible(),
        cursor_style: config.cursor_style,
        cursor_blink: config.cursor_blink,
        cursor_blink_interval_ms: config.cursor_blink_interval_ms,
        application_keypad: screen.application_keypad_enabled(),
        bracketed_paste: screen.bracketed_paste_enabled(),
        focus_events: screen.focus_events_enabled(),
        alternate_screen: screen.presentation_alternate_screen_active(),
        host_mouse_reporting: screen.application_mouse_enabled(),
        animation_refresh_interval_ms: 0,
        ui_theme: config.ui_theme.clone(),
        agent_prompt_region: None,
        primary_prompt_active: false,
        readline_input_active: false,
    }
}

/// Runs the apply copy mode selection spans operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn apply_copy_mode_selection_spans(
    copy_mode: &CopyMode,
    lines: &mut [TerminalStyledLine],
    ui_theme: &mez_mux::theme::UiTheme,
) {
    let Some((start, end)) = copy_mode.selection() else {
        return;
    };
    let (start, end) = ordered_copy_positions(start, end);
    let scroll_top = copy_mode.scroll_top();
    for (row_offset, line) in lines.iter_mut().enumerate() {
        let line_index = scroll_top.saturating_add(row_offset);
        if line_index < start.line || line_index > end.line {
            continue;
        }
        let selection_start = if line_index == start.line {
            start.column
        } else {
            0
        };
        let selection_end = if line_index == end.line {
            end.column
        } else {
            terminal_text_width(&line.text)
        };
        if selection_end <= selection_start {
            continue;
        }
        line.style_spans.push(TerminalStyleSpan {
            start: selection_start,
            length: selection_end.saturating_sub(selection_start),
            rendition: copy_selection_rendition(ui_theme),
        });
    }
}

/// Positions the attached terminal cursor at the active copy-mode cursor.
pub(super) fn apply_copy_mode_terminal_cursor(
    copy_mode: &CopyMode,
    view: &mut RenderedClientView,
    row: usize,
    column: usize,
    size: Size,
) {
    let cursor = copy_mode.cursor();
    let Some(row_offset) = cursor.line.checked_sub(copy_mode.scroll_top()) else {
        return;
    };
    if row_offset >= usize::from(size.rows) {
        return;
    }
    view.cursor_row = row.saturating_add(row_offset);
    view.cursor_column = column.saturating_add(
        cursor
            .column
            .min(usize::from(size.columns).saturating_sub(1)),
    );
    view.cursor_visible = view.cursor_row < usize::from(view.authoritative_size.rows)
        && view.cursor_column < usize::from(view.authoritative_size.columns);
}

/// Runs the ordered copy positions operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn ordered_copy_positions(
    first: CopyPosition,
    second: CopyPosition,
) -> (CopyPosition, CopyPosition) {
    if (first.line, first.column) <= (second.line, second.column) {
        (first, second)
    } else {
        (second, first)
    }
}

/// Runs the copy selection rendition operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn copy_selection_rendition(
    ui_theme: &mez_mux::theme::UiTheme,
) -> mez_terminal::GraphicRendition {
    let mut rendition = ui_theme.colors.copy_selection.rendition();
    rendition.inverse = true;
    rendition
}

impl RuntimeSessionService {
    /// Resolves the fully visible client-space Iroh status slot for one view.
    pub(crate) fn terminal_iroh_status_slot(
        &self,
        view: &RenderedClientView,
        config: &TerminalClientLoopConfig,
    ) -> Option<crate::host::terminal::TerminalIrohStatusSlot> {
        if view.role == ClientViewRole::Primary
            && self.presentation.primary_display_overlay.is_some()
        {
            return None;
        }
        let window = self.session.active_window()?;
        let row = self.window_presentation_plan(window)?.window_frame_row?;
        let (column, width) = crate::host::terminal::window_iroh_status_slot_layout(
            &config.frame_context,
            usize::from(window.size.columns),
        )?;
        let row_offset = usize::from(view.requires_client_scroll) * view.viewport_row;
        let column_offset = usize::from(view.requires_client_scroll) * view.viewport_column;
        let visible_row = usize::from(row).checked_sub(row_offset)?;
        let visible_column = column.checked_sub(column_offset)?;
        let visible_rows = if view.requires_client_scroll {
            usize::from(view.client_size.rows)
        } else {
            usize::from(view.authoritative_size.rows)
        };
        let visible_columns = if view.requires_client_scroll {
            usize::from(view.client_size.columns)
        } else {
            usize::from(view.authoritative_size.columns)
        };
        if visible_row >= visible_rows || visible_column.saturating_add(width) > visible_columns {
            return None;
        }
        Some(crate::host::terminal::TerminalIrohStatusSlot {
            row: visible_row,
            column: visible_column,
            width,
            good: config.ui_theme.colors.iroh_status_good.rendition(),
            degraded: config.ui_theme.colors.iroh_status_degraded.rendition(),
            poor: config.ui_theme.colors.iroh_status_poor.rendition(),
            unknown: config.ui_theme.colors.iroh_status_unknown.rendition(),
        })
    }

    /// Prepares compatibility focus and transient state for one exact client.
    pub(crate) fn prepare_client_render(
        &mut self,
        client_id: &mez_core::ids::ClientId,
        role: ClientViewRole,
    ) -> Result<()> {
        let client = self
            .session
            .clients()
            .iter()
            .find(|client| client.id == *client_id)
            .ok_or_else(|| MezError::forbidden("render requires an attached client"))?;
        if client.state != mez_mux::session::ClientState::Attached {
            return Err(MezError::forbidden("render requires an attached client"));
        }
        let role_matches = matches!(
            (client.role, role),
            (
                mez_mux::session::ClientRole::Primary,
                ClientViewRole::Primary
            ) | (
                mez_mux::session::ClientRole::Observer,
                ClientViewRole::Observer
            )
        );
        if !role_matches {
            return Err(MezError::forbidden(
                "render client role does not match session role",
            ));
        }
        self.presentation.activate_client_state(client_id);
        match role {
            ClientViewRole::Primary => self.session.activate_client_navigation(client_id)?,
            ClientViewRole::Observer => {
                let source_client_id = self
                    .session
                    .observer_attachments()
                    .iter()
                    .find(|observer| observer.client_id == *client_id)
                    .map(|observer| observer.view_source_client_id.clone())
                    .ok_or_else(|| MezError::forbidden("observer has no attached view source"))?;
                self.session.activate_client_navigation(&source_client_id)?;
            }
        }
        self.reconcile_pane_status_providers();
        Ok(())
    }

    /// Renders one exact attached client's view after validating its live role.
    #[allow(
        dead_code,
        reason = "transport-neutral exact-client view API retained for non-receipt callers"
    )]
    pub fn render_client_view_for_client_with_resolved_config(
        &mut self,
        client_id: &mez_core::ids::ClientId,
        role: ClientViewRole,
        client_size: Size,
        config: &TerminalClientLoopConfig,
    ) -> Result<Option<RenderedClientView>> {
        self.render_client_view_for_client_with_resolved_config_and_receipts(
            client_id,
            role,
            client_size,
            config,
        )
        .map(|(view, _)| view)
    }

    /// Renders one exact client and returns IDs for focus labels actually painted.
    pub(crate) fn render_client_view_for_client_with_resolved_config_and_receipts(
        &mut self,
        client_id: &mez_core::ids::ClientId,
        role: ClientViewRole,
        client_size: Size,
        config: &TerminalClientLoopConfig,
    ) -> Result<(Option<RenderedClientView>, Vec<u64>)> {
        self.prepare_client_render(client_id, role)?;
        self.render_client_view_with_resolved_config_and_receipts(role, client_size, config)
    }

    /// Captures the immutable base-frame inputs for one exact attached client.
    ///
    /// This deliberately excludes client-local overlays and focus-label
    /// receipts, which remain actor-owned because their acceptance is fenced by
    /// current presentation state.
    pub(crate) fn capture_client_render_snapshot(
        &mut self,
        client_id: &mez_core::ids::ClientId,
        role: ClientViewRole,
        client_size: Size,
        config: &TerminalClientLoopConfig,
    ) -> Result<RuntimeClientRenderSnapshot> {
        self.prepare_client_render(client_id, role)?;
        let window = self.session.active_window().cloned().ok_or_else(|| {
            MezError::invalid_state("cannot capture a client render without an active window")
        })?;
        let active_pane_id = window.active_pane().id.as_str();
        if self.external_editor_session_is_active(active_pane_id)
            && let Some(screen) = self.external_editor_screen(active_pane_id)
        {
            return Ok(RuntimeClientRenderSnapshot::ExternalEditor {
                role,
                client_size,
                config: Box::new(config.clone()),
                screen: std::sync::Arc::new(screen.clone()),
            });
        }
        let presentation_plan = self
            .window_presentation_plan(&window)
            .ok_or_else(|| MezError::invalid_state("cannot plan a window with no visible panes"))?;
        if role == ClientViewRole::Primary
            && let Some(view) = self.presentation.mouse_resize_drag_baseline_view.clone()
        {
            return Ok(RuntimeClientRenderSnapshot::ProvisionalResize {
                view: Box::new((*view).clone()),
                geometries: presentation_plan.pane_geometries(),
                body_row_offset: presentation_plan.body_row_offset,
                body_size: presentation_plan.body_size,
                active_pane_index: window.active_pane_index(),
                ui_theme: config.ui_theme.clone(),
            });
        }
        let screens = window
            .panes()
            .iter()
            .filter_map(|pane| {
                self.presented_pane_screen(pane.id.as_str())
                    .map(|screen| (pane.id.to_string(), std::sync::Arc::new(screen.clone())))
            })
            .collect();
        Ok(RuntimeClientRenderSnapshot::Window {
            window,
            screens,
            presentation_plan,
            role,
            client_size,
            config: Box::new(BaseViewConfig::capture(config)),
        })
    }

    /// Applies client-local overlays and focus-label receipts to a worker-built base frame.
    pub(crate) fn complete_client_render_snapshot(
        &mut self,
        role: ClientViewRole,
        config: &TerminalClientLoopConfig,
        view: Option<RenderedClientView>,
    ) -> Result<(Option<RenderedClientView>, Vec<u64>)> {
        let Some(window) = self.session.active_window() else {
            return Ok((view, Vec::new()));
        };
        let presentation_plan = self
            .window_presentation_plan(window)
            .ok_or_else(|| MezError::invalid_state("cannot plan a window with no visible panes"))?;
        self.finalize_client_view_overlays(role, config, window, presentation_plan.as_ref(), view)
    }

    /// Applies actor-owned overlays in presentation order to a normal window
    /// view. Editor takeover and provisional resize bypass this finalizer.
    fn finalize_client_view_overlays(
        &self,
        role: ClientViewRole,
        config: &TerminalClientLoopConfig,
        window: &mez_mux::layout::Window,
        presentation_plan: &WindowPresentationPlan,
        mut view: Option<RenderedClientView>,
    ) -> Result<(Option<RenderedClientView>, Vec<u64>)> {
        if role == ClientViewRole::Primary
            && let Some(view) = view.as_mut()
        {
            self.overlay_copy_modes_on_view(window, view)?;
            self.overlay_draft_selections(view);
        }
        let presentation_ids = view
            .as_mut()
            .map(|view| self.overlay_zen_focus_labels(window, presentation_plan, config, view))
            .unwrap_or_default();
        if role == ClientViewRole::Primary
            && let Some(view) = view.as_mut()
            && let Some(selector) = self.presentation.pane_agent_status_selector.as_ref()
        {
            self.overlay_pane_agent_status_selector(view, selector);
        }
        if role == ClientViewRole::Primary
            && let Some(view) = view.as_mut()
            && let Some(prompt_input) = self.presentation.primary_prompt_input.as_ref()
        {
            self.overlay_primary_prompt_input(view, prompt_input);
        }
        if role == ClientViewRole::Primary
            && let Some(view) = view.as_mut()
            && let Some(overlay) = self.presentation.primary_display_overlay.as_ref()
        {
            self.overlay_primary_display_overlay(view, overlay);
            if let Some(live_source) = overlay.live_source.as_ref() {
                view.animation_refresh_interval_ms = match view.animation_refresh_interval_ms {
                    0 => live_source.refresh_interval_ms,
                    interval_ms => interval_ms.min(live_source.refresh_interval_ms),
                };
            }
        }
        if role == ClientViewRole::Primary
            && let Some(view) = view.as_mut()
            && let Some(message) = self.presentation.primary_error_status_overlay.as_ref()
        {
            self.overlay_primary_error_status(view, message);
        }
        Ok((view, presentation_ids))
    }

    pub fn render_client_view(
        &self,
        role: ClientViewRole,
        client_size: Size,
        config: &TerminalClientLoopConfig,
    ) -> Result<Option<RenderedClientView>> {
        let config = self.terminal_client_loop_config(config.clone())?;
        self.render_client_view_with_resolved_config(role, client_size, &config)
    }
    /// Renders a client view using a terminal configuration that has already
    /// been resolved from runtime state.
    ///
    /// Hot paths that need both the loop configuration and a frame use this
    /// helper to avoid rebuilding frame context and mouse hit regions twice
    /// for the same control request.
    pub fn render_client_view_with_resolved_config(
        &self,
        role: ClientViewRole,
        client_size: Size,
        config: &TerminalClientLoopConfig,
    ) -> Result<Option<RenderedClientView>> {
        self.render_client_view_with_resolved_config_and_receipts(role, client_size, config)
            .map(|(view, _)| view)
    }

    /// Renders a view with transport-owned presentation receipt metadata.
    fn render_client_view_with_resolved_config_and_receipts(
        &self,
        role: ClientViewRole,
        client_size: Size,
        config: &TerminalClientLoopConfig,
    ) -> Result<(Option<RenderedClientView>, Vec<u64>)> {
        let Some(window) = self.session.active_window() else {
            return if self.session.windows().is_empty() {
                Ok((None, Vec::new()))
            } else {
                Err(MezError::invalid_state("session has no active window"))
            };
        };
        if let Some(view) = self.external_editor_takeover_view(role, client_size, config, window) {
            return Ok((Some(view), Vec::new()));
        }
        if role == ClientViewRole::Primary
            && let Some(view) = self.presentation.mouse_resize_drag_baseline_view.clone()
        {
            let mut view = (*view).clone();
            let plan = self.window_presentation_plan(window).ok_or_else(|| {
                MezError::invalid_state("cannot plan a window with no visible panes")
            })?;
            project_provisional_pane_resize(
                &mut view,
                &plan.pane_geometries(),
                plan.body_row_offset,
                plan.body_size,
                window.active_pane_index(),
                &config.ui_theme,
            );
            return Ok((Some(view), Vec::new()));
        }
        let pane_styled_row_cache = &self.presentation.pane_styled_row_cache;
        let presentation_plan = self
            .window_presentation_plan(window)
            .ok_or_else(|| MezError::invalid_state("cannot plan a window with no visible panes"))?;
        let view = render_attached_client_view_with_screen_and_row_resolvers(
            role,
            window,
            |pane_id| self.presented_pane_screen(pane_id),
            |pane_id, screen| {
                let generation = screen.presentation_render_generation();
                let mut cache = pane_styled_row_cache.borrow_mut();
                cache.next_use = cache.next_use.wrapping_add(1);
                let last_used = cache.next_use;
                if let Some(rows) = cache
                    .rows
                    .get_mut(pane_id)
                    .filter(|entry| entry.generation == generation)
                    .map(|entry| {
                        entry.last_used = last_used;
                        entry.rows.clone()
                    })
                {
                    cache.hits = cache.hits.saturating_add(1);
                    return rows;
                }
                let rows: std::sync::Arc<[TerminalStyledLine]> =
                    std::sync::Arc::from(agent_log_visual_rows(screen));
                cache.misses = cache.misses.saturating_add(1);
                cache.rows.insert(
                    pane_id.to_string(),
                    super::RuntimePaneStyledRowCacheEntry {
                        generation,
                        rows: rows.clone(),
                        last_used,
                    },
                );
                if cache.rows.len() > super::RUNTIME_PANE_STYLED_ROW_CACHE_LIMIT
                    && let Some(evicted) = cache
                        .rows
                        .iter()
                        .min_by_key(|(_, entry)| entry.last_used)
                        .map(|(pane_id, _)| pane_id.clone())
                {
                    cache.rows.remove(&evicted);
                }
                rows
            },
            presentation_plan.as_ref(),
            config,
            client_size,
        )?;
        self.finalize_client_view_overlays(role, config, window, presentation_plan.as_ref(), view)
    }

    /// Projects an active external editor as the complete attached terminal.
    ///
    /// Editor output still passes through the pane terminal parser so local
    /// and remote clients share one canonical screen model. Unlike ordinary
    /// pane rendering, this projection adds no window frames, pane frames,
    /// agent surfaces, prompts, copy state, selectors, notices, or status rows.
    fn external_editor_takeover_view(
        &self,
        role: ClientViewRole,
        client_size: Size,
        config: &TerminalClientLoopConfig,
        window: &mez_mux::layout::Window,
    ) -> Option<RenderedClientView> {
        let pane_id = window.active_pane().id.as_str();
        if !self.external_editor_session_is_active(pane_id) {
            return None;
        }
        let screen = self.external_editor_screen(pane_id)?;
        let styled_lines = screen.presentation_visible_styled_lines();
        let cursor = screen.presentation_cursor_state();
        Some(RenderedClientView {
            role,
            authoritative_size: client_size,
            client_size,
            lines: styled_lines.iter().map(|line| line.text.clone()).collect(),
            line_style_spans: styled_lines
                .into_iter()
                .map(|line| line.style_spans)
                .collect(),
            selection: None,
            requires_client_scroll: false,
            viewport_row: 0,
            viewport_column: 0,
            cursor_row: cursor.row,
            cursor_column: cursor.column,
            cursor_visible: screen.presentation_cursor_visible(),
            cursor_style: config.cursor_style,
            cursor_blink: config.cursor_blink,
            cursor_blink_interval_ms: config.cursor_blink_interval_ms,
            application_keypad: screen.application_keypad_enabled(),
            bracketed_paste: screen.bracketed_paste_enabled(),
            focus_events: screen.focus_events_enabled(),
            alternate_screen: screen.presentation_alternate_screen_active(),
            host_mouse_reporting: screen.application_mouse_enabled(),
            animation_refresh_interval_ms: 0,
            ui_theme: config.ui_theme.clone(),
            agent_prompt_region: None,
            primary_prompt_active: false,
            readline_input_active: false,
        })
    }

    /// Runs the overlay primary prompt input operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn overlay_primary_prompt_input(
        &self,
        view: &mut RenderedClientView,
        prompt_input: &RuntimePrimaryPromptInput,
    ) {
        let mut prompt = prompt_input.prompt.clone();
        if prompt.kind == ReadlinePromptKind::Command {
            prompt.set_selector_working_directory(
                self.active_pane_id()
                    .ok()
                    .and_then(|pane_id| self.pane_current_working_directory(&pane_id)),
            );
        }
        let presentation = compose_prompt_overlay_presentation_with_styles(
            &view.lines,
            &view.line_style_spans,
            &prompt,
            view.authoritative_size,
            &self.presentation.settings.ui_theme,
        );
        view.lines = presentation.lines;
        view.line_style_spans = presentation.line_style_spans;
        view.cursor_visible = presentation.cursor_visible;
        view.cursor_row = presentation.cursor_row;
        view.cursor_column = presentation.cursor_column;
        view.primary_prompt_active = true;
        view.readline_input_active = true;
    }

    /// Clips existing style spans so an overlay fully owns one column range.
    pub(super) fn clip_line_style_spans_for_overlay(
        spans: &mut Vec<TerminalStyleSpan>,
        start: usize,
        length: usize,
    ) {
        if length == 0 {
            return;
        }
        let end = start.saturating_add(length);
        let mut clipped = Vec::with_capacity(spans.len().saturating_add(1));
        for span in spans.drain(..) {
            let span_end = span.start.saturating_add(span.length);
            if span_end <= start || span.start >= end {
                clipped.push(span);
                continue;
            }
            if span.start < start {
                clipped.push(TerminalStyleSpan {
                    start: span.start,
                    length: start.saturating_sub(span.start),
                    rendition: span.rendition,
                });
            }
            if span_end > end {
                clipped.push(TerminalStyleSpan {
                    start: end,
                    length: span_end.saturating_sub(end),
                    rendition: span.rendition,
                });
            }
        }
        *spans = clipped;
    }

    /// Draws a pane agent model/reasoning selector over the rendered view.
    fn overlay_pane_agent_status_selector(
        &self,
        view: &mut RenderedClientView,
        selector: &RuntimePaneAgentStatusSelector,
    ) {
        let layout = runtime_pane_agent_status_selector_layout(selector, view.authoritative_size);
        let column = usize::from(layout.column);
        let width = usize::from(layout.width);
        for item in layout.visible_items {
            let Some(value) = selector.items.get(item.item_index) else {
                continue;
            };
            let row = usize::from(item.row);
            if row >= view.lines.len() {
                continue;
            }
            let active = item.item_index == selector.active_index;
            let marker = if active { "›" } else { " " };
            let text = runtime_selector_line(marker, value, width);
            overlay_text_at(&mut view.lines[row], column, width, &text);
            if let Some(spans) = view.line_style_spans.get_mut(row) {
                Self::clip_line_style_spans_for_overlay(spans, column, width);
                spans.push(TerminalStyleSpan {
                    start: column,
                    length: width,
                    rendition: runtime_pane_agent_selector_rendition(
                        selector.field,
                        value,
                        active,
                        &self.presentation.settings.ui_theme,
                    ),
                });
            }
        }
    }

    /// Runs the overlay primary display overlay operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn overlay_primary_display_overlay(
        &self,
        view: &mut RenderedClientView,
        overlay: &RuntimeDisplayOverlay,
    ) {
        let render_lines = overlay_render_lines(overlay);
        let visible_line_indices = overlay_visible_line_indices(overlay, view.authoritative_size);
        let visible_lines = visible_line_indices
            .iter()
            .filter_map(|line_index| render_lines.get(*line_index).cloned())
            .collect::<Vec<_>>();
        view.lines =
            compose_modal_display_overlay_lines(&visible_lines, view.authoritative_size, 0);
        view.line_style_spans = vec![Vec::new(); view.lines.len()];
        if let Some(footer) = view.lines.last_mut() {
            *footer = runtime_fit_status_line(
                &overlay_footer(overlay, view.authoritative_size),
                usize::from(view.authoritative_size.columns),
            );
        }
        let max_columns = usize::from(view.authoritative_size.columns);
        for (offset, line_index) in visible_line_indices.into_iter().enumerate() {
            let row = offset.saturating_add(1);
            let Some(spans) = view.line_style_spans.get_mut(row) else {
                continue;
            };
            *spans = overlay_rendered_line_style_spans(
                overlay,
                line_index,
                max_columns,
                &self.presentation.settings.ui_theme,
            );
        }
        view.cursor_visible = false;
        view.cursor_row = 0;
        view.cursor_column = 0;
        view.primary_prompt_active = false;
        view.readline_input_active = false;
    }

    /// Overlays a transient error notice on the window status bar row.
    fn overlay_primary_error_status(&self, view: &mut RenderedClientView, message: &str) {
        let Some(row) = self.primary_error_status_overlay_row(view) else {
            return;
        };
        let width = usize::from(view.authoritative_size.columns);
        if width == 0 {
            return;
        }
        let text = runtime_fit_status_line(message, width);
        if let Some(line) = view.lines.get_mut(row) {
            *line = text;
        }
        if let Some(spans) = view.line_style_spans.get_mut(row) {
            let rendition = if message.starts_with("mez error:") || message.starts_with("error:") {
                self.presentation
                    .settings
                    .ui_theme
                    .colors
                    .agent_status_failed
                    .rendition()
            } else {
                self.presentation
                    .settings
                    .ui_theme
                    .colors
                    .agent_status_running
                    .rendition()
            };
            spans.clear();
            spans.push(TerminalStyleSpan {
                start: 0,
                length: width,
                rendition,
            });
        }
        if view.cursor_row == row {
            view.cursor_visible = false;
        }
    }

    /// Returns the client row used for transient primary error notices.
    fn primary_error_status_overlay_row(&self, view: &RenderedClientView) -> Option<usize> {
        if self.presentation.settings.terminal_zen_mode {
            return None;
        }
        let rows = usize::from(view.authoritative_size.rows);
        if rows == 0 {
            return None;
        }
        if !self.presentation.settings.window_frames_enabled {
            return Some(rows.saturating_sub(1));
        }
        self.session
            .active_window()
            .and_then(|window| self.window_presentation_plan(window))
            .and_then(|plan| plan.window_frame_row)
            .map(usize::from)
    }

    /// Runs the overlay copy modes on view operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn overlay_copy_modes_on_view(
        &self,
        window: &mez_mux::layout::Window,
        view: &mut RenderedClientView,
    ) -> Result<()> {
        let mut deferred_cleanup = self.presentation.deferred_word_copy_cleanup.borrow_mut();
        let mut clear_deferred_cleanup = false;
        if let Some((pane_id, surface, copy_mode, cleanup_at_unix_ms)) = deferred_cleanup.as_ref() {
            clear_deferred_cleanup = current_unix_millis() >= *cleanup_at_unix_ms
                || self.presented_pane_surface(pane_id) != *surface;
            if !clear_deferred_cleanup
                && let Some(pane_index) = window
                    .panes()
                    .iter()
                    .position(|p| p.id.as_str() == pane_id.as_str())
                && let Some((row, column, size)) = self.copy_mode_overlay_region(window, pane_index)
            {
                let mut lines = copy_mode.visible_styled_lines();
                apply_copy_mode_selection_spans(
                    copy_mode,
                    &mut lines,
                    &self.presentation.settings.ui_theme,
                );
                overlay_styled_lines(
                    view,
                    row,
                    column,
                    usize::from(size.columns),
                    usize::from(size.rows),
                    &lines,
                );
            }
        }
        if clear_deferred_cleanup {
            deferred_cleanup.take();
        }
        drop(deferred_cleanup);
        for pane in window.panes() {
            let Some(copy_mode) = self.active_copy_mode_for_presented_surface(pane.id.as_str())
            else {
                continue;
            };
            // Copy owns the cursor even when the log rectangle is empty or its
            // retained cursor is outside the visible viewport. Never leave the
            // underlying screen cursor displayed over the pinned composer.
            if pane.index == window.active_pane_index() {
                view.cursor_visible = false;
            }
            let Some((row, column, size)) = self.copy_mode_overlay_region(window, pane.index)
            else {
                continue;
            };
            let mut lines = copy_mode.visible_styled_lines();
            apply_copy_mode_selection_spans(
                copy_mode,
                &mut lines,
                &self.presentation.settings.ui_theme,
            );
            overlay_styled_lines(
                view,
                row,
                column,
                usize::from(size.columns),
                usize::from(size.rows),
                &lines,
            );
            if pane.index == window.active_pane_index() {
                apply_copy_mode_terminal_cursor(copy_mode, view, row, column, size);
            }
        }
        Ok(())
    }

    /// Builds the mux-owned absolute presentation plan for one runtime window.
    ///
    /// The runtime resolves product configuration and group visibility, while
    /// `mez-mux` owns every deterministic geometry, focus, clipping, frame,
    /// overlay-region, and hit-target decision in the returned plan.
    pub(super) fn window_presentation_plan(
        &self,
        window: &mez_mux::layout::Window,
    ) -> Option<std::sync::Arc<WindowPresentationPlan>> {
        let options = WindowPresentationOptions {
            group_frame_visible: self.effective_group_frame_visible(),
            window_frame_visible: self.effective_window_frames_enabled(),
            window_frame_position: self.presentation.settings.window_frame_position,
            pane_frames_visible: self.effective_pane_frames_enabled(),
            pane_frame_position: self.presentation.settings.pane_frame_position,
        };
        let mut cache = self
            .presentation
            .window_presentation_plan_cache
            .borrow_mut();
        cache.next_use = cache.next_use.wrapping_add(1);
        let last_used = cache.next_use;
        if let Some(plan) = cache
            .entries
            .iter_mut()
            .find(|entry| entry.window == *window && entry.options == options)
            .map(|entry| {
                entry.last_used = last_used;
                entry.plan.clone()
            })
        {
            cache.hits = cache.hits.saturating_add(1);
            return Some(plan);
        }
        let plan = std::sync::Arc::new(plan_window_presentation(window, options)?);
        cache.misses = cache.misses.saturating_add(1);
        cache
            .entries
            .push(super::RuntimeWindowPresentationPlanCacheEntry {
                window: window.clone(),
                options,
                plan: plan.clone(),
                last_used,
            });
        if cache.entries.len() > super::RUNTIME_WINDOW_PRESENTATION_PLAN_CACHE_LIMIT {
            let evicted = cache
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(index, _)| index)?;
            cache.entries.remove(evicted);
        }
        Some(plan)
    }

    /// Returns the mux-planned absolute content region for a runtime pane.
    pub(super) fn pane_content_mouse_region(
        &self,
        window: &mez_mux::layout::Window,
        pane_index: usize,
    ) -> Option<(usize, usize, Size)> {
        let plan = self.window_presentation_plan(window)?;
        let content = plan.pane(pane_index)?.content_region;
        if content.is_empty() {
            return None;
        }
        Some((
            usize::from(content.row),
            usize::from(content.column),
            Size::new(content.columns, content.rows).ok()?,
        ))
    }

    /// Runs the copy mode overlay region operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn copy_mode_overlay_region(
        &self,
        window: &mez_mux::layout::Window,
        pane_index: usize,
    ) -> Option<(usize, usize, Size)> {
        let (row, column, full_content_size) =
            self.pane_content_mouse_region(window, pane_index)?;
        let pane = window
            .panes()
            .iter()
            .find(|pane| pane.index == pane_index)?;
        let layout = self.agent_composer_layout_for_pane(
            pane.id.as_str(),
            usize::from(full_content_size.columns),
            usize::from(full_content_size.rows),
        );
        let content_size = Size::new(
            full_content_size.columns,
            u16::try_from(layout.log.rows).ok()?,
        )
        .ok()?;
        Some((row, column, content_size))
    }

    /// Runs the agent prompt reserved rows for pane operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn agent_prompt_reserved_rows_for_pane(
        &self,
        pane_id: &str,
        width: usize,
        body_rows: usize,
    ) -> usize {
        self.agent_composer_layout_for_pane(pane_id, width, body_rows)
            .composer
            .map_or(0, |region| region.rows)
    }

    /// Uses the host's exact prompt-block layout for log and composer interaction
    /// boundaries. Hidden/editor-owned surfaces have no composer reservation.
    pub(crate) fn agent_composer_layout_for_pane(
        &self,
        pane_id: &str,
        width: usize,
        body_rows: usize,
    ) -> crate::host::terminal::AgentComposerLayout {
        let unreserved = || crate::host::terminal::agent_composer_layout(width, body_rows, None);
        if width == 0 || body_rows == 0 || self.external_editor_session_is_active(pane_id) {
            return unreserved();
        }
        let Some(agent_session) = self.agent_shell_store().get(pane_id) else {
            return unreserved();
        };
        if !matches!(agent_session.visibility, AgentShellVisibility::Visible) {
            return unreserved();
        }
        let pane_context = TerminalPaneFrameContext {
            agent_prompt: (!self.agent_command_is_active(pane_id))
                .then(|| self.agent_prompt_for_render(pane_id)),
            agent_composer: Some(self.agent_composer_context(pane_id)),
            agent_display_lines: self.runtime_agent_prompt_display_lines_for_pane(pane_id),
            ..TerminalPaneFrameContext::default()
        };
        crate::host::terminal::agent_composer_layout(width, body_rows, Some(&pane_context))
    }

    /// Projects the retained draft with the pane's current completion cwd.
    ///
    /// Idle cwd observations must affect hints before another input byte arrives.
    /// The clone shares existing nonblocking discovery/cache owners but cannot
    /// mutate the retained draft or carry selection into another prompt owner.
    pub(super) fn agent_prompt_for_render(&self, pane_id: &str) -> ReadlinePrompt {
        let input = self.presentation.agent_prompt_inputs.get(pane_id);
        let source = self.agent_prompt_selector_source(pane_id);
        let mut prompt = input
            .map(|input| input.prompt.clone())
            .unwrap_or_else(|| ReadlinePrompt::new(ReadlinePromptKind::Agent));
        if input
            .and_then(|input| input.selector_source.as_ref())
            .is_some_and(|installed| installed != &source)
        {
            // Rendering may project an inactive client's editor before input
            // has had a chance to replace a catalog from an old source.
            prompt.set_selector_extra_candidates(Vec::new());
        }
        prompt.set_selector_working_directory(source.working_directory);
        prompt
    }

    /// Captures submission/decoder facts and effective editor dispatch without
    /// inserting help into input or creating another presentation-state owner.
    fn agent_composer_context(&self, pane_id: &str) -> mez_mux::presentation::AgentComposerContext {
        let bindings = self.key_bindings();
        let reaches_prompt = |bytes: &[u8]| {
            !self.presentation.primary_prefix_key_pending
                && matches!(
                    mez_mux::input::classify_terminal_input(bytes, bindings),
                    Ok(mez_mux::input::TerminalInputClassification::ForwardToPane)
                )
        };
        let editor_binding = bindings
            .edit_prompt
            .filter(|chord| {
                *chord != bindings.escape && !self.command_bindings().contains_key(chord)
            })
            .map(|chord| {
                format!(
                    "{} {}",
                    composer_key_chord_notation(bindings.escape),
                    composer_key_chord_notation(chord)
                )
            });
        mez_mux::presentation::AgentComposerContext {
            read_only: false,
            session_title: self.composer_session_title(pane_id),
            guides_active_task: self
                .agent_shell_store()
                .get(pane_id)
                .and_then(|session| session.running_turn_id.as_deref())
                .and_then(|id| self.agent_turn_ledger().turn(id))
                .is_some_and(|turn| turn.state == AgentTurnState::Running),
            interruptible: self.agent_shell_pane_has_active_turn(pane_id),
            approval_pending: self
                .blocked_approvals()
                .pending()
                .iter()
                .any(|approval| approval.pane_id == pane_id),
            paste_discard_pending: self
                .presentation
                .agent_prompt_inputs
                .get(pane_id)
                .is_some_and(|state| state.decoder.bracketed_paste_resynchronization_pending()),
            editor_binding,
            keys: Some(mez_mux::presentation::AgentComposerKeys {
                enter: reaches_prompt(b"\r"),
                escape: reaches_prompt(b"\x1b"),
                search: reaches_prompt(b"\x12"),
                cancel_search: reaches_prompt(b"\x03"),
                tab: reaches_prompt(b"\t"),
                backtab: reaches_prompt(b"\x1b[Z"),
            }),
            editing_help: Some(
                [
                    (b"\x0a".as_slice(), "ctrl+j newline"),
                    (b"\x12".as_slice(), "ctrl+r history"),
                ]
                .into_iter()
                .filter_map(|(bytes, hint)| reaches_prompt(bytes).then_some(hint))
                .collect::<Vec<_>>()
                .join(" · "),
            ),
        }
    }

    /// Returns pane-local agent display lines plus the live turn timer footer.
    fn runtime_agent_prompt_display_lines_for_pane(&self, pane_id: &str) -> Vec<String> {
        let mut lines = self
            .presentation
            .agent_prompt_inputs
            .get(pane_id)
            .map(|input| input.display_lines.clone())
            .unwrap_or_default();
        if let Some(footer) = self.runtime_agent_working_footer_line(pane_id) {
            lines.push(footer);
        }
        lines
    }

    /// Builds the live working footer shown at the tail of an active agent pane.
    fn runtime_agent_working_footer_line(&self, pane_id: &str) -> Option<String> {
        if let Some(operation) = self.runtime_compaction_status(pane_id) {
            let elapsed = current_unix_seconds().saturating_sub(operation.started_at);
            return Some(format!(
                "compacting ({}{} • {} calls • {} • esc to interrupt)",
                operation.phase,
                operation
                    .pause
                    .map(|pause| format!(" • {pause}"))
                    .unwrap_or_default(),
                operation.model_calls,
                runtime_agent_turn_duration_display(elapsed)
            ));
        }
        if self.agent_command_is_active(pane_id) {
            return Some("command running".to_string());
        }
        if let Some(started_at) = self.agent_remember_started_at(pane_id) {
            let elapsed = current_unix_seconds().saturating_sub(started_at);
            return Some(format!(
                "memorizing ({} • esc to interrupt)",
                runtime_agent_turn_duration_display(elapsed)
            ));
        }
        let running_turn_id = self
            .agent_shell_store()
            .get(pane_id)?
            .running_turn_id
            .as_deref()?;
        let turn = self.agent_turn_ledger().turn(running_turn_id)?;
        let elapsed =
            current_unix_seconds().saturating_sub(self.agent_display_duration_started_at(turn));
        Some(format!(
            "{} ({} • esc to interrupt)",
            self.runtime_agent_working_footer_state_label(turn),
            runtime_agent_turn_duration_display(elapsed)
        ))
    }

    /// Returns the human-readable active state label for the live agent footer.
    fn runtime_agent_working_footer_state_label(&self, turn: &AgentTurnRecord) -> &'static str {
        match self.runtime_agent_frame_status(turn) {
            "queued" => "queued",
            "remembering" => "remembering",
            "thinking" => "thinking",
            "executing" => "executing",
            "waiting" => "waiting",
            "compacting" => "compacting",
            "routing" => "routing",
            "bootstrapping" => "bootstrapping",
            "certifying_sandbox" => "certifying sandbox",
            "running" => "running",
            "waiting_approval" => "waiting approval",
            "completed" => "completed",
            "failed" => "failed",
            "interrupted" => "interrupted",
            "stopped" => "stopped",
            _ => match turn.state {
                AgentTurnState::Queued => "queued",
                AgentTurnState::Running => {
                    if self.runtime_agent_turn_is_auto_sizing_routing(turn) {
                        "routing"
                    } else {
                        "running"
                    }
                }
                AgentTurnState::Blocked => "waiting approval",
                AgentTurnState::Completed => "completed",
                AgentTurnState::Failed => "failed",
                AgentTurnState::Interrupted => "interrupted",
            },
        }
    }

    /// Runs the terminal client loop config operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn terminal_client_loop_config(
        &self,
        mut config: TerminalClientLoopConfig,
    ) -> Result<TerminalClientLoopConfig> {
        config.bindings = self.presentation.settings.key_bindings.clone();
        config.command_bindings = self
            .presentation
            .settings
            .command_bindings
            .iter()
            .map(|(chord, binding)| (*chord, binding.command.clone()))
            .collect();
        config.prefix_key_pending = self.presentation.primary_prefix_key_pending;
        config.window_frames_enabled = self.effective_window_frames_enabled();
        config.window_frame_template = self.presentation.settings.window_frame_template.clone();
        config.window_frame_position = self.presentation.settings.window_frame_position;
        config.window_frame_style = self.presentation.settings.window_frame_style;
        config.window_frame_visible_fields = self
            .presentation
            .settings
            .window_frame_visible_fields
            .clone();
        config.pane_frames_enabled = self.effective_pane_frames_enabled();
        config.pane_frame_template = self.presentation.settings.pane_frame_template.clone();
        config.pane_frame_position = self.presentation.settings.pane_frame_position;
        config.pane_frame_style = self.presentation.settings.pane_frame_style;
        config.pane_frame_visible_fields =
            self.presentation.settings.pane_frame_visible_fields.clone();
        config.cursor_style = self.presentation.settings.terminal_cursor_style;
        config.cursor_blink = self.presentation.settings.terminal_cursor_blink;
        config.cursor_blink_interval_ms =
            self.presentation.settings.terminal_cursor_blink_interval_ms;
        config.resize_debounce_ms = self.presentation.settings.terminal_resize_debounce_ms;
        config.render_rate_limit_fps = self.presentation.settings.terminal_render_rate_limit_fps;
        config.ui_theme = self.presentation.settings.ui_theme.clone();
        config.enhanced_keyboard_reporting = self
            .presentation
            .settings
            .terminal_enhanced_keyboard_reporting;
        config.primary_display_overlay_active = self.presentation.primary_display_overlay.is_some();
        config.primary_prompt_active = self.presentation.primary_prompt_input.is_some()
            && self.presentation.primary_display_overlay.is_none();
        config.external_editor_takeover_active = false;
        let frame_context = self.terminal_frame_context();
        config.mouse_border_cells = self.active_window_mouse_border_cells();
        config.mouse_window_frame_cells = self.active_window_mouse_frame_cells(&frame_context);
        config.mouse_window_action_frame_cells =
            self.active_window_mouse_action_frame_cells(&frame_context);
        config.mouse_window_group_frame_cells =
            self.active_window_group_mouse_frame_cells(&frame_context);
        config.mouse_pane_agent_status_cells =
            self.active_window_mouse_pane_agent_status_cells(&frame_context);
        config.mouse_pane_agent_selector_cells = self.mouse_pane_agent_selector_cells();
        config.mouse_pane_regions = self.active_window_mouse_pane_regions();
        config.frame_context = frame_context;
        config.mouse_policy.pane_resize_active =
            self.presentation.mouse_resize_drag_state.is_some();
        let active_pane_id = self.active_pane_id().ok();
        let active_mouse_selection_state = active_pane_id.as_deref().and_then(|pane_id| {
            let surface = self.presented_pane_surface(pane_id);
            self.presentation
                .mouse_selection_drag_state
                .as_ref()
                .filter(|state| state.pane_id.as_str() == pane_id && state.surface == surface)
        });
        config.mouse_selection_active =
            active_mouse_selection_state.is_some() || self.draft_mouse_drag_active();
        config.mouse_selection_autoscroll_position =
            active_mouse_selection_state.and_then(|state| state.autoscroll_position);
        if let Some(pane_id) = active_pane_id {
            config.external_editor_takeover_active =
                self.external_editor_session_is_active(pane_id.as_str());
            let process_surface_presented = self.presented_pane_surface(pane_id.as_str())
                == crate::runtime::PaneSurfaceKind::Process;
            config.mouse_policy.copy_mode_active = self
                .active_copy_mode_for_presented_surface(pane_id.as_str())
                .is_some()
                || active_mouse_selection_state.is_some()
                || self.draft_keyboard_selection_active(&pane_id);
            config.scrollback_copy_mode_active = self
                .presented_surface_uses_scrollback_copy_mode(pane_id.as_str())
                && !self.draft_keyboard_selection_active(&pane_id);
            config.mouse_policy.pane_application_mouse_mode = process_surface_presented
                && self
                    .process_pane_screen(pane_id.as_str())
                    .is_some_and(TerminalScreen::application_mouse_enabled);
            config.mouse_policy.pane_sgr_mouse_mode = process_surface_presented
                && self
                    .process_pane_screen(pane_id.as_str())
                    .is_some_and(TerminalScreen::application_sgr_mouse_enabled);
            config.mouse_policy.pane_application_cursor_mode = process_surface_presented
                && self
                    .process_pane_screen(pane_id.as_str())
                    .is_some_and(TerminalScreen::application_cursor_enabled);
            config.mouse_policy.pane_application_keypad_mode = process_surface_presented
                && self
                    .process_pane_screen(pane_id.as_str())
                    .is_some_and(TerminalScreen::application_keypad_enabled);
            config.pane_bracketed_paste_mode = if process_surface_presented {
                self.process_pane_screen(pane_id.as_str())
                    .is_some_and(TerminalScreen::bracketed_paste_enabled)
            } else {
                true
            };
            if config.external_editor_takeover_active {
                let editor_screen = self.external_editor_screen(pane_id.as_str());
                config.mouse_policy.enabled =
                    editor_screen.is_some_and(TerminalScreen::application_mouse_enabled);
                config.mouse_policy.pane_application_mouse_mode =
                    editor_screen.is_some_and(TerminalScreen::application_mouse_enabled);
                config.mouse_policy.pane_sgr_mouse_mode =
                    editor_screen.is_some_and(TerminalScreen::application_sgr_mouse_enabled);
                config.mouse_policy.pane_application_cursor_mode =
                    editor_screen.is_some_and(TerminalScreen::application_cursor_enabled);
                config.mouse_policy.pane_application_keypad_mode =
                    editor_screen.is_some_and(TerminalScreen::application_keypad_enabled);
                config.pane_bracketed_paste_mode =
                    editor_screen.is_some_and(TerminalScreen::bracketed_paste_enabled);
                config.primary_display_overlay_active = false;
                config.primary_prompt_active = false;
            }
        }
        Ok(config)
    }

    /// Runs the active window mouse pane regions operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn active_window_mouse_pane_regions(&self) -> Vec<MousePaneRegion> {
        let Some(window) = self.session.active_window() else {
            return Vec::new();
        };
        let active_pane_id = window.active_pane().id.to_string();
        window
            .panes()
            .iter()
            .filter_map(|pane| {
                let (row, column, size) = self.pane_content_mouse_region(window, pane.index)?;
                let row = u16::try_from(row).ok()?;
                let column = u16::try_from(column).ok()?;
                let pane_id = pane.id.to_string();
                let process_surface_presented = self.presented_pane_surface(pane_id.as_str())
                    == crate::runtime::PaneSurfaceKind::Process;
                Some(MousePaneRegion {
                    pane_id: pane_id.clone(),
                    column,
                    row,
                    columns: size.columns,
                    rows: size.rows,
                    application_sgr_mouse_mode: process_surface_presented
                        && self
                            .process_pane_screen(pane_id.as_str())
                            .is_some_and(TerminalScreen::application_sgr_mouse_enabled),
                    application_mouse_mode: process_surface_presented
                        && self
                            .process_pane_screen(pane_id.as_str())
                            .is_some_and(TerminalScreen::application_mouse_enabled),
                    copy_mode_active: self
                        .active_copy_mode_for_presented_surface(pane_id.as_str())
                        .is_some(),
                    active: pane_id == active_pane_id,
                })
            })
            .collect()
    }

    /// Runs the active window mouse border cells operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn active_window_mouse_border_cells(&self) -> Vec<MouseBorderCell> {
        let Some(window) = self.session.active_window() else {
            return Vec::new();
        };
        let Some(plan) = self.window_presentation_plan(window) else {
            return Vec::new();
        };
        mouse_border_cells_for_geometries(&plan.pane_geometries(), plan.body_row_offset)
    }

    /// Captures the exact client view and divider cells visible when a resize
    /// gesture begins so later frames can move only the divider projection.
    pub(super) fn mouse_resize_drag_baseline(
        &self,
        primary_client_id: &mez_core::ids::ClientId,
    ) -> Result<(RenderedClientView, Vec<MouseBorderCell>)> {
        let client_size = self
            .session
            .clients()
            .iter()
            .find(|client| client.id == *primary_client_id)
            .and_then(|client| client.terminal.as_ref())
            .and_then(|terminal| Size::new(terminal.columns, terminal.rows).ok())
            .unwrap_or(self.session.authoritative_size);
        let config = self.terminal_client_loop_config(TerminalClientLoopConfig::default())?;
        let border_cells = config.mouse_border_cells.clone();
        let view = self
            .render_client_view_with_resolved_config(ClientViewRole::Primary, client_size, &config)?
            .ok_or_else(|| MezError::invalid_state("session has no renderable active window"))?;
        Ok((view, border_cells))
    }

    /// Runs the active window mouse frame cells operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn active_window_mouse_frame_cells(
        &self,
        frame_context: &TerminalFrameContext,
    ) -> Vec<MouseWindowFrameCell> {
        let Some(window) = self.session.active_window() else {
            return Vec::new();
        };
        if !self.effective_window_frames_enabled() {
            return Vec::new();
        }
        if self.presentation.settings.window_frame_template
            != crate::host::terminal::DEFAULT_WINDOW_FRAME_TEMPLATE
        {
            return Vec::new();
        }
        let Some(row) = self
            .window_presentation_plan(window)
            .and_then(|plan| plan.window_frame_row)
        else {
            return Vec::new();
        };
        window_frame_pillbox_cells(frame_context, row, window.size.columns)
    }

    /// Returns mouse hit cells for built-in window status-bar action pills.
    fn active_window_mouse_action_frame_cells(
        &self,
        frame_context: &TerminalFrameContext,
    ) -> Vec<MouseWindowActionFrameCell> {
        let Some(window) = self.session.active_window() else {
            return Vec::new();
        };
        if !self.effective_window_frames_enabled() {
            return Vec::new();
        }
        if self
            .presentation
            .settings
            .window_frame_right_status_template
            .trim()
            .is_empty()
        {
            return Vec::new();
        }
        let Some(row) = self
            .window_presentation_plan(window)
            .and_then(|plan| plan.window_frame_row)
        else {
            return Vec::new();
        };
        window_frame_action_pillbox_cells(frame_context, row, window.size.columns)
    }

    /// Returns mouse hit cells for the conditional top window-group bar.
    fn active_window_group_mouse_frame_cells(
        &self,
        frame_context: &TerminalFrameContext,
    ) -> Vec<mez_mux::input::MouseWindowGroupFrameCell> {
        let Some(window) = self.session.active_window() else {
            return Vec::new();
        };
        let Some(row) = self
            .window_presentation_plan(window)
            .and_then(|plan| plan.group_frame_row)
        else {
            return Vec::new();
        };
        window_group_frame_pillbox_cells(frame_context, row, window.size.columns)
    }

    /// Returns mouse hit cells for pane-frame agent model and reasoning pills.
    pub(super) fn active_window_mouse_pane_agent_status_cells(
        &self,
        frame_context: &TerminalFrameContext,
    ) -> Vec<MousePaneAgentStatusCell> {
        let Some(window) = self.session.active_window() else {
            return Vec::new();
        };
        if !self.effective_pane_frames_enabled() {
            return Vec::new();
        }
        let Some(plan) = self.window_presentation_plan(window) else {
            return Vec::new();
        };
        pane_frame_agent_status_pillbox_cells(
            window,
            frame_context,
            &self.presentation.settings.pane_frame_template,
            &plan,
        )
    }

    /// Returns mouse hit cells for the currently open pane agent selector.
    fn mouse_pane_agent_selector_cells(&self) -> Vec<MousePaneAgentSelectorCell> {
        let Some(selector) = self.presentation.pane_agent_status_selector.as_ref() else {
            return Vec::new();
        };
        let Some(window) = self.session.active_window() else {
            return Vec::new();
        };
        let layout = runtime_pane_agent_status_selector_layout(selector, window.size);
        layout
            .visible_items
            .into_iter()
            .flat_map(|item| {
                (0..layout.width).filter_map(move |offset| {
                    Some(MousePaneAgentSelectorCell {
                        column: layout.column.checked_add(offset)?,
                        row: item.row,
                        pane_index: selector.pane_index,
                        field: selector.field,
                        item_index: item.item_index,
                    })
                })
            })
            .collect()
    }
    /// Reports whether the active window currently needs agent animation.
    fn active_window_has_agent_animation(&self) -> bool {
        let pane_frames_visible = self.effective_pane_frames_enabled();
        self.session
            .active_window()
            .into_iter()
            .flat_map(|window| window.panes().iter())
            .any(|pane| {
                let pane_id = pane.id.as_str();
                self.pane_has_live_agent_footer(pane_id)
                    || pane_frames_visible
                        && (self.pane_has_active_agent_frame_status(pane_id)
                            || self
                                .live_pane_harness_status(pane_id)
                                .is_some_and(|status| {
                                    matches!(status.state.as_str(), "running" | "waiting")
                                }))
            })
    }

    /// Reports whether the pane currently renders a live agent footer.
    fn pane_has_live_agent_footer(&self, pane_id: &str) -> bool {
        if self.agent_is_compacting(pane_id) || self.agent_is_remembering(pane_id) {
            return true;
        }
        let Some(running_turn_id) = self
            .agent_shell_store()
            .get(pane_id)
            .and_then(|session| session.running_turn_id.as_deref())
        else {
            return false;
        };
        self.agent_turn_ledger().turn_is_running(running_turn_id)
    }

    /// Reports whether a pane has an active-work status in its frame context.
    fn pane_has_active_agent_frame_status(&self, pane_id: &str) -> bool {
        if self.agent_is_compacting(pane_id) || self.agent_is_remembering(pane_id) {
            return true;
        }
        self.agent_turn_ledger()
            .latest_turn_for_pane(pane_id)
            .is_some_and(|turn| {
                matches!(
                    self.runtime_agent_frame_status(turn),
                    "queued"
                        | "running"
                        | "remembering"
                        | "thinking"
                        | "executing"
                        | "waiting"
                        | "bootstrapping"
                        | "certifying_sandbox"
                        | "compacting"
                )
            })
    }

    /// Builds the animation tick used by terminal frame rendering.
    fn runtime_frame_animation_tick_ms(&self) -> u64 {
        if self.presentation.settings.terminal_reduced_motion
            || (!self.active_window_has_agent_animation()
                && (!self.has_visible_completion_attention()
                    && self.blocked_approvals().pending().is_empty()
                    || !self
                        .presentation
                        .settings
                        .terminal_completion_attention_flashing))
        {
            0
        } else {
            current_unix_millis()
        }
    }

    /// Reports whether a pending completion can currently reach a title pill.
    fn has_visible_completion_attention(&self) -> bool {
        if self.presentation.completion_attention_panes.is_empty() {
            return false;
        }
        let pane_titles_visible = self.effective_pane_frames_enabled()
            && self
                .presentation
                .settings
                .pane_frame_template
                .contains("#{pane.title}");
        let window_titles_visible = self.effective_window_frames_enabled()
            && self.presentation.settings.window_frame_template
                == crate::host::terminal::DEFAULT_WINDOW_FRAME_TEMPLATE;
        let group_titles_visible = self.effective_group_frame_visible();
        let active_window_id = self
            .session
            .active_window()
            .map(|window| window.id.as_str());
        let active_group = self.session.active_group();

        self.presentation
            .completion_attention_panes
            .iter()
            .any(|pane_id| {
                let Some(window) = self.session.windows().iter().find(|window| {
                    window
                        .panes()
                        .iter()
                        .any(|pane| pane.id.as_str() == pane_id)
                }) else {
                    return false;
                };
                if pane_titles_visible && active_window_id == Some(window.id.as_str()) {
                    return true;
                }
                let Some(group) = self
                    .session
                    .window_groups()
                    .iter()
                    .find(|group| group.window_ids.contains(&window.id))
                else {
                    return false;
                };
                (window_titles_visible && active_group.is_some_and(|active| active.id == group.id))
                    || group_titles_visible
            })
    }
    /// Builds right-status context only for fields the active template uses.
    fn runtime_window_status_context(&self) -> Option<TerminalWindowStatusContext> {
        if !self.effective_window_frames_enabled()
            || self
                .presentation
                .settings
                .window_frame_right_status_template
                .trim()
                .is_empty()
        {
            return None;
        }
        let template = self
            .presentation
            .settings
            .window_frame_right_status_template
            .clone();
        let active_pane_working_directory = if template.contains("#{pane.pwd}") {
            self.active_pane_id()
                .ok()
                .and_then(|pane_id| self.pane_current_working_directory(&pane_id))
                .as_deref()
                .map(Self::runtime_pane_frame_working_directory_display)
        } else {
            None
        };
        let system_uptime = if template.contains("#{system.uptime}") {
            runtime_human_system_uptime()
        } else {
            String::new()
        };
        let datetime_local = if template.contains("#{datetime.local}") {
            runtime_local_datetime_seconds_string()
        } else {
            String::new()
        };
        let status_pills = self
            .presentation
            .window_status_pill_cache
            .borrow_mut()
            .render_active(
                &self.presentation.settings.window_status_pill_definitions,
                &template,
            );
        Some(TerminalWindowStatusContext {
            template,
            active_pane_working_directory,
            status_pills,
            system_uptime,
            datetime_local,
        })
    }

    /// Runs the terminal frame context operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn terminal_frame_context(&self) -> TerminalFrameContext {
        let shell_process_name = self
            .session
            .shell
            .path()
            .file_name()
            .map(|name| name.to_string_lossy().to_string());
        let mut context = TerminalFrameContext {
            session_id: Some(self.session.id.to_string()),
            pressed_window_action: self.presentation.pressed_window_action.clone(),
            animation_tick_ms: self.runtime_frame_animation_tick_ms(),
            agent_status_wave_active: !self.presentation.settings.terminal_reduced_motion
                && self.active_window_has_agent_animation(),
            reduced_motion: self.presentation.settings.terminal_reduced_motion,
            completion_attention_static: !self
                .presentation
                .settings
                .terminal_completion_attention_flashing,
            window_status: self.runtime_window_status_context(),
            window_status_pill_color_overrides: self
                .presentation
                .settings
                .window_status_pill_definitions
                .iter()
                .map(|(name, definition)| (name.clone(), definition.color_overrides.clone()))
                .collect(),
            pane_status: self.presentation.settings.pane_status.clone(),
            ..TerminalFrameContext::default()
        };
        let active_window_id = self
            .session
            .active_window()
            .map(|window| window.id.to_string());
        let active_group_id = self
            .session
            .active_group()
            .map(|group| group.id.to_string());
        let pane_title_attention = self.effective_pane_frames_enabled()
            && self
                .presentation
                .settings
                .pane_frame_template
                .contains("#{pane.title}");
        let window_title_attention = self.effective_window_frames_enabled()
            && self.presentation.settings.window_frame_template
                == crate::host::terminal::DEFAULT_WINDOW_FRAME_TEMPLATE;
        let group_title_attention = self.effective_group_frame_visible();
        let mut attention_panes = std::collections::BTreeSet::new();
        let mut attention_windows = std::collections::BTreeSet::new();
        let mut attention_groups = std::collections::BTreeSet::new();
        for pane_id in &self.presentation.completion_attention_panes {
            let Some(window) = self.session.windows().iter().find(|window| {
                window
                    .panes()
                    .iter()
                    .any(|pane| pane.id.as_str() == pane_id)
            }) else {
                continue;
            };
            let Some(group) = self
                .session
                .window_groups()
                .iter()
                .find(|group| group.window_ids.contains(&window.id))
            else {
                continue;
            };
            if pane_title_attention && active_window_id.as_deref() == Some(window.id.as_str()) {
                attention_panes.insert(pane_id.clone());
            } else if window_title_attention
                && active_group_id.as_deref() == Some(group.id.as_str())
            {
                attention_windows.insert(window.id.to_string());
            } else if group_title_attention {
                attention_groups.insert(group.id.to_string());
            }
        }

        let pending_approval_panes = self
            .blocked_approvals()
            .pending()
            .into_iter()
            .map(|approval| approval.pane_id.clone())
            .collect::<std::collections::BTreeSet<_>>();
        for pane_id in pending_approval_panes {
            let Some(window) = self.session.windows().iter().find(|window| {
                window
                    .panes()
                    .iter()
                    .any(|pane| pane.id.as_str() == pane_id)
            }) else {
                continue;
            };
            let Some(group) = self
                .session
                .window_groups()
                .iter()
                .find(|group| group.window_ids.contains(&window.id))
            else {
                continue;
            };
            if pane_title_attention && active_window_id.as_deref() == Some(window.id.as_str()) {
                context.approval_attention_panes.insert(pane_id);
            } else if window_title_attention
                && active_group_id.as_deref() == Some(group.id.as_str())
            {
                context
                    .approval_attention_windows
                    .insert(window.id.to_string());
            } else if group_title_attention {
                context
                    .approval_attention_groups
                    .insert(group.id.to_string());
            }
        }

        for group in self.session.window_groups() {
            context.groups.push(TerminalWindowGroupFrameContext {
                id: group.id.to_string(),
                index: group.index,
                title: if group.name.trim().is_empty() {
                    group.id.to_string()
                } else {
                    group.name.clone()
                },
                active: active_group_id.as_ref() == Some(&group.id.to_string()),
                completion_attention: attention_groups.contains(group.id.as_str()),
            });
        }

        for window in self.session.active_group_windows() {
            let active_pane = window.active_pane();
            let active_pane_title_override =
                self.runtime_root_agent_pane_title_override(active_pane);
            let window_title = window.title();
            context.windows.push(TerminalWindowFrameContext {
                id: window.id.to_string(),
                index: self
                    .session
                    .active_group_window_display_index(&window.id)
                    .unwrap_or(window.index),
                title: if window.title_uses_active_pane() {
                    active_pane_title_override.unwrap_or(window_title)
                } else {
                    window_title
                },
                active: active_window_id.as_ref() == Some(&window.id.to_string()),
                subagent: self.is_subagent_window(window.id.as_str()),
                completion_attention: attention_windows.contains(window.id.as_str()),
            });
            let pane_ids = window
                .panes()
                .iter()
                .map(|pane| pane.id.to_string())
                .collect::<Vec<_>>();
            let active_count = self
                .agent_turn_ledger()
                .running_turn_count_for_panes(pane_ids.iter().map(String::as_str))
                .saturating_add(self.active_agent_background_work_count(&pane_ids));
            context
                .window_agent_active_counts
                .insert(window.id.to_string(), active_count);
            context.window_unread_message_counts.insert(
                window.id.to_string(),
                self.control
                    .message_service()
                    .queued_window_message_count(&window.id),
            );

            for pane in window.panes() {
                let pane_id = pane.id.to_string();
                let latest_turn = self.agent_turn_ledger().latest_turn_for_pane(&pane_id);
                let agent_session = self.agent_shell_store().get(&pane_id);
                let mode = if self
                    .active_copy_mode_for_presented_surface(pane_id.as_str())
                    .is_some()
                {
                    "copy"
                } else if agent_session.is_some_and(|session| {
                    matches!(session.visibility, AgentShellVisibility::Visible)
                }) {
                    "agent"
                } else {
                    "normal"
                };
                let agent_id = latest_turn
                    .map(|turn| turn.agent_id.clone())
                    .or_else(|| agent_session.map(|_| format!("agent-{pane_id}")));
                let agent_name = agent_id
                    .as_deref()
                    .map(|agent_id| self.runtime_agent_display_name(agent_id));
                let active_agent_profile = agent_session
                    .is_some()
                    .then(|| {
                        self.active_model_profile_for_pane(
                            &pane_id,
                            &format!("agent-{pane_id}"),
                            None,
                        )
                        .ok()
                    })
                    .flatten();
                let agent_status = self
                    .runtime_compaction_status(&pane_id)
                    .map(|_| "compacting".to_string())
                    .or_else(|| {
                        self.agent_is_remembering(&pane_id)
                            .then(|| "memorizing".to_string())
                    })
                    .or_else(|| {
                        latest_turn.map(|turn| self.runtime_agent_frame_status(turn).to_string())
                    })
                    .or_else(|| agent_session.map(|_| "idle".to_string()));
                let pane_harness_status = self.live_pane_harness_status(&pane_id).cloned();
                let active_turn_profile = latest_turn.filter(|turn| {
                    matches!(
                        turn.state,
                        AgentTurnState::Queued | AgentTurnState::Running | AgentTurnState::Blocked
                    )
                });
                let agent_model = active_turn_profile
                    .and_then(|turn| {
                        self.agent_turn_model_profile(&turn.turn_id)
                            .map(|profile| profile.model.clone())
                            .or_else(|| {
                                self.provider_registry()
                                    .resolve_profile(&turn.model_profile)
                                    .ok()
                                    .map(|profile| profile.model)
                            })
                    })
                    .or_else(|| {
                        active_agent_profile
                            .as_ref()
                            .map(|(_name, profile)| profile.model.clone())
                    });
                let agent_reasoning = active_turn_profile
                    .and_then(|turn| {
                        self.agent_turn_model_profile(&turn.turn_id)
                            .and_then(|profile| profile.reasoning_display_value())
                    })
                    .or_else(|| {
                        active_agent_profile
                            .as_ref()
                            .and_then(|(_name, profile)| profile.reasoning_display_value())
                    });
                let agent_thinking_profile = active_turn_profile
                    .and_then(|turn| self.agent_turn_model_profile(&turn.turn_id).cloned())
                    .or_else(|| {
                        active_agent_profile
                            .as_ref()
                            .map(|(_name, profile)| profile.clone())
                    });
                let agent_thinking = agent_thinking_profile.as_ref().and_then(|profile| {
                    self.model_profile_thinking_enabled(profile)
                        .map(|enabled| if enabled { "on" } else { "off" }.to_string())
                });
                let agent_planning = agent_session.map(|_| {
                    if self.agent_planning_enabled(&pane_id) {
                        "on".to_string()
                    } else {
                        "off".to_string()
                    }
                });
                let agent_routing = agent_session.map(|_| {
                    if self
                        .agent_routing_override(&pane_id)
                        .unwrap_or(self.agent_default_routing())
                    {
                        "auto:on".to_string()
                    } else {
                        "auto:off".to_string()
                    }
                });
                let agent_latency_profile = active_turn_profile
                    .and_then(|turn| self.agent_turn_model_profile(&turn.turn_id).cloned())
                    .or_else(|| {
                        active_agent_profile
                            .as_ref()
                            .map(|(_name, profile)| profile.clone())
                    });
                let agent_latency = agent_latency_profile.as_ref().and_then(|profile| {
                    self.model_profile_supports_latency_preference(profile)
                        .then(|| {
                            profile
                                .latency_preference
                                .clone()
                                .unwrap_or_else(|| "default".to_string())
                        })
                });
                let agent_context_usage = agent_session
                    .and_then(|session| self.agent_context_usage_display(&session.session_id));
                let history_position = self
                    .active_copy_mode_for_presented_surface(pane_id.as_str())
                    .filter(|copy_mode| !copy_mode.is_at_bottom())
                    .map(|copy_mode| {
                        format!(
                            "{}/{}",
                            copy_mode.visible_end_line(),
                            copy_mode.line_count()
                        )
                    });
                let current_working_directory = self
                    .pane_current_working_directory(pane_id.as_str())
                    .as_deref()
                    .map(Self::runtime_pane_frame_working_directory_display);
                let pane_title_override = self.runtime_root_agent_pane_title_override(pane);
                context.panes.insert(
                    pane_id.clone(),
                    TerminalPaneFrameContext {
                        pane_title_override,
                        completion_attention: attention_panes.contains(pane_id.as_str()),
                        terminal_progress_percent: self
                            .process
                            .pane_terminal_progress
                            .get(pane_id.as_str())
                            .and_then(|progress| match progress {
                                mez_terminal::TerminalProgressState::Normal { percent } => {
                                    Some(*percent)
                                }
                                _ => None,
                            }),
                        primary_pid: self.primary_pid_for_live_pane_process(pane_id.as_str()),
                        process_name: self.pane_process_name(pane_id.as_str()).or_else(|| {
                            self.primary_pid_for_live_pane_process(pane_id.as_str())
                                .and(shell_process_name.clone())
                        }),
                        exit_status: self
                            .pane_exit_status(pane_id.as_str())
                            .map(|status| status.frame_value()),
                        current_working_directory,
                        mode: Some(mode.to_string()),
                        policy_mode: Some(
                            Self::runtime_frame_policy_mode_name(
                                self.permission_policy_for_pane(&pane_id).approval_policy,
                            )
                            .to_string(),
                        ),
                        agent_id,
                        agent_name,
                        agent_status,
                        pane_status_state: pane_harness_status
                            .as_ref()
                            .map(|status| status.state.clone()),
                        pane_status_text: pane_harness_status.as_ref().map(|status| {
                            status.text.clone().unwrap_or_else(|| status.state.clone())
                        }),
                        agent_model,
                        agent_reasoning,
                        agent_thinking,
                        agent_planning,
                        agent_routing,
                        agent_latency,
                        agent_preset: self.agent_preset_display_value_for_pane(pane_id.as_str()),
                        agent_context_usage,
                        history_position,
                        status_pills: self.pane_status_provider_values(&pane_id),
                        agent_composer: Some(self.agent_composer_context(&pane_id)),
                        agent_prompt: (agent_session.is_some_and(|session| {
                            matches!(session.visibility, AgentShellVisibility::Visible)
                        }) && !self.agent_command_is_active(pane_id.as_str()))
                        .then(|| self.agent_prompt_for_render(&pane_id)),
                        agent_display_lines: self
                            .runtime_agent_prompt_display_lines_for_pane(&pane_id),
                    },
                );
            }
        }

        context
    }

    /// Returns the temporary pane-frame title for an active user-owned root
    /// agent session, unless an explicit pane title takes precedence.
    fn runtime_root_agent_pane_title_override(
        &self,
        pane: &mez_mux::layout::Pane,
    ) -> Option<String> {
        if pane.title_source.is_explicit() {
            return None;
        }
        self.agent_shell_store()
            .get(pane.id.as_str())
            .filter(|session| {
                session.conversation_kind == mez_agent::AgentConversationKind::Root
                    && !session.ephemeral
                    && matches!(
                        session.visibility,
                        AgentShellVisibility::Visible
                            | AgentShellVisibility::HidePendingTaskCompletion
                    )
                    && !pane.title_source.is_explicit()
            })
            .and_then(|session| session.display_name.clone())
            .or_else(|| self.external_agent_pane_title(pane.id.as_str()))
    }

    /// Resolves one pane's diagnostic status projection through the same
    /// condition evaluation and whole-pill layout used by frame rendering.
    pub(crate) fn pane_status_diagnostic_projection(
        &self,
        pane_id: &mez_core::ids::PaneId,
    ) -> Option<crate::host::terminal::PaneStatusDiagnosticProjection> {
        let window = self
            .session
            .windows()
            .iter()
            .find(|window| window.panes().iter().any(|pane| pane.id == *pane_id))?;
        let pane = window.panes().iter().find(|pane| pane.id == *pane_id)?;
        let width = self
            .window_presentation_plan(window)
            .and_then(|plan| {
                plan.pane(pane.index)
                    .map(|pane_plan| usize::from(pane_plan.render_region_size.columns))
            })
            .unwrap_or_else(|| usize::from(pane.size.columns));
        let fill = if self.presentation.settings.pane_frame_template
            == crate::host::terminal::DEFAULT_PANE_FRAME_TEMPLATE
        {
            '─'
        } else {
            ' '
        };
        Some(
            crate::host::terminal::pane_frame_status_diagnostic_projection(
                window,
                pane,
                &self.terminal_frame_context(),
                &self.presentation.settings.pane_frame_template,
                width,
                fill,
            ),
        )
    }

    /// Returns the human-readable display name for a pane-associated agent.
    fn runtime_agent_display_name(&self, agent_id: &str) -> String {
        self.subagent_lineage(agent_id)
            .and_then(|lineage| {
                let display_name = lineage.display_name.trim();
                (!display_name.is_empty()).then(|| display_name.to_string())
            })
            .or_else(|| {
                agent_id
                    .strip_prefix("agent-")
                    .and_then(|pane| self.primary_agent_display_name(pane))
                    .map(str::to_string)
            })
            .unwrap_or_else(|| ROOT_AGENT_DISPLAY_NAME.to_string())
    }

    /// Returns the pane-frame status for an agent turn.
    fn runtime_agent_frame_status(&self, turn: &AgentTurnRecord) -> &'static str {
        if let Some(status) = self.agent_human_pause_status(&turn.pane_id) {
            return status;
        }
        if turn.state == AgentTurnState::Queued
            && !self.agent_surface_allows_scheduler_start(&turn.pane_id)
        {
            return "bootstrapping";
        }
        if turn.state == AgentTurnState::Blocked {
            if self
                .agent_turn_executions()
                .get(&turn.turn_id)
                .is_some_and(|execution| {
                    execution.action_results.iter().any(|result| {
                        result.action_type == "wait"
                            && result.status == mez_agent::ActionStatus::Running
                    })
                })
            {
                return "waiting";
            }
            return if self.agent_turn_has_blocked_approval(&turn.turn_id) {
                "waiting_approval"
            } else {
                "waiting"
            };
        }
        if turn.state == AgentTurnState::Running {
            return self.runtime_running_agent_frame_status(turn);
        }
        runtime_agent_turn_state_name(turn.state)
    }

    /// Returns the active display substate for a running agent turn.
    fn runtime_running_agent_frame_status(&self, turn: &AgentTurnRecord) -> &'static str {
        if self.turn_has_running_agent_action_shell_transaction(&turn.turn_id) {
            return "executing";
        }
        if self
            .native_shell_progress_turn_ids()
            .iter()
            .any(|turn_id| turn_id == &turn.turn_id)
        {
            return "executing";
        }
        if self.turn_has_running_shell_transaction_kind(
            &turn.turn_id,
            &RunningShellTransactionKind::ReadinessProbe,
        ) {
            return "waiting";
        }
        if self
            .agent_turn_executions()
            .get(&turn.turn_id)
            .is_some_and(|execution| {
                self.execution_has_pending_shell_dispatch(&turn.turn_id, execution)
            })
        {
            return "waiting";
        }
        if self.runtime_agent_turn_is_auto_sizing_routing(turn) {
            return "routing";
        }
        if self.agent_provider_task_is_owned(&turn.turn_id) {
            if self.pane_agent_subshell_certification_is_pending(&turn.pane_id) {
                return "certifying_sandbox";
            }
            if self.pane_bootstrap_is_pending(&turn.pane_id) {
                return "bootstrapping";
            }
            return "thinking";
        }
        "running"
    }
    /// Returns whether a running turn is still in the auto-sizing router phase.
    fn runtime_agent_turn_is_auto_sizing_routing(&self, turn: &AgentTurnRecord) -> bool {
        if !self.agent_routing_enabled_for_pane(&turn.pane_id) {
            return false;
        }
        if self.agent_turn_routing_applied(&turn.turn_id) {
            return false;
        }
        if self.agent_turn_executions().contains_key(&turn.turn_id) {
            return false;
        }
        if !self.agent_provider_task_is_owned(&turn.turn_id) {
            return false;
        }
        true
    }

    /// Formats a pane working directory for compact pane-frame display.
    fn runtime_pane_frame_working_directory_display(path: &std::path::Path) -> String {
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(std::path::PathBuf::from);
        if let Some(home) = home.as_deref() {
            if path == home {
                return "~".to_string();
            }
            if let Ok(relative) = path.strip_prefix(home)
                && !relative.as_os_str().is_empty()
            {
                let segments = relative
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>();
                return Self::runtime_compact_working_directory_segments(Some("~"), &segments);
            }
        }

        let segments = path
            .components()
            .filter_map(|component| match component {
                std::path::Component::RootDir => None,
                std::path::Component::Normal(segment) => {
                    Some(segment.to_string_lossy().into_owned())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let prefix = path.has_root().then_some("/");
        Self::runtime_compact_working_directory_segments(prefix, &segments)
    }

    /// Compacts pane working-directory segments for frame rendering.
    fn runtime_compact_working_directory_segments(
        prefix: Option<&str>,
        segments: &[String],
    ) -> String {
        if segments.is_empty() {
            return prefix.unwrap_or_default().to_string();
        }
        if segments.len() <= 3 {
            return match prefix {
                Some("~") => format!("~/{segments}", segments = segments.join("/")),
                Some("/") => format!("/{segments}", segments = segments.join("/")),
                Some(prefix) => format!("{prefix}/{segments}", segments = segments.join("/")),
                None => segments.join("/"),
            };
        }
        format!(
            "…/{}",
            segments[segments.len().saturating_sub(3)..].join("/")
        )
    }
}
