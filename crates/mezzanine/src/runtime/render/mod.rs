//! Runtime Render implementation.
//!
//! This module owns the runtime render boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

use crate::runtime::RuntimeAgentPromptProviderInfoRefresh;
use crate::ui::selector::SelectorExtraCandidate;
use mez_mux::input::{
    GroupFocusTarget, MouseBorderCell, MousePaneRegion, MouseWindowFrameCell, MuxAction,
    PasteBufferTarget, WindowFocusTarget, key_chord_input_bytes,
};
#[cfg(test)]
use mez_mux::overlay::{
    OVERLAY_ACTIVE_SELECTOR as DISPLAY_OVERLAY_ACTIVE_SELECTOR,
    OVERLAY_INACTIVE_SELECTOR as DISPLAY_OVERLAY_INACTIVE_SELECTOR,
    overlay_rendered_selection_start,
};
use mez_mux::overlay::{
    OverlaySelectionKind, apply_overlay_scroll_delta, clamp_overlay_scroll,
    overlay_content_line_index_for_view_row, overlay_copy_selection, overlay_footer,
    overlay_line_prefix_columns, overlay_link_rendition, overlay_render_lines,
    overlay_rendered_line_style_spans, overlay_scroll_page_rows,
    overlay_selection_index_at_position, overlay_text_at, overlay_visible_line_indices,
};

use super::service_state::{
    RunningShellTransactionKind, RuntimeDisplayOverlay, RuntimeLiveOverlaySourceKind,
    RuntimeMouseClickState, RuntimePaneAgentStatusSelector, RuntimePrimaryPromptInput,
    RuntimeRecordBrowserOverlayFrame, RuntimeRecordBrowserOverlaySource,
};
use super::{
    AgentShellVisibility, AgentTurnRecord, AgentTurnState, AttachedClientStepApplication,
    AttachedTerminalClientStepPlan, ClientViewRole, ClipboardEffectIntent, ClipboardPasteSource,
    ClipboardPasteSourceKind, ClipboardPolicy, ClipboardWritePlan, CopyMode, CopyModeKeyAction,
    EffectiveConfig, EventKind, HostClipboard, KeyBindings, KeyChord, MezError, MouseAction,
    MouseResizeDragState, MouseSelectionDragState, MouseWindowActionFrameCell, PaneDescriptor,
    PaneInputDispatch, PaneNavigationDirection, PaneSurfaceKind, PasteBuffers,
    ReadlineInputDecoder, ReadlineOutcome, ReadlinePrompt, ReadlinePromptKind,
    RenderInvalidationReason, RenderedClientView, Result, RuntimeAgentPromptInput,
    RuntimeCommandBinding, RuntimePaneStatusProviderCache, RuntimeSessionService,
    RuntimeSideEffect, RuntimeStatusPillCache, RuntimeStatusPillDefinition, RuntimeTransition,
    Size, SplitDirection, TerminalClientLoopAction, TerminalClientLoopConfig, TerminalFrameContext,
    TerminalScreen, WindowFrameAction, current_unix_millis, current_unix_seconds, json_escape,
    mouse_action_name, mux_action_command_prompt_prefill, mux_action_name,
    pane_navigation_direction, render_attached_client_view_with_screen_and_row_resolvers,
    runtime_agent_shell_command_response_json, runtime_agent_turn_duration_display,
    runtime_agent_turn_state_name, runtime_approval_policy_name, runtime_copy_position_for_view,
    runtime_fit_status_line, runtime_paste_bytes, select_clipboard_paste_source,
    window_frame_action_pillbox_cells, window_frame_pillbox_cells,
};
/// Maximum elapsed time between two pane-content clicks recognized as a double click.
const DOUBLE_CLICK_WORD_SELECTION_WINDOW_MS: u64 = 500;
/// How long the copied-word highlight remains visible after a double click.
const DOUBLE_CLICK_WORD_SELECTION_HIGHLIGHT_MS: u64 = 500;

/// A retained display obligation, independent of receipt and persistence ownership.
/// Backoff caps cadence rather than attempts; only installation or retirement
/// discharges the original pane/conversation obligation.
#[derive(Debug, Clone)]
pub(super) struct RuntimeSteeringPresentationRetry {
    /// Earliest eligible ordinary drain, including drains caused by idle cleanup.
    pub(super) next_attempt_at: std::time::Instant,
    /// Saturating backoff exponent, not a remaining lifetime attempt budget.
    pub(super) backoff: u8,
    /// Whether the bounded source-free unavailability event reached its sink.
    pub(super) diagnostic_emitted: bool,
}

mod streaming_projection_outcome;
pub(crate) use streaming_projection_outcome::{
    RuntimeStreamingSayProjectionApplyOutcome, RuntimeStreamingSayProjectionRejection,
};

/// Exact client and pane generations used to validate one rendered primary view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeClientRenderIdentity {
    /// Attached primary whose navigation supplies the rendered window.
    pub(crate) view_source_client_id: mez_core::ids::ClientId,
    pub(crate) window_id: String,
    pub(crate) navigation_revision: u64,
    pub(crate) layout_revision: u64,
    pub(crate) presentation_revision: u64,
    /// Opaque active-editor lease identity when an editor owns the active pane.
    pub(crate) external_editor_session: Option<(String, String)>,
    pub(crate) pane_render_generations: Vec<(String, u64)>,
}

/// Immutable presentation configuration replaced atomically on config reload.
///
/// Parsing builds a complete value before the live component changes, so an
/// invalid option cannot leave cursor, frame-status, or render pacing policy
/// partially updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimePresentationSettings {
    /// Whether window frame rows are rendered.
    window_frames_enabled: bool,
    /// Window frame template rendered around each visible window.
    window_frame_template: String,
    /// Template rendered at the right side of a window frame.
    window_frame_right_status_template: String,
    /// Command-backed window status pill definitions keyed by pill name.
    window_status_pill_definitions: std::collections::BTreeMap<String, RuntimeStatusPillDefinition>,
    /// Placement of the window frame row.
    window_frame_position: TerminalFramePosition,
    /// Visual treatment of the window frame row.
    window_frame_style: TerminalFrameStyle,
    /// Window fields eligible for template expansion.
    window_frame_visible_fields: Vec<String>,
    /// Whether pane frame rows are rendered.
    pane_frames_enabled: bool,
    /// Pane frame template rendered around each visible pane.
    pane_frame_template: String,
    /// Typed title-adjacent and right-aligned pane status configuration.
    pub(super) pane_status: crate::host::terminal::PaneStatusConfig,
    /// Placement of pane frame rows.
    pane_frame_position: TerminalFramePosition,
    /// Visual treatment of pane frame rows.
    pane_frame_style: TerminalFrameStyle,
    /// Pane fields eligible for template expansion.
    pane_frame_visible_fields: Vec<String>,
    /// Cursor shape used for the focused terminal client.
    terminal_cursor_style: mez_mux::presentation::TerminalCursorStyle,
    /// Whether the focused terminal cursor blinks.
    terminal_cursor_blink: bool,
    /// Cursor blink interval in milliseconds.
    terminal_cursor_blink_interval_ms: u64,
    /// Resize-event debounce interval in milliseconds.
    terminal_resize_debounce_ms: u64,
    /// Maximum attached-client render frequency.
    terminal_render_rate_limit_fps: u64,
    /// Maximum display width for product-owned agent rows.
    terminal_agent_wrap_column_cap: usize,
    /// Whether structured log projections show captured occurrence timestamps.
    pub(super) terminal_agent_log_timestamps: bool,
    /// Validated immutable clock format shared by screens and projection workers.
    terminal_agent_log_timestamp_format: mez_core::presentation::LogTimestampFormat,
    /// Whether optional terminal animation is disabled.
    terminal_reduced_motion: bool,
    /// Whether passive Mezzanine chrome is configured to be hidden.
    terminal_zen_mode: bool,
    /// Transient focus-label lifetime in milliseconds; zero disables labels.
    terminal_zen_focus_label_duration_ms: u64,
    /// Whether provisional provider output is rendered while it arrives.
    terminal_streaming_output: bool,
    /// Whether Mez-owned readline prompts may request enhanced keyboard input.
    terminal_enhanced_keyboard_reporting: bool,
    /// Whether completion-attention title pills alternate their attention color.
    terminal_completion_attention_flashing: bool,
    /// Resolved color and rendition policy for product UI surfaces.
    ui_theme: UiTheme,
    /// Structured blocking-editor candidates used by explicit edit actions.
    external_editor: crate::runtime::RuntimeExternalEditorConfig,
    /// Configured mux key chords.
    key_bindings: KeyBindings,
    /// Configured prefix-table command bindings keyed by chord.
    command_bindings: std::collections::BTreeMap<KeyChord, RuntimeCommandBinding>,
    /// Clipboard policy used for OSC 52 terminal writes.
    terminal_clipboard: ClipboardPolicy,
}

impl Default for RuntimePresentationSettings {
    fn default() -> Self {
        Self {
            window_frames_enabled: true,
            window_frame_template: crate::host::terminal::DEFAULT_WINDOW_FRAME_TEMPLATE.to_string(),
            window_frame_right_status_template:
                crate::host::terminal::DEFAULT_WINDOW_FRAME_RIGHT_STATUS_TEMPLATE.to_string(),
            window_status_pill_definitions: std::collections::BTreeMap::new(),
            window_frame_position: TerminalFramePosition::Bottom,
            window_frame_style: TerminalFrameStyle::Default,
            window_frame_visible_fields: crate::host::terminal::DEFAULT_WINDOW_FRAME_VISIBLE_FIELDS
                .iter()
                .map(|field| (*field).to_string())
                .collect(),
            pane_frames_enabled: true,
            pane_frame_template: crate::host::terminal::DEFAULT_PANE_FRAME_TEMPLATE.to_string(),
            pane_status: crate::host::terminal::PaneStatusConfig::default(),
            pane_frame_position: TerminalFramePosition::Top,
            pane_frame_style: TerminalFrameStyle::Default,
            pane_frame_visible_fields: crate::host::terminal::DEFAULT_PANE_FRAME_VISIBLE_FIELDS
                .iter()
                .map(|field| (*field).to_string())
                .collect(),
            terminal_cursor_style: mez_mux::presentation::TerminalCursorStyle::Block,
            terminal_cursor_blink: false,
            terminal_cursor_blink_interval_ms: 500,
            terminal_resize_debounce_ms: 200,
            terminal_render_rate_limit_fps: 30,
            terminal_agent_wrap_column_cap: crate::host::terminal::DEFAULT_AGENT_WRAP_COLUMN_CAP,
            terminal_agent_log_timestamps: false,
            terminal_agent_log_timestamp_format:
                mez_core::presentation::LogTimestampFormat::default(),
            terminal_reduced_motion: false,
            terminal_zen_mode: false,
            terminal_zen_focus_label_duration_ms: 1000,
            terminal_streaming_output: true,
            terminal_enhanced_keyboard_reporting: false,
            terminal_completion_attention_flashing: true,
            ui_theme: UiTheme::default(),
            external_editor: crate::runtime::RuntimeExternalEditorConfig::default(),
            key_bindings: KeyBindings::default(),
            command_bindings: std::collections::BTreeMap::new(),
            terminal_clipboard: ClipboardPolicy::External,
        }
    }
}

impl RuntimePresentationSettings {
    /// Captures optional log geometry and semantic style for one agent screen.
    /// Process screens and editable composer geometry do not consume this policy.
    pub(crate) fn log_frame_settings(
        &self,
    ) -> (
        mez_core::presentation::LogFramePolicy,
        mez_terminal::GraphicRendition,
    ) {
        (
            mez_core::presentation::LogFramePolicy {
                timestamps: self.terminal_agent_log_timestamps,
                wrap_cap: self.terminal_agent_wrap_column_cap,
                timestamp_format: self.terminal_agent_log_timestamp_format.clone(),
            },
            self.ui_theme.agent_framing_rendition(),
        )
    }

    /// Returns the geometry-affecting frame policy after zen-mode suppression.
    fn effective_frame_geometry(
        &self,
        group_frame_available: bool,
    ) -> (
        bool,
        Option<TerminalFramePosition>,
        Option<TerminalFramePosition>,
    ) {
        let chrome_visible = !self.terminal_zen_mode;
        (
            chrome_visible && group_frame_available,
            (chrome_visible && self.window_frames_enabled).then_some(self.window_frame_position),
            (chrome_visible && self.pane_frames_enabled).then_some(self.pane_frame_position),
        )
    }

    /// Classifies the client repaint required by one resolved settings replacement.
    pub(crate) fn invalidation_reason(
        &self,
        replacement: &Self,
    ) -> Option<RenderInvalidationReason> {
        if self == replacement {
            None
        } else if self.requires_full_redraw(replacement) {
            Some(RenderInvalidationReason::FullRedraw)
        } else {
            Some(RenderInvalidationReason::Configuration)
        }
    }

    /// Reports whether changed settings affect retained cells or presentation geometry.
    fn requires_full_redraw(&self, replacement: &Self) -> bool {
        self.window_frames_enabled != replacement.window_frames_enabled
            || self.window_frame_template != replacement.window_frame_template
            || self.window_frame_right_status_template
                != replacement.window_frame_right_status_template
            || self.window_status_pill_definitions != replacement.window_status_pill_definitions
            || self.window_frame_position != replacement.window_frame_position
            || self.window_frame_style != replacement.window_frame_style
            || self.window_frame_visible_fields != replacement.window_frame_visible_fields
            || self.pane_frames_enabled != replacement.pane_frames_enabled
            || self.pane_frame_template != replacement.pane_frame_template
            || self.pane_status != replacement.pane_status
            || self.pane_frame_position != replacement.pane_frame_position
            || self.pane_frame_style != replacement.pane_frame_style
            || self.pane_frame_visible_fields != replacement.pane_frame_visible_fields
            || self.terminal_agent_wrap_column_cap != replacement.terminal_agent_wrap_column_cap
            || self.terminal_agent_log_timestamps != replacement.terminal_agent_log_timestamps
            || self.terminal_agent_log_timestamp_format
                != replacement.terminal_agent_log_timestamp_format
            || self.terminal_reduced_motion != replacement.terminal_reduced_motion
            || self.terminal_zen_mode != replacement.terminal_zen_mode
            || self.terminal_streaming_output != replacement.terminal_streaming_output
            || self.terminal_completion_attention_flashing
                != replacement.terminal_completion_attention_flashing
            || self.ui_theme != replacement.ui_theme
    }

    /// Reports whether live provider output is enabled after motion policy is applied.
    pub(crate) fn effective_agent_streaming_output(&self) -> bool {
        self.terminal_streaming_output && !self.terminal_reduced_motion
    }

    /// Parses one complete presentation settings replacement.
    pub(crate) fn from_config(
        root: &serde_json::Value,
        effective: &EffectiveConfig,
        layers: &[crate::config::ConfigLayer],
    ) -> Result<Self> {
        let key_bindings = crate::runtime::runtime_key_bindings_from_config(root)?;
        let command_bindings =
            crate::runtime::runtime_command_bindings_from_effective(root, effective)?;
        crate::runtime::runtime_validate_key_binding_collisions(&key_bindings, &command_bindings)?;
        Ok(Self {
            window_frames_enabled: crate::runtime::runtime_window_frames_enabled_from_config(root)?,
            window_frame_template: crate::runtime::runtime_window_frame_template_from_config(root)?,
            window_frame_right_status_template:
                crate::runtime::runtime_window_frame_right_status_template_from_config(root)?,
            window_status_pill_definitions:
                crate::runtime::runtime_status_pill_definitions_from_config(root)?,
            window_frame_position: crate::runtime::runtime_window_frame_position_from_config(root)?,
            window_frame_style: crate::runtime::runtime_window_frame_style_from_config(root)?,
            window_frame_visible_fields:
                crate::runtime::runtime_window_frame_visible_fields_from_config(root)?,
            pane_frames_enabled: crate::runtime::runtime_pane_frames_enabled_from_config(root)?,
            pane_frame_template: crate::runtime::runtime_pane_frame_template_from_config(root)?,
            pane_status: crate::runtime::config::runtime_pane_status_config_from_effective(
                root, effective, layers,
            )?,
            pane_frame_position: crate::runtime::runtime_pane_frame_position_from_config(root)?,
            pane_frame_style: crate::runtime::runtime_pane_frame_style_from_config(root)?,
            pane_frame_visible_fields:
                crate::runtime::runtime_pane_frame_visible_fields_from_config(root)?,
            terminal_cursor_style: crate::runtime::runtime_terminal_cursor_style_from_config(root)?,
            terminal_cursor_blink: crate::runtime::runtime_terminal_cursor_blink_from_config(root)?,
            terminal_cursor_blink_interval_ms:
                crate::runtime::runtime_terminal_cursor_blink_interval_ms_from_config(root)?,
            terminal_resize_debounce_ms:
                crate::runtime::runtime_terminal_resize_debounce_ms_from_config(root)?,
            terminal_render_rate_limit_fps:
                crate::runtime::runtime_terminal_render_rate_limit_fps_from_config(root)?,
            terminal_agent_wrap_column_cap:
                crate::runtime::runtime_terminal_agent_wrap_column_cap_from_config(root)?,
            terminal_agent_log_timestamps:
                crate::runtime::runtime_terminal_agent_log_timestamps_from_config(root)?,
            terminal_agent_log_timestamp_format:
                crate::runtime::config::runtime_terminal_agent_log_timestamp_format_from_config(
                    root,
                )?,
            terminal_reduced_motion: crate::runtime::runtime_terminal_reduced_motion_from_config(
                root,
            )?,
            terminal_zen_mode: crate::runtime::runtime_terminal_zen_mode_from_config(root)?,
            terminal_zen_focus_label_duration_ms:
                crate::runtime::runtime_terminal_zen_focus_label_duration_ms_from_config(root)?,
            terminal_streaming_output:
                crate::runtime::runtime_terminal_streaming_output_from_config(root)?,
            terminal_enhanced_keyboard_reporting:
                crate::runtime::runtime_terminal_enhanced_keyboard_reporting_from_config(root)?,
            terminal_completion_attention_flashing:
                crate::runtime::runtime_terminal_completion_attention_flashing_from_config(root)?,
            ui_theme: crate::runtime::runtime_ui_theme_from_config(root)?,
            external_editor: crate::runtime::runtime_external_editor_config_from_config(root)?,
            key_bindings,
            command_bindings,
            terminal_clipboard: crate::runtime::runtime_terminal_clipboard_from_config(root)?,
        })
    }
}

/// Owns paste-buffer, host-clipboard, and copy-mode presentation state.
#[derive(Debug)]
struct RuntimeCopyPresentationState {
    /// Named internal paste buffers and their bounded contents.
    paste_buffers: PasteBuffers,
    /// Buffer selected as the implicit copy and paste target.
    active_paste_buffer: Option<String>,
    /// Configured desktop clipboard adapter.
    host_clipboard: HostClipboard,
    /// Monotonic identity assigned to the newest host clipboard paste request.
    host_clipboard_paste_generation: u64,
    /// Newest destination awaiting a matching worker completion.
    pending_host_clipboard_paste: Option<(u64, crate::runtime::HostClipboardPasteTarget)>,
    /// Coalesced host clipboard work awaiting the external worker.
    pending_host_clipboard_reads: Vec<crate::runtime::RuntimeSideEffect>,
    /// Interactive copy modes keyed by pane and independently retained surface.
    active_copy_modes: std::collections::BTreeMap<(String, PaneSurfaceKind), CopyMode>,
    /// Pane surfaces using copy mode only as transient mouse scrollback.
    scrollback_copy_mode_panes: std::collections::BTreeSet<(String, PaneSurfaceKind)>,
}

impl Default for RuntimeCopyPresentationState {
    fn default() -> Self {
        Self {
            paste_buffers: PasteBuffers::default_limit(),
            active_paste_buffer: None,
            host_clipboard: HostClipboard::system(),
            host_clipboard_paste_generation: 0,
            pending_host_clipboard_paste: None,
            pending_host_clipboard_reads: Vec::new(),
            active_copy_modes: std::collections::BTreeMap::new(),
            scrollback_copy_mode_panes: std::collections::BTreeSet::new(),
        }
    }
}

/// Owns product presentation configuration and mutable client interaction state.
///
/// Fields are private to the render component and its descendants. Other
/// runtime components cross this boundary through narrow methods instead of
/// reaching into the session coordinator's former shared field bag.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RuntimeAgentShellPreviewOwner {
    /// Turn that owns the running shell action.
    pub(crate) turn_id: String,
    /// Stable action identity within the turn.
    pub(crate) action_id: String,
    /// Exact shell transaction marker fencing stale output.
    pub(crate) marker: String,
}

/// Latest transient output retained for one running shell action.
#[derive(Debug, Clone)]
struct RuntimeAgentShellPreview {
    /// Pane-local order assigned when this owner first appears.
    first_seen_order: u64,
    /// Original observed structured output component, retained across revisions.
    entry: mez_core::presentation::PresentationEntry,
    /// Positive producer proof that this bounded source includes its beginning.
    starts_at_entry: bool,
    /// Monotonic producer revision accepted for this owner.
    revision: u64,
    /// Sanitized logical source rows reflowed at the current pane width.
    lines: Vec<String>,
}

/// Pane-local projection of independently owned live shell previews.
///
/// `baseline_screen` contains durable presentation without these previews.
/// Runtime-owned lineage identifies the exact composite generation currently
/// installed without retaining another complete screen snapshot.
#[derive(Debug, Clone)]
struct RuntimeAgentShellPreviewPresentation {
    /// Source/cleanup freshness only, never execution or painting authority.
    snapshot_current: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Conversation that owns both retained screen generations.
    conversation_id: String,
    /// Runtime-owned lineage of the exact composite screen currently installed.
    installed_lineage: u64,
    /// Durable pane generation onto which previews are projected.
    baseline_screen: std::sync::Arc<TerminalScreen>,
    /// Physical rows occupied by the installed preview suffix.
    transient_rows: usize,
    /// Next pane-local first-seen order.
    next_order: u64,
    /// Independently mutable previews keyed by exact shell owner.
    previews: std::collections::BTreeMap<RuntimeAgentShellPreviewOwner, RuntimeAgentShellPreview>,
    /// Settled owners whose final tail remains until the next durable pane write.
    settled_owners: std::collections::BTreeSet<RuntimeAgentShellPreviewOwner>,
    /// Exact cancelled sources still owned until their cleanup screen commits.
    retirement_requested: std::collections::BTreeSet<RuntimeAgentShellPreviewOwner>,
    /// No suffix authority: only an eligible canonical rebuild can advance.
    retirement_refused: bool,
    /// Observed unavailable replay at (source revision, screen lineage).
    replay_unavailable: Option<(u64, u64)>,
}

/// Exact executor-owned progress component projected into one agent pane.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RuntimeActionPresentationProgressKey {
    turn_id: String,
    action_id: String,
    execution: mez_agent::ActionPresentationExecutionIdentity,
    component: mez_agent::ActionPresentationComponentIdentity,
}

/// Latest bounded source retained for one exact executor progress component.
#[derive(Debug, Clone)]
struct RuntimeActionPresentationProgressComponent {
    first_seen_order: u64,
    /// Immutable observed component provenance, not executor timing evidence.
    entry: mez_core::presentation::PresentationEntry,
    revision: u64,
    source: String,
    source_truncated: bool,
}

/// Render-affecting context captured by an executor-progress projection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeActionPresentationProjectionContext {
    size: Size,
    settings: RuntimePresentationSettings,
    visibility: mez_agent::AgentShellVisibility,
    debug: bool,
    trace: bool,
    shell_view: bool,
}

/// Pane-local executor progress composed over provider and shell-preview output.
///
/// The baseline excludes every executor component. Exact conversation and
/// screen lineage prevent stale attempts, cancellation, or conversation
/// replacement from rolling back unrelated pane content.
#[derive(Debug, Clone)]
struct RuntimeActionPresentationProgressPresentation {
    /// Observational freshness only: mutation/discharge invalidates old clones.
    /// This never authorizes painting, execution, cancellation or cleanup.
    snapshot_current: std::sync::Arc<std::sync::atomic::AtomicBool>,
    conversation_id: String,
    installed_lineage: u64,
    baseline_screen: std::sync::Arc<TerminalScreen>,
    /// Physical rows occupied by the installed executor-progress suffix.
    transient_rows: usize,
    projected_context: RuntimeActionPresentationProjectionContext,
    next_order: u64,
    components: std::collections::BTreeMap<
        RuntimeActionPresentationProgressKey,
        RuntimeActionPresentationProgressComponent,
    >,
    promoted_components: std::collections::BTreeMap<
        RuntimeActionPresentationProgressKey,
        RuntimeActionPresentationProgressComponent,
    >,
    /// Exact bounded cleanup intent; these sources cannot promote or suppress.
    retirement_requested: std::collections::BTreeSet<RuntimeActionPresentationProgressKey>,
    /// Optional paint failure belongs to this source, never canonical execution.
    retirement_error: Option<Box<MezError>>,
    /// Optional cleanup cadence, independent of turn/execution lifetime.
    retirement_retry_at: Option<std::time::Instant>,
    /// Suffix refusal is distinct from a transient install failure.
    retirement_refused: bool,
    /// Observed unavailable replay at (source revision, screen lineage).
    replay_unavailable: Option<(u64, u64)>,
}

impl RuntimeActionPresentationProgressPresentation {
    /// Invalidates snapshots before canonical source or cleanup intent changes.
    fn advance_snapshot_fence(&mut self) {
        self.snapshot_current
            .store(false, std::sync::atomic::Ordering::Release);
        self.snapshot_current = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    }

    /// Rejects a superseded/discharged clone even when its pane slot is absent.
    fn snapshot_is_current(&self) -> bool {
        self.snapshot_current
            .load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Outcome of optional progress cleanup, including partial committed owners.
/// Retained sources stay in the existing bounded pane owner; this value grants
/// neither worker cancellation nor authority over an unowned terminal suffix.
#[derive(Debug, Default)]
pub(crate) struct RuntimeActionProgressRetirement {
    /// Components actually removed from canonical presentation ownership.
    pub(crate) retired: usize,
    /// Matching components still owned with explicit cleanup intent.
    pub(crate) retained: usize,
    /// Per-pane failures; earlier successful removals are not lost on error.
    pub(crate) errors: Vec<(String, MezError)>,
}

/// Released divider-layout outcome awaiting debounce consumption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RuntimePendingDividerLayoutCommit {
    /// A released divider gesture did not change layout geometry.
    NoChange,
    /// A released divider gesture changed one window's layout geometry.
    Changed { window_id: String },
}

/// Transient terminal interaction state owned by one exact client.
///
/// The runtime still projects these values through the legacy presentation
/// fields while applying one client operation. The keyed copy is authoritative
/// between operations, which prevents another client from inheriting prompts,
/// overlays, prefix state, or incomplete mouse gestures.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RuntimeClientPresentationState {
    primary_prompt_input: Option<RuntimePrimaryPromptInput>,
    primary_prefix_key_pending: bool,
    primary_display_overlay: Option<RuntimeDisplayOverlay>,
    /// Exact pager replacement identity retained separately for each client.
    primary_display_overlay_generation: u32,
    zen_focus_labels: RuntimeZenFocusLabelState,
    agent_prompt_inputs: RuntimeAgentPromptInputs,
    active_copy_modes: std::collections::BTreeMap<(String, PaneSurfaceKind), CopyMode>,
    scrollback_copy_mode_panes: std::collections::BTreeSet<(String, PaneSurfaceKind)>,
    mouse_resize_drag_state: Option<MouseResizeDragState>,
    mouse_resize_drag_window_id: Option<String>,
    mouse_resize_drag_changed: bool,
    mouse_resize_drag_baseline_view: Option<std::sync::Arc<RenderedClientView>>,
    mouse_resize_drag_baseline_border_cells: Vec<MouseBorderCell>,
    mouse_resize_drag_baseline_geometries: Vec<crate::runtime::PaneGeometry>,
    pending_divider_layout_commit: Option<RuntimePendingDividerLayoutCommit>,
    mouse_selection_drag_state: Option<MouseSelectionDragState>,
    last_mouse_click_state: Option<RuntimeMouseClickState>,
    deferred_word_copy_cleanup: Option<(String, PaneSurfaceKind, CopyMode, u64)>,
    pressed_window_action: Option<WindowFrameAction>,
    primary_error_status_overlay: Option<String>,
    pane_agent_status_selector: Option<RuntimePaneAgentStatusSelector>,
    presentation_revision: u64,
}

/// Per-pane prompt handles shared between client projections until one exact
/// pane is edited.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RuntimeAgentPromptInputs(
    std::collections::BTreeMap<String, RuntimeAgentPromptInputHandle>,
);

impl std::ops::Deref for RuntimeAgentPromptInputs {
    type Target = std::collections::BTreeMap<String, RuntimeAgentPromptInputHandle>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for RuntimeAgentPromptInputs {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeAgentPromptInputHandle(std::sync::Arc<RuntimeAgentPromptInput>);

impl From<RuntimeAgentPromptInput> for RuntimeAgentPromptInputHandle {
    fn from(input: RuntimeAgentPromptInput) -> Self {
        Self(std::sync::Arc::new(input))
    }
}

impl RuntimeAgentPromptInputHandle {
    fn into_inner(self) -> RuntimeAgentPromptInput {
        std::sync::Arc::try_unwrap(self.0).unwrap_or_else(|input| (*input).clone())
    }

    #[cfg(test)]
    fn shares_storage_with(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl std::ops::Deref for RuntimeAgentPromptInputHandle {
    type Target = RuntimeAgentPromptInput;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for RuntimeAgentPromptInputHandle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        std::sync::Arc::make_mut(&mut self.0)
    }
}

/// Pane, turn, conversation, response group and action ordinal for log ordering.
type RuntimeProviderLogOrdinal = (
    String,
    String,
    String,
    mez_agent::ContextExecutionGroupId,
    usize,
);

/// Immutable action/result source and installation metadata for one queued
/// verbose result. Naming the existing tuple changes neither storage nor order.
type RuntimeQueuedProviderResult = (
    crate::runtime::AgentAction,
    mez_agent::ActionResult,
    String,
    mez_core::presentation::PresentationEntry,
    Option<String>,
    bool,
);

#[derive(Debug, Default)]
pub(crate) struct RuntimePresentationComponent {
    /// Current atomically replaceable presentation configuration.
    pub(super) settings: RuntimePresentationSettings,
    /// Temporary pane-scoped immutable provenance, not a retained event store.
    /// Heap ownership keeps new metadata out of large actor/future stack frames.
    occurrence_override: Option<Box<(String, mez_core::presentation::PresentationEntry)>>,
    /// Injectable local occurrence clock; absent uses the actor wall clock.
    /// This seam never affects catalog, execution, or provider clocks.
    #[cfg(test)]
    pub(super) occurrence_clock_millis: Option<Option<i64>>,
    /// Test-only countdown to a single failure before durable screen installation.
    #[cfg(test)]
    pub(super) agent_install_failure_countdown: Option<usize>,
    /// One-shot provider install refusal after all transient layers are prepared.
    #[cfg(test)]
    pub(super) reject_next_streaming_composite_install: bool,
    /// Test-only sustained preinstall failure until explicitly released.
    #[cfg(test)]
    pub(super) agent_install_failure_held: bool,
    /// Optional accepted-entry target for the existing test-only install cut.
    #[cfg(test)]
    pub(super) agent_install_failure_target: Option<(String, String)>,
    /// One-shot fault at outbound settlement, after real send acceptance.
    #[cfg(test)]
    reject_next_settled_outbound_projection: bool,
    /// Client renders deferred until the current runtime operation succeeds.
    deferred_render_effects: Vec<RuntimeSideEffect>,
    /// Generation-keyed immutable visible rows for pane composition.
    pane_styled_row_cache: std::cell::RefCell<RuntimePaneStyledRowCache>,
    /// Bounded geometry-plan cache for the current window snapshot.
    window_presentation_plan_cache: std::cell::RefCell<RuntimeWindowPresentationPlanCache>,
    /// Cached output for command-backed window status pills.
    window_status_pill_cache: std::cell::RefCell<RuntimeStatusPillCache>,
    /// Cached output and bounded work for admitted pane-scoped status providers.
    pub(super) pane_status_provider_cache: std::cell::RefCell<RuntimePaneStatusProviderCache>,
    /// Exact-client transient interaction state retained between operations.
    client_states:
        std::collections::HashMap<mez_core::ids::ClientId, RuntimeClientPresentationState>,
    /// Client whose state is currently projected through the compatibility fields.
    projected_client_id: Option<mez_core::ids::ClientId>,
    /// Copy, paste-buffer, and host-clipboard state.
    copy: RuntimeCopyPresentationState,
    /// Active agent prompt editor state keyed by pane id.
    agent_prompt_inputs: RuntimeAgentPromptInputs,
    /// Exact prompt snapshots retained while an external editor owns a pane.
    external_agent_prompt_edits:
        std::collections::BTreeMap<String, external_prompt::RuntimeAgentPromptEditSnapshot>,
    /// Provider refreshes submitted from agent prompts awaiting actor dispatch.
    pending_agent_prompt_provider_info_refreshes: Vec<RuntimeAgentPromptProviderInfoRefresh>,
    /// Deferred slash commands submitted from agent prompts awaiting dispatch.
    pending_deferred_agent_commands: Vec<crate::runtime::RuntimeAgentCommandDispatch>,
    /// Prompt history preparations awaiting actor-to-worker handoff.
    pending_agent_prompt_history: Vec<crate::runtime::RuntimeAgentHistoryPreparationDispatch>,
    /// Deferred record-browser refreshes awaiting dispatch, newest per key.
    pending_record_browser_refreshes: Vec<crate::runtime::RuntimeRecordBrowserRefreshDispatch>,
    /// Per-key refresh generations used to drop superseded rebuilt pages.
    record_browser_refresh_generations: std::collections::BTreeMap<String, u64>,
    /// Per-key refresh intents describing what the claimed rebuild does.
    record_browser_refresh_intents:
        std::collections::BTreeMap<String, crate::runtime::RuntimeRecordBrowserRefreshIntent>,
    /// Per-key filter targets whose rebuilt page has not installed yet.
    ///
    /// A filter key derives its target from the displayed source, so a second
    /// key arriving before the first page settles composes with the target the
    /// first one is still fetching. The entry clears when that claim settles.
    record_browser_pending_targets: std::collections::BTreeMap<
        String,
        crate::runtime::service_state::RuntimeRecordBrowserOverlaySource,
    >,
    /// Background selector discoveries keyed by exact client and pane owner.
    agent_prompt_selector_refreshes: std::collections::HashMap<
        (mez_core::ids::ClientId, String),
        RuntimeAgentSelectorCandidateRefresh,
    >,
    /// Fences retained catalogs when a backing store or discovery root changes.
    agent_prompt_selector_source_epoch: u64,
    /// Bounded selector-refresh workers owned by this presentation state.
    agent_prompt_selector_refresh_pool: Option<selector_pool::RuntimeAgentSelectorRefreshPool>,
    /// Pane-local owner-aware transient shell-output projections.
    agent_shell_output_previews:
        std::collections::BTreeMap<String, RuntimeAgentShellPreviewPresentation>,
    /// Executor-owned action progress, separate from provider and shell-preview state.
    action_presentation_progress:
        std::collections::BTreeMap<String, RuntimeActionPresentationProgressPresentation>,
    /// Fair bounded cleanup traversal; no action or provider scheduling authority.
    action_progress_retirement_cursor: Option<String>,
    /// Fair bounded traversal of existing cancelled-preview cleanup owners.
    shell_preview_retirement_cursor: Option<String>,
    /// Final receipt-owned suffix; source and delivery authority stay in the agent.
    pub(in crate::runtime) pending_steering_suffixes:
        std::collections::BTreeMap<String, (String, u64, usize)>,
    /// Settled occurrences installed once on the current conversation surface.
    pub(super) presented_steering_receipts: std::collections::BTreeSet<(String, String, String)>,
    /// Retained display-only obligations, one per original pane/conversation.
    pub(super) steering_presentation_retries:
        std::collections::BTreeMap<(String, String), RuntimeSteeringPresentationRetry>,
    /// Last attempted owner for fair bounded ordinary-drain retry selection.
    pub(super) steering_presentation_retry_cursor: (String, String),
    /// Source-backed provider `say` output awaiting validated completion.
    agent_streaming_say_presentations:
        std::collections::BTreeMap<String, RuntimeStreamingSayPresentation>,
    /// Final say kept visible but unpersisted until runtime-visible actions settle.
    agent_pending_final_say_previews:
        std::collections::BTreeMap<String, RuntimePendingFinalSayPreview>,
    /// Streamed action indices already installed as validated presentation.
    agent_promoted_streaming_say_actions:
        std::collections::BTreeMap<(String, String), std::collections::BTreeSet<usize>>,
    /// Exact provider responses whose ordinary MAAP source has already settled.
    pub(super) agent_settled_provider_log_groups:
        std::collections::BTreeSet<(String, String, String, mez_agent::ContextExecutionGroupId)>,
    /// Deferred say ordinals already appended for one exact provider response.
    pub(super) agent_deferred_provider_progress: std::collections::BTreeSet<(
        String,
        String,
        String,
        mez_agent::ContextExecutionGroupId,
        usize,
    )>,
    /// Unshown say ordinals retired after a failed or interrupted response.
    pub(super) agent_retired_provider_says: std::collections::BTreeSet<RuntimeProviderLogOrdinal>,
    /// Installed thinking prefixes of compound headers, fenced by exact response
    /// and ordinal. A failed header retry cannot append its prefix twice.
    pub(super) agent_published_header_thinking:
        std::collections::BTreeSet<(String, String, String, String, usize, String)>,
    /// Validated executor headers waiting for preceding action logs to publish.
    pub(super) agent_queued_provider_headers: std::collections::BTreeMap<
        RuntimeProviderLogOrdinal,
        (
            crate::runtime::AgentAction,
            String,
            Option<mez_core::presentation::PresentationEntry>,
        ),
    >,
    /// Validated shell command previews awaiting their response ordinal.
    pub(super) agent_queued_provider_commands: std::collections::BTreeMap<
        RuntimeProviderLogOrdinal,
        Vec<(String, mez_core::presentation::PresentationEntry)>,
    >,
    /// Exact shell preview sources already published for an action ordinal.
    pub(super) agent_published_provider_commands:
        std::collections::BTreeSet<(RuntimeProviderLogOrdinal, String)>,
    /// Settled verbose results waiting for their action's published header.
    pub(super) agent_queued_provider_results:
        std::collections::BTreeMap<RuntimeProviderLogOrdinal, RuntimeQueuedProviderResult>,
    /// Exact verbose result sources already published for an action ordinal.
    pub(super) agent_published_provider_results:
        std::collections::BTreeSet<(RuntimeProviderLogOrdinal, String)>,
    /// Runtime outcome rows waiting for preceding accepted action logs.
    pub(super) agent_queued_provider_outcomes: std::collections::BTreeMap<
        RuntimeProviderLogOrdinal,
        Vec<(
            bool,
            String,
            mez_core::presentation::PresentationEntry,
            mez_agent::ActionResult,
        )>,
    >,
    /// Exact outcome rows already published for a validated response and action.
    pub(super) agent_published_provider_outcomes:
        std::collections::BTreeSet<(RuntimeProviderLogOrdinal, bool, String)>,
    /// Validated response action order, used only to sequence visible logs.
    pub(super) agent_provider_log_orders: std::collections::BTreeMap<
        (String, String, String, mez_agent::ContextExecutionGroupId),
        RuntimeProviderPresentationOrder,
    >,
    /// Exact response publication snapshots retained across execution release.
    /// They can drain accepted display source, never restore action authority.
    pub(super) agent_provider_log_handoffs: std::collections::BTreeMap<
        (String, String, String, mez_agent::ContextExecutionGroupId),
        RuntimeProviderLogHandoff,
    >,
    /// Ordinals whose executor-owned headers have been published.
    pub(super) agent_published_provider_headers: std::collections::BTreeSet<(
        String,
        String,
        String,
        mez_agent::ContextExecutionGroupId,
        usize,
    )>,
    /// Accepted headers waiting for their exact execution-owned append.
    agent_accepted_streaming_headers: std::collections::BTreeMap<(String, String, String), String>,
    /// Accepted sender-side message actions already represented in a pane.
    agent_settled_outbound_message_actions: std::collections::BTreeSet<(String, String, String)>,
    /// Panes replaying durable agent presentation entries.
    agent_presentation_replay_panes: std::collections::BTreeSet<String>,
    /// Newest pane size awaiting source-backed agent presentation replay.
    pending_agent_presentation_resize_sizes: std::collections::BTreeMap<String, Size>,
    /// Panes whose newest resize generation still needs one worker dispatch.
    pending_agent_presentation_resize_dispatches: std::collections::BTreeSet<String>,
    /// Exact clients whose latest divider input must rearm the actor debounce timer.
    pending_divider_resize_debounce_clients: std::collections::HashSet<mez_core::ids::ClientId>,
    /// Installed source-backed presentation projections keyed by pane id.
    agent_presentation_projection_cache: std::collections::BTreeMap<String, (String, Size)>,
    /// Bounded decoded-source and canonical-width cache for background replay.
    agent_presentation_replay_cache: RuntimeAgentPresentationReplayCache,
    /// Submitted command-prompt history retained across prompt openings.
    primary_command_prompt_history: Vec<mez_mux::readline::ReadlineHistoryEntry>,
    /// Active primary-client readline prompt, when one is open.
    primary_prompt_input: Option<RuntimePrimaryPromptInput>,
    /// Whether the primary client's next key uses the prefix table.
    primary_prefix_key_pending: bool,
    /// Active primary-client modal display overlay.
    primary_display_overlay: Option<RuntimeDisplayOverlay>,
    /// Pager identity for the projected client, never another client's registry.
    primary_display_overlay_generation: u32,
    /// Transient candidate cycle for a record-browser Save path prompt.
    record_browser_save_completion: Option<RuntimeRecordBrowserSaveCompletion>,
    /// Product-owned typed targets for the current display-overlay generation.
    ///
    /// The mux carries only opaque action identities, so this registry is the
    /// only place that can turn an identity back into validated work.
    overlay_action_registry: OverlayActionRegistry,
    /// Typed record browsers waiting for display-response presentation.
    pending_record_browser_overlays:
        std::collections::BTreeMap<(String, String), mez_mux::record_browser::RecordBrowser>,
    /// Query sources waiting to accompany pending record browsers.
    pending_record_browser_overlay_sources:
        std::collections::BTreeMap<(String, String), RuntimeRecordBrowserOverlaySource>,
    /// Parent browser views waiting to accompany pending child views.
    pending_record_browser_overlay_stacks:
        std::collections::BTreeMap<(String, String), Vec<RuntimeRecordBrowserOverlayFrame>>,
    /// Parent issue-browser frames owned by one deferred command claim until its
    /// successful browser outcome is ready to install.
    pending_record_browser_overlay_claim_stacks:
        std::collections::BTreeMap<(String, u64), Vec<RuntimeRecordBrowserOverlayFrame>>,
    /// Active pane-divider resize gesture.
    mouse_resize_drag_state: Option<MouseResizeDragState>,
    /// Window whose divider geometry is being changed by the active gesture.
    mouse_resize_drag_window_id: Option<String>,
    /// Whether the active divider gesture has changed layout geometry.
    mouse_resize_drag_changed: bool,
    /// Exact pre-drag client view retained for outer chrome during divider movement.
    mouse_resize_drag_baseline_view: Option<std::sync::Arc<RenderedClientView>>,
    /// Absolute divider cells retained for drag-origin and cleanup bookkeeping.
    mouse_resize_drag_baseline_border_cells: Vec<MouseBorderCell>,
    /// Pane geometry represented by the retained pre-drag layout.
    mouse_resize_drag_baseline_geometries: Vec<crate::runtime::PaneGeometry>,
    /// Released divider outcome awaiting the client's resize debounce timer.
    pending_divider_layout_commit: Option<RuntimePendingDividerLayoutCommit>,
    /// Active mouse text-selection gesture.
    mouse_selection_drag_state: Option<MouseSelectionDragState>,
    /// Last pane-content click retained for double-click classification.
    last_mouse_click_state: Option<RuntimeMouseClickState>,
    /// Deferred copied-word highlight cleanup.
    deferred_word_copy_cleanup:
        std::cell::RefCell<Option<(String, PaneSurfaceKind, CopyMode, u64)>>,
    /// Parent pane projections retained while ephemeral loop conversations run.
    agent_loop_parent_projections:
        std::collections::BTreeMap<String, RuntimeAgentLoopParentProjectionSnapshot>,
    /// Window-frame action pressed until a matching mouse release.
    pressed_window_action: Option<WindowFrameAction>,
    /// Transient primary-client error status.
    primary_error_status_overlay: Option<String>,
    /// Active pane-agent status selector.
    pane_agent_status_selector: Option<RuntimePaneAgentStatusSelector>,
    /// Source-isolated harness statuses keyed first by pane and then source.
    pane_harness_statuses: std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, harness_status::RuntimePaneHarnessStatusEntry>,
    >,
    /// Monotonic sequence used to select the most recently updated source.
    next_pane_harness_status_sequence: u64,
    /// Unacknowledged background agent completions keyed by stable pane id.
    completion_attention_panes: std::collections::BTreeSet<String>,
}

/// Maximum immutable pane-row projections retained across window switches.
const RUNTIME_PANE_STYLED_ROW_CACHE_LIMIT: usize = 32;
/// Maximum immutable window-presentation plans retained across window switches.
const RUNTIME_WINDOW_PRESENTATION_PLAN_CACHE_LIMIT: usize = 8;

/// One generation-fenced immutable pane-row projection retained by recency.
#[derive(Debug)]
struct RuntimePaneStyledRowCacheEntry {
    generation: u64,
    rows: std::sync::Arc<[mez_terminal::TerminalStyledLine]>,
    last_used: u64,
}

/// Bounded pane-row projection cache retained across window switches.
#[derive(Debug, Default)]
struct RuntimePaneStyledRowCache {
    rows: std::collections::BTreeMap<String, RuntimePaneStyledRowCacheEntry>,
    hits: u64,
    misses: u64,
    next_use: u64,
}

/// One generation-fenced immutable presentation plan retained by recency.
#[derive(Debug)]
struct RuntimeWindowPresentationPlanCacheEntry {
    window: mez_mux::layout::Window,
    options: mez_mux::presentation::WindowPresentationOptions,
    plan: std::sync::Arc<mez_mux::presentation::WindowPresentationPlan>,
    last_used: u64,
}

/// Bounded presentation-plan cache keyed by every geometry-affecting input.
#[derive(Debug, Default)]
struct RuntimeWindowPresentationPlanCache {
    entries: Vec<RuntimeWindowPresentationPlanCacheEntry>,
    hits: u64,
    misses: u64,
    next_use: u64,
}

/// One in-flight pane-local selector candidate discovery.
#[derive(Debug)]
pub(super) struct RuntimeAgentSelectorCandidateRefresh {
    /// Prompt source generation captured when discovery started.
    generation: u64,
    /// Nonblocking completion receiver owned by serialized presentation state.
    receiver: std::sync::mpsc::Receiver<Vec<SelectorExtraCandidate>>,
}

/// One source-backed provider response currently projected into an agent pane.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeStreamingSayPresentation {
    /// Turn whose provider stream owns this presentation.
    turn_id: String,
    /// Provider interaction whose response-local ordinals own this source.
    response_index: usize,
    /// Conversation binding captured before the first streamed action.
    conversation_id: String,
    /// Ordinary pane writes revoke layout, not the original response evidence.
    /// Retired source can only transfer metadata after accepted-source validation.
    layout_retired: bool,
    /// Runtime-owned lineage of the exact composite screen currently installed.
    installed_lineage: u64,
    /// Exact pane state restored before each rich-source reprojection.
    baseline_screen: std::sync::Arc<TerminalScreen>,
    /// Latest provider-only screen before shell previews are composited.
    provider_screen: std::sync::Arc<TerminalScreen>,
    /// Direct batch rationale accumulated from the provider stream.
    rationale: Option<RuntimeStreamingTextSource>,
    /// Established streamed actions keyed by their MAAP array index.
    actions: std::collections::BTreeMap<usize, RuntimeStreamingSayAction>,
    /// Established outbound-message source keyed by MAAP action index.
    outbound_messages: std::collections::BTreeMap<usize, RuntimeStreamingMessageSource>,
    /// Original prefix and admitted echoes for the current live layout epoch.
    /// Keep these separate from the rollback image so callback order cannot
    /// become display order. Canonical replay starts a new layout epoch.
    admitted_outbound: Option<RuntimeAdmittedOutboundLayout>,
    /// Sender settlement still needs to project the baseline, even if no provisional sources remain.
    outbound_layout_pending: bool,
    /// Established shell-command source keyed by MAAP action index.
    shell_commands: std::collections::BTreeMap<usize, RuntimeStreamingTextSource>,
    /// Established shell-summary source keyed by MAAP action index.
    shell_summaries: std::collections::BTreeMap<usize, RuntimeStreamingTextSource>,
    /// Closed typed execution headers keyed by MAAP action index.
    action_headers: std::collections::BTreeMap<usize, RuntimeStreamingHeaderSource>,
    /// Direct action objects received in this response, distinct from field closure.
    received_actions: std::collections::BTreeSet<usize>,
    /// Monotonic render-input generation used to fence worker projections.
    revision: u64,
    /// Newest cumulative-source projection atomically installed in the pane.
    projected_revision: Option<u64>,
    /// Render inputs used by the newest atomically installed projection.
    projected_context: Option<RuntimeStreamingSayProjectionContext>,
    /// Worker-rendered action metadata retained for exact promotion.
    projected_actions: Option<Vec<RuntimeStreamingSayProjectedAction>>,
    /// Worker-rendered batch rationale retained with the installed projection.
    projected_rationale: Option<RuntimeStreamingSayProjectedRationale>,
    /// Installed screen lineage associated with retained projection metadata.
    projected_lineage: Option<u64>,
}

#[derive(Debug, Clone)]
struct RuntimeAdmittedOutboundLayout {
    prefix: std::sync::Arc<TerminalScreen>,
    sources: std::collections::BTreeMap<usize, RuntimeStreamingMessageSource>,
}

/// One final say still visible as provisional output while runtime work settles.
#[derive(Debug, Clone)]
struct RuntimePendingFinalSayPreview {
    /// Turn and conversation that own the projected final component.
    turn_id: String,
    conversation_id: String,
    /// Keeps unpublished ordinary reservations live across screen snapshots.
    reservation_owner: std::sync::Arc<()>,
    /// Snapshot clones share the one-shot transfer of this preview's writes.
    published: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Validated final components and their publication ownership in action order.
    finals: Vec<(usize, RuntimePendingFinalSayWrite)>,
    /// Exact pane generation containing the provisional final component.
    installed_lineage: u64,
    /// Complete screen without the final component, ready for an atomic handoff.
    without_final_screen: std::sync::Arc<TerminalScreen>,
}

#[derive(Debug, Clone)]
enum RuntimePendingFinalSayWrite {
    Ordinary(u64),
    Special(
        Box<(
            crate::storage::transcript::AgentTranscriptStore,
            crate::storage::transcript::AgentPresentationEntry,
        )>,
    ),
    NoWrite,
}

impl RuntimePendingFinalSayPreview {
    /// Publication consumes both the write and the ability to rewind its rows.
    fn is_published(&self) -> bool {
        self.published.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Non-source inputs that determine one streaming projection generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeStreamingSayProjectionContext {
    /// Whether thinking text was visible while the generation was rendered.
    thinking_enabled: bool,
    /// Shell dialect used by the command-preview highlighter.
    shell_classification: mez_agent::ShellClassification,
    /// Pane presentation width used by the static thinking renderer.
    presentation_columns: usize,
    /// Available width inside the agent presentation gutter.
    frame_width: usize,
    /// Full terminal width used by table and fenced renderers.
    table_width: usize,
    /// Immutable theme used to render the generation.
    ui_theme: mez_mux::theme::UiTheme,
    /// Exact terminal geometry used to render the generation.
    screen_size: Size,
}

/// Accumulated source and contract fields for one streamed `say` action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeStreamingHeaderSource {
    /// Exact closed provider header, not execution admission evidence.
    header: mez_agent::StreamingActionHeader,
    /// First local observation retained through validated header promotion.
    entry: Option<mez_core::presentation::PresentationEntry>,
}

/// Existing validated response-order owner with immutable acceptance evidence.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeProviderPresentationOrder {
    /// Authored action order; time never reorders or deduplicates it.
    pub(in crate::runtime) actions: Vec<crate::runtime::AgentAction>,
    /// Local batch acceptance, used only for components lacking stream evidence.
    pub(in crate::runtime) occurrence: mez_core::presentation::PresentationOccurrence,
    /// Exact validated stream evidence, independent of whether rows promoted.
    /// This immutable payload retires with the existing response-order owner.
    pub(in crate::runtime) streamed_entries: std::collections::BTreeMap<
        (Option<usize>, String),
        mez_core::presentation::PresentationEntry,
    >,
}

/// Publication-only custody retained after an execution or dependency handoff.
/// Canonical eligibility and the original typed display failure stay observable;
/// this record contains no worker, permission grant, or provider claim authority.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeProviderLogHandoff {
    /// Accepted response and canonical results used only for display eligibility.
    pub(in crate::runtime) execution: mez_agent::AgentTurnExecution,
    /// First optional installation failure; healthy recovery retires the record.
    pub(in crate::runtime) failure: Option<Box<crate::error::MezError>>,
}

/// Accumulated source and contract fields for one streamed `say` action.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeStreamingSayAction {
    /// Lifecycle status established before source text became visible.
    status: mez_agent::SayStatus,
    /// First locally observed entry; synthetic renderer inputs carry none.
    entry: Option<mez_core::presentation::PresentationEntry>,
    /// Normalized presentation media type.
    content_type: String,
    /// Complete decoded source received so far.
    text: String,
    /// Whether the JSON source string has closed.
    complete: bool,
}

/// Accumulated source and contract fields for one streamed outbound message.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeStreamingMessageSource {
    /// Requested recipient expression supplied by the provider.
    recipient: String,
    /// Original observed or accepted sender entry, independent of payload bytes.
    entry: Option<mez_core::presentation::PresentationEntry>,
    /// Stable presentation label resolved from the recipient at message start.
    recipient_label: String,
    /// Whether the requested recipient is this child agent's direct parent.
    direct_parent: bool,
    /// Normalized presentation media type.
    content_type: String,
    /// Complete decoded payload received so far.
    text: String,
    /// Whether the JSON payload string has closed.
    complete: bool,
}

/// Accumulated source for one streamed plain-text presentation field.
#[derive(Debug, Clone, Default)]
pub(crate) struct RuntimeStreamingTextSource {
    /// Complete decoded source received so far.
    text: String,
    /// Immutable first observation retained through completion and promotion.
    entry: Option<mez_core::presentation::PresentationEntry>,
    /// Whether the JSON source string has closed.
    complete: bool,
}

pub(crate) use mez_presentation::detached::{
    ProjectedAction as RuntimeStreamingSayProjectedAction,
    ProjectedActionKind as RuntimeStreamingSayProjectedActionKind,
    ProjectedRationale as RuntimeStreamingSayProjectedRationale,
};

/// Result of reconciling provisional output with one validated completion.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RuntimeStreamingSayCompletionReconciliation {
    /// Action indices whose installed rows now own durable presentation.
    pub(crate) promoted_action_indices: std::collections::BTreeSet<usize>,
}

/// Immutable input for one cumulative streaming-say projection worker.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeStreamingSayProjectionWork {
    /// Pane that owns the source-backed presentation.
    pub(crate) pane_id: String,
    /// Provider turn that owns the streamed source.
    pub(crate) turn_id: String,
    /// Provider interaction that owns response-local action ordinals.
    pub(crate) response_index: usize,
    /// Conversation binding captured when streaming began.
    pub(crate) conversation_id: String,
    /// Exact source generation represented by this work item.
    pub(crate) revision: u64,
    /// Installed screen lineage captured before worker rendering began.
    pub(crate) installed_lineage: u64,
    /// Pre-stream screen from which the complete candidate is rebuilt.
    pub(crate) baseline_screen: std::sync::Arc<TerminalScreen>,
    /// Cumulative batch rationale state captured for this generation.
    pub(crate) rationale: Option<RuntimeStreamingTextSource>,
    /// Cumulative action state captured for this generation.
    pub(crate) actions: std::collections::BTreeMap<usize, RuntimeStreamingSayAction>,
    /// Cumulative outbound-message state captured for this generation.
    pub(crate) outbound_messages: std::collections::BTreeMap<usize, RuntimeStreamingMessageSource>,
    /// Cumulative shell-command state captured for this generation.
    pub(crate) shell_commands: std::collections::BTreeMap<usize, RuntimeStreamingTextSource>,
    /// Cumulative shell-summary state captured for this generation.
    pub(crate) shell_summaries: std::collections::BTreeMap<usize, RuntimeStreamingTextSource>,
    /// Closed typed execution headers captured for this generation.
    pub(crate) action_headers: std::collections::BTreeMap<usize, RuntimeStreamingHeaderSource>,
    /// Whether thinking text is visible for this pane.
    pub(crate) thinking_enabled: bool,
    /// Shell dialect used by the existing command-preview highlighter.
    pub(crate) shell_classification: mez_agent::ShellClassification,
    /// Current pane presentation width used by the static thinking renderer.
    pub(crate) presentation_columns: usize,
    /// Available width inside the agent presentation gutter.
    pub(crate) frame_width: usize,
    /// Full terminal width used by table and fenced renderers.
    pub(crate) table_width: usize,
    /// Immutable theme generation captured for this projection.
    pub(crate) ui_theme: mez_mux::theme::UiTheme,
    /// Exact terminal geometry captured for this projection.
    pub(crate) screen_size: Size,
}

/// Complete screen generation produced outside the serialized runtime actor.
#[derive(Debug)]
pub(crate) struct RuntimeStreamingSayProjectionResult {
    /// Pane that owns the candidate screen.
    pub(crate) pane_id: String,
    /// Provider turn that owns the candidate screen.
    pub(crate) turn_id: String,
    /// Provider interaction that owns response-local action ordinals.
    pub(crate) response_index: usize,
    /// Conversation binding captured by the worker input.
    pub(crate) conversation_id: String,
    /// Exact source generation represented by the candidate.
    pub(crate) revision: u64,
    /// Installed screen lineage captured by the worker input.
    pub(crate) installed_lineage: u64,
    /// Thinking visibility captured by the worker input.
    pub(crate) thinking_enabled: bool,
    /// Shell dialect captured by the worker input.
    pub(crate) shell_classification: mez_agent::ShellClassification,
    /// Pane presentation width captured by the worker input.
    pub(crate) presentation_columns: usize,
    /// Available width used to build the candidate.
    pub(crate) frame_width: usize,
    /// Full terminal width used to build tables and fenced content.
    pub(crate) table_width: usize,
    /// Immutable theme used to build the candidate.
    pub(crate) ui_theme: mez_mux::theme::UiTheme,
    /// Exact terminal geometry used to build the candidate.
    pub(crate) screen_size: Size,
    /// Complete per-action metadata built with the candidate screen.
    pub(crate) projected_actions: Vec<RuntimeStreamingSayProjectedAction>,
    /// Batch-rationale metadata built with the candidate screen.
    pub(crate) projected_rationale: Option<RuntimeStreamingSayProjectedRationale>,
    /// Fully rendered candidate published only as one state replacement.
    pub(crate) screen: TerminalScreen,
}

/// Maximum decoded presentation conversations retained for resize replay.
const AGENT_PRESENTATION_DECODED_CACHE_LIMIT: usize = 4;
/// Maximum canonical width snapshots retained across resize cycles.
const AGENT_PRESENTATION_SNAPSHOT_CACHE_LIMIT: usize = 6;
/// Maximum conversation source generations retained for stale-work fencing.
const AGENT_PRESENTATION_SOURCE_REVISION_LIMIT: usize = 64;
/// Conservative combined memory budget for decoded entries and terminal snapshots.
const AGENT_PRESENTATION_REPLAY_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// One generation-compatible decoded durable presentation stream.
#[derive(Debug, Clone)]
struct RuntimeAgentPresentationDecodedCacheEntry {
    conversation_id: String,
    source_revision: u64,
    latest_sequence: u64,
    entries: std::sync::Arc<[crate::storage::transcript::AgentPresentationEntry]>,
    estimated_bytes: usize,
    last_used: u64,
}

/// Exact renderer inputs that authorize one reusable canonical screen.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeAgentPresentationSnapshotKey {
    conversation_id: String,
    source_revision: u64,
    latest_sequence: u64,
    size: Size,
    presentation_settings: RuntimePresentationSettings,
    history_limit: usize,
    history_rotate_lines: usize,
}

/// One canonical durable presentation snapshot at an exact cache key.
#[derive(Debug, Clone)]
struct RuntimeAgentPresentationSnapshotCacheEntry {
    key: RuntimeAgentPresentationSnapshotKey,
    screen: std::sync::Arc<TerminalScreen>,
    estimated_bytes: usize,
    last_used: u64,
}

/// Bounded actor-owned cache for decoded source and canonical width snapshots.
#[derive(Debug, Default)]
struct RuntimeAgentPresentationReplayCache {
    source_revisions: std::collections::BTreeMap<String, u64>,
    decoded: std::collections::VecDeque<RuntimeAgentPresentationDecodedCacheEntry>,
    snapshots: std::collections::VecDeque<RuntimeAgentPresentationSnapshotCacheEntry>,
    next_source_revision: u64,
    next_use: u64,
    estimated_bytes: usize,
}

impl RuntimeAgentPresentationReplayCache {
    fn source_revision(&mut self, conversation_id: &str) -> u64 {
        if let Some(revision) = self.source_revisions.get(conversation_id).copied() {
            return revision;
        }
        let revision = self.next_source_revision();
        self.source_revisions
            .insert(conversation_id.to_string(), revision);
        self.prune_source_revisions();
        revision
    }

    fn invalidate_conversation(&mut self, conversation_id: &str) {
        let revision = self.next_source_revision();
        self.source_revisions
            .insert(conversation_id.to_string(), revision);
        self.decoded
            .retain(|entry| entry.conversation_id != conversation_id);
        self.snapshots
            .retain(|entry| entry.key.conversation_id != conversation_id);
        self.recompute_estimated_bytes();
        self.prune_source_revisions();
    }

    fn clear_entries(&mut self) {
        self.decoded.clear();
        self.snapshots.clear();
        self.estimated_bytes = 0;
    }

    fn clear_all(&mut self) {
        self.clear_entries();
        self.source_revisions.clear();
    }

    fn next_source_revision(&mut self) -> u64 {
        self.next_source_revision = self.next_source_revision.saturating_add(1).max(1);
        self.next_source_revision
    }

    fn prune_source_revisions(&mut self) {
        while self.source_revisions.len() > AGENT_PRESENTATION_SOURCE_REVISION_LIMIT {
            let Some(conversation_id) = self.source_revisions.keys().next().cloned() else {
                break;
            };
            self.source_revisions.remove(&conversation_id);
            self.decoded
                .retain(|entry| entry.conversation_id != conversation_id);
            self.snapshots
                .retain(|entry| entry.key.conversation_id != conversation_id);
        }
        self.recompute_estimated_bytes();
    }

    fn decoded(
        &mut self,
        conversation_id: &str,
        source_revision: u64,
    ) -> Option<(
        std::sync::Arc<[crate::storage::transcript::AgentPresentationEntry]>,
        u64,
    )> {
        let index = self.decoded.iter().position(|entry| {
            entry.conversation_id == conversation_id && entry.source_revision == source_revision
        })?;
        let mut entry = self.decoded.remove(index)?;
        entry.last_used = self.next_use();
        let result = (entry.entries.clone(), entry.latest_sequence);
        self.decoded.push_back(entry);
        Some(result)
    }

    fn snapshot(
        &mut self,
        key: &RuntimeAgentPresentationSnapshotKey,
    ) -> Option<std::sync::Arc<TerminalScreen>> {
        let index = self.snapshots.iter().position(|entry| &entry.key == key)?;
        let mut entry = self.snapshots.remove(index)?;
        entry.last_used = self.next_use();
        let screen = entry.screen.clone();
        self.snapshots.push_back(entry);
        Some(screen)
    }

    fn insert_decoded(
        &mut self,
        conversation_id: String,
        source_revision: u64,
        latest_sequence: u64,
        entries: std::sync::Arc<[crate::storage::transcript::AgentPresentationEntry]>,
    ) -> u64 {
        self.decoded.retain(|entry| {
            entry.conversation_id != conversation_id || entry.source_revision != source_revision
        });
        let estimated_bytes = estimate_agent_presentation_entries_bytes(&entries);
        let last_used = self.next_use();
        self.decoded
            .push_back(RuntimeAgentPresentationDecodedCacheEntry {
                conversation_id,
                source_revision,
                latest_sequence,
                entries,
                estimated_bytes,
                last_used,
            });
        self.recompute_estimated_bytes();
        self.prune()
    }

    fn insert_snapshot(
        &mut self,
        key: RuntimeAgentPresentationSnapshotKey,
        screen: std::sync::Arc<TerminalScreen>,
    ) -> u64 {
        self.snapshots.retain(|entry| entry.key != key);
        let estimated_bytes = estimate_agent_presentation_screen_bytes(screen.as_ref());
        let last_used = self.next_use();
        self.snapshots
            .push_back(RuntimeAgentPresentationSnapshotCacheEntry {
                key,
                screen,
                estimated_bytes,
                last_used,
            });
        self.recompute_estimated_bytes();
        self.prune()
    }

    fn next_use(&mut self) -> u64 {
        self.next_use = self.next_use.saturating_add(1).max(1);
        self.next_use
    }

    fn prune(&mut self) -> u64 {
        let mut evicted = 0u64;
        while self.decoded.len() > AGENT_PRESENTATION_DECODED_CACHE_LIMIT {
            self.decoded.pop_front();
            evicted = evicted.saturating_add(1);
        }
        while self.snapshots.len() > AGENT_PRESENTATION_SNAPSHOT_CACHE_LIMIT {
            self.snapshots.pop_front();
            evicted = evicted.saturating_add(1);
        }
        self.recompute_estimated_bytes();
        while self.estimated_bytes > AGENT_PRESENTATION_REPLAY_CACHE_MAX_BYTES {
            let decoded_use = self.decoded.front().map(|entry| entry.last_used);
            let snapshot_use = self.snapshots.front().map(|entry| entry.last_used);
            match (decoded_use, snapshot_use) {
                (Some(decoded), Some(snapshot)) if decoded <= snapshot => {
                    self.decoded.pop_front();
                }
                (Some(_), Some(_)) | (None, Some(_)) => {
                    self.snapshots.pop_front();
                }
                (Some(_), None) => {
                    self.decoded.pop_front();
                }
                (None, None) => break,
            }
            evicted = evicted.saturating_add(1);
            self.recompute_estimated_bytes();
        }
        evicted
    }

    fn recompute_estimated_bytes(&mut self) {
        self.estimated_bytes = self
            .decoded
            .iter()
            .map(|entry| entry.estimated_bytes)
            .chain(self.snapshots.iter().map(|entry| entry.estimated_bytes))
            .sum();
    }
}

fn estimate_agent_presentation_entries_bytes(
    entries: &[crate::storage::transcript::AgentPresentationEntry],
) -> usize {
    entries
        .iter()
        .map(|entry| {
            entry.conversation_id.len()
                + entry.pane_id.len()
                + entry.turn_id.as_ref().map_or(0, String::len)
                + entry.style_names.iter().map(String::len).sum::<usize>()
                + entry.display_lines.iter().map(String::len).sum::<usize>()
                + entry.copy_lines.iter().map(String::len).sum::<usize>()
                + entry.ansi_text.as_ref().map_or(0, String::len)
                + entry.source_text.as_ref().map_or(0, String::len)
                + entry.source_content_type.as_ref().map_or(0, String::len)
        })
        .sum()
}

fn estimate_agent_presentation_screen_bytes(screen: &TerminalScreen) -> usize {
    let rows = screen
        .history()
        .len()
        .saturating_add(usize::from(screen.size().rows));
    rows.saturating_mul(usize::from(screen.size().columns))
        .saturating_mul(16)
}

/// Immutable actor snapshot used to rebuild one resized agent presentation.
#[derive(Debug)]
pub(crate) struct RuntimeAgentPresentationResizeWork {
    /// Pane that owns the source-backed presentation.
    pub(crate) pane_id: String,
    /// Conversation binding captured before worker execution.
    conversation_id: String,
    /// Exact resized screen lineage that the candidate may replace.
    captured_lineage: u64,
    /// Original actor progress allocation, including cleanup-intent freshness.
    captured_progress: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Original preview source/cleanup allocation captured by the actor.
    captured_preview: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Actor-local durable presentation generation captured for cache authority.
    source_revision: u64,
    /// Exact terminal geometry represented by the candidate.
    size: Size,
    /// Durable presentation repository read only by the blocking worker.
    transcript_store: crate::storage::transcript::AgentTranscriptStore,
    /// Generation-compatible decoded entries supplied by the actor cache.
    cached_entries: Option<std::sync::Arc<[crate::storage::transcript::AgentPresentationEntry]>>,
    /// Latest durable sequence represented by `cached_entries`.
    cached_latest_sequence: u64,
    /// Exact canonical durable snapshot for this width and renderer generation.
    cached_snapshot: Option<std::sync::Arc<TerminalScreen>>,
    /// Clone of the mux layout used by the canonical presentation renderer.
    session: mez_mux::session::Session,
    /// Runtime socket identity needed to construct an isolated renderer.
    socket_path: std::path::PathBuf,
    /// Runtime creation timestamp retained by the isolated renderer.
    created_at_unix_seconds: u64,
    /// Exact pane conversation state captured with the resize generation.
    agent_session: mez_agent::AgentShellSession,
    /// Immutable presentation settings captured with the resize generation.
    presentation_settings: RuntimePresentationSettings,
    /// Maximum history retained by the rebuilt terminal screen.
    history_limit: usize,
    /// History rotation batch retained by the rebuilt terminal screen.
    history_rotate_lines: usize,
    /// Provisionally resized screen used to preserve current terminal state.
    screen: TerminalScreen,
    /// Current transient shell previews to composite over durable replay.
    shell_output_previews: Option<RuntimeAgentShellPreviewPresentation>,
    /// Current executor-owned progress to composite over durable replay.
    action_presentation_progress: Option<RuntimeActionPresentationProgressPresentation>,
    /// Current streamed provider presentation to composite over durable replay.
    streaming_say_presentation: Option<RuntimeStreamingSayPresentation>,
}

/// Complete canonical resize candidate built outside the serialized actor.
#[derive(Debug)]
pub(crate) struct RuntimeAgentPresentationResizeResult {
    /// Pane that owns the candidate screen.
    pane_id: String,
    /// Conversation binding captured by the worker input.
    conversation_id: String,
    /// Exact resized screen lineage that the candidate may replace.
    captured_lineage: u64,
    /// Original actor allocation, not the worker's reconstructed progress owner.
    captured_progress: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Original preview allocation, independent of the worker's private owner.
    captured_preview: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Actor-local durable presentation generation captured by the work item.
    source_revision: u64,
    /// Latest durable sequence represented by the canonical candidate.
    latest_sequence: u64,
    /// Exact terminal geometry represented by the candidate.
    size: Size,
    /// Presentation settings that determined semantic rendering.
    presentation_settings: RuntimePresentationSettings,
    /// History policy that determined retained canonical rows.
    history_limit: usize,
    /// History rotation policy that determined retained canonical rows.
    history_rotate_lines: usize,
    /// Fully rendered candidate published only as one state replacement.
    screen: TerminalScreen,
    /// False is an exact no-source observation, never permission to install.
    source_available: bool,
    /// Decoded durable entries returned after a worker-side storage miss.
    decoded_entries: Option<std::sync::Arc<[crate::storage::transcript::AgentPresentationEntry]>>,
    /// Whether actor-owned decoded entries avoided durable storage decoding.
    decoded_cache_hit: bool,
    /// Whether an exact canonical terminal snapshot avoided semantic replay.
    snapshot_cache_hit: bool,
    /// Number of durable entries semantically replayed by this worker.
    replayed_entries: usize,
    /// Whether the final screen contains only canonical durable presentation.
    cacheable_snapshot: bool,
    /// Worker-reconciled shell preview state accompanying the candidate.
    shell_output_previews: Option<RuntimeAgentShellPreviewPresentation>,
    /// Worker-reconciled executor progress accompanying the candidate.
    action_presentation_progress: Option<RuntimeActionPresentationProgressPresentation>,
    /// Worker-reconciled streaming state accompanying the candidate.
    streaming_say_presentation: Option<RuntimeStreamingSayPresentation>,
}

/// Pane-local presentation state restored when conversation resume fails.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeAgentResumePresentationSnapshot {
    /// Exact pane generation that owned accepted header handoffs at capture.
    header_owner: Option<(String, u64)>,
    prompt_input: Option<RuntimeAgentPromptInput>,
    pending_steering_suffix: Option<(String, u64, usize)>,
    presented_steering_receipts: std::collections::BTreeSet<(String, String, String)>,
    /// Exact display obligations and pacing restored only for the surviving owner.
    steering_presentation_retries:
        std::collections::BTreeMap<(String, String), RuntimeSteeringPresentationRetry>,
    shell_output_previews: Option<RuntimeAgentShellPreviewPresentation>,
    action_presentation_progress: Option<RuntimeActionPresentationProgressPresentation>,
    streaming_say_presentation: Option<RuntimeStreamingSayPresentation>,
    pending_final_say_preview: Option<RuntimePendingFinalSayPreview>,
    promoted_streaming_say_actions:
        std::collections::BTreeMap<(String, String), std::collections::BTreeSet<usize>>,
    accepted_streaming_headers: std::collections::BTreeMap<(String, String, String), String>,
    projection: Option<(String, Size)>,
    pending_resize: Option<Size>,
    replay_active: bool,
    copy_modes: Vec<((String, PaneSurfaceKind), CopyMode)>,
    scrollback_surfaces: Vec<(String, PaneSurfaceKind)>,
    mouse_selection_drag_state: Option<MouseSelectionDragState>,
    last_mouse_click_state: Option<RuntimeMouseClickState>,
    deferred_word_copy_cleanup: Option<(String, PaneSurfaceKind, CopyMode, u64)>,
}

/// Exact parent projection retained while a logical loop uses ephemeral conversations.
#[derive(Debug, Clone)]
struct RuntimeAgentLoopParentProjectionSnapshot {
    pane_id: String,
    agent_screen: Option<(String, TerminalScreen)>,
    presentation: RuntimeAgentResumePresentationSnapshot,
}

/// Candidate cycle retained while one record-browser Save prompt is active.
///
/// The backend-neutral browser continues to own the editable path. Runtime
/// presentation retains only candidate ordering and the active candidate so
/// completion remains scoped to the pane that opened the overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeRecordBrowserSaveCompletion {
    /// Input used to construct this candidate set.
    base_input: String,
    /// Literal candidate paths in stable filesystem order.
    candidates: Vec<String>,
    /// Candidate currently selected by Tab cycling.
    selected_index: usize,
}

/// Priority used to retain the strongest pending presentation invalidation.
fn presentation_render_invalidation_priority(reason: RenderInvalidationReason) -> u8 {
    match reason {
        RenderInvalidationReason::CursorBlink => 0,
        RenderInvalidationReason::StatusLine => 1,
        RenderInvalidationReason::PaneOutput => 2,
        RenderInvalidationReason::AgentPrompt => 3,
        RenderInvalidationReason::Overlay => 4,
        RenderInvalidationReason::Configuration => 5,
        RenderInvalidationReason::ResizeDrag => 6,
        RenderInvalidationReason::Resize => 7,
        RenderInvalidationReason::Layout => 8,
        RenderInvalidationReason::FullRedraw => 9,
    }
}

impl RuntimePresentationComponent {
    /// Commits preview custody only after its complete screen install succeeds.
    fn commit_shell_preview(
        &mut self,
        pane_id: &str,
        mut owner: Option<RuntimeAgentShellPreviewPresentation>,
    ) {
        if let Some(previous) = self.agent_shell_output_previews.remove(pane_id) {
            previous
                .snapshot_current
                .store(false, std::sync::atomic::Ordering::Release);
        }
        if let Some(owner) = owner.as_mut() {
            owner.snapshot_current = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        }
        if let Some(owner) = owner {
            self.agent_shell_output_previews
                .insert(pane_id.to_string(), owner);
        }
    }

    /// Commits exact progress metadata after its screen transaction. Old clones
    /// become unusable even when the committed destination is an empty slot.
    fn commit_action_progress(
        &mut self,
        pane_id: &str,
        mut owner: Option<RuntimeActionPresentationProgressPresentation>,
    ) {
        if let Some(previous) = self.action_presentation_progress.remove(pane_id) {
            previous
                .snapshot_current
                .store(false, std::sync::atomic::Ordering::Release);
        }
        if let Some(owner) = owner.as_mut() {
            owner.snapshot_current = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        }
        if let Some(owner) = owner {
            self.action_presentation_progress
                .insert(pane_id.to_string(), owner);
        }
    }

    /// Moves projection custody into the owning operation's already captured
    /// snapshot before temporary replay. Original sources are not active on the
    /// replacement screen and are not discharged by provisional cleanup.
    pub(crate) fn suspend_agent_presentation_state(
        &mut self,
        pane_id: &str,
        snapshot: &RuntimeAgentResumePresentationSnapshot,
    ) -> Result<()> {
        let progress_matches = match (
            self.action_presentation_progress.get(pane_id),
            snapshot.action_presentation_progress.as_ref(),
        ) {
            (Some(current), Some(original)) => {
                original.snapshot_is_current()
                    && std::sync::Arc::ptr_eq(&current.snapshot_current, &original.snapshot_current)
            }
            (None, None) => true,
            _ => false,
        };
        let preview_matches = match (
            self.agent_shell_output_previews.get(pane_id),
            snapshot.shell_output_previews.as_ref(),
        ) {
            (Some(current), Some(original)) => {
                original
                    .snapshot_current
                    .load(std::sync::atomic::Ordering::Acquire)
                    && std::sync::Arc::ptr_eq(&current.snapshot_current, &original.snapshot_current)
            }
            (None, None) => true,
            _ => false,
        };
        if !progress_matches || !preview_matches {
            return Err(MezError::invalid_state(
                "resume presentation source changed before suspension",
            ));
        }
        self.action_presentation_progress.remove(pane_id);
        self.agent_shell_output_previews.remove(pane_id);
        self.remove_agent_presentation_state(pane_id);
        Ok(())
    }

    /// Checks only the projected client's retained waiting pager identity.
    pub(crate) fn terminal_status_overlay_is_current(&self, generation: u32) -> bool {
        self.primary_display_overlay.is_some()
            && self.primary_display_overlay_generation == generation
    }

    /// Returns the actor-local durable source generation for one conversation.
    pub(crate) fn agent_presentation_source_revision(&mut self, conversation_id: &str) -> u64 {
        self.agent_presentation_replay_cache
            .source_revision(conversation_id)
    }

    /// Invalidates every decoded and rendered cache entry for one source mutation.
    pub(crate) fn invalidate_agent_presentation_replay_cache(&mut self, conversation_id: &str) {
        self.agent_presentation_replay_cache
            .invalidate_conversation(conversation_id);
    }

    /// Clears cache entries after renderer or history-policy replacement.
    pub(crate) fn clear_agent_presentation_replay_cache_entries(&mut self) {
        self.agent_presentation_replay_cache.clear_entries();
    }

    /// Clears cache entries and source generations after transcript-store replacement.
    pub(crate) fn clear_agent_presentation_replay_cache(&mut self) {
        self.agent_presentation_replay_cache.clear_all();
        for owner in self.action_presentation_progress.values_mut() {
            owner.replay_unavailable = None;
        }
        for owner in self.agent_shell_output_previews.values_mut() {
            owner.replay_unavailable = None;
        }
    }

    /// Returns the next live-overlay refresh deadline for one exact client.
    pub(crate) fn client_live_overlay_next_due_ms(
        &mut self,
        client_id: &mez_core::ids::ClientId,
    ) -> Option<u64> {
        self.capture_projected_client_state();
        self.client_states
            .get(client_id)
            .and_then(|state| state.primary_display_overlay.as_ref())
            .and_then(|overlay| overlay.live_source.as_ref())
            .map(|source| source.next_due_ms)
    }

    /// Returns the newest captured transient presentation revision for one client.
    pub(crate) fn client_presentation_revision(
        &mut self,
        client_id: &mez_core::ids::ClientId,
    ) -> u64 {
        self.capture_projected_client_state();
        self.client_states
            .get(client_id)
            .map(|state| state.presentation_revision)
            .unwrap_or_default()
    }

    /// Switches the compatibility fields to one exact client's transient state.
    pub(crate) fn activate_client_state(&mut self, client_id: &mez_core::ids::ClientId) {
        if self.projected_client_id.as_ref() == Some(client_id) {
            return;
        }
        self.capture_projected_client_state();
        let state = self
            .client_states
            .get(client_id)
            .cloned()
            .unwrap_or_default();
        self.primary_prompt_input = state.primary_prompt_input;
        self.primary_prefix_key_pending = state.primary_prefix_key_pending;
        self.primary_display_overlay = state.primary_display_overlay;
        self.primary_display_overlay_generation = state.primary_display_overlay_generation;
        self.agent_prompt_inputs = state.agent_prompt_inputs;
        self.copy.active_copy_modes = state.active_copy_modes;
        self.copy.scrollback_copy_mode_panes = state.scrollback_copy_mode_panes;
        self.mouse_resize_drag_state = state.mouse_resize_drag_state;
        self.mouse_resize_drag_window_id = state.mouse_resize_drag_window_id;
        self.mouse_resize_drag_changed = state.mouse_resize_drag_changed;
        self.mouse_resize_drag_baseline_view = state.mouse_resize_drag_baseline_view;
        self.mouse_resize_drag_baseline_border_cells =
            state.mouse_resize_drag_baseline_border_cells;
        self.mouse_resize_drag_baseline_geometries = state.mouse_resize_drag_baseline_geometries;
        self.pending_divider_layout_commit = state.pending_divider_layout_commit;
        self.mouse_selection_drag_state = state.mouse_selection_drag_state;
        self.last_mouse_click_state = state.last_mouse_click_state;
        self.deferred_word_copy_cleanup
            .replace(state.deferred_word_copy_cleanup);
        self.pressed_window_action = state.pressed_window_action;
        self.primary_error_status_overlay = state.primary_error_status_overlay;
        self.pane_agent_status_selector = state.pane_agent_status_selector;
        self.projected_client_id = Some(client_id.clone());
    }

    /// Persists the currently projected compatibility fields for their owner.
    pub(crate) fn capture_projected_client_state(&mut self) {
        let Some(client_id) = self.projected_client_id.clone() else {
            return;
        };
        let previous = self.client_states.entry(client_id).or_default();
        let mut next = RuntimeClientPresentationState {
            primary_prompt_input: self.primary_prompt_input.clone(),
            primary_prefix_key_pending: self.primary_prefix_key_pending,
            primary_display_overlay: self.primary_display_overlay.clone(),
            primary_display_overlay_generation: self.primary_display_overlay_generation,
            zen_focus_labels: previous.zen_focus_labels.clone(),
            agent_prompt_inputs: self.agent_prompt_inputs.clone(),
            active_copy_modes: self.copy.active_copy_modes.clone(),
            scrollback_copy_mode_panes: self.copy.scrollback_copy_mode_panes.clone(),
            mouse_resize_drag_state: self.mouse_resize_drag_state.clone(),
            mouse_resize_drag_window_id: self.mouse_resize_drag_window_id.clone(),
            mouse_resize_drag_changed: self.mouse_resize_drag_changed,
            mouse_resize_drag_baseline_view: self.mouse_resize_drag_baseline_view.clone(),
            mouse_resize_drag_baseline_border_cells: self
                .mouse_resize_drag_baseline_border_cells
                .clone(),
            mouse_resize_drag_baseline_geometries: self
                .mouse_resize_drag_baseline_geometries
                .clone(),
            pending_divider_layout_commit: self.pending_divider_layout_commit.clone(),
            mouse_selection_drag_state: self.mouse_selection_drag_state.clone(),
            last_mouse_click_state: self.last_mouse_click_state.clone(),
            deferred_word_copy_cleanup: self.deferred_word_copy_cleanup.borrow().clone(),
            pressed_window_action: self.pressed_window_action.clone(),
            primary_error_status_overlay: self.primary_error_status_overlay.clone(),
            pane_agent_status_selector: self.pane_agent_status_selector.clone(),
            presentation_revision: previous.presentation_revision,
        };
        // A rescheduled refresh alone does not change the rendered view. Compare
        // in place, then restore the actual deadline before saving the state.
        let actual_due = match (
            next.primary_display_overlay
                .as_mut()
                .and_then(|overlay| overlay.live_source.as_mut()),
            previous
                .primary_display_overlay
                .as_ref()
                .and_then(|overlay| overlay.live_source.as_ref()),
        ) {
            (Some(next_source), Some(previous_source))
                if next_source.source == previous_source.source
                    && next_source.refresh_interval_ms == previous_source.refresh_interval_ms =>
            {
                Some(std::mem::replace(
                    &mut next_source.next_due_ms,
                    previous_source.next_due_ms,
                ))
            }
            _ => None,
        };
        if next != *previous {
            next.presentation_revision = previous.presentation_revision.saturating_add(1);
        }
        if let Some(actual_due) = actual_due
            && let Some(source) = next
                .primary_display_overlay
                .as_mut()
                .and_then(|overlay| overlay.live_source.as_mut())
        {
            source.next_due_ms = actual_due;
        }
        *previous = next;
    }

    /// Removes all transient presentation owned by one detached client.
    pub(crate) fn remove_client_state(&mut self, client_id: &mez_core::ids::ClientId) {
        let removed_deferred_divider = self.client_states.remove(client_id).is_some_and(|state| {
            state.mouse_resize_drag_state.is_some()
                || state.mouse_resize_drag_window_id.is_some()
                || state.mouse_resize_drag_baseline_view.is_some()
                || state.pending_divider_layout_commit.is_some()
        });
        self.pending_divider_resize_debounce_clients
            .remove(client_id);
        self.agent_prompt_selector_refreshes
            .retain(|(candidate, _), _| candidate != client_id);
        if self.projected_client_id.as_ref() == Some(client_id) {
            let projected_deferred_divider = self.mouse_resize_drag_state.is_some()
                || self.mouse_resize_drag_window_id.is_some()
                || self.mouse_resize_drag_baseline_view.is_some()
                || self.pending_divider_layout_commit.is_some();
            self.primary_prompt_input = None;
            self.primary_prefix_key_pending = false;
            self.primary_display_overlay = None;
            self.agent_prompt_inputs.clear();
            self.copy.active_copy_modes.clear();
            self.copy.scrollback_copy_mode_panes.clear();
            self.mouse_resize_drag_state = None;
            self.mouse_resize_drag_window_id = None;
            self.mouse_resize_drag_changed = false;
            self.mouse_resize_drag_baseline_view = None;
            self.mouse_resize_drag_baseline_border_cells.clear();
            self.mouse_resize_drag_baseline_geometries.clear();
            self.pending_divider_layout_commit = None;
            self.mouse_selection_drag_state = None;
            self.last_mouse_click_state = None;
            self.deferred_word_copy_cleanup.replace(None);
            self.pressed_window_action = None;
            self.primary_error_status_overlay = None;
            self.pane_agent_status_selector = None;
            self.projected_client_id = None;
            if projected_deferred_divider {
                self.redispatch_pending_agent_presentation_resizes();
            }
        } else if removed_deferred_divider {
            self.redispatch_pending_agent_presentation_resizes();
        }
    }

    /// Returns exact clients retained by provider refresh work awaiting dispatch.
    pub(crate) fn pending_client_references(
        &self,
    ) -> std::collections::HashSet<mez_core::ids::ClientId> {
        self.pending_agent_prompt_provider_info_refreshes
            .iter()
            .map(|refresh| refresh.primary_client_id.clone())
            .collect()
    }

    /// Queues one deferred slash command for actor-side effect emission.
    pub(crate) fn push_pending_deferred_agent_command(
        &mut self,
        dispatch: crate::runtime::RuntimeAgentCommandDispatch,
    ) {
        self.pending_deferred_agent_commands.push(dispatch);
    }

    /// Queues one admitted prompt for immutable history preparation.
    pub(crate) fn push_pending_agent_prompt_history(
        &mut self,
        dispatch: crate::runtime::RuntimeAgentHistoryPreparationDispatch,
    ) {
        self.pending_agent_prompt_history.push(dispatch);
    }

    /// Bumps one refresh key's generation and returns the new claim value.
    ///
    /// Each claimed refresh carries the generation it started from, so a page
    /// rebuilt for a superseded source is dropped when it settles instead of
    /// replacing newer content.
    pub(crate) fn begin_record_browser_refresh(&mut self, refresh_key: &str) -> u64 {
        let generation = self
            .record_browser_refresh_generations
            .entry(refresh_key.to_string())
            .or_insert(0);
        *generation = generation.saturating_add(1);
        *generation
    }

    /// Returns one refresh key's current generation.
    pub(crate) fn record_browser_refresh_generation(&self, refresh_key: &str) -> u64 {
        self.record_browser_refresh_generations
            .get(refresh_key)
            .copied()
            .unwrap_or(0)
    }

    /// Queues one deferred record-browser refresh, coalescing per key.
    ///
    /// Rapid paging or typing claims one refresh after another; only the newest
    /// claim for a key stays queued, so a burst of keystrokes costs one worker
    /// item instead of one per keystroke. The newest intent replaces the one its
    /// dropped predecessor carried, because a dropped dispatch is one no worker
    /// has read yet.
    pub(crate) fn push_pending_record_browser_refresh(
        &mut self,
        dispatch: crate::runtime::RuntimeRecordBrowserRefreshDispatch,
        intent: crate::runtime::RuntimeRecordBrowserRefreshIntent,
    ) {
        self.record_browser_refresh_intents
            .insert(dispatch.refresh_key.clone(), intent);
        self.pending_record_browser_refreshes
            .retain(|queued| queued.refresh_key != dispatch.refresh_key);
        self.pending_record_browser_refreshes.push(dispatch);
    }

    /// Takes the intent one refresh key was claimed with.
    ///
    /// A claim consumes its intent because the derived work carries it into the
    /// worker. A superseded generation never reaches this call, so its intent is
    /// replaced by the successor claim instead of leaking.
    pub(crate) fn take_record_browser_refresh_intent(
        &mut self,
        refresh_key: &str,
    ) -> Option<crate::runtime::RuntimeRecordBrowserRefreshIntent> {
        self.record_browser_refresh_intents.remove(refresh_key)
    }

    /// Records the source a claimed filter rebuild will install.
    pub(crate) fn set_record_browser_pending_target(
        &mut self,
        refresh_key: &str,
        source: crate::runtime::service_state::RuntimeRecordBrowserOverlaySource,
    ) {
        self.record_browser_pending_targets
            .insert(refresh_key.to_string(), source);
    }

    /// Returns the source a pending filter rebuild will install.
    pub(crate) fn record_browser_pending_target(
        &self,
        refresh_key: &str,
    ) -> Option<crate::runtime::service_state::RuntimeRecordBrowserOverlaySource> {
        self.record_browser_pending_targets
            .get(refresh_key)
            .cloned()
    }

    /// Forgets the pending filter target of one refresh key.
    pub(crate) fn clear_record_browser_pending_target(&mut self, refresh_key: &str) {
        self.record_browser_pending_targets.remove(refresh_key);
    }

    /// Removes pane-scoped interaction state from every retained client.
    pub(crate) fn remove_pane_state_for_all_clients(&mut self, pane_id: &str) {
        self.capture_projected_client_state();
        self.agent_prompt_selector_refreshes
            .retain(|(_, candidate), _| candidate != pane_id);
        for state in self.client_states.values_mut() {
            let before = state.clone();
            if state
                .primary_display_overlay
                .as_ref()
                .and_then(|overlay| overlay.live_source.as_ref())
                .is_some_and(|source| {
                    matches!(
                        &source.source,
                        RuntimeLiveOverlaySourceKind::AgentStatus {
                            pane_id: source_pane_id,
                            ..
                        } if source_pane_id == pane_id
                    )
                })
            {
                state.primary_display_overlay = None;
            }
            state.agent_prompt_inputs.remove(pane_id);
            state
                .active_copy_modes
                .retain(|(candidate, _), _| candidate != pane_id);
            state
                .scrollback_copy_mode_panes
                .retain(|(candidate, _)| candidate != pane_id);
            if state
                .mouse_selection_drag_state
                .as_ref()
                .is_some_and(|drag| drag.pane_id == pane_id)
            {
                state.mouse_selection_drag_state = None;
            }
            if state
                .last_mouse_click_state
                .as_ref()
                .is_some_and(|click| click.pane_id == pane_id)
            {
                state.last_mouse_click_state = None;
            }
            if state
                .deferred_word_copy_cleanup
                .as_ref()
                .is_some_and(|(candidate, _, _, _)| candidate == pane_id)
            {
                state.deferred_word_copy_cleanup = None;
            }
            if *state != before {
                state.presentation_revision = before.presentation_revision.saturating_add(1);
            }
        }
        if let Some(client_id) = self.projected_client_id.clone() {
            self.projected_client_id = None;
            self.activate_client_state(&client_id);
        }
    }

    /// Reports whether provisional provider output may be rendered live.
    pub(crate) fn effective_agent_streaming_output(&self) -> bool {
        self.settings.effective_agent_streaming_output()
    }

    /// Records a completion only when its pane is not currently focused.
    pub(crate) fn register_completion_attention(
        &mut self,
        pane_id: &str,
        focused_pane_id: Option<&str>,
    ) {
        if focused_pane_id != Some(pane_id) {
            self.completion_attention_panes.insert(pane_id.to_string());
        }
    }

    /// Acknowledges any completion currently owned by the focused pane.
    pub(crate) fn acknowledge_completion_attention(&mut self, pane_id: &str) {
        self.completion_attention_panes.remove(pane_id);
    }

    /// Removes completion state for a pane that no longer exists.
    pub(crate) fn remove_completion_attention(&mut self, pane_id: &str) {
        self.completion_attention_panes.remove(pane_id);
    }

    /// Removes every pane-keyed agent presentation artifact during teardown.
    pub(crate) fn remove_agent_presentation_state(&mut self, pane_id: &str) {
        self.pane_status_provider_cache
            .borrow_mut()
            .remove_pane(pane_id);
        self.agent_prompt_inputs.remove(pane_id);
        self.external_agent_prompt_edits.remove(pane_id);
        self.agent_prompt_selector_refreshes
            .retain(|(_, candidate), _| candidate != pane_id);
        self.commit_shell_preview(pane_id, None);
        self.pending_steering_suffixes.remove(pane_id);
        self.presented_steering_receipts
            .retain(|(pane, _, _)| pane != pane_id);
        self.steering_presentation_retries
            .retain(|(pane, _), _| pane != pane_id);
        self.commit_action_progress(pane_id, None);
        self.agent_streaming_say_presentations.remove(pane_id);
        self.agent_pending_final_say_previews.remove(pane_id);
        self.agent_promoted_streaming_say_actions
            .retain(|(candidate_pane_id, _turn_id), _indices| candidate_pane_id != pane_id);
        self.agent_settled_provider_log_groups
            .retain(|(candidate_pane_id, _, _, _)| candidate_pane_id != pane_id);
        self.agent_deferred_provider_progress
            .retain(|(candidate_pane_id, _, _, _, _)| candidate_pane_id != pane_id);
        self.agent_retired_provider_says
            .retain(|(candidate_pane_id, _, _, _, _)| candidate_pane_id != pane_id);
        self.agent_published_header_thinking
            .retain(|(candidate_pane_id, _, _, _, _, _)| candidate_pane_id != pane_id);
        self.agent_queued_provider_headers
            .retain(|(candidate_pane_id, _, _, _, _), _| candidate_pane_id != pane_id);
        self.agent_queued_provider_commands
            .retain(|(candidate_pane_id, _, _, _, _), _| candidate_pane_id != pane_id);
        self.agent_queued_provider_results
            .retain(|(candidate_pane_id, _, _, _, _), _| candidate_pane_id != pane_id);
        self.agent_published_provider_results
            .retain(|((candidate_pane_id, _, _, _, _), _)| candidate_pane_id != pane_id);
        self.agent_queued_provider_outcomes
            .retain(|(candidate_pane_id, _, _, _, _), _| candidate_pane_id != pane_id);
        self.agent_published_provider_outcomes
            .retain(|((candidate_pane_id, _, _, _, _), _, _)| candidate_pane_id != pane_id);
        self.agent_provider_log_orders
            .retain(|(candidate_pane_id, _, _, _), _| candidate_pane_id != pane_id);
        self.agent_provider_log_handoffs
            .retain(|(candidate_pane_id, _, _, _), _| candidate_pane_id != pane_id);
        self.agent_published_provider_headers
            .retain(|(candidate_pane_id, _, _, _, _)| candidate_pane_id != pane_id);
        self.agent_accepted_streaming_headers
            .retain(|(candidate_pane_id, _, _), _| candidate_pane_id != pane_id);
        self.agent_settled_outbound_message_actions
            .retain(|(candidate_pane_id, _turn_id, _action_id)| candidate_pane_id != pane_id);
        self.agent_presentation_replay_panes.remove(pane_id);
        self.pending_agent_presentation_resize_sizes.remove(pane_id);
        self.pending_agent_presentation_resize_dispatches
            .remove(pane_id);
        self.pending_record_browser_overlay_claim_stacks
            .retain(|(candidate_pane_id, _), _| candidate_pane_id != pane_id);
        self.agent_presentation_projection_cache.remove(pane_id);
        self.pane_harness_statuses.remove(pane_id);
    }

    /// Seeds every pane-keyed agent presentation map for teardown regressions.
    #[cfg(test)]
    pub(crate) fn seed_agent_presentation_state_for_tests(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
        size: Size,
    ) {
        self.agent_prompt_inputs.insert(
            pane_id.to_string(),
            default_runtime_agent_prompt_input().into(),
        );
        let baseline_screen =
            TerminalScreen::new(size, 10).expect("test presentation screen should be valid");
        self.agent_shell_output_previews.insert(
            pane_id.to_string(),
            RuntimeAgentShellPreviewPresentation {
                snapshot_current: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                conversation_id: conversation_id.to_string(),
                installed_lineage: 0,
                baseline_screen: std::sync::Arc::new(baseline_screen),
                transient_rows: 0,
                next_order: 0,
                previews: std::collections::BTreeMap::new(),
                settled_owners: std::collections::BTreeSet::new(),
                retirement_requested: std::collections::BTreeSet::new(),
                retirement_refused: false,
                replay_unavailable: None,
            },
        );
        self.agent_presentation_replay_panes
            .insert(pane_id.to_string());
        self.pending_agent_presentation_resize_sizes
            .insert(pane_id.to_string(), size);
        self.agent_presentation_projection_cache
            .insert(pane_id.to_string(), (conversation_id.to_string(), size));
    }

    /// Seeds and observes an execution-header handoff for resume-lineage tests.
    #[cfg(test)]
    pub(crate) fn seed_accepted_streaming_header_for_tests(
        &mut self,
        pane_id: &str,
        turn_id: &str,
        action_id: &str,
        header: &str,
    ) {
        self.agent_accepted_streaming_headers.insert(
            (
                pane_id.to_string(),
                turn_id.to_string(),
                action_id.to_string(),
            ),
            header.to_string(),
        );
    }

    /// Reports whether the exact header handoff still owns a row in test state.
    #[cfg(test)]
    pub(crate) fn has_accepted_streaming_header_for_tests(
        &self,
        pane_id: &str,
        turn_id: &str,
        action_id: &str,
    ) -> bool {
        self.agent_accepted_streaming_headers.contains_key(&(
            pane_id.to_string(),
            turn_id.to_string(),
            action_id.to_string(),
        ))
    }

    /// Reports whether any pane-keyed agent presentation artifact remains.
    #[cfg(test)]
    pub(crate) fn has_agent_presentation_state_for_tests(&self, pane_id: &str) -> bool {
        self.agent_prompt_inputs.contains_key(pane_id)
            || self.agent_shell_output_previews.contains_key(pane_id)
            || self.action_presentation_progress.contains_key(pane_id)
            || self.agent_streaming_say_presentations.contains_key(pane_id)
            || self
                .agent_promoted_streaming_say_actions
                .keys()
                .any(|(candidate_pane_id, _turn_id)| candidate_pane_id == pane_id)
            || self.agent_presentation_replay_panes.contains(pane_id)
            || self
                .pending_agent_presentation_resize_sizes
                .contains_key(pane_id)
            || self
                .agent_presentation_projection_cache
                .contains_key(pane_id)
    }

    /// Replaces validated settings and returns their required client invalidation.
    pub(crate) fn apply_settings(
        &mut self,
        settings: RuntimePresentationSettings,
    ) -> Option<RenderInvalidationReason> {
        let invalidation_reason = self.settings.invalidation_reason(&settings);
        let clear_zen_focus_labels =
            !settings.terminal_zen_mode || settings.terminal_zen_focus_label_duration_ms == 0;
        let pane_status_changed = self.settings.pane_status != settings.pane_status;
        let pane_providers_changed = !self
            .settings
            .pane_status
            .providers_eq(&settings.pane_status);
        let pane_provider_visibility_changed = self.settings.pane_frames_enabled
            != settings.pane_frames_enabled
            || self.settings.terminal_zen_mode != settings.terminal_zen_mode;
        self.settings = settings;
        if clear_zen_focus_labels {
            self.clear_all_zen_focus_labels();
        }
        if pane_providers_changed {
            self.pane_status_provider_cache
                .borrow_mut()
                .invalidate_all();
        } else if pane_provider_visibility_changed {
            self.pane_status_provider_cache.borrow_mut().suspend_all();
        }
        if pane_status_changed {
            self.pane_agent_status_selector = None;
            for state in self.client_states.values_mut() {
                if state.pane_agent_status_selector.take().is_some() {
                    state.presentation_revision = state.presentation_revision.saturating_add(1);
                }
            }
        }
        self.agent_presentation_projection_cache.clear();
        self.agent_presentation_replay_cache.clear_entries();
        invalidation_reason
    }

    /// Installs immutable settings on an isolated projection worker.
    ///
    /// Worker-local renderers must not mutate process-global terminal policy;
    /// the live runtime already installed the captured policy before the work
    /// item was created.
    pub(crate) fn apply_projection_settings(&mut self, settings: RuntimePresentationSettings) {
        self.settings = settings;
        self.agent_presentation_projection_cache.clear();
    }

    /// Queues the strongest pending render effect per client after config succeeds.
    pub(crate) fn defer_render_effects(
        &mut self,
        effects: impl IntoIterator<Item = RuntimeSideEffect>,
    ) {
        for effect in effects {
            let RuntimeSideEffect::RenderClient {
                client_id,
                reason: incoming_reason,
            } = effect
            else {
                debug_assert!(
                    false,
                    "presentation render queue received a non-render effect"
                );
                continue;
            };
            let existing_reason =
                self.deferred_render_effects
                    .iter_mut()
                    .find_map(|effect| match effect {
                        RuntimeSideEffect::RenderClient {
                            client_id: existing_client_id,
                            reason,
                        } if existing_client_id == &client_id => Some(reason),
                        _ => None,
                    });
            if let Some(existing_reason) = existing_reason {
                if presentation_render_invalidation_priority(incoming_reason)
                    > presentation_render_invalidation_priority(*existing_reason)
                {
                    *existing_reason = incoming_reason;
                }
            } else {
                self.deferred_render_effects
                    .push(RuntimeSideEffect::RenderClient {
                        client_id,
                        reason: incoming_reason,
                    });
            }
        }
    }

    /// Drains render effects through the transport-neutral deferred-effect boundary.
    pub(crate) fn take_deferred_render_effects(&mut self) -> Vec<RuntimeSideEffect> {
        std::mem::take(&mut self.deferred_render_effects)
    }

    /// Starts a pane-divider gesture and supersedes an older released commit.
    pub(crate) fn begin_mouse_resize_drag(
        &mut self,
        state: MouseResizeDragState,
        window_id: String,
        baseline_view: RenderedClientView,
        baseline_border_cells: Vec<MouseBorderCell>,
    ) {
        let initial_geometries = state.baseline().to_vec();
        if self.mouse_resize_drag_baseline_view.is_none() {
            self.mouse_resize_drag_baseline_view = Some(std::sync::Arc::new(baseline_view));
            self.mouse_resize_drag_baseline_border_cells = baseline_border_cells;
            self.mouse_resize_drag_baseline_geometries = initial_geometries.clone();
        }
        self.mouse_resize_drag_state = Some(state);
        self.mouse_resize_drag_window_id = Some(window_id);
        self.mouse_resize_drag_changed =
            self.mouse_resize_drag_baseline_geometries != initial_geometries;
        self.pending_divider_layout_commit = None;
    }

    /// Records whether the active divider differs from its starting geometry.
    pub(crate) fn update_mouse_resize_drag_changed(
        &mut self,
        geometries: &[crate::runtime::PaneGeometry],
    ) {
        self.mouse_resize_drag_changed = self.mouse_resize_drag_state.is_some()
            && self.mouse_resize_drag_baseline_geometries != geometries;
    }

    /// Releases a divider gesture into one debounce-owned commit outcome.
    pub(crate) fn finish_mouse_resize_drag(&mut self) {
        let changed_window_id = self
            .mouse_resize_drag_state
            .take()
            .and_then(|_| {
                self.mouse_resize_drag_changed
                    .then(|| self.mouse_resize_drag_window_id.clone())
            })
            .flatten();
        self.mouse_resize_drag_window_id = None;
        self.mouse_resize_drag_changed = false;
        if let Some(window_id) = changed_window_id {
            self.pending_divider_layout_commit =
                Some(RuntimePendingDividerLayoutCommit::Changed { window_id });
        } else if self.pending_divider_layout_commit.is_none() {
            self.pending_divider_layout_commit = Some(RuntimePendingDividerLayoutCommit::NoChange);
        }
    }

    /// Consumes one released divider outcome after its debounce timer fires.
    pub(crate) fn take_pending_divider_layout_commit(
        &mut self,
    ) -> Option<RuntimePendingDividerLayoutCommit> {
        let commit = self.pending_divider_layout_commit.take();
        if commit.is_some() {
            self.mouse_resize_drag_baseline_view = None;
            self.mouse_resize_drag_baseline_border_cells.clear();
            self.mouse_resize_drag_baseline_geometries.clear();
        }
        commit
    }

    /// Records one exact client whose latest divider action must rearm debounce.
    pub(crate) fn request_divider_resize_debounce(&mut self, client_id: mez_core::ids::ClientId) {
        self.pending_divider_resize_debounce_clients
            .insert(client_id);
    }

    /// Selects one deterministic divider owner without consuming its intent.
    pub(crate) fn next_divider_resize_debounce_request(&self) -> Option<mez_core::ids::ClientId> {
        self.pending_divider_resize_debounce_clients
            .iter()
            .min_by(|left, right| left.as_str().cmp(right.as_str()))
            .cloned()
    }

    /// Retires only the exact intent whose complete timer batch was admitted.
    pub(crate) fn retire_divider_resize_debounce_request(
        &mut self,
        client_id: &mez_core::ids::ClientId,
    ) {
        self.pending_divider_resize_debounce_clients
            .remove(client_id);
    }

    /// Clears every in-progress or released pane-divider resize operation.
    pub(crate) fn clear_mouse_resize_drag_state(&mut self) {
        self.capture_projected_client_state();
        for state in self.client_states.values_mut() {
            let changed = state.mouse_resize_drag_state.is_some()
                || state.mouse_resize_drag_window_id.is_some()
                || state.mouse_resize_drag_changed
                || state.mouse_resize_drag_baseline_view.is_some()
                || state.pending_divider_layout_commit.is_some();
            state.mouse_resize_drag_state = None;
            state.mouse_resize_drag_window_id = None;
            state.mouse_resize_drag_changed = false;
            state.mouse_resize_drag_baseline_view = None;
            state.mouse_resize_drag_baseline_border_cells.clear();
            state.mouse_resize_drag_baseline_geometries.clear();
            state.pending_divider_layout_commit = None;
            if changed {
                state.presentation_revision = state.presentation_revision.saturating_add(1);
            }
        }
        self.mouse_resize_drag_state = None;
        self.mouse_resize_drag_window_id = None;
        self.mouse_resize_drag_changed = false;
        self.mouse_resize_drag_baseline_view = None;
        self.mouse_resize_drag_baseline_border_cells.clear();
        self.mouse_resize_drag_baseline_geometries.clear();
        self.pending_divider_layout_commit = None;
        self.pending_divider_resize_debounce_clients.clear();
        self.redispatch_pending_agent_presentation_resizes();
    }

    /// Clears pointer state whose coordinates were derived from old frame geometry.
    pub(crate) fn clear_stale_frame_coordinate_state(&mut self) {
        self.capture_projected_client_state();
        for state in self.client_states.values_mut() {
            let changed = state.mouse_selection_drag_state.is_some()
                || state.last_mouse_click_state.is_some()
                || state.pressed_window_action.is_some()
                || state.pane_agent_status_selector.is_some();
            state.mouse_selection_drag_state = None;
            state.last_mouse_click_state = None;
            state.pressed_window_action = None;
            state.pane_agent_status_selector = None;
            if changed {
                state.presentation_revision = state.presentation_revision.saturating_add(1);
            }
        }
        self.mouse_selection_drag_state = None;
        self.last_mouse_click_state = None;
        self.pressed_window_action = None;
        self.pane_agent_status_selector = None;
    }

    /// Reports whether a pane-divider resize gesture is active.
    pub(crate) fn mouse_resize_drag_active(&self) -> bool {
        self.mouse_resize_drag_state.is_some()
    }

    /// Reports whether a released divider outcome awaits debounce consumption.
    pub(crate) fn pending_divider_layout_commit_active(&self) -> bool {
        self.pending_divider_layout_commit.is_some()
    }

    /// Returns windows whose resized pane content must remain hidden until commit.
    pub(crate) fn deferred_pane_content_window_ids(&self) -> std::collections::BTreeSet<String> {
        let mut window_ids = self
            .client_states
            .iter()
            .filter(|(client_id, _)| self.projected_client_id.as_ref() != Some(*client_id))
            .filter_map(|(_, state)| {
                state.mouse_resize_drag_window_id.clone().or_else(|| {
                    match state.pending_divider_layout_commit.as_ref() {
                        Some(RuntimePendingDividerLayoutCommit::Changed { window_id }) => {
                            Some(window_id.clone())
                        }
                        Some(RuntimePendingDividerLayoutCommit::NoChange) | None => None,
                    }
                })
            })
            .collect::<std::collections::BTreeSet<_>>();
        if let Some(window_id) = self.mouse_resize_drag_window_id.clone().or_else(|| {
            match self.pending_divider_layout_commit.as_ref() {
                Some(RuntimePendingDividerLayoutCommit::Changed { window_id }) => {
                    Some(window_id.clone())
                }
                Some(RuntimePendingDividerLayoutCommit::NoChange) | None => None,
            }
        }) {
            window_ids.insert(window_id);
        }
        window_ids
    }

    /// Rebinds transient projections to one cheap provisional screen resize.
    ///
    /// Baseline screens are resized with the same bounded terminal operation
    /// as the live screen. Canonical semantic replay remains deferred, while
    /// streaming and shell-preview updates retain authority over the interim
    /// generation.
    pub(crate) fn rebase_agent_presentations_after_provisional_resize(
        &mut self,
        pane_id: &str,
        previous_lineage: u64,
        resized_lineage: u64,
        size: Size,
    ) -> Result<()> {
        size.validate()?;
        let (policy, rendition) = self.settings.log_frame_settings();
        if let Some(preview) = self.agent_shell_output_previews.get_mut(pane_id)
            && preview.installed_lineage == previous_lineage
        {
            let mut baseline = preview.baseline_screen.as_ref().clone();
            baseline.set_log_frame_settings(policy.clone(), rendition);
            baseline.resize(size)?;
            preview.baseline_screen = std::sync::Arc::new(baseline);
            preview.installed_lineage = resized_lineage;
        }
        if let Some(progress) = self.action_presentation_progress.get_mut(pane_id)
            && progress.installed_lineage == previous_lineage
        {
            let mut baseline = progress.baseline_screen.as_ref().clone();
            baseline.set_log_frame_settings(policy.clone(), rendition);
            baseline.resize(size)?;
            progress.advance_snapshot_fence();
            progress.baseline_screen = std::sync::Arc::new(baseline);
            progress.installed_lineage = resized_lineage;
            progress.projected_context.size = size;
        }
        if let Some(streaming) = self.agent_streaming_say_presentations.get_mut(pane_id)
            && streaming.installed_lineage == previous_lineage
        {
            let mut baseline = streaming.baseline_screen.as_ref().clone();
            baseline.set_log_frame_settings(policy.clone(), rendition);
            baseline.resize(size)?;
            if let Some(layout) = streaming.admitted_outbound.as_mut() {
                let mut prefix = layout.prefix.as_ref().clone();
                prefix.set_log_frame_settings(policy.clone(), rendition);
                prefix.resize(size)?;
                layout.prefix = std::sync::Arc::new(prefix);
            }
            let mut provider = streaming.provider_screen.as_ref().clone();
            provider.set_log_frame_settings(policy, rendition);
            provider.resize(size)?;
            streaming.baseline_screen = std::sync::Arc::new(baseline);
            streaming.provider_screen = std::sync::Arc::new(provider);
            streaming.installed_lineage = resized_lineage;
            streaming.projected_revision = None;
            streaming.projected_context = None;
            streaming.projected_actions = None;
            streaming.projected_rationale = None;
            streaming.projected_lineage = None;
        }
        Ok(())
    }

    /// Coalesces source-backed agent presentation replay to one final pane size.
    pub(crate) fn defer_agent_presentation_resize(&mut self, pane_id: &str, size: Size) {
        self.pending_agent_presentation_resize_sizes
            .insert(pane_id.to_string(), size);
        self.pending_agent_presentation_resize_dispatches
            .insert(pane_id.to_string());
    }

    /// Reports whether one pane has deferred agent presentation replay.
    #[cfg(test)]
    pub(crate) fn agent_presentation_resize_is_deferred(&self, pane_id: &str) -> bool {
        self.pending_agent_presentation_resize_sizes
            .contains_key(pane_id)
    }

    /// Drains one coalesced worker dispatch per pane while retaining its newest size.
    pub(crate) fn take_agent_presentation_resize_dispatch_effects(
        &mut self,
    ) -> Vec<RuntimeSideEffect> {
        self.take_agent_presentation_resize_dispatch_effects_up_to(usize::MAX)
    }

    /// Reports accepted presentation/clipboard/status dispatches still at source.
    /// Pane-status preparation is a level-triggered due cue, not accepted work:
    /// its due bit can remain set after its descriptor is already offered.
    pub(crate) fn deferred_dispatches_pending(&self) -> bool {
        !self.pending_agent_presentation_resize_dispatches.is_empty()
            || !self.copy.pending_host_clipboard_reads.is_empty()
            || self
                .window_status_pill_cache
                .borrow()
                .refresh_plans_pending()
    }

    /// Transfers fitting resize dispatches while retaining every unadmitted token.
    pub(crate) fn take_agent_presentation_resize_dispatch_effects_up_to(
        &mut self,
        limit: usize,
    ) -> Vec<RuntimeSideEffect> {
        let debounce_ms = self.settings.terminal_resize_debounce_ms.max(1);
        let mut effects = Vec::new();
        while effects.len() < limit {
            let Some(pane_id) = self
                .pending_agent_presentation_resize_dispatches
                .pop_first()
            else {
                break;
            };
            effects.push(RuntimeSideEffect::DispatchAgentPresentationResize {
                pane_id,
                debounce_ms,
            });
        }
        effects
    }

    /// Requests another worker dispatch for every resize retained during a drag.
    pub(crate) fn redispatch_pending_agent_presentation_resizes(&mut self) {
        self.pending_agent_presentation_resize_dispatches
            .extend(self.pending_agent_presentation_resize_sizes.keys().cloned());
    }

    /// Requests another worker dispatch when one pane still has deferred replay.
    pub(crate) fn redispatch_pending_agent_presentation_resize(&mut self, pane_id: &str) {
        if self
            .pending_agent_presentation_resize_sizes
            .contains_key(pane_id)
        {
            self.pending_agent_presentation_resize_dispatches
                .insert(pane_id.to_string());
        }
    }
}

impl RuntimeSessionService {
    /// Suppresses only a witnessed impossible replay for unchanged source and
    /// image. Cache eviction is not a new source receipt; store replacement
    /// explicitly clears these observations through the existing cache reset.
    fn presentation_replay_is_unavailable(
        &self,
        pane: &str,
        conversation: &str,
        observation: Option<(u64, u64)>,
    ) -> bool {
        observation.is_some_and(|(revision, lineage)| {
            self.agent_pane_screen_lineage(pane, conversation) == Some(lineage)
                && self
                    .presentation
                    .agent_presentation_replay_cache
                    .source_revisions
                    .get(conversation)
                    .is_none_or(|current| *current == revision)
        })
    }

    /// Captures presentation state owned only by one pane's resume transition.
    pub(crate) fn snapshot_agent_resume_presentation(
        &self,
        pane_id: &str,
    ) -> RuntimeAgentResumePresentationSnapshot {
        RuntimeAgentResumePresentationSnapshot {
            header_owner: self.agent_pane_screen_state(pane_id).and_then(|state| {
                let conversation = state.conversation_id().to_string();
                self.agent_pane_screen_lineage(pane_id, &conversation)
                    .map(|lineage| (conversation, lineage))
            }),
            prompt_input: self
                .presentation
                .agent_prompt_inputs
                .get(pane_id)
                .map(|input| (**input).clone()),
            pending_steering_suffix: self
                .presentation
                .pending_steering_suffixes
                .get(pane_id)
                .cloned(),
            presented_steering_receipts: self
                .presentation
                .presented_steering_receipts
                .iter()
                .filter(|(pane, _, _)| pane == pane_id)
                .cloned()
                .collect(),
            steering_presentation_retries: self
                .presentation
                .steering_presentation_retries
                .iter()
                .filter(|((pane, _), _)| pane == pane_id)
                .map(|(key, retry)| (key.clone(), retry.clone()))
                .collect(),
            shell_output_previews: self
                .presentation
                .agent_shell_output_previews
                .get(pane_id)
                .cloned(),
            action_presentation_progress: self
                .presentation
                .action_presentation_progress
                .get(pane_id)
                .cloned(),
            streaming_say_presentation: self
                .presentation
                .agent_streaming_say_presentations
                .get(pane_id)
                .cloned(),
            pending_final_say_preview: self
                .presentation
                .agent_pending_final_say_previews
                .get(pane_id)
                .cloned(),
            promoted_streaming_say_actions: self
                .presentation
                .agent_promoted_streaming_say_actions
                .iter()
                .filter(|((candidate_pane_id, _turn_id), _indices)| candidate_pane_id == pane_id)
                .map(|(key, indices)| (key.clone(), indices.clone()))
                .collect(),
            accepted_streaming_headers: self
                .presentation
                .agent_accepted_streaming_headers
                .iter()
                .filter(|((candidate_pane_id, _, _), _)| candidate_pane_id == pane_id)
                .map(|(key, header)| (key.clone(), header.clone()))
                .collect(),
            projection: self
                .presentation
                .agent_presentation_projection_cache
                .get(pane_id)
                .cloned(),
            pending_resize: self
                .presentation
                .pending_agent_presentation_resize_sizes
                .get(pane_id)
                .copied(),
            replay_active: self
                .presentation
                .agent_presentation_replay_panes
                .contains(pane_id),
            copy_modes: self
                .presentation
                .copy
                .active_copy_modes
                .iter()
                .filter(|((candidate, _), _)| candidate == pane_id)
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            scrollback_surfaces: self
                .presentation
                .copy
                .scrollback_copy_mode_panes
                .iter()
                .filter(|(candidate, _)| candidate == pane_id)
                .cloned()
                .collect(),
            mouse_selection_drag_state: self
                .presentation
                .mouse_selection_drag_state
                .as_ref()
                .filter(|state| state.pane_id == pane_id)
                .cloned(),
            last_mouse_click_state: self
                .presentation
                .last_mouse_click_state
                .as_ref()
                .filter(|state| state.pane_id == pane_id)
                .cloned(),
            deferred_word_copy_cleanup: self
                .presentation
                .deferred_word_copy_cleanup
                .borrow()
                .as_ref()
                .filter(|(candidate, _, _, _)| candidate == pane_id)
                .cloned(),
        }
    }

    /// Discharges only the unchanged original progress projection after the
    /// owning resume/hydration operation accepts its complete replacement.
    /// Canonical execution and completion-group ownership are not changed.
    pub(crate) fn commit_agent_resume_progress_replacement(
        &mut self,
        pane_id: &str,
        snapshot: &RuntimeAgentResumePresentationSnapshot,
    ) {
        if let Some(original) = snapshot.action_presentation_progress.as_ref() {
            if self
                .presentation
                .action_presentation_progress
                .get(pane_id)
                .is_some_and(|current| {
                    std::sync::Arc::ptr_eq(&original.snapshot_current, &current.snapshot_current)
                })
            {
                self.presentation.commit_action_progress(pane_id, None);
            }
            original
                .snapshot_current
                .store(false, std::sync::atomic::Ordering::Release);
        }
        if let Some(original) = snapshot.shell_output_previews.as_ref() {
            if self
                .presentation
                .agent_shell_output_previews
                .get(pane_id)
                .is_some_and(|current| {
                    std::sync::Arc::ptr_eq(&original.snapshot_current, &current.snapshot_current)
                })
            {
                self.presentation.commit_shell_preview(pane_id, None);
            }
            original
                .snapshot_current
                .store(false, std::sync::atomic::Ordering::Release);
        }
    }

    /// Rebinds only an unchanged original source to the exact screen image the
    /// owning resume/hydration transaction just restored. Generic setters and
    /// stale snapshot restoration never acquire this rollback association.
    pub(crate) fn restore_agent_resume_presentation_after_screen_rollback(
        &mut self,
        pane_id: &str,
        mut snapshot: RuntimeAgentResumePresentationSnapshot,
    ) {
        if let Some(original) = snapshot.shell_output_previews.as_mut()
            && original
                .snapshot_current
                .load(std::sync::atomic::Ordering::Acquire)
        {
            if snapshot
                .header_owner
                .as_ref()
                .is_some_and(|(conversation, lineage)| {
                    conversation == &original.conversation_id
                        && *lineage == original.installed_lineage
                })
                && let Some(lineage) =
                    self.agent_pane_screen_lineage(pane_id, &original.conversation_id)
            {
                original.installed_lineage = lineage;
            }
            original
                .snapshot_current
                .store(false, std::sync::atomic::Ordering::Release);
            self.presentation
                .commit_shell_preview(pane_id, Some(original.clone()));
            if let Some(current) = self.presentation.agent_shell_output_previews.get(pane_id) {
                *original = current.clone();
            }
        }
        if let Some(original) = snapshot.action_presentation_progress.as_mut()
            && original.snapshot_is_current()
        {
            if snapshot
                .header_owner
                .as_ref()
                .is_some_and(|(conversation, lineage)| {
                    conversation == &original.conversation_id
                        && *lineage == original.installed_lineage
                })
                && let Some(lineage) =
                    self.agent_pane_screen_lineage(pane_id, &original.conversation_id)
            {
                original.installed_lineage = lineage;
            }
            original
                .snapshot_current
                .store(false, std::sync::atomic::Ordering::Release);
            self.presentation
                .commit_action_progress(pane_id, Some(original.clone()));
            if let Some(current) = self.presentation.action_presentation_progress.get(pane_id) {
                *original = current.clone();
            }
        }
        self.restore_agent_resume_presentation(pane_id, snapshot);
    }

    /// Restores one pane's exact presentation state after resume failure.
    pub(crate) fn restore_agent_resume_presentation(
        &mut self,
        pane_id: &str,
        mut snapshot: RuntimeAgentResumePresentationSnapshot,
    ) {
        let retry_owner = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.session_id.clone());
        let current_conversation = self
            .agent_pane_screen_state(pane_id)
            .map(|state| state.conversation_id().to_string());
        let current_lineage = current_conversation
            .as_deref()
            .and_then(|conversation_id| self.agent_pane_screen_lineage(pane_id, conversation_id));
        if snapshot
            .header_owner
            .as_ref()
            .is_none_or(|(conversation, lineage)| {
                current_conversation.as_deref() != Some(conversation.as_str())
                    || current_lineage != Some(*lineage)
            })
        {
            snapshot.accepted_streaming_headers.clear();
        }
        snapshot.shell_output_previews = snapshot.shell_output_previews.take().filter(|preview| {
            preview
                .snapshot_current
                .load(std::sync::atomic::Ordering::Acquire)
                && self
                    .presentation
                    .agent_shell_output_previews
                    .get(pane_id)
                    .is_some_and(|current| {
                        std::sync::Arc::ptr_eq(&preview.snapshot_current, &current.snapshot_current)
                    })
                && current_conversation.as_deref() == Some(preview.conversation_id.as_str())
                && current_lineage == Some(preview.installed_lineage)
        });
        snapshot.action_presentation_progress = snapshot
            .action_presentation_progress
            .take()
            .filter(|progress| {
                progress.snapshot_is_current()
                    && self
                        .presentation
                        .action_presentation_progress
                        .get(pane_id)
                        .is_some_and(|current| {
                            std::sync::Arc::ptr_eq(
                                &progress.snapshot_current,
                                &current.snapshot_current,
                            )
                        })
                    && current_conversation.as_deref() == Some(progress.conversation_id.as_str())
                    && current_lineage == Some(progress.installed_lineage)
            });
        snapshot.streaming_say_presentation =
            snapshot
                .streaming_say_presentation
                .take()
                .filter(|streaming| {
                    current_conversation.as_deref() == Some(streaming.conversation_id.as_str())
                        && current_lineage == Some(streaming.installed_lineage)
                });
        let matching_final_preview = snapshot.pending_final_say_preview.take().filter(|preview| {
            current_conversation.as_deref() == Some(preview.conversation_id.as_str())
                && current_lineage == Some(preview.installed_lineage)
        });
        if snapshot.streaming_say_presentation.is_none() {
            snapshot.promoted_streaming_say_actions.clear();
        }
        if let Some(preview) = matching_final_preview {
            if preview.is_published() {
                // Promotion need not change screen lineage. Keep the live
                // receipts for these finals rather than restoring the older
                // snapshot's provisional owner or losing duplicate suppression.
                let key = (pane_id.to_owned(), preview.turn_id.clone());
                if let Some(live) = self
                    .presentation
                    .agent_promoted_streaming_say_actions
                    .get(&key)
                {
                    let indices = snapshot
                        .promoted_streaming_say_actions
                        .entry(key)
                        .or_default();
                    indices.extend(
                        preview
                            .finals
                            .iter()
                            .map(|(index, _)| *index)
                            .filter(|index| live.contains(index)),
                    );
                }
            } else {
                snapshot.pending_final_say_preview = Some(preview);
            }
        }
        self.presentation.pending_steering_suffixes.remove(pane_id);
        self.presentation
            .presented_steering_receipts
            .retain(|(pane, _, _)| pane != pane_id);
        if let Some((owner, _, rows)) = snapshot.pending_steering_suffix
            && current_conversation.as_deref() == Some(owner.as_str())
            && let Some(lineage) = current_lineage
        {
            self.presentation
                .pending_steering_suffixes
                .insert(pane_id.to_string(), (owner, lineage, rows));
        }
        self.presentation.presented_steering_receipts.extend(
            snapshot
                .presented_steering_receipts
                .into_iter()
                .filter(|(_, owner, _)| current_conversation.as_deref() == Some(owner.as_str())),
        );
        // Provisional replacement is not owner retirement when resume rolls
        // back. Restore exact deadlines/backoff even if no screen was installed
        // before the failure; shell conversation identity owns this obligation.
        self.presentation
            .steering_presentation_retries
            .retain(|(pane, _), _| pane != pane_id);
        self.presentation.steering_presentation_retries.extend(
            snapshot
                .steering_presentation_retries
                .into_iter()
                .filter(|((_, owner), _)| retry_owner.as_deref() == Some(owner.as_str())),
        );
        self.presentation.agent_prompt_inputs.remove(pane_id);
        self.presentation
            .agent_prompt_selector_refreshes
            .retain(|(_, candidate), _| candidate != pane_id);
        if let Some(value) = snapshot.prompt_input {
            self.presentation
                .agent_prompt_inputs
                .insert(pane_id.to_string(), value.into());
        }
        if let Some(value) = snapshot.shell_output_previews {
            self.presentation
                .agent_shell_output_previews
                .insert(pane_id.to_string(), value);
        }
        if let Some(value) = snapshot.action_presentation_progress {
            // Missing/rejected snapshots do not delete a newer owner, and an
            // empty canonical slot is never permission to resurrect old source.
            self.presentation
                .action_presentation_progress
                .insert(pane_id.to_string(), value);
        }
        self.presentation
            .agent_streaming_say_presentations
            .remove(pane_id);
        if let Some(value) = snapshot.streaming_say_presentation {
            self.presentation
                .agent_streaming_say_presentations
                .insert(pane_id.to_string(), value);
        }
        self.presentation
            .agent_pending_final_say_previews
            .remove(pane_id);
        if let Some(value) = snapshot.pending_final_say_preview {
            self.presentation
                .agent_pending_final_say_previews
                .insert(pane_id.to_string(), value);
        }
        self.presentation
            .agent_promoted_streaming_say_actions
            .retain(|(candidate_pane_id, _turn_id), _indices| candidate_pane_id != pane_id);
        self.presentation
            .agent_promoted_streaming_say_actions
            .extend(snapshot.promoted_streaming_say_actions);
        self.presentation
            .agent_accepted_streaming_headers
            .retain(|(candidate_pane_id, _, _), _| candidate_pane_id != pane_id);
        self.presentation
            .agent_accepted_streaming_headers
            .extend(snapshot.accepted_streaming_headers);
        self.presentation
            .agent_presentation_projection_cache
            .remove(pane_id);
        if let Some(value) = snapshot.projection {
            self.presentation
                .agent_presentation_projection_cache
                .insert(pane_id.to_string(), value);
        }
        self.presentation
            .pending_agent_presentation_resize_sizes
            .remove(pane_id);
        if let Some(value) = snapshot.pending_resize {
            self.presentation
                .pending_agent_presentation_resize_sizes
                .insert(pane_id.to_string(), value);
        }
        self.presentation
            .agent_presentation_replay_panes
            .remove(pane_id);
        if snapshot.replay_active {
            self.presentation
                .agent_presentation_replay_panes
                .insert(pane_id.to_string());
        }
        self.clear_copy_state_for_pane(pane_id);
        self.presentation
            .copy
            .active_copy_modes
            .extend(snapshot.copy_modes);
        self.presentation
            .copy
            .scrollback_copy_mode_panes
            .extend(snapshot.scrollback_surfaces);
        if let Some(state) = snapshot.mouse_selection_drag_state {
            self.presentation.mouse_selection_drag_state = Some(state);
        }
        if let Some(state) = snapshot.last_mouse_click_state {
            self.presentation.last_mouse_click_state = Some(state);
        }
        if let Some(state) = snapshot.deferred_word_copy_cleanup {
            self.presentation
                .deferred_word_copy_cleanup
                .replace(Some(state));
        }
    }

    /// Retains one pane's parent projection before an ephemeral loop rebinds it.
    pub(crate) fn retain_agent_loop_parent_projection(&mut self, loop_id: &str, pane_id: &str) {
        if self
            .presentation
            .agent_loop_parent_projections
            .contains_key(loop_id)
        {
            return;
        }
        let agent_screen = self
            .agent_pane_screen_state(pane_id)
            .map(|state| (state.conversation_id().to_string(), state.screen().clone()));
        let presentation = self.snapshot_agent_resume_presentation(pane_id);
        self.presentation.agent_loop_parent_projections.insert(
            loop_id.to_string(),
            RuntimeAgentLoopParentProjectionSnapshot {
                pane_id: pane_id.to_string(),
                agent_screen,
                presentation,
            },
        );
    }

    /// Restores and consumes the exact parent projection retained for one loop.
    pub(crate) fn restore_agent_loop_parent_projection(&mut self, loop_id: &str, pane_id: &str) {
        let Some(snapshot) = self
            .presentation
            .agent_loop_parent_projections
            .remove(loop_id)
        else {
            return;
        };
        if snapshot.pane_id != pane_id {
            return;
        }
        if let Some((conversation_id, screen)) = snapshot.agent_screen {
            self.set_agent_pane_screen(pane_id, conversation_id, screen);
        } else {
            self.remove_agent_pane_screen(pane_id);
        }
        self.restore_agent_resume_presentation(pane_id, snapshot.presentation);
    }

    /// Discards retained loop projections owned by a pane that is being removed.
    pub(crate) fn discard_agent_loop_parent_projections_for_pane(&mut self, pane_id: &str) {
        self.presentation
            .agent_loop_parent_projections
            .retain(|_, snapshot| snapshot.pane_id != pane_id);
    }

    /// Acknowledges pending completion attention for the currently focused pane.
    pub(crate) fn acknowledge_focused_pane_completion(&mut self) {
        if let Ok(pane_id) = self.active_pane_id() {
            self.presentation
                .acknowledge_completion_attention(pane_id.as_str());
        }
    }

    /// Returns host clipboard state for presentation integration tests.
    #[cfg(test)]
    pub(crate) fn host_clipboard_for_tests(&self) -> &HostClipboard {
        &self.presentation.copy.host_clipboard
    }

    /// Returns mutable host clipboard state for presentation integration fixtures.
    #[cfg(test)]
    pub(crate) fn host_clipboard_mut_for_tests(&mut self) -> &mut HostClipboard {
        &mut self.presentation.copy.host_clipboard
    }

    /// Returns active agent prompt editors for integration tests.
    #[cfg(test)]
    pub(crate) fn agent_prompt_inputs_for_tests(&self) -> &RuntimeAgentPromptInputs {
        &self.presentation.agent_prompt_inputs
    }

    /// Returns mutable agent prompt editors for integration fixtures.
    #[cfg(test)]
    pub(crate) fn agent_prompt_inputs_mut_for_tests(&mut self) -> &mut RuntimeAgentPromptInputs {
        &mut self.presentation.agent_prompt_inputs
    }

    /// Replaces frame visibility for a presentation integration fixture.
    #[cfg(test)]
    pub(crate) fn set_frame_visibility_for_tests(
        &mut self,
        window_frames_enabled: bool,
        pane_frames_enabled: bool,
    ) {
        self.presentation.settings.window_frames_enabled = window_frames_enabled;
        self.presentation.settings.pane_frames_enabled = pane_frames_enabled;
    }

    /// Replaces zen-mode visibility for a presentation integration fixture.
    #[cfg(test)]
    pub(crate) fn set_terminal_zen_mode_for_tests(&mut self, enabled: bool) {
        self.presentation.settings.terminal_zen_mode = enabled;
    }

    /// Replaces pane frame placement for a presentation integration fixture.
    #[cfg(test)]
    pub(crate) fn set_pane_frame_position_for_tests(&mut self, position: TerminalFramePosition) {
        self.presentation.settings.pane_frame_position = position;
    }

    /// Removes every staged component after one synchronous pager adoption,
    /// including failed rendering. No later response can borrow this capability.
    pub(crate) fn discard_pending_record_browser_overlay(&mut self, pane_id: &str, command: &str) {
        let key = (pane_id.to_string(), command.to_string());
        self.presentation
            .pending_record_browser_overlays
            .remove(&key);
        self.presentation
            .pending_record_browser_overlay_sources
            .remove(&key);
        self.presentation
            .pending_record_browser_overlay_stacks
            .remove(&key);
    }

    /// Registers typed browser state for a later agent-shell display response.
    pub(crate) fn register_pending_record_browser_overlay(
        &mut self,
        pane_id: &str,
        command: &str,
        browser: mez_mux::record_browser::RecordBrowser,
        source: Option<RuntimeRecordBrowserOverlaySource>,
    ) {
        let key = (pane_id.to_string(), command.to_string());
        self.presentation
            .pending_record_browser_overlay_stacks
            .remove(&key);
        // A registration owns the key: without a source the previous entry must
        // go, or a later refresh of this overlay would query the old backend and
        // replace the browser the caller just registered.
        if let Some(source) = source.as_ref()
            && matches!(
                source,
                RuntimeRecordBrowserOverlaySource::SavedSessions { .. }
                    | RuntimeRecordBrowserOverlaySource::Issues { .. }
                    | RuntimeRecordBrowserOverlaySource::Memories { .. }
                    | RuntimeRecordBrowserOverlaySource::Context { .. }
            )
        {
            // A browser opening now must not inherit a claim queued for the one it
            // replaces, whichever family owns the key.
            let refresh_key = Self::record_browser_refresh_key_for(source, pane_id);
            self.presentation.begin_record_browser_refresh(&refresh_key);
            self.presentation
                .clear_record_browser_pending_target(&refresh_key);
        }
        match source {
            Some(source) => {
                self.presentation
                    .pending_record_browser_overlay_sources
                    .insert(key.clone(), source);
            }
            None => {
                self.presentation
                    .pending_record_browser_overlay_sources
                    .remove(&key);
            }
        }
        self.presentation
            .pending_record_browser_overlays
            .insert(key, browser);
    }

    /// Registers a browser and the parent frame owned by its settled deferred
    /// command claim.
    pub(crate) fn register_pending_record_browser_overlay_with_stack(
        &mut self,
        pane_id: &str,
        command: &str,
        browser: mez_mux::record_browser::RecordBrowser,
        source: Option<RuntimeRecordBrowserOverlaySource>,
        stack: Option<Vec<RuntimeRecordBrowserOverlayFrame>>,
    ) {
        self.register_pending_record_browser_overlay(pane_id, command, browser, source);
        if let Some(stack) = stack {
            self.presentation
                .pending_record_browser_overlay_stacks
                .insert((pane_id.to_string(), command.to_string()), stack);
        }
    }

    /// Retains a parent browser frame until its deferred command claim settles.
    pub(crate) fn set_pending_record_browser_overlay_claim_stack(
        &mut self,
        pane_id: &str,
        claim_generation: u64,
        stack: Vec<RuntimeRecordBrowserOverlayFrame>,
    ) {
        self.presentation
            .pending_record_browser_overlay_claim_stacks
            .insert((pane_id.to_string(), claim_generation), stack);
    }

    /// Takes the parent browser frame owned by one deferred command claim.
    pub(crate) fn take_pending_record_browser_overlay_claim_stack(
        &mut self,
        pane_id: &str,
        claim_generation: u64,
    ) -> Option<Vec<RuntimeRecordBrowserOverlayFrame>> {
        self.presentation
            .pending_record_browser_overlay_claim_stacks
            .remove(&(pane_id.to_string(), claim_generation))
    }

    /// Reports how many deferred record-browser parent frames remain for tests.
    #[cfg(test)]
    pub(crate) fn pending_record_browser_overlay_claim_stack_count_for_tests(&self) -> usize {
        self.presentation
            .pending_record_browser_overlay_claim_stacks
            .len()
    }

    /// Reports whether product window frames are enabled.
    pub(crate) fn window_frames_enabled(&self) -> bool {
        self.presentation.settings.window_frames_enabled
    }

    /// Reports whether window frame rows are visible after zen-mode policy.
    pub(crate) fn effective_window_frames_enabled(&self) -> bool {
        self.presentation.settings.window_frames_enabled
            && !self.presentation.settings.terminal_zen_mode
    }

    /// Reports whether a conditional window-group frame is visible.
    pub(crate) fn effective_group_frame_visible(&self) -> bool {
        !self.presentation.settings.terminal_zen_mode && self.session.window_groups().len() > 1
    }

    /// Reports whether passive Mezzanine chrome is configured to be hidden.
    pub(crate) fn terminal_zen_mode(&self) -> bool {
        self.presentation.settings.terminal_zen_mode
    }

    /// Returns the configured window frame template.
    pub(crate) fn window_frame_template(&self) -> &str {
        &self.presentation.settings.window_frame_template
    }

    /// Returns the configured window frame placement.
    pub(crate) fn window_frame_position(&self) -> TerminalFramePosition {
        self.presentation.settings.window_frame_position
    }

    /// Returns the configured window frame style.
    pub(crate) fn window_frame_style(&self) -> TerminalFrameStyle {
        self.presentation.settings.window_frame_style
    }

    /// Returns window fields eligible for frame template expansion.
    pub(crate) fn window_frame_visible_fields(&self) -> &[String] {
        &self.presentation.settings.window_frame_visible_fields
    }

    /// Reports whether product pane frames are enabled.
    pub(crate) fn pane_frames_enabled(&self) -> bool {
        self.presentation.settings.pane_frames_enabled
    }

    /// Reports whether pane frame rows are visible after zen-mode policy.
    pub(crate) fn effective_pane_frames_enabled(&self) -> bool {
        self.presentation.settings.pane_frames_enabled
            && !self.presentation.settings.terminal_zen_mode
    }

    /// Returns the configured pane frame template.
    pub(crate) fn pane_frame_template(&self) -> &str {
        &self.presentation.settings.pane_frame_template
    }

    /// Returns the atomically resolved pane-status configuration.
    #[cfg(test)]
    pub(crate) fn pane_status_config(&self) -> &crate::host::terminal::PaneStatusConfig {
        &self.presentation.settings.pane_status
    }

    /// Returns the configured pane frame placement.
    pub(crate) fn pane_frame_position(&self) -> TerminalFramePosition {
        self.presentation.settings.pane_frame_position
    }

    /// Returns the configured pane frame style.
    pub(crate) fn pane_frame_style(&self) -> TerminalFrameStyle {
        self.presentation.settings.pane_frame_style
    }

    /// Returns pane fields eligible for frame template expansion.
    pub(crate) fn pane_frame_visible_fields(&self) -> &[String] {
        &self.presentation.settings.pane_frame_visible_fields
    }

    /// Returns the active product UI theme.
    pub(crate) fn ui_theme(&self) -> &UiTheme {
        &self.presentation.settings.ui_theme
    }

    /// Returns the configured maximum width for product-owned agent display rows.
    pub(crate) fn terminal_agent_wrap_column_cap(&self) -> usize {
        self.presentation.settings.terminal_agent_wrap_column_cap
    }

    /// Returns the structured blocking-editor command candidates.
    pub(crate) fn external_editor_config(&self) -> &crate::runtime::RuntimeExternalEditorConfig {
        &self.presentation.settings.external_editor
    }

    /// Returns the configured mux key bindings.
    pub(crate) fn key_bindings(&self) -> &KeyBindings {
        &self.presentation.settings.key_bindings
    }

    /// Returns configured prefix-table command bindings.
    pub(crate) fn command_bindings(
        &self,
    ) -> &std::collections::BTreeMap<KeyChord, RuntimeCommandBinding> {
        &self.presentation.settings.command_bindings
    }

    /// Returns the runtime's bounded internal paste-buffer store.
    pub fn paste_buffers(&self) -> &PasteBuffers {
        &self.presentation.copy.paste_buffers
    }

    /// Returns mutable paste-buffer storage to product command adapters.
    pub(crate) fn paste_buffers_mut(&mut self) -> &mut PasteBuffers {
        &mut self.presentation.copy.paste_buffers
    }

    /// Returns the selected implicit copy and paste buffer.
    pub(crate) fn active_paste_buffer(&self) -> Option<&str> {
        self.presentation.copy.active_paste_buffer.as_deref()
    }

    /// Replaces the selected implicit copy and paste buffer.
    pub(crate) fn set_active_paste_buffer(&mut self, name: Option<String>) {
        self.presentation.copy.active_paste_buffer = name;
    }

    /// Returns active copy modes keyed by pane and retained surface.
    pub(crate) fn active_copy_modes(
        &self,
    ) -> &std::collections::BTreeMap<(String, PaneSurfaceKind), CopyMode> {
        &self.presentation.copy.active_copy_modes
    }

    /// Returns mutable surface-qualified copy modes to copy and process adapters.
    pub(crate) fn active_copy_modes_mut(
        &mut self,
    ) -> &mut std::collections::BTreeMap<(String, PaneSurfaceKind), CopyMode> {
        &mut self.presentation.copy.active_copy_modes
    }

    /// Returns the interaction key for a pane's currently presented surface.
    pub(crate) fn presented_copy_mode_key(&self, pane_id: &str) -> (String, PaneSurfaceKind) {
        self.copy_mode_key(pane_id, self.presented_pane_surface(pane_id))
    }

    /// Returns the interaction key for one explicitly owned pane surface.
    pub(crate) fn copy_mode_key(
        &self,
        pane_id: &str,
        surface: PaneSurfaceKind,
    ) -> (String, PaneSurfaceKind) {
        (pane_id.to_string(), surface)
    }

    /// Returns the retained copy mode for a pane's currently presented surface.
    pub(crate) fn active_copy_mode_for_presented_surface(
        &self,
        pane_id: &str,
    ) -> Option<&CopyMode> {
        let key = self.presented_copy_mode_key(pane_id);
        self.presentation.copy.active_copy_modes.get(&key)
    }

    /// Returns mutable copy state for a pane's currently presented surface.
    pub(crate) fn active_copy_mode_for_presented_surface_mut(
        &mut self,
        pane_id: &str,
    ) -> Option<&mut CopyMode> {
        let key = self.presented_copy_mode_key(pane_id);
        self.presentation.copy.active_copy_modes.get_mut(&key)
    }

    /// Installs copy state for a pane's currently presented surface.
    pub(crate) fn insert_active_copy_mode_for_presented_surface(
        &mut self,
        pane_id: &str,
        mut copy_mode: CopyMode,
    ) {
        let key = self.presented_copy_mode_key(pane_id);
        copy_mode.set_agent_surface(key.1 == PaneSurfaceKind::Agent);
        self.presentation
            .copy
            .active_copy_modes
            .insert(key, copy_mode);
    }

    /// Removes copy state for a pane's currently presented surface.
    pub(crate) fn remove_active_copy_mode_for_presented_surface(
        &mut self,
        pane_id: &str,
    ) -> Option<CopyMode> {
        let key = self.presented_copy_mode_key(pane_id);
        self.presentation.copy.active_copy_modes.remove(&key)
    }

    /// Reports whether transient scrollback copy mode owns the presented surface.
    pub(crate) fn presented_surface_uses_scrollback_copy_mode(&self, pane_id: &str) -> bool {
        let key = self.presented_copy_mode_key(pane_id);
        self.presentation
            .copy
            .scrollback_copy_mode_panes
            .contains(&key)
    }

    /// Marks the pane's currently presented surface as transient scrollback copy mode.
    pub(crate) fn mark_presented_surface_scrollback_copy_mode(&mut self, pane_id: &str) {
        let key = self.presented_copy_mode_key(pane_id);
        self.presentation
            .copy
            .scrollback_copy_mode_panes
            .insert(key);
    }

    /// Removes transient scrollback state from the pane's presented surface.
    pub(crate) fn remove_presented_surface_scrollback_copy_mode(&mut self, pane_id: &str) -> bool {
        let key = self.presented_copy_mode_key(pane_id);
        self.presentation
            .copy
            .scrollback_copy_mode_panes
            .remove(&key)
    }

    /// Clears copy and transient scrollback state for the presented surface only.
    pub(crate) fn clear_copy_state_for_presented_surface(&mut self, pane_id: &str) {
        let surface = self.presented_pane_surface(pane_id);
        self.clear_copy_state_for_surface(pane_id, surface);
    }

    /// Clears copy and transient scrollback state for one explicit surface.
    pub(crate) fn clear_copy_state_for_surface(&mut self, pane_id: &str, surface: PaneSurfaceKind) {
        let key = self.copy_mode_key(pane_id, surface);
        self.presentation.copy.active_copy_modes.remove(&key);
        self.presentation
            .copy
            .scrollback_copy_mode_panes
            .remove(&key);
    }

    /// Removes copy and transient scrollback state for every surface of a pane.
    pub(crate) fn clear_copy_state_for_pane(&mut self, pane_id: &str) {
        self.presentation
            .copy
            .active_copy_modes
            .retain(|(candidate, _), _| candidate != pane_id);
        self.presentation
            .copy
            .scrollback_copy_mode_panes
            .retain(|(candidate, _)| candidate != pane_id);
        if self
            .presentation
            .mouse_selection_drag_state
            .as_ref()
            .is_some_and(|state| state.pane_id == pane_id)
        {
            self.presentation.mouse_selection_drag_state = None;
        }
        if self
            .presentation
            .last_mouse_click_state
            .as_ref()
            .is_some_and(|state| state.pane_id == pane_id)
        {
            self.presentation.last_mouse_click_state = None;
        }
        if self
            .presentation
            .deferred_word_copy_cleanup
            .borrow()
            .as_ref()
            .is_some_and(|(candidate, _, _, _)| candidate == pane_id)
        {
            self.presentation.deferred_word_copy_cleanup.replace(None);
        }
    }

    /// Removes pane-scoped interaction state from every exact client.
    pub(crate) fn clear_client_interaction_state_for_removed_pane(&mut self, pane_id: &str) {
        self.presentation.remove_pane_state_for_all_clients(pane_id);
    }

    /// Clears copy and transient mouse state owned by one retained pane surface.
    pub(crate) fn clear_interaction_state_for_surface(
        &mut self,
        pane_id: &str,
        surface: PaneSurfaceKind,
    ) {
        self.clear_copy_state_for_surface(pane_id, surface);
        if self
            .presentation
            .mouse_selection_drag_state
            .as_ref()
            .is_some_and(|state| state.pane_id == pane_id && state.surface == surface)
        {
            self.presentation.mouse_selection_drag_state = None;
        }
        if self
            .presentation
            .last_mouse_click_state
            .as_ref()
            .is_some_and(|state| state.pane_id == pane_id && state.surface == surface)
        {
            self.presentation.last_mouse_click_state = None;
        }
        if self
            .presentation
            .deferred_word_copy_cleanup
            .borrow()
            .as_ref()
            .is_some_and(|(candidate, candidate_surface, _, _)| {
                candidate == pane_id && *candidate_surface == surface
            })
        {
            self.presentation.deferred_word_copy_cleanup.replace(None);
        }
    }

    /// Replaces the desktop clipboard adapter after configuration changes.
    pub(crate) fn set_host_clipboard(&mut self, host_clipboard: HostClipboard) {
        self.presentation.copy.host_clipboard =
            self.host_clipboard_with_session_environment(host_clipboard);
    }

    /// Rebinds the existing clipboard after the session proxy is installed.
    pub(super) fn refresh_host_clipboard_environment(&mut self) {
        self.set_host_clipboard(self.presentation.copy.host_clipboard.clone());
    }

    /// Returns the configured OSC 52 terminal clipboard policy.
    pub(crate) fn terminal_clipboard(&self) -> ClipboardPolicy {
        self.presentation.settings.terminal_clipboard
    }

    /// Removes one active agent prompt editor and returns its state.
    pub(crate) fn remove_agent_prompt_input(
        &mut self,
        pane_id: &str,
    ) -> Option<RuntimeAgentPromptInput> {
        self.presentation
            .agent_prompt_selector_refreshes
            .retain(|(_, candidate), _| candidate != pane_id);
        self.presentation
            .agent_prompt_inputs
            .remove(pane_id)
            .map(RuntimeAgentPromptInputHandle::into_inner)
    }

    /// Returns mutable agent prompt editor state for one pane.
    pub(crate) fn agent_prompt_input_mut(
        &mut self,
        pane_id: &str,
    ) -> Option<&mut RuntimeAgentPromptInput> {
        self.presentation
            .agent_prompt_inputs
            .get_mut(pane_id)
            .map(|input| &mut **input)
    }

    /// Clones one pane prompt from the exact client's transient presentation.
    pub(crate) fn agent_prompt_input_for_client(
        &mut self,
        client_id: &mez_core::ids::ClientId,
        pane_id: &str,
    ) -> Option<RuntimeAgentPromptInput> {
        self.presentation.capture_projected_client_state();
        self.presentation
            .client_states
            .get(client_id)
            .and_then(|state| state.agent_prompt_inputs.get(pane_id))
            .map(|input| (**input).clone())
    }

    /// Replaces one pane prompt in the exact client's transient presentation.
    pub(crate) fn set_agent_prompt_input_for_client(
        &mut self,
        client_id: &mez_core::ids::ClientId,
        pane_id: &str,
        prompt_input: RuntimeAgentPromptInput,
    ) {
        self.presentation.capture_projected_client_state();
        self.presentation
            .agent_prompt_selector_refreshes
            .remove(&(client_id.clone(), pane_id.to_string()));
        if self.presentation.projected_client_id.as_ref() == Some(client_id) {
            self.presentation
                .agent_prompt_inputs
                .insert(pane_id.to_string(), prompt_input.into());
            self.presentation.capture_projected_client_state();
            return;
        }
        let state = self
            .presentation
            .client_states
            .entry(client_id.clone())
            .or_default();
        state
            .agent_prompt_inputs
            .insert(pane_id.to_string(), prompt_input.into());
        state.presentation_revision = state.presentation_revision.saturating_add(1);
    }

    /// Fences all projected and retained editors without changing live config authority.
    pub(crate) fn advance_agent_prompt_selector_source_epoch(&mut self) {
        let epoch = &mut self.presentation.agent_prompt_selector_source_epoch;
        *epoch = epoch.saturating_add(1);
        self.presentation.agent_prompt_selector_refreshes.clear();
    }

    /// Marks runtime-provided agent selector candidates stale for every prompt.
    ///
    /// The next input batch starts a nonblocking refresh after the durable
    /// source backing completions has changed. Existing candidates remain
    /// available until the replacement snapshot completes.
    pub(crate) fn invalidate_agent_prompt_selector_extra_candidates(&mut self) {
        for prompt in self.presentation.agent_prompt_inputs.values_mut() {
            prompt.selector_extra_candidates_loaded = false;
            prompt.selector_extra_candidates_generation = prompt
                .selector_extra_candidates_generation
                .saturating_add(1);
        }
        self.presentation.agent_prompt_selector_refreshes.clear();
        let pane_ids = self
            .presentation
            .agent_prompt_inputs
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for pane_id in pane_ids {
            self.request_agent_prompt_selector_extra_candidates_refresh(&pane_id);
        }
    }

    /// Clears every active agent prompt editor during lifecycle teardown.
    pub(crate) fn clear_agent_prompt_inputs(&mut self) {
        self.presentation.agent_prompt_inputs.clear();
        self.presentation.agent_prompt_selector_refreshes.clear();
        self.presentation.external_agent_prompt_edits.clear();
        if let Some(pool) = self
            .presentation
            .agent_prompt_selector_refresh_pool
            .as_mut()
        {
            pool.shutdown();
        }
        self.presentation.agent_prompt_selector_refresh_pool = None;
    }

    /// Returns the selector-refresh pool, starting it on first use.
    pub(crate) fn agent_prompt_selector_refresh_pool(
        &mut self,
    ) -> &mut selector_pool::RuntimeAgentSelectorRefreshPool {
        self.presentation
            .agent_prompt_selector_refresh_pool
            .get_or_insert_with(selector_pool::RuntimeAgentSelectorRefreshPool::new)
    }

    /// Drains command-backed status pill refreshes scheduled during rendering.
    pub(crate) fn drain_status_pill_refresh_transition(&self) -> RuntimeTransition {
        self.drain_status_pill_refresh_transition_up_to(usize::MAX)
    }

    /// Leaves unadmitted status generations at their original cache owner.
    pub(crate) fn drain_status_pill_refresh_transition_up_to(
        &self,
        limit: usize,
    ) -> RuntimeTransition {
        let window_plans = self
            .presentation
            .window_status_pill_cache
            .borrow_mut()
            .drain_refresh_plans_up_to(limit);
        let pane_preparation_needed = window_plans.len() < limit
            && self
                .presentation
                .pane_status_provider_cache
                .borrow()
                .preparation_needed();
        RuntimeTransition {
            applied: false,
            side_effects: window_plans
                .into_iter()
                .map(|plan| RuntimeSideEffect::RefreshStatusPill { plan })
                .chain(
                    pane_preparation_needed
                        .then_some(RuntimeSideEffect::PreparePaneStatusProviders),
                )
                .collect(),
        }
    }

    /// Applies a current status pill completion and reports visible change.
    pub(crate) fn apply_status_pill_event(
        &self,
        event: crate::runtime::RuntimeStatusPillEvent,
    ) -> Option<bool> {
        self.presentation
            .window_status_pill_cache
            .borrow_mut()
            .apply_event(
                &self.presentation.settings.window_status_pill_definitions,
                &self
                    .presentation
                    .settings
                    .window_frame_right_status_template,
                event,
            )
    }

    /// Applies one exact pane-provider completion after lifecycle reconciliation.
    pub(crate) fn apply_pane_status_provider_event(
        &self,
        event: crate::runtime::RuntimePaneStatusProviderEvent,
    ) -> Option<bool> {
        self.presentation
            .pane_status_provider_cache
            .borrow_mut()
            .apply_event(event)
    }

    /// Returns renderer-pure cached values for one stable pane owner.
    pub(crate) fn pane_status_provider_values(
        &self,
        pane_id: &str,
    ) -> std::collections::BTreeMap<String, String> {
        self.presentation
            .pane_status_provider_cache
            .borrow()
            .values_for_pane(pane_id)
    }
}

impl RuntimeSessionService {
    /// Returns the effective frame policy that can change pane content geometry.
    pub(crate) fn effective_frame_geometry(
        &self,
    ) -> (
        bool,
        Option<TerminalFramePosition>,
        Option<TerminalFramePosition>,
    ) {
        self.presentation
            .settings
            .effective_frame_geometry(self.session.window_groups().len() > 1)
    }

    /// Returns the exact render identity currently owned by an attached client.
    pub(crate) fn client_render_identity(
        &mut self,
        client_id: &mez_core::ids::ClientId,
        role: ClientViewRole,
    ) -> Result<RuntimeClientRenderIdentity> {
        self.prepare_client_render(client_id, role)?;
        let view_source_client_id = match role {
            ClientViewRole::Primary => client_id.clone(),
            ClientViewRole::Observer => self
                .session
                .observer_attachments()
                .iter()
                .find(|observer| observer.client_id == *client_id)
                .map(|observer| observer.view_source_client_id.clone())
                .ok_or_else(|| MezError::forbidden("observer has no attached view source"))?,
        };
        let window = self.session.active_window_for(&view_source_client_id)?;
        let window_id = window.id.to_string();
        let navigation_revision = self.session.navigation(&view_source_client_id)?.revision;
        let layout_revision = self.session.mutation_revision();
        let presentation_revision = self.presentation.client_presentation_revision(client_id);
        let active_pane_id = window.active_pane().id.as_str();
        let external_editor_session = self
            .external_editor_session_id(active_pane_id)
            .map(|session_id| (active_pane_id.to_string(), session_id.to_string()));
        let pane_render_generations = window
            .panes()
            .iter()
            .filter_map(|pane| {
                self.external_editor_screen(pane.id.as_str())
                    .or_else(|| self.presented_pane_screen(pane.id.as_str()))
                    .map(|screen| (pane.id.to_string(), screen.presentation_render_generation()))
            })
            .collect();
        Ok(RuntimeClientRenderIdentity {
            view_source_client_id,
            window_id,
            navigation_revision,
            layout_revision,
            presentation_revision,
            external_editor_session,
            pane_render_generations,
        })
    }

    /// Cancels coordinate input derived from a stale frame and notifies its owner.
    pub(crate) fn cancel_stale_client_coordinate_input(
        &mut self,
        client_id: &mez_core::ids::ClientId,
    ) -> Result<AttachedClientStepApplication> {
        self.prepare_client_render(client_id, ClientViewRole::Primary)?;
        self.presentation.clear_mouse_resize_drag_state();
        self.show_primary_notice_overlay(vec![
            "view changed; pointer input was cancelled".to_string(),
        ])?;
        self.presentation.capture_projected_client_state();
        Ok(AttachedClientStepApplication {
            view_refresh_required: true,
            full_redraw_required: true,
            ..AttachedClientStepApplication::default()
        })
    }
}

#[cfg(test)]
impl RuntimeSessionService {
    /// Replaces the active UI theme for a presentation integration fixture.
    pub(crate) fn set_ui_theme_for_tests(&mut self, ui_theme: UiTheme) {
        self.presentation.settings.ui_theme = ui_theme;
    }

    /// Returns retained primary command-prompt history for integration tests.
    pub(crate) fn primary_command_prompt_history(&self) -> Vec<String> {
        self.presentation
            .primary_command_prompt_history
            .iter()
            .map(|entry| entry.text.clone())
            .collect()
    }

    /// Replaces retained command-prompt history for an integration fixture.
    pub(crate) fn set_primary_command_prompt_history_for_tests(&mut self, history: Vec<String>) {
        self.presentation.primary_command_prompt_history = history
            .into_iter()
            .map(mez_mux::readline::ReadlineHistoryEntry::literal)
            .collect();
    }

    /// Adds one command-prompt history entry for an integration fixture.
    pub(crate) fn push_primary_command_prompt_history_for_tests(&mut self, command: String) {
        self.presentation
            .primary_command_prompt_history
            .push(mez_mux::readline::ReadlineHistoryEntry::literal(command));
    }

    /// Returns the active primary prompt for product integration tests.
    pub(crate) fn primary_prompt_input(&self) -> Option<&RuntimePrimaryPromptInput> {
        self.presentation.primary_prompt_input.as_ref()
    }

    /// Reports whether the primary client is waiting for a prefix-table key.
    pub(crate) fn primary_prefix_key_pending(&self) -> bool {
        self.presentation.primary_prefix_key_pending
    }

    /// Returns the active primary display overlay for product integration tests.
    pub(crate) fn primary_display_overlay(&self) -> Option<&RuntimeDisplayOverlay> {
        self.presentation.primary_display_overlay.as_ref()
    }

    /// Returns mutable overlay state for focused product integration tests.
    #[cfg(test)]
    pub(crate) fn primary_display_overlay_mut(&mut self) -> Option<&mut RuntimeDisplayOverlay> {
        self.presentation.primary_display_overlay.as_mut()
    }

    /// Returns the right-side frame status template for integration tests.
    pub(crate) fn window_frame_right_status_template(&self) -> &str {
        &self
            .presentation
            .settings
            .window_frame_right_status_template
    }

    /// Replaces a pending record browser's parent stack for a test fixture.
    pub(crate) fn set_pending_record_browser_overlay_stack_for_tests(
        &mut self,
        pane_id: &str,
        command: &str,
        stack: Vec<RuntimeRecordBrowserOverlayFrame>,
    ) {
        self.presentation
            .pending_record_browser_overlay_stacks
            .insert((pane_id.to_string(), command.to_string()), stack);
    }

    /// Reports whether any typed record browser still awaits presentation.
    pub(crate) fn pending_record_browser_overlays_is_empty(&self) -> bool {
        self.presentation.pending_record_browser_overlays.is_empty()
            && self
                .presentation
                .pending_record_browser_overlay_sources
                .is_empty()
            && self
                .presentation
                .pending_record_browser_overlay_stacks
                .is_empty()
    }

    /// Returns the transient primary error status for product integration tests.
    pub(crate) fn primary_error_status_overlay(&self) -> Option<&str> {
        self.presentation.primary_error_status_overlay.as_deref()
    }

    /// Returns the active pane-agent selector for product integration tests.
    pub(crate) fn pane_agent_status_selector(&self) -> Option<&RuntimePaneAgentStatusSelector> {
        self.presentation.pane_agent_status_selector.as_ref()
    }

    /// Returns mutable pane-agent selector state for focused interaction tests.
    #[cfg(test)]
    pub(crate) fn pane_agent_status_selector_mut_for_tests(
        &mut self,
    ) -> Option<&mut RuntimePaneAgentStatusSelector> {
        self.presentation.pane_agent_status_selector.as_mut()
    }

    /// Returns pane styled-row cache hit, miss, and entry counts for tests.
    #[cfg(test)]
    pub(crate) fn pane_styled_row_cache_stats_for_tests(&self) -> (u64, u64, usize) {
        let cache = self.presentation.pane_styled_row_cache.borrow();
        (cache.hits, cache.misses, cache.rows.len())
    }

    /// Returns window presentation-plan cache hit, miss, and entry counts.
    #[cfg(test)]
    pub(crate) fn window_presentation_plan_cache_stats_for_tests(&self) -> (u64, u64, usize) {
        let cache = self.presentation.window_presentation_plan_cache.borrow();
        (cache.hits, cache.misses, cache.entries.len())
    }

    /// Returns the cached presentation plan for one test window snapshot.
    #[cfg(test)]
    pub(crate) fn window_presentation_plan_for_tests(
        &self,
        window: &mez_mux::layout::Window,
    ) -> Option<std::sync::Arc<mez_mux::presentation::WindowPresentationPlan>> {
        self.window_presentation_plan(window)
    }

    /// Returns deferred copied-word cleanup state for product integration tests.
    pub(crate) fn deferred_word_copy_cleanup(
        &self,
    ) -> &std::cell::RefCell<Option<(String, PaneSurfaceKind, CopyMode, u64)>> {
        &self.presentation.deferred_word_copy_cleanup
    }
}

use crate::host::terminal::{
    MousePaneAgentSelectorCell, MousePaneAgentStatusCell, PaneAgentStatusField, PaneStatusAction,
    PaneStatusSegmentIdentity, WindowFrameCommandKind, compose_modal_display_overlay_lines,
    compose_prompt_overlay_presentation_with_styles, pane_frame_agent_status_pillbox_cells,
    window_group_frame_pillbox_cells,
};
use crate::storage::transcript::AgentPresentationEntry;
use crate::ui::command::baseline_commands;
use crate::ui::selector::SelectorSurface;
use mez_agent::mcp::McpServerStatus;
use mez_agent::{ActionResult, agent_output_content_type_is_markdown};
use mez_mux::attached_client::mouse_border_cells_for_geometries;
use mez_mux::copy::CopyPosition;
use mez_mux::presentation::{
    TerminalFramePosition, TerminalFrameStyle, TerminalPaneFrameContext,
    TerminalWindowFrameContext, TerminalWindowGroupFrameContext, TerminalWindowStatusContext,
    WindowPresentationOptions, WindowPresentationPlan, plan_window_presentation,
};
use mez_mux::readline::DEFAULT_READLINE_HISTORY_LIMIT;
use mez_mux::selector::{SelectorCandidate, SelectorCandidateKind};
use mez_mux::theme::UiTheme;
use mez_terminal::{
    GraphicRendition, TerminalStyleSpan, TerminalStyledLine,
    active_terminal_text_width as terminal_text_width,
};

mod attached_step;
mod client_view;
mod copy_mode;
pub(crate) mod draft_selection;
mod external_prompt;
mod focus_labels;
pub(in crate::runtime) use external_prompt::{
    ExternalPromptEditSettlement, normalize_external_agent_prompt,
};
use focus_labels::RuntimeZenFocusLabelState;
mod harness_status;
pub(crate) use harness_status::RuntimePaneHarnessStatus;
mod input;
mod mouse;
mod mux;
mod overlay;
mod paste;
mod presentation;
mod selector_pool;

// Narrow test-only inputs for fixture-owned selector shutdown regressions.
pub(crate) use presentation::{
    PeerMessagePresentation, peer_message_presentation_receive_identity,
};
#[cfg(test)]
pub(crate) use selector_pool::{
    RuntimeAgentSelectorRefreshOutcome, RuntimeAgentSelectorRefreshSnapshot,
};
mod time;

use mez_mux::overlay::{
    OverlayInputAction, OverlayInputOutcome, SelectorInputAction, SelectorInputOutcome,
    apply_overlay_input, apply_selector_input, overlay_input_action,
    scroll_selector as runtime_scroll_selector, selector_input_action,
    set_selector_index as runtime_set_selector_index,
};
#[cfg(test)]
use mez_mux::render::wrap_rich_text_line_to_width;
use mez_mux::render::{RichTextLine, push_or_extend_style_span};
use mez_mux::render::{
    RichTextLineKind, markdown_rendered_line_is_table_row,
    wrap_rich_text_line_to_width_with_source_ranges_hard,
};
#[cfg(test)]
pub(crate) use overlay::OverlayActionTarget;
#[cfg(test)]
pub(crate) use overlay::RuntimeCommandDisplayOverlayContent;
pub(in crate::runtime) use overlay::default_runtime_agent_prompt_input;
pub(crate) use overlay::runtime_display_field_text;
use overlay::{
    OverlayActionRegistry, agent_shell_mcp_display_state_name,
    runtime_command_display_should_open_overlay, runtime_pane_agent_selector_rendition,
    runtime_pane_agent_status_selector_layout, runtime_primary_prompt_input, runtime_selector_line,
};
pub(crate) use overlay::{
    RuntimeAgentShellDisplayOutput, runtime_agent_shell_display_output,
    runtime_agent_shell_visibility,
};
#[cfg(test)]
use overlay::{
    runtime_agent_shell_markdown_overlay_content, runtime_command_display_overlay_content,
    runtime_human_readable_display_lines,
};
pub(in crate::runtime) use presentation::AgentTerminalPresentationStyle;
pub(crate) use presentation::agent_action_execution_display_header;
#[cfg(test)]
use presentation::{
    agent_action_result_uses_diff_preview, agent_thinking_display_lines_for_width,
    command_preview_terminal_rendered_lines, readable_agent_diff_display_lines,
    readable_agent_diff_display_lines_for_width, render_agent_markdown_body_lines,
    render_command_markdown_body_lines, rendered_line_rendition_at, wrap_agent_terminal_text,
    wrapped_prefixed_agent_terminal_lines,
};
use presentation::{
    agent_display_lines_are_error, agent_display_lines_are_low_level_status,
    agent_prompt_error_display_lines, overlay_styled_lines,
    render_command_markdown_body_lines_for_width,
};
use time::{runtime_human_system_uptime, runtime_local_datetime_seconds_string};

// Attached terminal input application and client view rendering.

/// Root pane-agent display name shown in pane status surfaces.
const ROOT_AGENT_DISPLAY_NAME: &str = "manager";

/// Carries Mouse Pane Target state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MousePaneTarget {
    /// Stores the pane id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pane_id: String,
    /// Stores the position value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    position: CopyPosition,
}

/// Carries Mouse Selection Edge state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseSelectionEdge {
    /// Represents the Above case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Above,
    /// Represents the Below case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Below,
}

/// Carries Mouse Selection Target state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MouseSelectionTarget {
    /// Stores the pane id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pane_id: String,
    /// Stores the position value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    position: CopyPosition,
    /// Stores the edge value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    edge: Option<MouseSelectionEdge>,
}

impl MouseSelectionEdge {
    /// Runs the scroll delta operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn scroll_delta(self, origin: CopyPosition, current: CopyPosition) -> isize {
        let lines = origin.line.abs_diff(current.line).max(1);
        let lines = isize::try_from(lines).unwrap_or(isize::MAX);
        match self {
            MouseSelectionEdge::Above => -lines,
            MouseSelectionEdge::Below => lines,
        }
    }
}

mod focus_composition;
pub(crate) use client_view::{RuntimeClientRenderSnapshot, compose_client_render_snapshot};
#[cfg(test)]
mod tests;
