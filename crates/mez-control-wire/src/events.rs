//! JSON-RPC notification encoding for visible events.
//!
//! The encoder preserves object payloads when possible and wraps plain payload
//! text in an object so event notifications always carry object params.

use crate::helpers::{json_escape, optional_string_json};

/// Kinds of state changes emitted by the Mezzanine runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    /// A client attached to the session.
    ClientAttached,
    /// A client detached from the session.
    ClientDetached,
    /// Window state changed.
    WindowChanged,
    /// Pane state changed.
    PaneChanged,
    /// Agent status changed.
    AgentStatus,
    /// A message was created or changed.
    #[allow(
        dead_code,
        reason = "event taxonomy is retained for protocol encoding and filtering"
    )]
    Message,
    /// Configuration changed.
    ConfigChanged,
    /// Snapshot state changed.
    SnapshotChanged,
    /// Approval state changed.
    ApprovalChanged,
    /// MCP server state changed.
    McpServerChanged,
    /// A hook failed.
    HookFailed,
    /// Diagnostic information was emitted.
    Diagnostic,
}

/// Event projected for a specific audience.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleEvent {
    /// Monotonic event id.
    pub id: u64,
    /// RFC 3339 timestamp for when the event was appended.
    pub time: String,
    /// Event kind.
    pub kind: EventKind,
    /// Optional session id visible to the audience.
    pub session_id: Option<String>,
    /// Audience-visible payload.
    pub payload: String,
}

/// Returns the JSON-RPC notification method for an event kind.
pub fn event_method_name(kind: EventKind) -> &'static str {
    match kind {
        EventKind::ClientAttached => "event/client_attached",
        EventKind::ClientDetached => "event/client_detached",
        EventKind::WindowChanged => "event/window_changed",
        EventKind::PaneChanged => "event/pane_changed",
        EventKind::AgentStatus => "event/agent_status",
        EventKind::Message => "event/message",
        EventKind::ConfigChanged => "event/config_changed",
        EventKind::SnapshotChanged => "event/snapshot_changed",
        EventKind::ApprovalChanged => "event/approval_changed",
        EventKind::McpServerChanged => "event/mcp_server_changed",
        EventKind::HookFailed => "event/hook_failed",
        EventKind::Diagnostic => "event/diagnostic",
    }
}

/// Returns the compact event type name for an event kind.
pub fn event_type_name(kind: EventKind) -> &'static str {
    match kind {
        EventKind::ClientAttached => "client_attached",
        EventKind::ClientDetached => "client_detached",
        EventKind::WindowChanged => "window_changed",
        EventKind::PaneChanged => "pane_changed",
        EventKind::AgentStatus => "agent_status",
        EventKind::Message => "message",
        EventKind::ConfigChanged => "config_changed",
        EventKind::SnapshotChanged => "snapshot_changed",
        EventKind::ApprovalChanged => "approval_changed",
        EventKind::McpServerChanged => "mcp_server_changed",
        EventKind::HookFailed => "hook_failed",
        EventKind::Diagnostic => "diagnostic",
    }
}

/// Encodes a visible event as a JSON-RPC event notification string.
pub fn encode_event_notification(event: &VisibleEvent) -> String {
    let object = event_object_json(&event.payload);
    format!(
        r#"{{"jsonrpc":"2.0","method":"{}","params":{{"event_id":{},"time":"{}","event_type":"{}","session_id":{},"object":{}}}}}"#,
        event_method_name(event.kind),
        event.id,
        json_escape(&event.time),
        event_type_name(event.kind),
        optional_string_json(event.session_id.as_deref()),
        object
    )
}

/// Wraps one event payload for notification params.
fn event_object_json(payload: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(payload) {
        Ok(serde_json::Value::Object(_)) => payload.to_string(),
        _ => format!(r#"{{"payload":"{}"}}"#, json_escape(payload)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event() -> VisibleEvent {
        VisibleEvent {
            id: 3,
            time: "2026-01-01T00:00:00Z".to_string(),
            kind: EventKind::PaneChanged,
            session_id: Some("$1".to_string()),
            payload: "{\"pane\":\"%1\"}".to_string(),
        }
    }

    #[test]
    fn object_payloads_are_preserved_verbatim() {
        let encoded = encode_event_notification(&sample_event());
        assert_eq!(
            encoded,
            r#"{"jsonrpc":"2.0","method":"event/pane_changed","params":{"event_id":3,"time":"2026-01-01T00:00:00Z","event_type":"pane_changed","session_id":"$1","object":{"pane":"%1"}}}"#
        );
    }

    #[test]
    fn plain_payloads_are_wrapped_and_absent_sessions_are_null() {
        let mut event = sample_event();
        event.payload = "plain".to_string();
        event.session_id = None;
        let encoded = encode_event_notification(&event);
        assert!(
            encoded.contains(r#""object":{"payload":"plain"}"#),
            "{encoded}"
        );
        assert!(encoded.contains(r#""session_id":null"#), "{encoded}");
    }

    #[test]
    fn notification_names_match_the_event_taxonomy() {
        assert_eq!(
            event_method_name(EventKind::ClientAttached),
            "event/client_attached"
        );
        assert_eq!(event_method_name(EventKind::Message), "event/message");
        assert_eq!(event_type_name(EventKind::Diagnostic), "diagnostic");
        assert_eq!(
            event_type_name(EventKind::McpServerChanged),
            "mcp_server_changed"
        );
    }
}
