//! Dependency-neutral multiplexer presentation contracts.
//!
//! This module owns small value types used to compose terminal surfaces into
//! pane and window presentation. Product configuration and agent-specific
//! frame metadata remain in the Mezzanine composition crate.

use std::collections::BTreeMap;

use mez_terminal::{GraphicRendition, TerminalSize, TerminalStyleSpan};

use crate::copy::CopyPosition;
use crate::theme::UiTheme;

/// Cursor shape used when presenting an attached interactive surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TerminalCursorStyle {
    /// A full-cell block cursor.
    #[default]
    Block,
    /// An underline cursor.
    Underline,
    /// A vertical bar cursor.
    Bar,
}

impl TerminalCursorStyle {
    /// Returns the DECSCUSR parameter for this shape and blink behavior.
    pub const fn decscusr_parameter(self, blink: bool) -> u8 {
        match (self, blink) {
            (Self::Block, true) => 1,
            (Self::Block, false) => 2,
            (Self::Underline, true) => 3,
            (Self::Underline, false) => 4,
            (Self::Bar, true) => 5,
            (Self::Bar, false) => 6,
        }
    }
}

/// Role of one rendered attached-client view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientViewRole {
    /// Primary interactive client.
    Primary,
    /// Read-only observer client.
    Observer,
}

/// Absolute client-space region reserved for a readline prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadlinePromptRegion {
    /// Top row of the region.
    pub row: usize,
    /// Left column of the region.
    pub column: usize,
    /// Width of the region in terminal cells.
    pub columns: usize,
    /// Height of the region in terminal cells.
    pub rows: usize,
}

/// Semantic role of one attached-client status row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientStatusKind {
    /// Ordinary prompt or informational status.
    Plain,
    /// Copy-mode status.
    CopyMode,
    /// Diagnostic status emitted by the product adapter.
    Diagnostic,
}

/// One transport-neutral attached-client status row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientStatusLine {
    /// Semantic status role used for prefix and style selection.
    pub kind: ClientStatusKind,
    /// Product-supplied status text without the semantic prefix.
    pub text: String,
}

/// Transport-neutral rendered attached-client viewport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedClientView {
    /// Client role for which this view was rendered.
    pub role: ClientViewRole,
    /// Authoritative multiplexer size used to compose the view.
    pub authoritative_size: TerminalSize,
    /// Actual attached-client size.
    pub client_size: TerminalSize,
    /// Rendered text rows.
    pub lines: Vec<String>,
    /// Per-line non-default SGR style spans aligned with `lines`.
    pub line_style_spans: Vec<Vec<TerminalStyleSpan>>,
    /// Active copy-mode selection range.
    pub selection: Option<(CopyPosition, CopyPosition)>,
    /// Whether presenting the view requires host-client scrolling.
    pub requires_client_scroll: bool,
    /// First visible source row.
    pub viewport_row: usize,
    /// First visible source column.
    pub viewport_column: usize,
    /// Cursor row in client coordinates.
    pub cursor_row: usize,
    /// Cursor column in client coordinates.
    pub cursor_column: usize,
    /// Whether the cursor is visible.
    pub cursor_visible: bool,
    /// Cursor shape requested from the host terminal.
    pub cursor_style: TerminalCursorStyle,
    /// Whether the host cursor should blink.
    pub cursor_blink: bool,
    /// Cursor blink interval in milliseconds.
    pub cursor_blink_interval_ms: u64,
    /// Whether application-keypad mode is active.
    pub application_keypad: bool,
    /// Whether host bracketed paste should be enabled.
    pub bracketed_paste: bool,
    /// Whether host focus reporting should be enabled.
    pub focus_events: bool,
    /// Whether the active pane is using its alternate screen.
    pub alternate_screen: bool,
    /// Whether host mouse reporting should be enabled.
    pub host_mouse_reporting: bool,
    /// Requested animation refresh cadence in milliseconds, or zero.
    pub animation_refresh_interval_ms: u64,
    /// Resolved UI theme used for this view.
    pub ui_theme: UiTheme,
    /// Absolute client-space prompt region, when present.
    pub agent_prompt_region: Option<ReadlinePromptRegion>,
    /// Whether the primary prompt is active.
    pub primary_prompt_active: bool,
    /// Whether a Mez-owned readline prompt semantically owns client input.
    pub readline_input_active: bool,
}

impl RenderedClientView {
    /// Reports whether configured enhanced keyboard reporting should be active.
    pub fn enhanced_keyboard_reporting_active(&self, configured: bool) -> bool {
        configured && self.role == ClientViewRole::Primary && self.readline_input_active
    }
}

/// Composes a rendered viewport and optional semantic status row as plain text.
pub fn compose_client_presentation(
    view: &RenderedClientView,
    status: Option<&ClientStatusLine>,
) -> Vec<String> {
    compose_client_presentation_with_styles(view, status).0
}

/// Composes a rendered viewport and optional semantic status row with styles.
pub fn compose_client_presentation_with_styles(
    view: &RenderedClientView,
    status: Option<&ClientStatusLine>,
) -> (Vec<String>, Vec<Vec<TerminalStyleSpan>>) {
    let (mut lines, mut line_style_spans) = compose_client_viewport(view);
    let target_rows = lines.len();
    let target_columns = if view.requires_client_scroll {
        usize::from(view.client_size.columns)
    } else {
        usize::from(view.authoritative_size.columns)
    };
    if let Some(status) = status
        && target_rows > 0
    {
        let prefix = match status.kind {
            ClientStatusKind::Plain => "",
            ClientStatusKind::CopyMode => "copy: ",
            ClientStatusKind::Diagnostic => "status: ",
        };
        lines[target_rows - 1] =
            crate::render::fit_width(&format!("{prefix}{}", status.text), target_columns);
        line_style_spans[target_rows - 1].clear();
        if target_columns > 0 {
            line_style_spans[target_rows - 1].push(TerminalStyleSpan {
                start: 0,
                length: target_columns,
                rendition: status_line_rendition(status.kind, &view.ui_theme),
            });
        }
    }
    (lines, line_style_spans)
}

/// Resolves the theme rendition for one semantic attached-client status row.
pub fn status_line_rendition(kind: ClientStatusKind, ui_theme: &UiTheme) -> GraphicRendition {
    match kind {
        ClientStatusKind::Plain => ui_theme.colors.prompt.rendition(),
        ClientStatusKind::CopyMode | ClientStatusKind::Diagnostic => {
            ui_theme.colors.display_overlay.rendition()
        }
    }
}

/// Composes the visible text and style rows for an attached-client viewport.
///
/// The compositor applies authoritative/client size clipping, scroll offsets,
/// row padding, and copy-selection highlighting. Product-specific status rows
/// and host-terminal encoding remain composition-layer responsibilities.
pub fn compose_client_viewport(
    view: &RenderedClientView,
) -> (Vec<String>, Vec<Vec<TerminalStyleSpan>>) {
    let (target_rows, target_columns) = if view.requires_client_scroll {
        (
            usize::from(view.client_size.rows),
            usize::from(view.client_size.columns),
        )
    } else {
        (
            usize::from(view.authoritative_size.rows),
            usize::from(view.authoritative_size.columns),
        )
    };
    let row_offset = if view.requires_client_scroll {
        view.viewport_row.min(max_viewport_row(view))
    } else {
        0
    };
    let column_offset = if view.requires_client_scroll {
        view.viewport_column.min(max_viewport_column(view))
    } else {
        0
    };
    let mut lines = view
        .lines
        .iter()
        .skip(row_offset)
        .take(target_rows)
        .map(|line| {
            crate::render::line_slice(
                line,
                column_offset,
                column_offset.saturating_add(target_columns),
            )
        })
        .collect::<Vec<_>>();
    let mut line_style_spans = view
        .line_style_spans
        .iter()
        .skip(row_offset)
        .take(target_rows)
        .enumerate()
        .map(|(visible_row, spans)| {
            let line = view
                .lines
                .get(row_offset.saturating_add(visible_row))
                .map(String::as_str)
                .unwrap_or_default();
            crate::render::line_slice_style_spans(line, spans, column_offset, target_columns)
        })
        .collect::<Vec<_>>();
    while lines.len() < target_rows {
        lines.push(" ".repeat(target_columns));
        line_style_spans.push(Vec::new());
    }
    push_client_selection_style_spans(
        &mut line_style_spans,
        view.selection,
        row_offset,
        column_offset,
        target_columns,
        view.ui_theme.colors.copy_selection.rendition(),
    );
    (lines, line_style_spans)
}

/// Applies a requested viewport offset, clamping it to the rendered surface.
pub fn apply_client_view_offset(view: &mut RenderedClientView, row: usize, column: usize) {
    if view.requires_client_scroll {
        view.viewport_row = row.min(max_viewport_row(view));
        view.viewport_column = column.min(max_viewport_column(view));
    } else {
        view.viewport_row = 0;
        view.viewport_column = 0;
    }
}

/// Returns the largest valid viewport row offset for this rendered view.
pub fn max_viewport_row(view: &RenderedClientView) -> usize {
    usize::from(view.authoritative_size.rows).saturating_sub(usize::from(view.client_size.rows))
}

/// Returns the largest valid viewport column offset for this rendered view.
pub fn max_viewport_column(view: &RenderedClientView) -> usize {
    usize::from(view.authoritative_size.columns)
        .saturating_sub(usize::from(view.client_size.columns))
}

fn push_client_selection_style_spans(
    line_style_spans: &mut [Vec<TerminalStyleSpan>],
    selection: Option<(CopyPosition, CopyPosition)>,
    row_offset: usize,
    column_offset: usize,
    target_columns: usize,
    rendition: mez_terminal::GraphicRendition,
) {
    if target_columns == 0 {
        return;
    }
    let Some((selection_start, selection_end)) = selection else {
        return;
    };
    let (selection_start, selection_end) = if selection_start <= selection_end {
        (selection_start, selection_end)
    } else {
        (selection_end, selection_start)
    };
    let visible_column_end = column_offset.saturating_add(target_columns);
    for (visible_row, spans) in line_style_spans.iter_mut().enumerate() {
        let source_row = row_offset.saturating_add(visible_row);
        if source_row < selection_start.line || source_row > selection_end.line {
            continue;
        }
        let source_start = if source_row == selection_start.line {
            selection_start.column
        } else {
            0
        };
        let source_end = if source_row == selection_end.line {
            selection_end.column
        } else {
            visible_column_end
        };
        let clipped_start = source_start.max(column_offset);
        let clipped_end = source_end.min(visible_column_end);
        if clipped_end <= clipped_start {
            continue;
        }
        crate::render::push_or_extend_style_span(
            spans,
            TerminalStyleSpan {
                start: clipped_start.saturating_sub(column_offset),
                length: clipped_end.saturating_sub(clipped_start),
                rendition,
            },
        );
    }
}

/// Host-terminal modes required to present one attached-client frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachedTerminalOutputModes {
    /// Whether application-keypad mode should be enabled.
    pub application_keypad: bool,
    /// Whether Kitty enhanced keyboard reporting should be active.
    pub enhanced_keyboard_reporting: bool,
    /// Whether bracketed-paste mode should be enabled.
    pub bracketed_paste: bool,
    /// Whether focus-event reporting should be enabled.
    pub focus_events: bool,
    /// Whether the active pane is using its alternate screen.
    pub alternate_screen: bool,
    /// Whether host mouse reporting should be enabled.
    pub host_mouse_reporting: bool,
    /// Host cursor shape.
    pub cursor_style: TerminalCursorStyle,
    /// Whether the host cursor should blink.
    pub cursor_blink: bool,
    /// Cursor blink interval in milliseconds.
    pub cursor_blink_interval_ms: u64,
    /// Elapsed cursor blink phase in milliseconds.
    pub cursor_blink_elapsed_ms: u64,
    /// Requested animation refresh cadence in milliseconds, or zero.
    pub animation_refresh_interval_ms: u64,
    /// Whether the cursor should be visible in this phase.
    pub cursor_visible: bool,
    /// Cursor row in client coordinates.
    pub cursor_row: usize,
    /// Cursor column in client coordinates.
    pub cursor_column: usize,
}

impl Default for AttachedTerminalOutputModes {
    fn default() -> Self {
        Self {
            application_keypad: false,
            enhanced_keyboard_reporting: false,
            bracketed_paste: false,
            focus_events: false,
            alternate_screen: false,
            host_mouse_reporting: true,
            cursor_style: TerminalCursorStyle::default(),
            cursor_blink: false,
            cursor_blink_interval_ms: 500,
            cursor_blink_elapsed_ms: 0,
            animation_refresh_interval_ms: 0,
            cursor_visible: false,
            cursor_row: 0,
            cursor_column: 0,
        }
    }
}

/// Transport-neutral result of one attached-client planning step.
///
/// The mux owns the output presentation and lifecycle envelope while callers
/// specialize the action and host-error role types at the product boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedClientStepPlan<Action, ErrorRole> {
    /// Input or mux actions selected during this planning step.
    pub actions: Vec<Action>,
    /// Rendered output lines ready for host presentation.
    pub output_lines: Vec<String>,
    /// Per-line non-default SGR style spans aligned with `output_lines`.
    pub output_line_style_spans: Vec<Vec<TerminalStyleSpan>>,
    /// Whether the attached input endpoint reported a hangup.
    pub input_hangup: bool,
    /// Whether the attached output endpoint reported a hangup.
    pub output_hangup: bool,
    /// Host endpoint roles that reported errors during this step.
    pub error_roles: Vec<ErrorRole>,
}

/// Complete transport-neutral plan for one attached-client cycle.
///
/// The cycle keeps the readiness-gated step envelope and its selected output
/// work together so headless clients cannot independently reinterpret whether
/// pending bytes, a newly rendered frame, or no output should be processed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedClientCyclePlan<Action, ErrorRole> {
    /// Input, presentation, and lifecycle observations for this cycle.
    pub step: AttachedClientStepPlan<Action, ErrorRole>,
    /// Host-output work selected after accounting for pending bytes.
    pub output_decision: AttachedClientOutputDecision,
}

/// Transport-neutral output work selected for one attached-client step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachedClientOutputDecision {
    /// Output is not currently writable, so no host work can proceed.
    WaitForOutput,
    /// Previously encoded output must be flushed before accepting a new frame.
    FlushPending,
    /// A newly rendered frame should be presented to the attached client.
    Present,
    /// No output work is currently required.
    Idle,
}

/// Selects the next host-output operation for an attached client.
///
/// Previously encoded output always takes precedence over a newly rendered
/// frame so adapters never replace bytes that have not reached the client.
pub const fn plan_attached_client_output(
    output_writable: bool,
    pending_output_bytes: usize,
    rendered_output_available: bool,
) -> AttachedClientOutputDecision {
    if !output_writable {
        AttachedClientOutputDecision::WaitForOutput
    } else if pending_output_bytes > 0 {
        AttachedClientOutputDecision::FlushPending
    } else if rendered_output_available {
        AttachedClientOutputDecision::Present
    } else {
        AttachedClientOutputDecision::Idle
    }
}

/// Combines one planned attached-client step with pending-output precedence.
///
/// Product adapters still encode and write terminal bytes, but the mux owns
/// the complete decision that a fake or real client consumes for each cycle.
pub fn plan_attached_client_cycle<Action, ErrorRole>(
    output_writable: bool,
    pending_output_bytes: usize,
    step: AttachedClientStepPlan<Action, ErrorRole>,
) -> AttachedClientCyclePlan<Action, ErrorRole> {
    let output_decision = plan_attached_client_output(
        output_writable,
        pending_output_bytes,
        !step.output_lines.is_empty(),
    );

    AttachedClientCyclePlan {
        step,
        output_decision,
    }
}

/// Transport-neutral readiness for one attached-client endpoint.
///
/// Product adapters identify which endpoints carry client input or output;
/// the mux then derives the lifecycle and I/O state needed by one headless
/// planning step without depending on file descriptors or host polling APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachedClientEndpointReadiness<Role> {
    /// Product-owned identity used when reporting endpoint errors.
    pub role: Role,
    /// Whether this endpoint carries attached-client input.
    pub input: bool,
    /// Whether this endpoint carries attached-client output.
    pub output: bool,
    /// Whether input is currently available.
    pub readable: bool,
    /// Whether output can currently be written.
    pub writable: bool,
    /// Whether the endpoint reported a hangup.
    pub hangup: bool,
    /// Whether the endpoint reported an error.
    pub error: bool,
}

/// Aggregated readiness and lifecycle state for one attached-client step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedClientReadiness<Role> {
    /// Whether an attached-client input endpoint is readable.
    pub input_readable: bool,
    /// Whether an attached-client output endpoint is writable.
    pub output_writable: bool,
    /// Whether an attached-client input endpoint reported a hangup.
    pub input_hangup: bool,
    /// Whether an attached-client output endpoint reported a hangup.
    pub output_hangup: bool,
    /// Product-owned endpoint roles that reported errors.
    pub error_roles: Vec<Role>,
}

/// Aggregates host endpoint readiness into the transport-neutral state used by
/// attached-client planning.
pub fn classify_attached_client_readiness<Role: Copy>(
    endpoints: impl IntoIterator<Item = AttachedClientEndpointReadiness<Role>>,
) -> AttachedClientReadiness<Role> {
    let mut state = AttachedClientReadiness {
        input_readable: false,
        output_writable: false,
        input_hangup: false,
        output_hangup: false,
        error_roles: Vec::new(),
    };

    for endpoint in endpoints {
        state.input_readable |= endpoint.input && endpoint.readable;
        state.output_writable |= endpoint.output && endpoint.writable;
        state.input_hangup |= endpoint.input && endpoint.hangup;
        state.output_hangup |= endpoint.output && endpoint.hangup;
        if endpoint.error {
            state.error_roles.push(endpoint.role);
        }
    }

    state
}

/// Completes one transport-neutral attached-client planning step.
///
/// Product adapters remain responsible for decoding host input and composing
/// styled viewport rows. The mux owns the final readiness gate and lifecycle
/// envelope so headless clients do not need to duplicate output suppression or
/// hangup/error propagation.
pub fn plan_attached_client_step<Action, ErrorRole>(
    readiness: AttachedClientReadiness<ErrorRole>,
    actions: Vec<Action>,
    output: Option<(Vec<String>, Vec<Vec<TerminalStyleSpan>>)>,
) -> AttachedClientStepPlan<Action, ErrorRole> {
    let (output_lines, output_line_style_spans) = if readiness.output_writable {
        output.unwrap_or_default()
    } else {
        (Vec::new(), Vec::new())
    };

    AttachedClientStepPlan {
        actions,
        output_lines,
        output_line_style_spans,
        input_hangup: readiness.input_hangup,
        output_hangup: readiness.output_hangup,
        error_roles: readiness.error_roles,
    }
}

/// Plans one complete headless attached-client cycle from endpoint readiness.
///
/// This is the dependency-neutral integration boundary used by fake clients:
/// it aggregates endpoint state, gates rendered output, retains decoded
/// actions, propagates lifecycle observations, and selects output work.
pub fn plan_headless_attached_client_cycle<Action, ErrorRole: Copy>(
    endpoints: impl IntoIterator<Item = AttachedClientEndpointReadiness<ErrorRole>>,
    actions: Vec<Action>,
    output: Option<(Vec<String>, Vec<Vec<TerminalStyleSpan>>)>,
    pending_output_bytes: usize,
) -> AttachedClientCyclePlan<Action, ErrorRole> {
    let readiness = classify_attached_client_readiness(endpoints);
    let output_writable = readiness.output_writable;
    let step = plan_attached_client_step(readiness, actions, output);
    plan_attached_client_cycle(output_writable, pending_output_bytes, step)
}

/// Per-pane metadata consumed by mux frame and body presentation.
///
/// Scalar fields are presentation-only values. The prompt and supplemental
/// body-line types remain generic so the product can supply richer UI state
/// without making the mux depend on product-owned prompt or agent types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalPaneFrameContext<Prompt = (), DisplayLines = Vec<String>> {
    /// Temporary product-owned title override for the pane frame.
    pub pane_title_override: Option<String>,
    /// Whether this pane's visible title pill should request completion attention.
    pub completion_attention: bool,
    /// Active determinate terminal progress shown beside the pane title.
    pub terminal_progress_percent: Option<u8>,
    /// Primary process id shown by `pane.primary_pid`.
    pub primary_pid: Option<u32>,
    /// Primary process name shown by `pane.process_name` when known.
    pub process_name: Option<String>,
    /// Primary process exit status shown by `pane.exit_status` when known.
    pub exit_status: Option<String>,
    /// Home-relative current working directory shown by `pane.pwd` when known.
    pub current_working_directory: Option<String>,
    /// Current pane interaction mode shown by `pane.mode`.
    pub mode: Option<String>,
    /// Effective approval or permission mode shown by `policy.mode`.
    pub policy_mode: Option<String>,
    /// Opaque agent identity shown by `agent.id`.
    pub agent_id: Option<String>,
    /// Human-readable agent label shown by `agent.name`.
    pub agent_name: Option<String>,
    /// Opaque agent state shown by `agent.status`.
    pub agent_status: Option<String>,
    /// Harness-owned pane status state shown by `pane.status`.
    pub pane_status_state: Option<String>,
    /// Harness-owned pane status display text shown by `pane.status`.
    pub pane_status_text: Option<String>,
    /// Active model label shown by `agent.model`.
    pub agent_model: Option<String>,
    /// Active reasoning label shown by `agent.reasoning`.
    pub agent_reasoning: Option<String>,
    /// Provider thinking-mode label shown by `agent.thinking`.
    pub agent_thinking: Option<String>,
    /// Pane-local plan-only mode shown by `agent.planning`.
    pub agent_planning: Option<String>,
    /// Pane-local routing label shown by `agent.routing`.
    pub agent_routing: Option<String>,
    /// Active latency label shown by `agent.latency`.
    pub agent_latency: Option<String>,
    /// Active model preset label shown by `agent.preset`.
    pub agent_preset: Option<String>,
    /// Last known input-context usage shown by `agent.context_usage`.
    pub agent_context_usage: Option<String>,
    /// Scrollback position shown by `history.position` when not at the live bottom.
    pub history_position: Option<String>,
    /// Cached pane-scoped command-provider values keyed by configured pill name.
    pub status_pills: BTreeMap<String, String>,
    /// Product-owned prompt state rendered inside the pane body.
    pub agent_prompt: Option<Prompt>,
    /// Display-only runtime submission and binding context for the composer.
    pub agent_composer: Option<AgentComposerContext>,
    /// Product-owned supplemental lines rendered above the prompt.
    pub agent_display_lines: DisplayLines,
}

/// Runtime-owned composer facts; never draft bytes or execution authority.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentComposerContext {
    /// This projection cannot accept input (observer or unfocused pane).
    pub read_only: bool,
    /// Resolved inert conversation title, distinct from agent identity and pane title.
    pub session_title: Option<String>,
    /// Ordinary prose submitted now guides an active task rather than starting one.
    pub guides_active_task: bool,
    /// Escape currently interrupts before readline decoding.
    pub interruptible: bool,
    /// A pending approval requires its existing review surface, not typed prose.
    pub approval_pending: bool,
    /// The input decoder is discarding rejected paste bytes.
    pub paste_discard_pending: bool,
    /// Effective prefix/editor binding, absent when overridden or unavailable.
    pub editor_binding: Option<String>,
    /// Baseline editing hints that survive effective mux interception.
    pub editing_help: Option<String>,
    /// Effective routing availability for every state-specific control.
    pub keys: Option<AgentComposerKeys>,
}

/// Whether a baseline composer key reaches readline rather than mux dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentComposerKeys {
    /// Carriage-return submission/acceptance.
    pub enter: bool,
    /// Escape reset/interruption.
    pub escape: bool,
    /// Reverse-search repeat.
    pub search: bool,
    /// Reverse-search cancellation.
    pub cancel_search: bool,
    /// Forward completion cycling.
    pub tab: bool,
    /// Backward completion cycling.
    pub backtab: bool,
}

impl Default for AgentComposerKeys {
    /// Synthetic contexts retain baseline controls; runtime contexts set each
    /// field from effective dispatch classification.
    fn default() -> Self {
        Self {
            enter: true,
            escape: true,
            search: true,
            cancel_search: true,
            tab: true,
            backtab: true,
        }
    }
}

impl<Prompt, DisplayLines: Default> Default for TerminalPaneFrameContext<Prompt, DisplayLines> {
    fn default() -> Self {
        Self {
            pane_title_override: None,
            completion_attention: false,
            terminal_progress_percent: None,
            primary_pid: None,
            process_name: None,
            exit_status: None,
            current_working_directory: None,
            mode: None,
            policy_mode: None,
            agent_id: None,
            agent_name: None,
            agent_status: None,
            pane_status_state: None,
            pane_status_text: None,
            agent_model: None,
            agent_reasoning: None,
            agent_thinking: None,
            agent_planning: None,
            agent_routing: None,
            agent_latency: None,
            agent_preset: None,
            agent_context_usage: None,
            history_position: None,
            status_pills: BTreeMap::new(),
            agent_prompt: None,
            agent_composer: None,
            agent_display_lines: DisplayLines::default(),
        }
    }
}

/// Runtime fields available to the right side of a window status line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalWindowStatusContext {
    /// Named-field template for the right status line.
    pub template: String,
    /// Home-relative active pane working directory shown by `pane.pwd`.
    pub active_pane_working_directory: Option<String>,
    /// Cached command-backed pill values keyed by configured pill name.
    pub status_pills: BTreeMap<String, String>,
    /// Human-readable system uptime shown by `system.uptime`.
    pub system_uptime: String,
    /// Human-readable local datetime shown by `datetime.local`.
    pub datetime_local: String,
}

/// Runtime window metadata made available to default window-frame rendering.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalWindowFrameContext {
    /// Stable window identity.
    pub id: String,
    /// Display index in the session window list.
    pub index: usize,
    /// User-facing title or name for the window.
    pub title: String,
    /// Whether this window is currently focused.
    pub active: bool,
    /// Whether this window is dedicated to spawned subagent panes.
    pub subagent: bool,
    /// Whether this window title pill should request completion attention.
    pub completion_attention: bool,
}

/// Runtime window-group metadata made available to group-frame rendering.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalWindowGroupFrameContext {
    /// Stable group identity.
    pub id: String,
    /// Display index in the session group list.
    pub index: usize,
    /// User-facing title or name for the group.
    pub title: String,
    /// Whether this group is currently focused.
    pub active: bool,
    /// Whether this group title pill should request completion attention.
    pub completion_attention: bool,
}

/// Placement of a one-row terminal frame within its owning region.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TerminalFramePosition {
    /// Render the frame before region body content.
    #[default]
    Top,
    /// Render the frame after region body content.
    Bottom,
}

mod window_plan;
pub use window_plan::*;

mod focus_label;
pub use focus_label::{FocusLabelScope, FocusSnapshot, focus_label_region, paint_focus_label};

/// Style applied to a rendered frame row when styled terminal output is used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TerminalFrameStyle {
    /// Leave frame text unstyled.
    #[default]
    Default,
    /// Render the frame with bold/intense text.
    Bold,
    /// Render the frame with underline text.
    Underline,
    /// Render the frame with inverse video.
    Inverse,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use mez_terminal::{TerminalScreen, TerminalSize, TerminalStyleSpan};

    use crate::input::{
        KeyBindings, MuxAction, TerminalInputClassification, classify_terminal_input,
    };
    use crate::layout::{PaneGeometry, PaneNavigationDirection, Size, SplitDirection};
    use crate::process::PaneProcessOutput;
    use crate::session::{Session, SessionShell};

    use crate::copy::{
        CopyBuffer, CopyModeActionOutcome, CopyModeKeyAction, CopyPosition,
        classify_copy_mode_key_action,
    };

    use super::{
        AttachedClientEndpointReadiness, AttachedClientOutputDecision, AttachedClientStepPlan,
        ClientStatusKind, ClientStatusLine, ClientViewRole, RenderedClientView,
        TerminalCursorStyle, TerminalFramePosition, TerminalFrameStyle, WindowPresentationOptions,
        apply_client_view_offset, classify_attached_client_readiness,
        compose_client_presentation_with_styles, compose_client_viewport, max_viewport_column,
        max_viewport_row, pane_canvas_placements, pane_content_size_for_geometry,
        pane_divider_cells, pane_divider_glyph, pane_frame_merges_into_divider,
        pane_render_region_size_for_geometry, place_group_frame, place_window_frame,
        plan_attached_client_output, plan_attached_client_step,
        plan_headless_attached_client_cycle, plan_window_presentation, rendered_window_body_size,
    };

    /// Verifies neutral frame contracts retain the product's established
    /// top-positioned and unstyled defaults after ownership moves to the mux.
    #[test]
    fn frame_contract_defaults_remain_stable() {
        assert_eq!(TerminalFramePosition::default(), TerminalFramePosition::Top);
        assert_eq!(TerminalFrameStyle::default(), TerminalFrameStyle::Default);
    }

    /// Verifies enhanced keyboard reporting requires an explicit opt-in, a
    /// primary client, and semantic ownership by a Mez readline prompt.
    #[test]
    fn enhanced_keyboard_reporting_requires_primary_readline_ownership() {
        let mut view = RenderedClientView {
            role: ClientViewRole::Primary,
            authoritative_size: Size::new(8, 2).unwrap(),
            client_size: Size::new(8, 2).unwrap(),
            lines: vec!["pane".to_owned(), "prompt".to_owned()],
            line_style_spans: vec![Vec::new(), Vec::new()],
            selection: None,
            requires_client_scroll: false,
            viewport_row: 0,
            viewport_column: 0,
            cursor_row: 1,
            cursor_column: 0,
            cursor_visible: true,
            cursor_style: TerminalCursorStyle::Block,
            cursor_blink: false,
            cursor_blink_interval_ms: 500,
            application_keypad: false,
            bracketed_paste: false,
            focus_events: false,
            alternate_screen: false,
            host_mouse_reporting: true,
            animation_refresh_interval_ms: 0,
            ui_theme: Default::default(),
            agent_prompt_region: None,
            primary_prompt_active: true,
            readline_input_active: true,
        };

        assert!(!view.enhanced_keyboard_reporting_active(false));
        assert!(view.enhanced_keyboard_reporting_active(true));

        view.role = ClientViewRole::Observer;
        assert!(!view.enhanced_keyboard_reporting_active(true));

        view.role = ClientViewRole::Primary;
        view.readline_input_active = false;
        assert!(!view.enhanced_keyboard_reporting_active(true));
    }

    /// Verifies the mux-owned viewport compositor clips text and style spans,
    /// highlights the visible copy selection, and clamps requested offsets
    /// without relying on the product terminal-rendering adapter.
    #[test]
    fn client_viewport_composition_owns_scrolling_and_selection() {
        let mut view = RenderedClientView {
            role: ClientViewRole::Primary,
            authoritative_size: Size::new(8, 4).unwrap(),
            client_size: Size::new(4, 2).unwrap(),
            lines: vec![
                "abcdefgh".to_owned(),
                "ijklmnop".to_owned(),
                "qrstuvwx".to_owned(),
                "yz012345".to_owned(),
            ],
            line_style_spans: vec![
                Vec::new(),
                vec![TerminalStyleSpan {
                    start: 2,
                    length: 4,
                    rendition: Default::default(),
                }],
                Vec::new(),
                Vec::new(),
            ],
            selection: Some((
                CopyPosition { line: 1, column: 3 },
                CopyPosition { line: 2, column: 2 },
            )),
            requires_client_scroll: true,
            viewport_row: 1,
            viewport_column: 2,
            cursor_row: 0,
            cursor_column: 0,
            cursor_visible: false,
            cursor_style: TerminalCursorStyle::Block,
            cursor_blink: false,
            cursor_blink_interval_ms: 500,
            application_keypad: false,
            bracketed_paste: false,
            focus_events: false,
            alternate_screen: false,
            host_mouse_reporting: true,
            animation_refresh_interval_ms: 0,
            ui_theme: Default::default(),
            agent_prompt_region: None,
            primary_prompt_active: false,
            readline_input_active: false,
        };

        let (lines, spans) = compose_client_viewport(&view);

        assert_eq!(lines, ["klmn", "stuv"]);
        assert_eq!(spans.len(), 2);
        assert!(
            spans[0]
                .iter()
                .any(|span| span.start == 1 && span.length == 3)
        );
        assert_eq!(max_viewport_row(&view), 2);
        assert_eq!(max_viewport_column(&view), 4);

        apply_client_view_offset(&mut view, 99, 99);
        assert_eq!((view.viewport_row, view.viewport_column), (2, 4));
    }

    /// Verifies a horizontal client viewport keeps exact cell geometry and
    /// clears source styles when either edge intersects a two-column grapheme.
    /// Selection styling is layered afterward and may still cover a blanked
    /// placeholder cell.
    #[test]
    fn client_viewport_preserves_columns_across_clipped_wide_graphemes() {
        let source_rendition = mez_terminal::GraphicRendition {
            bold: true,
            ..Default::default()
        };
        let mut view = RenderedClientView {
            role: ClientViewRole::Observer,
            authoritative_size: Size::new(5, 2).unwrap(),
            client_size: Size::new(3, 2).unwrap(),
            lines: vec!["a界bc".to_owned(), "ab界c".to_owned()],
            line_style_spans: vec![
                vec![TerminalStyleSpan {
                    start: 1,
                    length: 3,
                    rendition: source_rendition,
                }],
                vec![TerminalStyleSpan {
                    start: 1,
                    length: 3,
                    rendition: source_rendition,
                }],
            ],
            selection: None,
            requires_client_scroll: true,
            viewport_row: 0,
            viewport_column: 2,
            cursor_row: 0,
            cursor_column: 0,
            cursor_visible: false,
            cursor_style: TerminalCursorStyle::Block,
            cursor_blink: false,
            cursor_blink_interval_ms: 500,
            application_keypad: false,
            bracketed_paste: false,
            focus_events: false,
            alternate_screen: false,
            host_mouse_reporting: true,
            animation_refresh_interval_ms: 0,
            ui_theme: Default::default(),
            agent_prompt_region: None,
            primary_prompt_active: false,
            readline_input_active: false,
        };

        let (lines, spans) = compose_client_viewport(&view);

        assert_eq!(lines, [" bc", "界c"]);
        assert!(
            lines
                .iter()
                .all(|line| crate::render::char_count(line) == 3)
        );
        assert_eq!(
            spans[0]
                .iter()
                .map(|span| (span.start, span.length, span.rendition))
                .collect::<Vec<_>>(),
            vec![(1, 1, source_rendition)]
        );

        view.viewport_column = 0;
        view.selection = Some((
            CopyPosition { line: 1, column: 2 },
            CopyPosition { line: 1, column: 3 },
        ));
        let (lines, spans) = compose_client_viewport(&view);
        let selection_rendition = view.ui_theme.colors.copy_selection.rendition();

        assert_eq!(lines, ["a界", "ab "]);
        assert_eq!(
            spans[1]
                .iter()
                .map(|span| (span.start, span.length, span.rendition))
                .collect::<Vec<_>>(),
            vec![(1, 1, source_rendition), (2, 1, selection_rendition),]
        );
    }

    /// Verifies attached-client status composition is fully mux-owned by
    /// applying semantic prefixes, exact viewport width, and theme styling
    /// without relying on the product terminal renderer.
    #[test]
    fn client_status_composition_is_mux_owned() {
        let view = RenderedClientView {
            role: ClientViewRole::Primary,
            authoritative_size: Size::new(8, 2).unwrap(),
            client_size: Size::new(8, 2).unwrap(),
            lines: vec!["pane".to_owned(), "old".to_owned()],
            line_style_spans: vec![Vec::new(), Vec::new()],
            selection: None,
            requires_client_scroll: false,
            viewport_row: 0,
            viewport_column: 0,
            cursor_row: 0,
            cursor_column: 0,
            cursor_visible: false,
            cursor_style: TerminalCursorStyle::Block,
            cursor_blink: false,
            cursor_blink_interval_ms: 500,
            application_keypad: false,
            bracketed_paste: false,
            focus_events: false,
            alternate_screen: false,
            host_mouse_reporting: true,
            animation_refresh_interval_ms: 0,
            ui_theme: Default::default(),
            agent_prompt_region: None,
            primary_prompt_active: false,
            readline_input_active: false,
        };
        let status = ClientStatusLine {
            kind: ClientStatusKind::CopyMode,
            text: "line 2".to_owned(),
        };

        let (lines, spans) = compose_client_presentation_with_styles(&view, Some(&status));

        assert_eq!(lines, ["pane", "copy: li"]);
        assert_eq!(spans[1].len(), 1);
        assert_eq!(spans[1][0].start, 0);
        assert_eq!(spans[1][0].length, 8);
        assert_eq!(
            spans[1][0].rendition,
            view.ui_theme.colors.display_overlay.rendition()
        );
    }

    /// Verifies the mux-owned attached-client result envelope remains generic
    /// over product actions and host endpoint roles while retaining styles.
    #[test]
    fn attached_client_step_plan_is_transport_neutral() {
        let plan = AttachedClientStepPlan {
            actions: vec!["redraw"],
            output_lines: vec!["pane".to_owned()],
            output_line_style_spans: vec![vec![TerminalStyleSpan {
                start: 0,
                length: 4,
                rendition: Default::default(),
            }]],
            input_hangup: false,
            output_hangup: true,
            error_roles: vec![7_u8],
        };

        assert_eq!(plan.actions, ["redraw"]);
        assert_eq!(plan.output_lines, ["pane"]);
        assert!(plan.output_hangup);
        assert_eq!(plan.error_roles, [7]);
    }

    /// Verifies host endpoint details are reduced to the input, output, and
    /// lifecycle state required by a headless mux client planning step.
    #[test]
    fn attached_client_readiness_is_transport_neutral() {
        let readiness = classify_attached_client_readiness([
            AttachedClientEndpointReadiness {
                role: "input",
                input: true,
                output: false,
                readable: true,
                writable: false,
                hangup: true,
                error: false,
            },
            AttachedClientEndpointReadiness {
                role: "output",
                input: false,
                output: true,
                readable: false,
                writable: true,
                hangup: false,
                error: true,
            },
        ]);

        assert!(readiness.input_readable);
        assert!(readiness.output_writable);
        assert!(readiness.input_hangup);
        assert!(!readiness.output_hangup);
        assert_eq!(readiness.error_roles, ["output"]);
    }

    /// Verifies headless step planning gates rendered output on host readiness
    /// while retaining actions and propagating lifecycle/error observations.
    #[test]
    fn attached_client_step_planning_is_transport_neutral() {
        let plan = plan_attached_client_step(
            super::AttachedClientReadiness {
                input_readable: true,
                output_writable: false,
                input_hangup: false,
                output_hangup: true,
                error_roles: vec!["output"],
            },
            vec!["forward-input"],
            Some((vec!["pane".to_owned()], vec![Vec::new()])),
        );

        assert_eq!(plan.actions, ["forward-input"]);
        assert!(plan.output_lines.is_empty());
        assert!(plan.output_line_style_spans.is_empty());
        assert!(plan.output_hangup);
        assert_eq!(plan.error_roles, ["output"]);
    }

    /// Verifies pending output is flushed before a newly rendered frame and
    /// that writable clients otherwise distinguish presentation from idling.
    #[test]
    fn attached_client_output_work_preserves_pending_frame_precedence() {
        assert_eq!(
            plan_attached_client_output(true, 12, true),
            AttachedClientOutputDecision::FlushPending
        );
        assert_eq!(
            plan_attached_client_output(true, 0, true),
            AttachedClientOutputDecision::Present
        );
        assert_eq!(
            plan_attached_client_output(true, 0, false),
            AttachedClientOutputDecision::Idle
        );
        assert_eq!(
            plan_attached_client_output(false, 12, true),
            AttachedClientOutputDecision::WaitForOutput
        );
    }

    /// Verifies a fake client can drive the complete mux-owned cycle from
    /// endpoint readiness through pending-output and lifecycle decisions.
    #[test]
    fn headless_attached_client_cycle_integrates_readiness_and_output_work() {
        let cycle = plan_headless_attached_client_cycle(
            [
                AttachedClientEndpointReadiness {
                    role: "input",
                    input: true,
                    output: false,
                    readable: true,
                    writable: false,
                    hangup: false,
                    error: false,
                },
                AttachedClientEndpointReadiness {
                    role: "output",
                    input: false,
                    output: true,
                    readable: false,
                    writable: true,
                    hangup: true,
                    error: true,
                },
            ],
            vec!["forward-input"],
            Some((vec!["pane".to_owned()], vec![Vec::new()])),
            7,
        );

        assert_eq!(
            cycle.output_decision,
            AttachedClientOutputDecision::FlushPending
        );
        assert_eq!(cycle.step.actions, ["forward-input"]);
        assert_eq!(cycle.step.output_lines, ["pane"]);
        assert!(cycle.step.output_hangup);
        assert_eq!(cycle.step.error_roles, ["output"]);
    }

    /// Verifies fake pane-process output can flow through terminal emulation
    /// into a writable headless mux client without product runtime adapters.
    #[test]
    fn headless_client_presents_fake_pane_process_output() {
        let output = PaneProcessOutput {
            pane_id: "pane-1".to_owned(),
            primary_pid: 42,
            bytes: b"ready\r\n$ ".to_vec(),
        };
        let mut screen = TerminalScreen::new(TerminalSize::new(8, 2).unwrap(), 16).unwrap();
        screen.feed(&output.bytes);

        let lines = screen.visible_lines();
        let line_style_spans = screen
            .visible_styled_lines()
            .into_iter()
            .map(|line| line.style_spans)
            .collect();
        let cycle = plan_headless_attached_client_cycle(
            [AttachedClientEndpointReadiness {
                role: "output",
                input: false,
                output: true,
                readable: false,
                writable: true,
                hangup: false,
                error: false,
            }],
            vec![output.pane_id],
            Some((lines, line_style_spans)),
            0,
        );

        assert_eq!(cycle.output_decision, AttachedClientOutputDecision::Present);
        assert_eq!(cycle.step.actions, ["pane-1"]);
        assert_eq!(cycle.step.output_lines, ["ready", "$"]);
        assert_eq!(cycle.step.output_line_style_spans, [vec![], vec![]]);
    }

    /// Verifies a headless client can route raw terminal input through the
    /// mux-owned classifier before retaining the resulting action in its cycle.
    #[test]
    fn headless_client_routes_mux_and_pane_input() {
        let bindings = KeyBindings::default();
        let mux_input = classify_terminal_input(b"\x01 ", &bindings).unwrap();
        let pane_input = classify_terminal_input(b"echo ready\r", &bindings).unwrap();
        let cycle = plan_headless_attached_client_cycle(
            [AttachedClientEndpointReadiness {
                role: "input",
                input: true,
                output: false,
                readable: true,
                writable: false,
                hangup: false,
                error: false,
            }],
            vec![mux_input, pane_input],
            None,
            0,
        );

        assert_eq!(
            cycle.step.actions,
            [
                TerminalInputClassification::Mux(MuxAction::CycleLayouts),
                TerminalInputClassification::ForwardToPane,
            ]
        );
        assert_eq!(
            cycle.output_decision,
            AttachedClientOutputDecision::WaitForOutput
        );
    }

    /// Verifies a headless client's classified layout action can drive the
    /// mux session through layout, focus, and authoritative resize effects.
    #[test]
    fn headless_client_drives_layout_focus_and_resize_effects() {
        let mut session = Session::new_default(
            SessionShell::new(PathBuf::from("/bin/sh"), "fallback-bin-sh", true),
            Size::new(80, 24).unwrap(),
        )
        .unwrap();
        let primary = session.attach_primary("primary", true).unwrap();
        let first_pane_id = session.windows()[0].panes()[0].id.clone();
        session
            .split_active_pane(&primary, SplitDirection::Vertical)
            .unwrap();

        let action = classify_terminal_input(b"\x01 ", &KeyBindings::default()).unwrap();
        assert_eq!(
            action,
            TerminalInputClassification::Mux(MuxAction::CycleLayouts)
        );
        let (_, layout_effects) = session.cycle_layout_transition(&primary).unwrap();
        assert_eq!(layout_effects.len(), 2);

        let focused_pane_id = session
            .select_adjacent_pane(&primary, PaneNavigationDirection::Left)
            .unwrap();
        assert_eq!(focused_pane_id, first_pane_id);

        let resize_effects = session
            .resize_authoritative_terminal_transition(&primary, Size::new(100, 30).unwrap())
            .unwrap();
        assert_eq!(resize_effects.len(), 2);
        assert!(resize_effects.iter().all(|effect| effect.size.columns > 0));
        assert!(resize_effects.iter().all(|effect| effect.size.rows > 0));
    }

    /// Verifies window presentation planning owns normal and zoomed pane
    /// selection, frame reservations, focus, and geometry without product
    /// rendering adapters.
    #[test]
    fn window_presentation_plan_owns_normal_and_zoomed_geometry() {
        let mut session = Session::new_default(
            SessionShell::new(PathBuf::from("/bin/sh"), "fallback-bin-sh", true),
            Size::new(80, 24).unwrap(),
        )
        .unwrap();
        let primary = session.attach_primary("primary", true).unwrap();
        session
            .split_active_pane(&primary, SplitDirection::Vertical)
            .unwrap();

        let options = WindowPresentationOptions {
            window_frame_visible: true,
            pane_frames_visible: true,
            ..WindowPresentationOptions::default()
        };
        let plan = plan_window_presentation(session.active_window().unwrap(), options).unwrap();
        assert_eq!(plan.body_size, Size::new(80, 23).unwrap());
        assert_eq!(plan.panes.len(), 2);
        assert!(
            plan.panes
                .iter()
                .all(|pane| pane.render_region_size.rows > 0)
        );

        session.toggle_active_pane_zoom(&primary).unwrap();
        assert_eq!(plan.panes.iter().filter(|pane| pane.active).count(), 1);

        let zoomed = plan_window_presentation(session.active_window().unwrap(), options).unwrap();
        assert_eq!(zoomed.panes.len(), 1);
        assert_eq!(zoomed.panes[0].geometry.column, 0);
        assert_eq!(zoomed.panes[0].geometry.row, 0);
        assert_eq!(zoomed.panes[0].render_region_size, zoomed.body_size);
        assert!(!zoomed.panes[0].frame_merges_into_divider);
    }

    /// Verifies the mux plan is the single authority for absolute group,
    /// window, pane-frame, content, divider, focus, and hit-test placement.
    #[test]
    fn window_presentation_plan_maps_absolute_layers_and_content_hits() {
        let mut session = Session::new_default(
            SessionShell::new(PathBuf::from("/bin/sh"), "fallback-bin-sh", true),
            Size::new(80, 24).unwrap(),
        )
        .unwrap();
        let primary = session.attach_primary("primary", true).unwrap();
        session
            .split_active_pane(&primary, SplitDirection::Vertical)
            .unwrap();

        let plan = plan_window_presentation(
            session.active_window().unwrap(),
            WindowPresentationOptions {
                group_frame_visible: true,
                window_frame_visible: true,
                window_frame_position: TerminalFramePosition::Top,
                pane_frames_visible: true,
                pane_frame_position: TerminalFramePosition::Top,
            },
        )
        .unwrap();

        assert_eq!(plan.group_frame_row, Some(0));
        assert_eq!(plan.window_frame_row, Some(1));
        assert_eq!(plan.body_row_offset, 2);
        assert_eq!(plan.display_size, Size::new(80, 23).unwrap());
        assert_eq!(plan.body_size, Size::new(80, 22).unwrap());
        assert_eq!(plan.panes.len(), 2);
        assert_eq!(plan.panes.iter().filter(|pane| pane.active).count(), 1);
        assert_ne!(plan.panes[0].active, plan.panes[1].active);
        assert_eq!(plan.panes[0].frame_row, Some(2));
        assert_eq!(plan.panes[0].content_region.row, 3);
        assert_eq!(plan.panes[0].content_region.column, 0);

        assert_eq!(plan.pane_content_target_at(0, 0), None);
        assert_eq!(plan.pane_content_target_at(1, 0), None);
        assert_eq!(plan.pane_content_target_at(2, 0), None);
        assert_eq!(
            plan.pane_content_target_at(3, 0),
            Some(super::PanePresentationTarget {
                source_index: plan.panes[0].source_index,
                row: 0,
                column: 0,
            })
        );
        let divider_column = plan.panes[0]
            .geometry
            .column
            .saturating_add(plan.panes[0].render_region_size.columns);
        assert_eq!(plan.pane_content_target_at(3, divider_column), None);
    }

    /// Verifies tiny authoritative bounds clip lower presentation layers to
    /// no-op regions instead of exposing out-of-range cursor or overlay cells.
    #[test]
    fn window_presentation_plan_clips_fully_occluded_tiny_bounds() {
        let session = Session::new_default(
            SessionShell::new(PathBuf::from("/bin/sh"), "fallback-bin-sh", true),
            Size::new(1, 1).unwrap(),
        )
        .unwrap();
        let plan = plan_window_presentation(
            session.active_window().unwrap(),
            WindowPresentationOptions {
                group_frame_visible: true,
                window_frame_visible: true,
                window_frame_position: TerminalFramePosition::Top,
                pane_frames_visible: true,
                pane_frame_position: TerminalFramePosition::Top,
            },
        )
        .unwrap();

        assert_eq!(plan.group_frame_row, Some(0));
        assert_eq!(plan.window_frame_row, None);
        assert_eq!(plan.panes[0].frame_row, None);
        assert!(plan.panes[0].render_region.is_empty());
        assert!(plan.panes[0].content_region.is_empty());
        assert_eq!(plan.body_row_at(0), None);
        assert_eq!(plan.pane_content_target_at(0, 0), None);
        assert_eq!(plan.pane(usize::MAX), None);
    }

    /// Verifies a headless client can drive mux-owned copy navigation and use
    /// the resulting invalidation to present a new viewport without product
    /// copy-mode or terminal-loop adapters.
    #[test]
    fn headless_client_drives_copy_state_and_redraw() {
        let mut copy = CopyBuffer::new(
            vec![
                "zero".to_owned(),
                "one".to_owned(),
                "two".to_owned(),
                "three".to_owned(),
            ],
            2,
            2,
            CopyPosition { line: 3, column: 5 },
        )
        .unwrap();
        let action = classify_copy_mode_key_action(b"\x1b[5~").unwrap();
        assert_eq!(action, CopyModeKeyAction::PageUp);
        let outcome = copy.apply_key_action(action);
        assert_eq!(outcome, CopyModeActionOutcome::Updated);
        assert!(outcome.requires_redraw());

        let cycle = plan_headless_attached_client_cycle(
            [AttachedClientEndpointReadiness {
                role: "output",
                input: false,
                output: true,
                readable: false,
                writable: true,
                hangup: false,
                error: false,
            }],
            vec![outcome],
            outcome
                .requires_redraw()
                .then(|| (copy.visible_lines().to_vec(), vec![Vec::new(); 2])),
            0,
        );

        assert_eq!(copy.scroll_top(), 0);
        assert_eq!(cycle.output_decision, AttachedClientOutputDecision::Present);
        assert_eq!(cycle.step.actions, [CopyModeActionOutcome::Updated]);
        assert_eq!(cycle.step.output_lines, ["zero", "one"]);
    }

    /// Verifies mux-owned frame placement preserves authoritative viewport
    /// height for top, bottom, and conditional group frame rows.
    #[test]
    fn frame_rows_are_placed_within_authoritative_height() {
        let mut top = vec!["body-1", "body-2", "body-3"];
        place_window_frame(&mut top, "frame", TerminalFramePosition::Top, 3);
        assert_eq!(top, ["frame", "body-1", "body-2"]);

        let mut bottom = vec!["body-1", "body-2", "body-3"];
        place_window_frame(&mut bottom, "frame", TerminalFramePosition::Bottom, 3);
        assert_eq!(bottom, ["body-1", "body-2", "frame"]);

        let mut group = vec!["body-1", "body-2", "body-3"];
        place_group_frame(&mut group, "group", 3);
        assert_eq!(group, ["group", "body-1", "body-2"]);
    }

    /// Verifies mux-owned sizing reserves frame and divider cells while
    /// retaining a positive body for narrow pane regions.
    #[test]
    fn pane_presentation_sizes_reserve_mux_owned_rows_and_columns() {
        let size = TerminalSize::new(20, 10).unwrap();
        assert_eq!(
            rendered_window_body_size(size, true),
            TerminalSize::new(20, 9).unwrap()
        );

        let left = PaneGeometry {
            index: 0,
            column: 0,
            row: 0,
            columns: 10,
            rows: 5,
        };
        let right = PaneGeometry {
            index: 1,
            column: 10,
            row: 0,
            columns: 10,
            rows: 5,
        };
        let bottom = PaneGeometry {
            index: 2,
            column: 0,
            row: 5,
            columns: 20,
            rows: 5,
        };
        let geometries = [left, right, bottom];

        assert_eq!(
            pane_render_region_size_for_geometry(&left, &geometries),
            TerminalSize::new(9, 4).unwrap()
        );
        assert_eq!(
            pane_content_size_for_geometry(&left, &geometries, true, TerminalFramePosition::Top,),
            TerminalSize::new(9, 3).unwrap()
        );
        assert_eq!(
            pane_canvas_placements(TerminalSize::new(15, 4).unwrap(), &geometries),
            [
                super::PaneCanvasPlacement {
                    source_index: 0,
                    row_start: 0,
                    column_start: 0,
                    pane_rows: 4,
                    pane_columns: 9,
                },
                super::PaneCanvasPlacement {
                    source_index: 1,
                    row_start: 0,
                    column_start: 10,
                    pane_rows: 4,
                    pane_columns: 5,
                },
            ]
        );

        let clipped_then_visible = [
            PaneGeometry {
                index: 0,
                column: 20,
                row: 0,
                columns: 5,
                rows: 4,
            },
            PaneGeometry {
                index: 1,
                column: 0,
                row: 0,
                columns: 5,
                rows: 4,
            },
        ];
        assert_eq!(
            pane_canvas_placements(TerminalSize::new(15, 4).unwrap(), &clipped_then_visible,),
            [super::PaneCanvasPlacement {
                source_index: 1,
                row_start: 0,
                column_start: 0,
                pane_rows: 4,
                pane_columns: 5,
            }]
        );
    }

    /// Verifies pane-frame placement consumes shared split geometry without
    /// depending on product rendering, prompt state, or agent metadata.
    #[test]
    fn pane_frames_merge_only_with_adjacent_horizontal_dividers() {
        let top = PaneGeometry {
            index: 0,
            column: 0,
            row: 0,
            columns: 20,
            rows: 5,
        };
        let bottom = PaneGeometry {
            index: 1,
            column: 0,
            row: 5,
            columns: 20,
            rows: 5,
        };
        let side = PaneGeometry {
            index: 2,
            column: 20,
            row: 0,
            columns: 20,
            rows: 10,
        };
        let geometries = [top, bottom, side];

        assert!(pane_frame_merges_into_divider(
            &bottom,
            &geometries,
            TerminalFramePosition::Top,
        ));
        assert!(pane_frame_merges_into_divider(
            &top,
            &geometries,
            TerminalFramePosition::Bottom,
        ));
        assert!(!pane_frame_merges_into_divider(
            &top,
            &geometries,
            TerminalFramePosition::Top,
        ));
        assert_eq!(
            super::pane_frame_row_for_geometry(&bottom, &geometries, TerminalFramePosition::Top, 2,),
            6
        );
        assert_eq!(
            super::pane_frame_row_for_geometry(&top, &geometries, TerminalFramePosition::Bottom, 2,),
            6
        );
        assert_eq!(
            super::pane_frame_row_for_geometry(
                &side,
                &geometries,
                TerminalFramePosition::Bottom,
                2,
            ),
            11
        );
        assert_eq!(
            super::merged_pane_frame_placements(&geometries, TerminalFramePosition::Top),
            vec![super::MergedPaneFramePlacement {
                pane_index: 1,
                row: 4,
                column_start: 0,
                width: 19,
            }]
        );
    }

    /// Verifies mux divider composition selects stable line, corner, and
    /// junction glyphs without relying on product canvases or mouse types.
    #[test]
    fn pane_divider_glyphs_match_connection_shapes() {
        assert_eq!(pane_divider_glyph(true, true, false, false), '│');
        assert_eq!(pane_divider_glyph(false, false, true, true), '─');
        assert_eq!(pane_divider_glyph(false, true, false, true), '┌');
        assert_eq!(pane_divider_glyph(true, true, true, true), '┼');

        let geometries = [
            PaneGeometry {
                index: 0,
                column: 0,
                row: 0,
                columns: 10,
                rows: 5,
            },
            PaneGeometry {
                index: 1,
                column: 10,
                row: 0,
                columns: 10,
                rows: 5,
            },
        ];
        let cells = pane_divider_cells(&geometries, true);
        assert_eq!(cells.len(), 5);
        assert!(cells.iter().all(|cell| cell.column == 9));
    }
}
