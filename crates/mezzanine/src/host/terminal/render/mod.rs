//! Product presentation adapters over mux-owned render primitives.
//!
//! `mez-mux` owns geometry, canvases, frame/status layout, overlay pagination,
//! prompt layout, styling math, and attached-client presentation contracts.
//! This module injects Mezzanine pane/frame fields, agent and readline view
//! models, product labels, configured themes, animation timing, and hit actions
//! into those lower plans.

use super::{
    AGENT_STATUS_ANIMATION_REFRESH_INTERVAL_MS, AGENT_STATUS_WAVE_REFRESH_INTERVAL_MS,
    GraphicRendition, MezError, MousePaneAgentStatusCell, MouseWindowActionFrameCell, Result,
    TerminalClientLoopConfig, TerminalFrameContext, TerminalPaneFrameContext, TerminalScreen,
    TerminalStyleSpan, TerminalStyledLine, WindowFrameAction,
};
#[cfg(test)]
use super::{BTreeMap, PaneRenderInput};
use mez_mux::input::{MouseWindowFrameCell, MouseWindowGroupFrameCell};
#[cfg(test)]
use mez_mux::layout::PaneGeometry;
use mez_mux::layout::{Size, Window};
use mez_mux::presentation::{ClientViewRole, ReadlinePromptRegion, RenderedClientView};
use mez_mux::presentation::{
    TerminalFramePosition, TerminalFrameStyle, TerminalWindowFrameContext,
    TerminalWindowGroupFrameContext, TerminalWindowStatusContext, WindowPresentationPlan,
};
#[cfg(test)]
use mez_mux::presentation::{WindowPresentationOptions, plan_window_presentation};
use mez_mux::render::{
    FramePillboxEntry, FramePillboxSegment, FrameStatusSegment, PositionedFrameStatus,
    RenderedFrameStatus, compose_frame_pillbox_row, compose_frame_text_row, fitted_text_width,
    frame_pillbox_segment_columns, frame_style_rendition, position_frame_status,
    render_frame_pillbox_segments, render_frame_pillbox_text, sanitize_frame_text,
    styled_frame_line_with_rendition,
};
#[cfg(test)]
use mez_mux::render::{
    TerminalRenderCell, fit_width, normalize_overlay_style_spans,
    overlay_display_lines as overlay_agent_display_lines,
    write_text_cells_with_width as write_frame_text_cells,
};
use mez_mux::theme::{UiColorPair, UiTheme};
use mez_presentation::base_frame::{PaneCursor, project_pane_cursor, prompt_region};

// Client view composition and pane/window rendering.
mod dividers;
mod frame;
mod overlay;
mod panes;
mod prompt;

mod text;

use dividers::pane_divider_rendition;
pub(crate) use dividers::project_provisional_pane_resize;
pub(crate) use frame::render_focus_label;
pub(crate) use frame::window_iroh_status_slot_layout;
pub(in crate::host::terminal::render) use frame::{
    AGENT_STATUS_WAVE_INTENSITY_MAX, agent_status_scan_column,
};
pub(crate) use frame::{
    PaneStatusDiagnosticProjection, pane_frame_row_layout, pane_frame_status_diagnostic_projection,
};
#[cfg(test)]
use frame::{
    group_frame_text, render_pane_lines, render_window_frame_text,
    write_merged_pane_frames_on_dividers,
};
use frame::{
    pane_agent_prompt_space_reserved, pane_agent_shell_visible, pane_border_rendition,
    render_styled_pane_lines, shape_merged_pane_frame, styled_group_frame_line,
    styled_window_frame_line,
};
pub use frame::{
    pane_frame_agent_status_pillbox_cells, window_frame_action_pillbox_cells,
    window_frame_pillbox_cells, window_group_frame_pillbox_cells,
};
#[cfg(test)]
use mez_mux::presentation::{
    compose_client_presentation_with_styles, place_group_frame, place_window_frame,
};
use mez_mux::render::{
    agent_status_running_gradient_palette, animated_scan_background, blend_terminal_color,
    contrasting_binary_foreground, gradient_highlight_for_offset, neutral_surface_step,
    normalize_overlay_canvas, overlay_text_style_width, push_or_extend_style_span,
};
pub use overlay::compose_modal_display_overlay_lines;
#[cfg(test)]
pub use overlay::{
    compose_display_overlay_line_style_spans, compose_modal_display_overlay_line_style_spans,
};
#[cfg(test)]
pub use panes::{draw_window_from_screens, render_window, render_window_with_pane_frame_template};
#[cfg(test)]
use prompt::agent_live_footer_style_spans;
#[cfg(test)]
pub(crate) use prompt::agent_prompt_input_rendition;
#[cfg(test)]
use prompt::display_overlay_text_rendition;
pub(crate) use prompt::{AgentComposerLayout, agent_composer_layout, agent_draft_selection_layout};
use prompt::{AgentPromptBlock, render_agent_prompt_block};
pub use prompt::{
    agent_prompt_reserved_line_count, compose_prompt_overlay_presentation_with_styles,
};
#[cfg(test)]
pub use prompt::{
    compose_display_region_overlay_line_style_spans, compose_display_region_overlay_lines,
    compose_prompt_overlay_presentation, compose_prompt_region_presentation_with_styles,
    compose_readline_prompt_client_presentation, render_readline_prompt_status_row,
};
pub(crate) use text::DEFAULT_AGENT_WRAP_COLUMN_CAP;

pub use mez_settings::pane_status::{
    DEFAULT_PANE_FRAME_TEMPLATE, DEFAULT_PANE_FRAME_VISIBLE_FIELDS,
    DEFAULT_WINDOW_FRAME_RIGHT_STATUS_TEMPLATE, DEFAULT_WINDOW_FRAME_TEMPLATE,
    DEFAULT_WINDOW_FRAME_VISIBLE_FIELDS,
};

/// Returns true when the top window-group bar should be visible.
pub fn group_frame_visible(frame_context: &TerminalFrameContext) -> bool {
    frame_context.groups.len() > 1
}

/// Frame rendering choices for a window or pane region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalFrameRenderOptions<'a> {
    /// Whether the frame row should be rendered.
    pub enabled: bool,
    /// Named-field template used to build the frame row.
    pub template: &'a str,
    /// Placement of the frame row inside its owning region.
    pub position: TerminalFramePosition,
    /// Style applied to the frame row for styled attached-terminal output.
    pub style: TerminalFrameStyle,
}

impl<'a> TerminalFrameRenderOptions<'a> {
    /// Builds frame options with default styling for plain text rendering.
    #[cfg(test)]
    pub const fn plain(enabled: bool, template: &'a str, position: TerminalFramePosition) -> Self {
        Self {
            enabled,
            template,
            position,
            style: TerminalFrameStyle::Default,
        }
    }

    /// Builds frame options with an explicit attached-terminal style.
    pub const fn styled(
        enabled: bool,
        template: &'a str,
        position: TerminalFramePosition,
        style: TerminalFrameStyle,
    ) -> Self {
        Self {
            enabled,
            template,
            position,
            style,
        }
    }
}

/// Runs the render attached client view operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(test)]
pub fn render_attached_client_view(
    role: ClientViewRole,
    window: &Window,
    screens: &BTreeMap<String, TerminalScreen>,
    config: &TerminalClientLoopConfig,
    client_size: Size,
) -> Result<Option<RenderedClientView>> {
    render_attached_client_view_with_screen_resolvers(
        role,
        window,
        |pane_id| screens.get(pane_id),
        |pane_id| screens.get(pane_id),
        config,
        client_size,
    )
}

/// Renders selected pane surfaces while retaining process screens separately.
#[cfg(test)]
pub fn render_attached_client_view_with_screen_resolvers<'a>(
    role: ClientViewRole,
    window: &Window,
    visual_screen_for_pane: impl Fn(&str) -> Option<&'a TerminalScreen> + Copy,
    _process_screen_for_pane: impl Fn(&str) -> Option<&'a TerminalScreen> + Copy,
    config: &TerminalClientLoopConfig,
    client_size: Size,
) -> Result<Option<RenderedClientView>> {
    let presentation_plan = window_presentation_plan(window, config)?;
    render_attached_client_view_with_screen_and_row_resolvers(
        role,
        window,
        visual_screen_for_pane,
        |_pane_id, screen| std::sync::Arc::from(screen.presentation_visible_styled_lines()),
        &presentation_plan,
        config,
        client_size,
    )
}

/// Renders selected pane surfaces with caller-owned shared row projections.
pub fn render_attached_client_view_with_screen_and_row_resolvers<'a>(
    role: ClientViewRole,
    window: &Window,
    visual_screen_for_pane: impl Fn(&str) -> Option<&'a TerminalScreen> + Copy,
    styled_rows_for_pane: impl Fn(&str, &TerminalScreen) -> std::sync::Arc<[TerminalStyledLine]>,
    presentation_plan: &WindowPresentationPlan,
    config: &TerminalClientLoopConfig,
    client_size: Size,
) -> Result<Option<RenderedClientView>> {
    render_captured_base_view(
        role,
        window,
        visual_screen_for_pane,
        styled_rows_for_pane,
        presentation_plan,
        BaseViewConfig::borrow(config),
        client_size,
    )
}

/// Product-side shaping inputs for the normal base view. Detached workers
/// own these values without carrying input bindings, dispatch, or hit state.
#[derive(Debug, Clone)]
pub(crate) struct BaseViewConfig<'a> {
    frame_context: std::borrow::Cow<'a, TerminalFrameContext>,
    ui_theme: std::borrow::Cow<'a, UiTheme>,
    window_frame_template: std::borrow::Cow<'a, str>,
    pane_frame_template: std::borrow::Cow<'a, str>,
    window_frames_enabled: bool,
    window_frame_position: TerminalFramePosition,
    window_frame_style: TerminalFrameStyle,
    pane_frames_enabled: bool,
    pane_frame_position: TerminalFramePosition,
    pane_frame_style: TerminalFrameStyle,
    cursor_style: mez_mux::presentation::TerminalCursorStyle,
    cursor_blink: bool,
    cursor_blink_interval_ms: u64,
    application_keypad: bool,
    bracketed_paste: bool,
    host_mouse_reporting: bool,
}

impl<'a> BaseViewConfig<'a> {
    fn borrow(config: &'a TerminalClientLoopConfig) -> Self {
        Self {
            frame_context: std::borrow::Cow::Borrowed(&config.frame_context),
            ui_theme: std::borrow::Cow::Borrowed(&config.ui_theme),
            window_frame_template: std::borrow::Cow::Borrowed(&config.window_frame_template),
            pane_frame_template: std::borrow::Cow::Borrowed(&config.pane_frame_template),
            window_frames_enabled: config.window_frames_enabled,
            window_frame_position: config.window_frame_position,
            window_frame_style: config.window_frame_style,
            pane_frames_enabled: config.pane_frames_enabled,
            pane_frame_position: config.pane_frame_position,
            pane_frame_style: config.pane_frame_style,
            cursor_style: config.cursor_style,
            cursor_blink: config.cursor_blink,
            cursor_blink_interval_ms: config.cursor_blink_interval_ms,
            application_keypad: config.mouse_policy.pane_application_keypad_mode,
            bracketed_paste: config.pane_bracketed_paste_mode,
            host_mouse_reporting: config.mouse_policy.enabled,
        }
    }

    /// Captures the same view inputs used by attached rendering for off-actor use.
    pub(crate) fn capture(config: &TerminalClientLoopConfig) -> BaseViewConfig<'static> {
        let borrowed = BaseViewConfig::borrow(config);
        BaseViewConfig {
            frame_context: std::borrow::Cow::Owned(borrowed.frame_context.into_owned()),
            ui_theme: std::borrow::Cow::Owned(borrowed.ui_theme.into_owned()),
            window_frame_template: std::borrow::Cow::Owned(
                borrowed.window_frame_template.into_owned(),
            ),
            pane_frame_template: std::borrow::Cow::Owned(borrowed.pane_frame_template.into_owned()),
            ..borrowed
        }
    }
}

/// Shapes the caller's captured values, then uses the common compositor.
pub(crate) fn render_captured_base_view<'a>(
    role: ClientViewRole,
    window: &Window,
    visual_screen_for_pane: impl Fn(&str) -> Option<&'a TerminalScreen> + Copy,
    styled_rows_for_pane: impl Fn(&str, &TerminalScreen) -> std::sync::Arc<[TerminalStyledLine]>,
    presentation_plan: &WindowPresentationPlan,
    mut config: BaseViewConfig<'_>,
    client_size: Size,
) -> Result<Option<RenderedClientView>> {
    if config
        .frame_context
        .panes
        .values()
        .any(|pane| pane.agent_composer.is_some())
    {
        for (pane_id, pane) in &mut config.frame_context.to_mut().panes {
            if let Some(composer) = pane.agent_composer.as_mut() {
                composer.read_only =
                    role != ClientViewRole::Primary || pane_id != window.active_pane().id.as_str();
            }
        }
    }
    let styled_lines = panes::draw_styled_window_from_screen_and_row_resolvers(
        window,
        &config,
        visual_screen_for_pane,
        styled_rows_for_pane,
        presentation_plan,
    )?;
    let mut lines = Vec::with_capacity(styled_lines.len());
    let mut line_style_spans = Vec::with_capacity(styled_lines.len());
    for line in styled_lines {
        lines.push(line.text);
        line_style_spans.push(line.style_spans);
    }
    let (cursor_row, cursor_column, cursor_visible) = rendered_cursor(
        window,
        visual_screen_for_pane,
        presentation_plan,
        &config.frame_context,
        role,
    )?;
    let readline_input_active = role == ClientViewRole::Primary
        && window
            .panes()
            .get(window.active_pane_index())
            .is_some_and(|pane| pane_agent_shell_visible(&config.frame_context, pane.id.as_str()));
    let agent_prompt_region =
        active_agent_prompt_region(window, presentation_plan, &config.frame_context, role)?;
    let requires_client_scroll = role == ClientViewRole::Observer
        && (client_size.columns < window.size.columns || client_size.rows < window.size.rows);
    let active_pane_screen =
        window
            .panes()
            .get(window.active_pane_index())
            .and_then(|active_pane| {
                let pane_id = active_pane.id.to_string();
                visual_screen_for_pane(&pane_id)
            });
    Ok(Some(RenderedClientView {
        role,
        authoritative_size: window.size,
        client_size,
        lines,
        line_style_spans,
        selection: None,
        requires_client_scroll,
        viewport_row: 0,
        viewport_column: 0,
        cursor_row,
        cursor_column,
        cursor_visible,
        cursor_style: config.cursor_style,
        cursor_blink: config.cursor_blink,
        cursor_blink_interval_ms: config.cursor_blink_interval_ms,
        application_keypad: config.application_keypad,
        bracketed_paste: config.bracketed_paste,
        focus_events: active_pane_screen.is_some_and(|screen| screen.focus_events_enabled()),
        alternate_screen: active_pane_screen
            .is_some_and(|screen| screen.presentation_alternate_screen_active()),
        host_mouse_reporting: config.host_mouse_reporting,
        animation_refresh_interval_ms: if config.frame_context.agent_status_wave_active {
            AGENT_STATUS_WAVE_REFRESH_INTERVAL_MS
        } else if config.frame_context.animation_tick_ms > 0 {
            AGENT_STATUS_ANIMATION_REFRESH_INTERVAL_MS
        } else {
            0
        },
        ui_theme: config.ui_theme.into_owned(),
        agent_prompt_region,
        primary_prompt_active: false,
        readline_input_active,
    }))
}

/// Returns a display window whose body is reduced by the conditional group bar.
#[cfg(test)]
fn window_with_group_frame_space(
    window: &Window,
    config: &TerminalClientLoopConfig,
) -> Result<Window> {
    let plan = window_presentation_plan(window, config)?;
    let mut window = window.clone();
    window.size = plan.display_size;
    Ok(window)
}

/// Resolves product frame configuration into the narrow mux presentation input.
#[cfg(test)]
fn window_presentation_options(config: &TerminalClientLoopConfig) -> WindowPresentationOptions {
    WindowPresentationOptions {
        group_frame_visible: group_frame_visible(&config.frame_context),
        window_frame_visible: config.window_frames_enabled,
        window_frame_position: config.window_frame_position,
        pane_frames_visible: config.pane_frames_enabled,
        pane_frame_position: config.pane_frame_position,
    }
}

/// Plans one product window through the mux-owned presentation boundary.
#[cfg(test)]
fn window_presentation_plan(
    window: &Window,
    config: &TerminalClientLoopConfig,
) -> Result<WindowPresentationPlan> {
    plan_window_presentation(window, window_presentation_options(config))
        .ok_or_else(|| MezError::invalid_state("cannot plan a window with no visible panes"))
}

/// Runs the rendered cursor operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn rendered_cursor<'a>(
    window: &Window,
    screen_for_pane: impl Fn(&str) -> Option<&'a TerminalScreen>,
    presentation_plan: &WindowPresentationPlan,
    frame_context: &TerminalFrameContext,
    role: ClientViewRole,
) -> Result<(usize, usize, bool)> {
    if role != ClientViewRole::Primary {
        return Ok((0, 0, false));
    }
    let active_index = window.active_pane_index();
    let Some(active_pane) = window.panes().get(active_index) else {
        return Ok((0, 0, false));
    };
    let pane_plan = presentation_plan
        .pane(active_index)
        .ok_or_else(|| MezError::invalid_state("active pane is missing from presentation plan"))?;
    if pane_plan.content_region.is_empty() {
        return Ok((0, 0, false));
    }
    let content_rows = usize::from(pane_plan.content_region.rows);
    let content_columns = usize::from(pane_plan.content_region.columns);
    if pane_agent_shell_visible(frame_context, active_pane.id.as_str()) {
        let block = render_agent_prompt_block(
            content_columns,
            content_rows,
            frame_context.panes.get(active_pane.id.as_str()),
        );
        return Ok(project_pane_cursor(
            pane_plan.content_region,
            PaneCursor::Prompt {
                position: mez_terminal::TerminalCursorState {
                    row: block.cursor_row,
                    column: block.cursor_column,
                },
                rows: block.prompt_lines.len(),
            },
            block.cursor_visible,
        ));
    }
    let pane_id = active_pane.id.to_string();
    let screen = screen_for_pane(&pane_id);
    let cursor = screen
        .map(TerminalScreen::presentation_cursor_state)
        .unwrap_or(mez_terminal::TerminalCursorState { row: 0, column: 0 });
    let cursor_visible = screen
        .map(TerminalScreen::presentation_cursor_visible)
        .unwrap_or(true);
    Ok(project_pane_cursor(
        pane_plan.content_region,
        PaneCursor::Terminal(cursor),
        cursor_visible,
    ))
}

/// Runs the active agent prompt region operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn active_agent_prompt_region(
    window: &Window,
    presentation_plan: &WindowPresentationPlan,
    frame_context: &TerminalFrameContext,
    role: ClientViewRole,
) -> Result<Option<ReadlinePromptRegion>> {
    let active_index = window.active_pane_index();
    let Some(active_pane) = window.panes().get(active_index) else {
        return Ok(None);
    };
    if !pane_agent_shell_visible(frame_context, active_pane.id.as_str()) {
        return Ok(None);
    }
    active_pane_render_region(window, presentation_plan, role)
}

/// Runs the active pane render region operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn active_pane_render_region(
    window: &Window,
    presentation_plan: &WindowPresentationPlan,
    role: ClientViewRole,
) -> Result<Option<ReadlinePromptRegion>> {
    if role != ClientViewRole::Primary {
        return Ok(None);
    }
    let active_index = window.active_pane_index();
    if window.panes().get(active_index).is_none() {
        return Ok(None);
    }
    let pane_plan = presentation_plan
        .pane(active_index)
        .ok_or_else(|| MezError::invalid_state("active pane is missing from presentation plan"))?;
    Ok(prompt_region(pane_plan.content_region))
}
