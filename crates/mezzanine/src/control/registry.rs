//! Control method registry.
//!
//! The control endpoint has two responsibilities that must stay aligned:
//! dispatching each JSON-RPC method to its owner and rejecting unknown
//! parameters before handler-specific parsing. This module is the shared source
//! of method metadata so new methods do not require matching edits in unrelated
//! string switches.

/// Describes how a registered control method validates its params object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlParamsSchema {
    /// Handler-specific validation owns the params shape.
    Unchecked,
    /// The params object may contain only the listed top-level keys.
    Allowed(&'static [&'static str]),
    /// The config subsystem owns specialized validation for this method.
    Config,
}

/// Identifies the parsed dispatch path for a registered control method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlDispatchKind {
    /// Initialize a control connection.
    ControlInitialize,
    /// Shut down a control connection.
    ControlShutdown,
    /// Cancel a pending request.
    ControlCancel,
    /// List sessions.
    SessionList,
    /// Inspect the active session.
    SessionGet,
    /// Rename the active session.
    SessionRename,
    /// Kill the active session.
    SessionKill,
    /// List windows.
    WindowList,
    /// Create a window.
    WindowCreate,
    /// Rename a window.
    WindowRename,
    /// Select a window.
    WindowSelect,
    /// Close a window.
    WindowClose,
    /// Select a window layout policy.
    WindowLayout,
    /// Reapply a window layout policy.
    WindowRebalance,
    /// List panes.
    PaneList,
    /// Create a pane.
    PaneCreate,
    /// Select a pane.
    PaneSelect,
    /// Resize a pane.
    PaneResize,
    /// Swap panes.
    PaneSwap,
    /// Break a pane into a new window.
    PaneBreak,
    /// Join or move a pane.
    PaneJoinMove,
    /// Close a pane.
    PaneClose,
    /// Assign an explicit pane title.
    PaneRename,
    /// Explicitly set pane zoom state.
    PaneZoom,
    /// Set or inspect synchronized input for a pane's window.
    PaneInputSync,
    /// Set or clear a pane's attention indicator.
    PaneAttention,
    /// Set or clear a source-owned pane status.
    PaneStatus,
    /// Emit a bounded pane-scoped notice.
    PaneNotice,
    /// Capture pane output.
    PaneCapture,
    /// List internal paste buffers.
    BufferList,
    /// Create an internal paste buffer.
    BufferCreate,
    /// Read an internal paste buffer.
    BufferRead,
    /// Delete an internal paste buffer.
    BufferDelete,
    /// Read a rendered frame.
    FrameRead,
    /// Render a terminal view.
    TerminalView,
    /// Acknowledge focus-label presentations committed by an attach client.
    TerminalPresentationAcknowledge,
    /// Update one attached client's local terminal geometry.
    TerminalResize,
    /// Step terminal input.
    TerminalStep,
    /// Execute a terminal command.
    TerminalCommand,
    /// List clients.
    ClientList,
    /// Detach a client.
    ClientDetach,
    /// Transfer canonical layout ownership to an attached primary.
    ClientSetLayoutOwner,
    /// List agents.
    AgentList,
    /// Delegate restricted external lifecycle work to the live runtime.
    ExternalAgent,
    /// List agent tasks.
    AgentTaskList,
    /// Spawn an agent.
    AgentSpawn,
    /// Show or hide the pane agent shell.
    AgentShellVisibility { visible: bool },
    /// Submit text to the pane agent shell.
    AgentShellCommand,
    /// List events.
    EventList,
    /// List approvals.
    ApprovalList,
    /// Decide an approval.
    ApprovalDecide,
    /// List snapshots.
    SnapshotList,
    /// Create a snapshot.
    LayoutSave,
    /// Resume a snapshot.
    LayoutLoad,
    /// Delete a snapshot.
    SnapshotDelete,
    /// List project trust entries.
    ProjectTrustList,
    /// Inspect project trust state.
    ProjectTrustInspect,
    /// Decide project trust state.
    ProjectTrustDecide,
    /// Revoke project trust state.
    ProjectTrustRevoke,
    /// Delegate to the live runtime remote-administration owner.
    Remote,
    /// List MCP servers and tools.
    McpList,
    /// Retry an MCP server.
    McpRetry,
    /// Delegate to the configuration dispatcher.
    Config,
}

/// Carries the registry entry for one control method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ControlMethodSpec {
    /// JSON-RPC method name.
    pub(super) method: &'static str,
    /// Parsed dispatch path for this method.
    pub(super) dispatch: ControlDispatchKind,
    /// Top-level params schema for early unknown-field rejection.
    pub(super) params_schema: ControlParamsSchema,
}

const NO_PARAMS: &[&str] = &[];
const TARGET_PARAMS: &[&str] = &["target"];
const CLIENT_IDEMPOTENCY_PARAMS: &[&str] = &["client_id", "idempotency_key"];
const WINDOW_TARGET_MUTATION_PARAMS: &[&str] = &[
    "target",
    "window_id",
    "window_name",
    "window_index",
    "name",
    "force",
    "idempotency_key",
];
const PANE_TARGET_MUTATION_PARAMS: &[&str] = &[
    "target",
    "pane_id",
    "pane_title",
    "pane_index",
    "size",
    "name",
    "force",
    "range",
    "include_history",
    "idempotency_key",
];
const PANE_TRANSFER_PARAMS: &[&str] = &[
    "source",
    "source_pane_id",
    "target",
    "pane_id",
    "pane_title",
    "pane_index",
    "destination",
    "destination_pane_id",
    "destination_window_id",
    "position",
    "idempotency_key",
];
const FRAME_TARGET_PARAMS: &[&str] = &[
    "target",
    "window_id",
    "window_name",
    "window_index",
    "pane_id",
    "pane_title",
    "pane_index",
];

/// Registered control method metadata.
pub(super) const CONTROL_METHOD_REGISTRY: &[ControlMethodSpec] = &[
    ControlMethodSpec {
        method: "control/initialize",
        dispatch: ControlDispatchKind::ControlInitialize,
        params_schema: ControlParamsSchema::Unchecked,
    },
    ControlMethodSpec {
        method: "control/shutdown",
        dispatch: ControlDispatchKind::ControlShutdown,
        params_schema: ControlParamsSchema::Allowed(NO_PARAMS),
    },
    ControlMethodSpec {
        method: "control/cancel",
        dispatch: ControlDispatchKind::ControlCancel,
        params_schema: ControlParamsSchema::Allowed(&["request_id"]),
    },
    ControlMethodSpec {
        method: "session/list",
        dispatch: ControlDispatchKind::SessionList,
        params_schema: ControlParamsSchema::Allowed(NO_PARAMS),
    },
    ControlMethodSpec {
        method: "session/get",
        dispatch: ControlDispatchKind::SessionGet,
        params_schema: ControlParamsSchema::Allowed(TARGET_PARAMS),
    },
    ControlMethodSpec {
        method: "session/rename",
        dispatch: ControlDispatchKind::SessionRename,
        params_schema: ControlParamsSchema::Allowed(&["name", "idempotency_key"]),
    },
    ControlMethodSpec {
        method: "session/kill",
        dispatch: ControlDispatchKind::SessionKill,
        params_schema: ControlParamsSchema::Allowed(&["force", "idempotency_key"]),
    },
    ControlMethodSpec {
        method: "client/list",
        dispatch: ControlDispatchKind::ClientList,
        params_schema: ControlParamsSchema::Allowed(TARGET_PARAMS),
    },
    ControlMethodSpec {
        method: "client/detach",
        dispatch: ControlDispatchKind::ClientDetach,
        params_schema: ControlParamsSchema::Allowed(CLIENT_IDEMPOTENCY_PARAMS),
    },
    ControlMethodSpec {
        method: "client/set_layout_owner",
        dispatch: ControlDispatchKind::ClientSetLayoutOwner,
        params_schema: ControlParamsSchema::Allowed(CLIENT_IDEMPOTENCY_PARAMS),
    },
    ControlMethodSpec {
        method: "window/list",
        dispatch: ControlDispatchKind::WindowList,
        params_schema: ControlParamsSchema::Allowed(TARGET_PARAMS),
    },
    ControlMethodSpec {
        method: "window/create",
        dispatch: ControlDispatchKind::WindowCreate,
        params_schema: ControlParamsSchema::Allowed(&[
            "target",
            "name",
            "start_directory",
            "shell_command",
            "select",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "window/rename",
        dispatch: ControlDispatchKind::WindowRename,
        params_schema: ControlParamsSchema::Allowed(WINDOW_TARGET_MUTATION_PARAMS),
    },
    ControlMethodSpec {
        method: "window/select",
        dispatch: ControlDispatchKind::WindowSelect,
        params_schema: ControlParamsSchema::Allowed(WINDOW_TARGET_MUTATION_PARAMS),
    },
    ControlMethodSpec {
        method: "window/close",
        dispatch: ControlDispatchKind::WindowClose,
        params_schema: ControlParamsSchema::Allowed(WINDOW_TARGET_MUTATION_PARAMS),
    },
    ControlMethodSpec {
        method: "window/layout",
        dispatch: ControlDispatchKind::WindowLayout,
        params_schema: ControlParamsSchema::Allowed(&[
            "target",
            "window_id",
            "window_name",
            "window_index",
            "layout",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "window/rebalance",
        dispatch: ControlDispatchKind::WindowRebalance,
        params_schema: ControlParamsSchema::Allowed(&[
            "target",
            "window_id",
            "window_name",
            "window_index",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "pane/list",
        dispatch: ControlDispatchKind::PaneList,
        params_schema: ControlParamsSchema::Allowed(TARGET_PARAMS),
    },
    ControlMethodSpec {
        method: "pane/create",
        dispatch: ControlDispatchKind::PaneCreate,
        params_schema: ControlParamsSchema::Allowed(&[
            "target",
            "pane_id",
            "pane_title",
            "pane_index",
            "split",
            "start_directory",
            "shell_command",
            "size",
            "select",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "pane/select",
        dispatch: ControlDispatchKind::PaneSelect,
        params_schema: ControlParamsSchema::Allowed(PANE_TARGET_MUTATION_PARAMS),
    },
    ControlMethodSpec {
        method: "pane/resize",
        dispatch: ControlDispatchKind::PaneResize,
        params_schema: ControlParamsSchema::Allowed(PANE_TARGET_MUTATION_PARAMS),
    },
    ControlMethodSpec {
        method: "pane/break",
        dispatch: ControlDispatchKind::PaneBreak,
        params_schema: ControlParamsSchema::Allowed(PANE_TARGET_MUTATION_PARAMS),
    },
    ControlMethodSpec {
        method: "pane/close",
        dispatch: ControlDispatchKind::PaneClose,
        params_schema: ControlParamsSchema::Allowed(PANE_TARGET_MUTATION_PARAMS),
    },
    ControlMethodSpec {
        method: "pane/rename",
        dispatch: ControlDispatchKind::PaneRename,
        params_schema: ControlParamsSchema::Allowed(PANE_TARGET_MUTATION_PARAMS),
    },
    ControlMethodSpec {
        method: "pane/zoom",
        dispatch: ControlDispatchKind::PaneZoom,
        params_schema: ControlParamsSchema::Allowed(&[
            "target",
            "pane_id",
            "pane_title",
            "pane_index",
            "zoomed",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "pane/input-sync",
        dispatch: ControlDispatchKind::PaneInputSync,
        params_schema: ControlParamsSchema::Allowed(&[
            "target",
            "window_id",
            "window_name",
            "window_index",
            "enabled",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "pane/attention",
        dispatch: ControlDispatchKind::PaneAttention,
        params_schema: ControlParamsSchema::Allowed(&[
            "target",
            "pane_id",
            "pane_title",
            "pane_index",
            "attention",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "pane/status",
        dispatch: ControlDispatchKind::PaneStatus,
        params_schema: ControlParamsSchema::Allowed(&[
            "target",
            "pane_id",
            "pane_title",
            "pane_index",
            "source",
            "state",
            "text",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "pane/notice",
        dispatch: ControlDispatchKind::PaneNotice,
        params_schema: ControlParamsSchema::Allowed(&[
            "target",
            "pane_id",
            "pane_title",
            "pane_index",
            "source",
            "severity",
            "text",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "pane/capture",
        dispatch: ControlDispatchKind::PaneCapture,
        params_schema: ControlParamsSchema::Allowed(PANE_TARGET_MUTATION_PARAMS),
    },
    ControlMethodSpec {
        method: "buffer/list",
        dispatch: ControlDispatchKind::BufferList,
        params_schema: ControlParamsSchema::Allowed(NO_PARAMS),
    },
    ControlMethodSpec {
        method: "buffer/create",
        dispatch: ControlDispatchKind::BufferCreate,
        params_schema: ControlParamsSchema::Allowed(&[
            "name",
            "content",
            "replace",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "buffer/read",
        dispatch: ControlDispatchKind::BufferRead,
        params_schema: ControlParamsSchema::Allowed(&["name"]),
    },
    ControlMethodSpec {
        method: "buffer/delete",
        dispatch: ControlDispatchKind::BufferDelete,
        params_schema: ControlParamsSchema::Allowed(&["name", "idempotency_key"]),
    },
    ControlMethodSpec {
        method: "pane/swap",
        dispatch: ControlDispatchKind::PaneSwap,
        params_schema: ControlParamsSchema::Allowed(PANE_TRANSFER_PARAMS),
    },
    ControlMethodSpec {
        method: "pane/join",
        dispatch: ControlDispatchKind::PaneJoinMove,
        params_schema: ControlParamsSchema::Allowed(PANE_TRANSFER_PARAMS),
    },
    ControlMethodSpec {
        method: "pane/move",
        dispatch: ControlDispatchKind::PaneJoinMove,
        params_schema: ControlParamsSchema::Allowed(PANE_TRANSFER_PARAMS),
    },
    ControlMethodSpec {
        method: "frame/read",
        dispatch: ControlDispatchKind::FrameRead,
        params_schema: ControlParamsSchema::Allowed(FRAME_TARGET_PARAMS),
    },
    ControlMethodSpec {
        method: "terminal/view",
        dispatch: ControlDispatchKind::TerminalView,
        params_schema: ControlParamsSchema::Allowed(&[
            "client_size",
            "view_offset",
            "viewport",
            "if_view_identity",
        ]),
    },
    ControlMethodSpec {
        method: "terminal/presentation/acknowledge",
        dispatch: ControlDispatchKind::TerminalPresentationAcknowledge,
        params_schema: ControlParamsSchema::Allowed(&["idempotency_key", "presentation_ids"]),
    },
    ControlMethodSpec {
        method: "terminal/resize",
        dispatch: ControlDispatchKind::TerminalResize,
        params_schema: ControlParamsSchema::Allowed(&["idempotency_key", "client_size"]),
    },
    ControlMethodSpec {
        method: "terminal/step",
        dispatch: ControlDispatchKind::TerminalStep,
        params_schema: ControlParamsSchema::Allowed(&[
            "idempotency_key",
            "client_size",
            "render",
            "input_bytes",
        ]),
    },
    ControlMethodSpec {
        method: "terminal/command",
        dispatch: ControlDispatchKind::TerminalCommand,
        params_schema: ControlParamsSchema::Allowed(&["idempotency_key", "input"]),
    },
    ControlMethodSpec {
        method: "agent/list",
        dispatch: ControlDispatchKind::AgentList,
        params_schema: ControlParamsSchema::Allowed(TARGET_PARAMS),
    },
    ControlMethodSpec {
        method: "agent/task/list",
        dispatch: ControlDispatchKind::AgentTaskList,
        params_schema: ControlParamsSchema::Allowed(&["target", "agent_id", "pane_id"]),
    },
    ControlMethodSpec {
        method: "agent/external/launch",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "pane_id",
            "harness",
            "version",
            "root_generation",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/curated-enroll",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "pane_id",
            "harness",
            "version",
            "external_session_id",
            "display_name",
            "observer_kind",
            "observer_instance",
            "source_contract",
            "session_boundary",
            "predecessor_generation",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/enroll",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "pane_id",
            "harness",
            "version",
            "external_session_id",
            "display_name",
            "observer_kind",
            "observer_instance",
            "predecessor_generation",
            "source_resume",
            "durable_source_resume",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/register",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "generation",
            "external_session_id",
            "display_name",
            "objective",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/helper-presentation",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "generation",
            "external_session_id",
            "sequence",
            "state",
            "title",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/curated-heartbeat",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "harness",
            "observer_witness",
            "generation",
            "external_session_id",
            "sequence",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/curated-usage-begin",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "harness",
            "observer_witness",
            "generation",
            "external_session_id",
            "request_id",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/renew",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "generation",
            "external_session_id",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/curated-usage-gap",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "harness",
            "observer_witness",
            "generation",
            "external_session_id",
            "reason",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/curated-usage-end",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "harness",
            "observer_witness",
            "generation",
            "external_session_id",
            "request_id",
            "event_id",
            "observed_at",
            "provider",
            "model",
            "counters",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/helper-observe",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "harness",
            "generation",
            "observer_witness",
            "external_session_id",
            "sequence",
            "state",
            "title",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/codex-observe",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "pane_id",
            "external_session_id",
            "event",
            "agent_id",
            "turn_id",
            "counters",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/pairing-probe",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&["launch_token", "no_original"]),
    },
    ControlMethodSpec {
        method: "agent/external/codex-paired",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "pairing_generation",
            "server_instance",
            "external_session_id",
            "event",
            "turn_id",
            "agent_id",
            "session_boundary",
            "counters",
            "worker",
            "daemon_pid",
            "daemon_start_token",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/copilot-pulse",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "pane_id",
            "external_session_id",
            "generation",
            "observer_witness",
            "observer_id",
            "sequence",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/copilot-terminal",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "pane_id",
            "external_session_id",
            "generation",
            "observer_witness",
            "observer_id",
            "call_id",
            "model",
            "counters",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/copilot-usage-gap",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "pane_id",
            "external_session_id",
            "generation",
            "observer_witness",
            "observer_id",
            "reason",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/copilot-attach",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&["pane_id", "external_session_id"]),
    },
    ControlMethodSpec {
        method: "agent/external/copilot-observe",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "pane_id",
            "external_session_id",
            "event",
            "timestamp",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/deregister",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "generation",
            "external_session_id",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/source-end",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "generation",
            "external_session_id",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/cursor-observe",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "pane_id",
            "external_session_id",
            "event",
            "generation_id",
            "status",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/cursor-paired",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "no_original",
            "pairing_generation",
            "server_instance",
            "external_session_id",
            "event",
            "generation_id",
            "status",
            "loop_count",
            "is_background_agent",
            "composer_mode",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/usage",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "generation",
            "external_session_id",
            "epoch",
            "event_id",
            "sequence",
            "mode",
            "baseline",
            "observed_at",
            "provider",
            "model",
            "counters",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/usage-begin",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "generation",
            "external_session_id",
            "request_id",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/usage-end",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "generation",
            "external_session_id",
            "request_id",
            "event_id",
            "observed_at",
            "provider",
            "model",
            "counters",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/presentation",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "generation",
            "external_session_id",
            "sequence",
            "state",
            "title",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/pi-observation",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "generation",
            "external_session_id",
            "sequence",
            "event",
        ]),
    },
    ControlMethodSpec {
        method: "agent/external/opencode-observation",
        dispatch: ControlDispatchKind::ExternalAgent,
        params_schema: ControlParamsSchema::Allowed(&[
            "launch_token",
            "generation",
            "external_session_id",
            "sequence",
            "message",
        ]),
    },
    ControlMethodSpec {
        method: "agent/spawn",
        dispatch: ControlDispatchKind::AgentSpawn,
        params_schema: ControlParamsSchema::Allowed(&[
            "parent_agent",
            "placement",
            "role",
            "cooperation_mode",
            "read_scopes",
            "write_scopes",
            "prompt",
            "session",
            "skip_initial_turn",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "agent/shell/show",
        dispatch: ControlDispatchKind::AgentShellVisibility { visible: true },
        params_schema: ControlParamsSchema::Allowed(&[
            "target",
            "pane_id",
            "pane_title",
            "pane_index",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "agent/shell/hide",
        dispatch: ControlDispatchKind::AgentShellVisibility { visible: false },
        params_schema: ControlParamsSchema::Allowed(&[
            "target",
            "pane_id",
            "pane_title",
            "pane_index",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "agent/shell/command",
        dispatch: ControlDispatchKind::AgentShellCommand,
        params_schema: ControlParamsSchema::Allowed(&["input", "idempotency_key"]),
    },
    ControlMethodSpec {
        method: "event/list",
        dispatch: ControlDispatchKind::EventList,
        params_schema: ControlParamsSchema::Allowed(&["after_event_id", "limit", "extensions"]),
    },
    ControlMethodSpec {
        method: "approval/list",
        dispatch: ControlDispatchKind::ApprovalList,
        params_schema: ControlParamsSchema::Allowed(&["target", "state"]),
    },
    ControlMethodSpec {
        method: "approval/decide",
        dispatch: ControlDispatchKind::ApprovalDecide,
        params_schema: ControlParamsSchema::Allowed(&[
            "approval_id",
            "decision",
            "scope",
            "instruction",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "snapshot/list",
        dispatch: ControlDispatchKind::SnapshotList,
        params_schema: ControlParamsSchema::Allowed(TARGET_PARAMS),
    },
    ControlMethodSpec {
        method: "snapshot/create",
        dispatch: ControlDispatchKind::LayoutSave,
        params_schema: ControlParamsSchema::Allowed(&["target", "name", "idempotency_key"]),
    },
    ControlMethodSpec {
        method: "snapshot/resume",
        dispatch: ControlDispatchKind::LayoutLoad,
        params_schema: ControlParamsSchema::Allowed(&["snapshot_id", "idempotency_key"]),
    },
    ControlMethodSpec {
        method: "snapshot/delete",
        dispatch: ControlDispatchKind::SnapshotDelete,
        params_schema: ControlParamsSchema::Allowed(&["snapshot_id", "idempotency_key"]),
    },
    ControlMethodSpec {
        method: "project/trust/list",
        dispatch: ControlDispatchKind::ProjectTrustList,
        params_schema: ControlParamsSchema::Allowed(&["state"]),
    },
    ControlMethodSpec {
        method: "project/trust/inspect",
        dispatch: ControlDispatchKind::ProjectTrustInspect,
        params_schema: ControlParamsSchema::Allowed(&["project_root"]),
    },
    ControlMethodSpec {
        method: "project/trust/decide",
        dispatch: ControlDispatchKind::ProjectTrustDecide,
        params_schema: ControlParamsSchema::Allowed(&[
            "project_root",
            "decision",
            "reason",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "project/trust/revoke",
        dispatch: ControlDispatchKind::ProjectTrustRevoke,
        params_schema: ControlParamsSchema::Allowed(&["project_root", "reason", "idempotency_key"]),
    },
    ControlMethodSpec {
        method: "remote/status",
        dispatch: ControlDispatchKind::Remote,
        params_schema: ControlParamsSchema::Allowed(NO_PARAMS),
    },
    ControlMethodSpec {
        method: "remote/invite",
        dispatch: ControlDispatchKind::Remote,
        params_schema: ControlParamsSchema::Allowed(&[
            "role",
            "allow_create",
            "allow_kill",
            "max_leases",
            "max_live_sessions",
            "lease_lifetime_ceiling_seconds",
            "expires_seconds",
            "idempotency_key",
        ]),
    },
    ControlMethodSpec {
        method: "remote/client/list",
        dispatch: ControlDispatchKind::Remote,
        params_schema: ControlParamsSchema::Allowed(NO_PARAMS),
    },
    ControlMethodSpec {
        method: "remote/client/rename",
        dispatch: ControlDispatchKind::Remote,
        params_schema: ControlParamsSchema::Allowed(&["client_id", "label", "idempotency_key"]),
    },
    ControlMethodSpec {
        method: "remote/client/revoke",
        dispatch: ControlDispatchKind::Remote,
        params_schema: ControlParamsSchema::Allowed(&["client_id", "reason", "idempotency_key"]),
    },
    ControlMethodSpec {
        method: "mcp/list",
        dispatch: ControlDispatchKind::McpList,
        params_schema: ControlParamsSchema::Allowed(TARGET_PARAMS),
    },
    ControlMethodSpec {
        method: "mcp/retry",
        dispatch: ControlDispatchKind::McpRetry,
        params_schema: ControlParamsSchema::Allowed(&["server_id", "id", "idempotency_key"]),
    },
    ControlMethodSpec {
        method: "config/validate",
        dispatch: ControlDispatchKind::Config,
        params_schema: ControlParamsSchema::Config,
    },
    ControlMethodSpec {
        method: "config/get",
        dispatch: ControlDispatchKind::Config,
        params_schema: ControlParamsSchema::Config,
    },
    ControlMethodSpec {
        method: "config/set",
        dispatch: ControlDispatchKind::Config,
        params_schema: ControlParamsSchema::Config,
    },
    ControlMethodSpec {
        method: "config/unset",
        dispatch: ControlDispatchKind::Config,
        params_schema: ControlParamsSchema::Config,
    },
    ControlMethodSpec {
        method: "config/reload",
        dispatch: ControlDispatchKind::Config,
        params_schema: ControlParamsSchema::Config,
    },
];

/// Finds the registry entry for one JSON-RPC method name.
pub(super) fn control_method_spec(method: &str) -> Option<&'static ControlMethodSpec> {
    CONTROL_METHOD_REGISTRY
        .iter()
        .find(|spec| spec.method == method)
}
