//! Control protocol types retained by the product.
//!
//! Wire-facing initialize DTOs, capability tables, method tables, and server
//! identity moved to the `mez-control-wire` leaf; this module re-exports them
//! at the established control paths. The initialize params/result/context
//! types stay here because they carry runtime X11 offer/result custody, and
//! capture DTOs stay at the product capture boundary.

pub use mez_control_wire::{
    AuthenticationMaterial, AuthenticationMechanism, CONTROL_CONTENT_TYPE, Capabilities,
    ClientDescriptor, ClientStdioDescriptor, GrantedRole, MAX_EVENT_REPLAY_RETENTION,
    RequestedRole, ServerIdentity, SessionIntent, TerminalDescriptor,
};

use mez_mux::process::PaneExitStatus;
use mez_terminal::TerminalStyleSpan;

/// Carries Initialize Params state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitializeParams {
    /// Stores the client name value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub client_name: String,
    /// Stores the requested version value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub requested_version: u32,
    /// Stores the requested role value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub requested_role: RequestedRole,
    /// Stores the client version value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub client_version: Option<String>,
    /// Stores the protocol-v3 host routing intent, when present.
    pub session_intent: Option<SessionIntent>,
    /// Stores the durable idempotency key used by a create intent.
    pub idempotency_key: Option<String>,
    /// Stores the session target json value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub session_target_json: Option<String>,
    /// Stores whether a primary connection should detach its client on disconnect.
    ///
    /// Foreground attach clients set this for the long-lived terminal control
    /// socket. Short-lived administrative control clients leave it disabled so
    /// closing a request connection does not clear primary ownership.
    pub detach_primary_on_disconnect: bool,
    /// Version of the server-opened event stream requested by this client.
    pub event_stream_version: Option<u32>,
    /// Optional versioned X11 forwarding offer for an authenticated Iroh primary.
    pub(crate) x11_forwarding: Option<crate::runtime::x11::X11ForwardingOffer>,
    /// Stores the client value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub client: Option<ClientDescriptor>,
    /// Stores the authentication value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub authentication: Option<AuthenticationMaterial>,
}

/// Carries Initialize Result state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitializeResult {
    /// Stores the selected version value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub selected_version: u32,
    /// Stores the server value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub server: ServerIdentity,
    /// Stores the session value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub session: Option<String>,
    /// Exact initialized client record returned to the connection owner.
    pub client: Option<String>,
    /// Stores the granted role value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub granted_role: GrantedRole,
    /// Stores the capabilities value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub capabilities: Capabilities,
    /// Negotiated X11 route metadata, without any client-local credential.
    pub(crate) x11_forwarding: Option<crate::runtime::x11::X11ForwardingResult>,
}

/// Carries Initialize Context state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitializeContext {
    /// Stores the outer authenticated value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub outer_authenticated: bool,
    /// Stores the trusted interactive assertion value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub trusted_interactive_assertion: bool,
}

/// Carries Pane Capture Source state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneCaptureSource {
    /// Stores the pane id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub pane_id: String,
    /// Stores the visible lines value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub visible_lines: Vec<String>,
    /// Non-default SGR style spans aligned to `visible_lines`.
    pub visible_line_style_spans: Vec<Vec<TerminalStyleSpan>>,
    /// Stores the history lines value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub history_lines: Vec<String>,
    /// Non-default SGR style spans aligned to `history_lines`.
    pub history_line_style_spans: Vec<Vec<TerminalStyleSpan>>,
    /// Stores the alternate screen active value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub alternate_screen_active: bool,
    /// Stores the truncated value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub truncated: bool,
    /// Stores the primary pid value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub primary_pid: Option<u32>,
    /// Stores the process state value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub process_state: Option<String>,
    /// Stores the readiness state value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub readiness_state: Option<String>,
    /// Stores the exit status value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub exit_status: Option<PaneExitStatus>,
}

impl PaneCaptureSource {
    /// Runs the visible operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn visible(pane_id: impl Into<String>, lines: Vec<String>) -> Self {
        Self {
            pane_id: pane_id.into(),
            visible_line_style_spans: vec![Vec::new(); lines.len()],
            visible_lines: lines,
            history_lines: Vec::new(),
            history_line_style_spans: Vec::new(),
            alternate_screen_active: false,
            truncated: false,
            primary_pid: None,
            process_state: None,
            readiness_state: None,
            exit_status: None,
        }
    }
}

/// Carries Capture Origin state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CaptureOrigin {
    /// Represents the Visible case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Visible,
    /// Represents the History case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    History,
    /// Represents the Combined case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Combined,
}

/// Carries Capture Endpoint state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CaptureEndpoint {
    /// Represents the Start case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Start,
    /// Represents the End case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    End,
    /// Represents the Offset case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Offset(usize),
}

/// Carries Capture Range state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CaptureRange {
    /// Stores the origin value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) origin: CaptureOrigin,
    /// Stores the start value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) start: CaptureEndpoint,
    /// Stores the end value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) end: CaptureEndpoint,
}

/// Methods an observer connection may invoke.
///
/// These lists are authorization policy: `control::authz` decides access by
/// membership, so they stay with the product rather than the wire encoder.
pub(crate) const OBSERVER_CONTROL_METHODS: &[&str] = &[
    "control/initialize",
    "control/shutdown",
    "control/cancel",
    "client/detach",
    "terminal/resize",
    "terminal/view",
    "terminal/presentation/acknowledge",
    "event/list",
];

/// Methods an agent connection may invoke.
pub(crate) const AGENT_CONTROL_METHODS: &[&str] = &[
    "control/initialize",
    "control/shutdown",
    "control/cancel",
    "mcp/list",
    "agent/spawn",
    "event/list",
];

/// Methods an automation connection may invoke.
pub(crate) const AUTOMATION_CONTROL_METHODS: &[&str] = &[
    "control/initialize",
    "control/shutdown",
    "control/cancel",
    "session/list",
    "event/list",
    "pane/attention",
    "pane/status",
    "pane/notice",
];

/// Methods available before authentication.
pub(crate) const UNAUTHENTICATED_CONTROL_METHODS: &[&str] =
    &["control/initialize", "control/shutdown"];

/// Methods a primary connection may invoke.
pub(crate) const PRIMARY_CONTROL_METHODS: &[&str] = &[
    "control/initialize",
    "control/cancel",
    "control/shutdown",
    "session/list",
    "session/get",
    "session/rename",
    "session/kill",
    "window/list",
    "window/create",
    "window/rename",
    "window/select",
    "window/close",
    "window/layout",
    "window/rebalance",
    "pane/list",
    "pane/create",
    "pane/select",
    "pane/resize",
    "pane/move",
    "pane/swap",
    "pane/break",
    "pane/join",
    "pane/close",
    "pane/rename",
    "pane/zoom",
    "pane/input-sync",
    "pane/attention",
    "pane/status",
    "pane/notice",
    "pane/capture",
    "buffer/list",
    "buffer/create",
    "buffer/read",
    "buffer/delete",
    "terminal/step",
    "terminal/view",
    "terminal/presentation/acknowledge",
    "terminal/command",
    "frame/read",
    "agent/shell/show",
    "agent/shell/hide",
    "agent/shell/command",
    "agent/list",
    "agent/task/list",
    "agent/spawn",
    "agent/external/launch",
    "agent/external/enroll",
    "agent/external/curated-enroll",
    "agent/external/curated-heartbeat",
    "agent/external/curated-usage-begin",
    "agent/external/curated-usage-end",
    "agent/external/curated-usage-gap",
    "agent/external/register",
    "agent/external/renew",
    "agent/external/deregister",
    "agent/external/source-end",
    "agent/external/usage",
    "agent/external/usage-begin",
    "agent/external/usage-end",
    "agent/external/presentation",
    "agent/external/helper-presentation",
    "agent/external/helper-observe",
    "agent/external/codex-observe",
    "agent/external/codex-paired",
    "agent/external/pairing-probe",
    "agent/external/copilot-observe",
    "agent/external/copilot-attach",
    "agent/external/copilot-pulse",
    "agent/external/copilot-terminal",
    "agent/external/copilot-usage-gap",
    "agent/external/cursor-observe",
    "agent/external/cursor-paired",
    "agent/external/pi-observation",
    "agent/external/opencode-observation",
    "client/list",
    "client/detach",
    "client/set_layout_owner",
    "event/list",
    "config/validate",
    "config/get",
    "config/set",
    "config/unset",
    "config/reload",
    "project/trust/list",
    "project/trust/inspect",
    "project/trust/decide",
    "project/trust/revoke",
    "remote/status",
    "remote/invite",
    "remote/client/list",
    "remote/client/rename",
    "remote/client/revoke",
    "mcp/list",
    "mcp/retry",
    "approval/list",
    "approval/decide",
    "snapshot/list",
    "snapshot/create",
    "snapshot/resume",
    "snapshot/delete",
];

/// Capability advertisement for a granted primary role.
pub(crate) fn capabilities_primary() -> Capabilities {
    Capabilities::with_methods(PRIMARY_CONTROL_METHODS.to_vec())
}

/// Capability advertisement before authentication.
pub(crate) fn capabilities_unauthenticated() -> Capabilities {
    let mut capabilities = Capabilities::with_methods(UNAUTHENTICATED_CONTROL_METHODS.to_vec());
    capabilities.features.event_replay = false;
    capabilities.features.observers = false;
    capabilities.features.mcp = false;
    capabilities.features.snapshots = false;
    capabilities.features.audit = false;
    capabilities.features.approval_bypass = false;
    capabilities
}

/// Capability advertisement for a granted observer role.
pub(crate) fn capabilities_observer() -> Capabilities {
    let mut capabilities = Capabilities::with_methods(OBSERVER_CONTROL_METHODS.to_vec());
    capabilities.features.mcp = false;
    capabilities.features.snapshots = false;
    capabilities.features.audit = false;
    capabilities.features.approval_bypass = false;
    capabilities
}

/// Capability advertisement for a granted agent role.
pub(crate) fn capabilities_agent() -> Capabilities {
    Capabilities::with_methods(AGENT_CONTROL_METHODS.to_vec())
}

/// Capability advertisement for a granted automation role.
pub(crate) fn capabilities_automation() -> Capabilities {
    Capabilities::with_methods(AUTOMATION_CONTROL_METHODS.to_vec())
}

/// Reports whether the declared authentication material proves authentication.
pub(crate) fn payload_authenticated(material: &AuthenticationMaterial) -> bool {
    matches!(material.mechanism, AuthenticationMechanism::PeerCredentials)
}

/// Reports whether a client descriptor identifies a verified interactive terminal.
pub(crate) fn identifies_interactive_terminal(
    descriptor: &ClientDescriptor,
    trusted_assertion: bool,
) -> bool {
    descriptor.interactive && descriptor.terminal.is_some() && trusted_assertion
}
