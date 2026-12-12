//! Event data types and retained log storage.
//!
//! These types define the stable event stream contract. The log owns retention
//! state while visibility and notification encoding live in sibling modules.

use std::collections::VecDeque;

pub use mez_control_wire::{EventKind, VisibleEvent};
use mez_core::ids::ClientId;

/// Visibility policy attached to an event at append time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventVisibility {
    /// Visible to every attached primary, but never to observers.
    AllPrimaries,
    /// Visible only to one exact attached primary client.
    PrimaryClient(ClientId),
    /// Visible to the session view, subject to an observer attachment cutoff.
    SessionView,
    /// Visible only to one agent.
    #[allow(
        dead_code,
        reason = "visibility taxonomy is retained for protocol audience filtering"
    )]
    Agent(String),
    /// Visible to automation clients.
    #[allow(
        dead_code,
        reason = "visibility taxonomy is retained for protocol audience filtering"
    )]
    Automation,
}

/// Audience requesting retained event replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventAudience {
    /// Aggregate shared-primary projection used by canonical diagnostics.
    AllPrimaries,
    /// One exact primary client, including shared session-view events.
    PrimaryClient(ClientId),
    /// Shared session view without primary-only visibility.
    #[allow(
        dead_code,
        reason = "aggregate session-view projection is retained for protocol adapters"
    )]
    SessionView,
    /// Attached observer, visible only from its attachment marker onward.
    ApprovedObserver {
        /// Earliest event id the observer may see.
        visible_from_event_id: u64,
    },
    /// Agent-local event stream.
    Agent {
        /// Agent id requesting replay.
        agent_id: String,
    },
    /// Automation client stream.
    Automation,
}

/// Retained event with full visibility metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MezzanineEvent {
    /// Monotonic event id.
    pub id: u64,
    /// RFC 3339 timestamp for when the event was appended.
    pub time: String,
    /// Event kind.
    pub kind: EventKind,
    /// Optional session id associated with the event.
    pub session_id: Option<String>,
    /// Visibility policy for replay.
    pub visibility: EventVisibility,
    /// JSON object string or plain payload to encode in notifications.
    pub payload: String,
}

/// Bounded retained event log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventLog {
    /// Stores the max events value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) max_events: usize,
    /// Stores the max payload bytes value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) max_payload_bytes: usize,
    /// Stores the next id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) next_id: u64,
    #[cfg(test)]
    pub(super) refuse_kind_once: Option<EventKind>,
    /// Stores the events value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) events: VecDeque<MezzanineEvent>,
}
