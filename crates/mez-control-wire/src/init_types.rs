//! Control initialize wire DTOs, method tables, and capability constructors.
//!
//! These values cross the control seam as inert wire state. Product code
//! retains authorization, routing, connection state, and X11 route custody;
//! the leaf only carries and validates the wire-facing bytes.

use std::time::{SystemTime, UNIX_EPOCH};

use rustix::process::geteuid;

use crate::helpers::unix_seconds_to_rfc3339;
use crate::x11_seam::{X11WireOffer, X11WireResult};

/// Maximum retained event replay length advertised by control capabilities.
pub const MAX_EVENT_REPLAY_RETENTION: usize = 1_000;

/// Retained wire value for concurrently attached interactive primary clients.
///
/// Product parity against `mez_mux::session::MAX_ATTACHED_PRIMARY_CLIENTS` is
/// frozen by a product-side test; the leaf owns the advertised wire number.
pub const MAX_ATTACHED_PRIMARY_CLIENTS: usize = 16;

/// Role requested by one initialize request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestedRole {
    /// Interactive primary terminal role.
    Primary,
    /// Read-mostly observer role.
    Observer,
    /// Pane-local agent role.
    Agent,
    /// Automation client role.
    Automation,
}

/// Host-level routing operation selected by protocol version 3 initialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionIntent {
    /// Creates one new lease-backed session and attaches to it.
    Create,
    /// Resolves the host default or creates one session when none exists.
    ResolveOrCreate,
    /// Attaches to the existing session selected by `session_target`.
    Attach,
    /// Attaches to an existing session selected by host default policy.
    Default,
    /// Initializes only the host control surface without selecting a session.
    HostOnly,
}

/// Role granted by the server after initialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantedRole {
    /// Interactive primary terminal role.
    Primary,
    /// Read-mostly observer role.
    Observer,
    /// Pane-local agent role.
    Agent,
    /// Automation client role.
    Automation,
}

/// Authentication mechanism declared in initialize params.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthenticationMechanism {
    /// Peer socket credentials.
    PeerCredentials,
    /// Bearer token material.
    BearerToken,
    /// No authentication material.
    None,
    /// Vendor extension mechanism with a stable suffix.
    Extension(String),
}

/// Authentication material carried in initialize params.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticationMaterial {
    /// Declared mechanism.
    pub mechanism: AuthenticationMechanism,
    /// Optional bearer token.
    pub token: Option<String>,
}

impl AuthenticationMaterial {
    /// Builds inert bearer-token authentication material.
    pub fn bearer(token: impl Into<String>) -> Self {
        Self {
            mechanism: AuthenticationMechanism::BearerToken,
            token: Some(token.into()),
        }
    }

    /// Builds inert peer-credential authentication material.
    pub fn peer_credentials() -> Self {
        Self {
            mechanism: AuthenticationMechanism::PeerCredentials,
            token: None,
        }
    }

    /// Builds empty authentication material.
    pub fn none() -> Self {
        Self {
            mechanism: AuthenticationMechanism::None,
            token: None,
        }
    }
}

/// Client terminal surface descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalDescriptor {
    /// Requested terminal columns.
    pub columns: u16,
    /// Requested terminal rows.
    pub rows: u16,
    /// Requested TERM value.
    pub term: String,
    /// Declared terminal features.
    pub features: Vec<String>,
}

/// Client stdio descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientStdioDescriptor {
    /// Whether stdin is a terminal.
    pub stdin_is_tty: Option<bool>,
    /// Whether stdout is a terminal.
    pub stdout_is_tty: Option<bool>,
    /// Whether stderr is a terminal.
    pub stderr_is_tty: Option<bool>,
    /// Controlling terminal path when declared.
    pub controlling_tty: Option<String>,
    /// Exact tty device when declared.
    pub tty_device: Option<String>,
}

/// Client descriptor carried by initialize requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientDescriptor {
    /// Client name.
    pub name: String,
    /// Client version when declared.
    pub version: Option<String>,
    /// Client pid when declared.
    pub pid: Option<u32>,
    /// Client host when declared.
    pub host: Option<String>,
    /// Client user when declared.
    pub user: Option<String>,
    /// Client purpose when declared.
    pub purpose: Option<String>,
    /// Role requested by the client descriptor.
    pub requested_role: Option<RequestedRole>,
    /// Whether the client declares an interactive terminal.
    pub interactive: bool,
    /// Stdio descriptor when declared.
    pub stdio: Option<ClientStdioDescriptor>,
    /// Raw metadata object bytes when declared.
    pub metadata_json: Option<String>,
    /// Terminal descriptor when declared.
    pub terminal: Option<TerminalDescriptor>,
}

/// Parsed initialize parameters with inert wire state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitializeParams {
    /// Declared client name.
    pub client_name: String,
    /// Requested protocol version.
    pub requested_version: u32,
    /// Requested role.
    pub requested_role: RequestedRole,
    /// Declared client version.
    pub client_version: Option<String>,
    /// Protocol-v3 host routing intent, when present.
    pub session_intent: Option<SessionIntent>,
    /// Durable idempotency key used by a create intent.
    pub idempotency_key: Option<String>,
    /// Raw session_target object bytes when declared.
    pub session_target_json: Option<String>,
    /// Whether a primary connection should detach its client on disconnect.
    pub detach_primary_on_disconnect: bool,
    /// Version of the server-opened event stream requested by this client.
    pub event_stream_version: Option<u32>,
    /// Optional versioned X11 forwarding offer.
    pub x11_forwarding: Option<X11WireOffer>,
    /// Client descriptor when declared.
    pub client: Option<ClientDescriptor>,
    /// Authentication material when declared.
    pub authentication: Option<AuthenticationMaterial>,
}

/// Advertised control capabilities for one granted role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    /// Negotiated control protocol version.
    pub protocol_version: u32,
    /// Methods allowed for the granted role.
    pub methods: Vec<&'static str>,
    /// Event types delivered on the event stream.
    pub event_types: Vec<&'static str>,
    /// Roles the control endpoint grants.
    pub roles: Vec<&'static str>,
    /// Transports the endpoint accepts.
    pub transports: Vec<&'static str>,
    /// Bounded limits advertised to clients.
    pub limits: CapabilityLimits,
    /// Feature flags advertised to clients.
    pub features: CapabilityFeatures,
}

/// Bounded limits advertised with control capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityLimits {
    /// Maximum encoded frame content length.
    pub max_frame_size: usize,
    /// Maximum request size.
    pub max_request_size: usize,
    /// Maximum retained event replay length.
    pub max_event_replay_retention: usize,
    /// Maximum capture payload size.
    pub max_capture_payload_size: usize,
    /// Maximum number of concurrently attached interactive primary clients.
    pub max_attached_primaries: usize,
}

/// Feature flags advertised with control capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityFeatures {
    /// Whether TCP transport is available.
    pub tcp: bool,
    /// Whether event replay is available.
    pub event_replay: bool,
    /// Whether observers may attach.
    pub observers: bool,
    /// Whether MCP integration is available.
    pub mcp: bool,
    /// Whether snapshots are available.
    pub snapshots: bool,
    /// Whether audit records are retained.
    pub audit: bool,
    /// Whether approval bypass is available.
    pub approval_bypass: bool,
    /// Whether several independent primary clients may attach concurrently.
    pub multiple_primaries: bool,
    /// Whether group, window, pane, and presentation focus is caller-local.
    pub client_local_focus: bool,
    /// Whether one explicit primary owns canonical terminal geometry.
    pub layout_owner: bool,
    /// Whether event delivery is bound to one exact initialized client.
    pub client_bound_events: bool,
    /// Whether negotiated event-stream v3 carries exact-client render updates.
    pub pushed_render_updates: bool,
    /// Whether this initialized connection may receive client-local clipboard writes.
    pub client_clipboard_write: bool,
    /// Whether this connection negotiated an X11 forwarding route.
    pub x11_forwarding: bool,
}

/// Methods allowed for observer-role connections.
impl Capabilities {
    /// Builds one capability advertisement for an exact method list.
    pub fn with_methods(methods: Vec<&'static str>) -> Self {
        Self {
            protocol_version: 2,
            methods,
            event_types: vec![
                "client_attached",
                "client_detached",
                "window_changed",
                "pane_changed",
                "agent_status",
                "message",
                "config_changed",
                "snapshot_changed",
                "approval_changed",
                "mcp_server_changed",
                "hook_failed",
                "diagnostic",
            ],
            roles: vec!["primary", "observer", "agent", "automation"],
            transports: vec!["unix"],
            limits: CapabilityLimits {
                max_frame_size: 1_048_576,
                max_request_size: 1_048_576,
                max_event_replay_retention: MAX_EVENT_REPLAY_RETENTION,
                max_capture_payload_size: 1_048_576,
                max_attached_primaries: MAX_ATTACHED_PRIMARY_CLIENTS,
            },
            features: CapabilityFeatures {
                tcp: false,
                event_replay: true,
                observers: true,
                mcp: true,
                snapshots: true,
                audit: true,
                approval_bypass: true,
                multiple_primaries: true,
                client_local_focus: true,
                layout_owner: true,
                client_bound_events: true,
                pushed_render_updates: false,
                client_clipboard_write: false,
                x11_forwarding: false,
            },
        }
    }
}

/// Server identity advertised by initialize results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerIdentity {
    /// Stable server id derived from the process id.
    pub id: String,
    /// Implementation name.
    pub implementation_name: &'static str,
    /// Implementation version.
    pub version: &'static str,
    /// Supported control protocol versions.
    pub protocol_versions: Vec<u32>,
    /// RFC 3339 server start time.
    pub started_at: String,
    /// Effective user id when available.
    pub user_id: Option<u32>,
    /// Host name when advertised by the environment.
    pub host: Option<String>,
    /// Server process id.
    pub pid: Option<u32>,
}

impl ServerIdentity {
    /// Captures the current process identity without live handles.
    pub fn current() -> Self {
        let pid = std::process::id();
        Self {
            id: format!("mez-{pid}"),
            implementation_name: "mezzanine",
            version: env!("CARGO_PKG_VERSION"),
            protocol_versions: vec![2],
            started_at: current_rfc3339_seconds(),
            user_id: Some(effective_uid()),
            host: std::env::var("HOSTNAME")
                .ok()
                .filter(|host| !host.trim().is_empty()),
            pid: Some(pid),
        }
    }
}

/// Initialize context supplied by the authenticated transport boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitializeContext {
    /// Whether the transport already authenticated this connection.
    pub outer_authenticated: bool,
    /// Whether the transport verified an interactive terminal assertion.
    pub trusted_interactive_assertion: bool,
}

/// Wire-facing initialize result without runtime credential custody.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitializeResult {
    /// Selected control protocol version.
    pub selected_version: u32,
    /// Server identity advertised to the client.
    pub server: ServerIdentity,
    /// Session summary JSON when a session context is returned.
    pub session: Option<String>,
    /// Exact initialized client record returned to the connection owner.
    pub client: Option<String>,
    /// Role granted after initialization.
    pub granted_role: GrantedRole,
    /// Advertised control capabilities for the granted role.
    pub capabilities: Capabilities,
    /// Negotiated X11 route metadata without any client-local credential.
    pub x11_forwarding: Option<X11WireResult>,
}

/// Renders the current wall clock as RFC 3339 UTC at second precision.
fn current_rfc3339_seconds() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    unix_seconds_to_rfc3339(seconds)
}

/// Returns the effective user id for server identity.
fn effective_uid() -> u32 {
    geteuid().as_raw()
}
