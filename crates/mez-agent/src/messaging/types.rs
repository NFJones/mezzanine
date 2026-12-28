//! Message protocol data types and service state containers.
//!
//! These types define agent identity, recipients, delivery batches, presence,
//! task payloads, and queue state without owning dispatch or serialization code.
//! Retired floors explicitly separate reusable delivery intervals from fresh raw
//! sender provenance. Fresh historical versions grant no registration, project
//! membership, reconnect or subscription authority.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use mez_core::ids::{AgentId, IdFactory, PaneId, WindowId};
use serde::{Deserialize, Serialize};

use super::outcomes::MessageDeliveryTerminalSnapshot;
use super::pending_limits::PendingDeliveryLimits;

/// Defines the MMP PROTOCOL const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const MMP_PROTOCOL: &str = "mmp/1";
/// Defines the MMP DUPLICATE MESSAGE ID MESSAGE const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const MMP_DUPLICATE_MESSAGE_ID_MESSAGE: &str =
    "message id has already been accepted with different envelope content";
/// Defines the MMP EXPIRED MESSAGE const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const MMP_EXPIRED_MESSAGE: &str = "message expired before delivery";
/// Defines the MMP PAYLOAD TOO LARGE MESSAGE const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const MMP_PAYLOAD_TOO_LARGE_MESSAGE: &str =
    "message payload exceeds configured payload size limit";
/// Defines the MMP UNDELIVERABLE MESSAGE const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const MMP_UNDELIVERABLE_MESSAGE: &str =
    "message recipient is not registered or available";
/// Defines the MMP UNSUPPORTED PROTOCOL MESSAGE const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const MMP_UNSUPPORTED_PROTOCOL_MESSAGE: &str = "unsupported message protocol";
/// Defines the MMP CONTENT TYPE const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub const MMP_CONTENT_TYPE: &str = "application/vnd.mezzanine.mmp+json; version=1";

/// Opaque trusted identity for one canonical project root.
///
/// The digest is service/runtime-owned routing state. It must not be included
/// in model-visible identity projections or transport sender JSON.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProjectScopeId(String);

impl ProjectScopeId {
    /// Derives a versioned full SHA-256 identity from canonical project-root bytes.
    pub fn from_canonical_root_bytes(root: &[u8]) -> Self {
        use sha2::{Digest, Sha256};

        let mut hasher = Sha256::new();
        hasher.update(b"mezzanine-mmp-project-scope-v1\0");
        hasher.update(root);
        let digest = hasher.finalize();
        Self(digest.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// Restores one canonical opaque scope identifier from snapshot state.
    pub(crate) fn from_snapshot_value(value: &str) -> Option<Self> {
        (value.len() == 64
            && value.bytes().all(|byte| {
                byte.is_ascii_digit() || (byte.is_ascii_lowercase() && byte.is_ascii_hexdigit())
            }))
        .then(|| Self(value.to_string()))
    }

    /// Returns the canonical opaque value for durable private snapshot state.
    pub(crate) fn snapshot_value(&self) -> &str {
        &self.0
    }

    /// Derives a scope from an already-canonical project-root path.
    #[cfg(unix)]
    pub fn from_canonical_root_path(root: &std::path::Path) -> Self {
        use std::os::unix::ffi::OsStrExt;

        Self::from_canonical_root_bytes(root.as_os_str().as_bytes())
    }
}

/// Runtime-trusted project membership captured for one agent conversation.
///
/// The canonical root remains private runtime state used for durable
/// checkpointing and restoration, while the opaque scope identifier is used
/// only for in-memory routing metadata. Neither value is part of message
/// transport or model-visible identity JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMembership {
    canonical_root: std::path::PathBuf,
    scope_id: ProjectScopeId,
}

impl ProjectMembership {
    /// Builds membership from a root the runtime has already canonicalized.
    #[cfg(unix)]
    pub fn from_canonical_root(canonical_root: std::path::PathBuf) -> Self {
        let scope_id = ProjectScopeId::from_canonical_root_path(&canonical_root);
        Self {
            canonical_root,
            scope_id,
        }
    }

    /// Returns the immutable canonical root retained for durable checkpoints.
    pub fn canonical_root(&self) -> &std::path::Path {
        &self.canonical_root
    }

    /// Clones the opaque routing identifier without exposing the root.
    pub fn scope_id(&self) -> ProjectScopeId {
        self.scope_id.clone()
    }
}

/// Audience selected for a discovery or delivery operation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MessageScope {
    /// Restrict the operation to the requester's trusted project membership.
    #[default]
    Project,
    /// Deliberately widen the operation to the containing Mezzanine session.
    Session,
}

/// Resolved in-memory delivery audience for one accepted message.
///
/// Project delivery records the authenticated sender's opaque membership at
/// acceptance time; session delivery deliberately crosses that boundary. This
/// runtime-only value is not serialized into message snapshots or transport
/// payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ResolvedMessageAudience {
    /// Recipients must share this opaque trusted project membership.
    Project(ProjectScopeId),
    /// Recipients may belong to any trusted project in the current session.
    Session,
}

/// Carries Sender Identity state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderIdentity {
    /// Stores the agent id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub agent_id: AgentId,
    /// Trusted opaque project membership assigned by the runtime.
    pub project_scope: Option<ProjectScopeId>,
    /// Stores the pane id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub pane_id: Option<PaneId>,
    /// Stores the window id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub window_id: Option<WindowId>,
    /// Stores the role value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub role: Option<String>,
    /// Stores the capabilities value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub capabilities: Vec<String>,
    /// Stores the bounded generated objective value for this data structure.
    ///
    /// The objective is the agent's current factual objective published for
    /// peer discovery. It is additive to mmp/1 with no version bump, is absent
    /// when the agent has no generated objective yet, and is always normalized
    /// through the shared objective bounds when present.
    pub objective: Option<String>,
}

/// Carries Recipient state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Recipient {
    /// Represents the Agent case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Agent(AgentId),
    /// Represents the Pane case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Pane(PaneId),
    /// Represents the Window case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Window(WindowId),
    /// Represents the Session case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Session,
    /// Represents the Role case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Role(String),
    /// Represents the Capability case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Capability(String),
    /// Represents the Group case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Group(String),
}

/// Carries Envelope state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    /// Stores the protocol value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub protocol: &'static str,
    /// Stores the id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub id: String,
    /// Stores the message type value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub message_type: String,
    /// Stores the time value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub time: String,
    /// Stores the sender value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub sender: SenderIdentity,
    /// Stores the recipient value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub recipient: Recipient,
    /// Stores the correlation id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub correlation_id: Option<String>,
    /// Stores the ttl ms value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub ttl_ms: Option<u64>,
    /// Stores the content type value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub content_type: String,
    /// Stores the payload value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub payload: String,
    /// Stores the extension fields value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub extension_fields: Vec<(String, String)>,
}

/// Defines the Message Sequence type used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub type MessageSequence = u64;

/// Carries Sequenced Envelope state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequencedEnvelope {
    /// Stores the sequence value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub sequence: MessageSequence,
    /// Stores the envelope value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub envelope: Arc<Envelope>,
}

/// Carries Delivery Cursor state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryCursor {
    /// Stores the recipient value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub recipient: AgentId,
    /// Stores the last sequence value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub last_sequence: MessageSequence,
}

/// Carries Delivery Batch state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryBatch {
    /// Stores the cursor value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub cursor: DeliveryCursor,
    /// Stores the messages value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub messages: Vec<SequencedEnvelope>,
}

/// Carries Fanout Batch state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanoutBatch {
    /// Stores the recipient value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub recipient: AgentId,
    /// Stores the batch value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub batch: DeliveryBatch,
}

/// Aggregate work limits for one fair message-fanout cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FanoutBudget {
    /// Maximum subscribers considered during one cycle.
    pub max_recipients: usize,
    /// Maximum messages selected across all subscriber batches.
    pub max_messages: usize,
    /// Maximum payload bytes selected across all subscriber batches.
    pub max_payload_bytes: usize,
}

impl Default for FanoutBudget {
    fn default() -> Self {
        Self {
            max_recipients: 64,
            max_messages: 1_024,
            max_payload_bytes: 4 * 1_024 * 1_024,
        }
    }
}

/// Cumulative low-cardinality diagnostics for indexed fanout work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MessageFanoutDiagnostics {
    /// Number of bounded fanout selection cycles.
    pub cycles: u64,
    /// Number of subscribers considered across fanout cycles.
    pub recipients_considered: u64,
    /// Number of retained sequence lookups performed for delivery.
    pub sequence_lookups: u64,
    /// Number of messages selected across subscriber batches.
    pub messages_selected: u64,
    /// Payload bytes selected across subscriber batches.
    pub payload_bytes_selected: u64,
}

/// Carries Delivery state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    /// Stores the accepted value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub accepted: bool,
    /// Stores the message id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub message_id: String,
    /// Stores the sequence value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub sequence: MessageSequence,
    /// Stores the queued recipients value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub queued_recipients: usize,
    /// Stores the status value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub status: DeliveryStatus,
}

/// Idempotency metadata referencing the same canonical occurrence as custody.
/// The receipt cannot independently pin a resident envelope when its source
/// later moves between memory and storage.
#[derive(Debug, Clone)]
pub(super) struct AcceptedMessage {
    /// Live storage adoption fact; snapshots cannot recreate this authority.
    pub(super) storage_scope: Option<super::service::MessageStorageScope>,
    /// Original immutable envelope, audience, clock and recipient obligations.
    pub(super) source: Arc<QueuedEnvelope>,
    /// Stores the delivery value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) delivery: Delivery,
}

/// Carries Delivery Status state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryStatus {
    /// Represents the Accepted case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Accepted,
    /// Represents the Undeliverable case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Undeliverable,
    /// Represents the Expired case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Expired,
}

/// Carries Agent Presence Status state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentPresenceStatus {
    /// Represents the Available case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Available,
    /// Represents the Busy case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Busy,
    /// Represents the Blocked case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Blocked,
    /// Represents the Offline case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Offline,
}

/// Carries Presence Record state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresenceRecord {
    /// Stores the identity value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub identity: SenderIdentity,
    /// Stores the status value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub status: AgentPresenceStatus,
    /// Stores the updated at ms value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub updated_at_ms: u64,
}

/// Carries Task State state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    /// Represents the Queued case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Queued,
    /// Represents the Running case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Running,
    /// Represents the Blocked case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Blocked,
    /// Represents the Succeeded case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Succeeded,
    /// Represents the Failed case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Failed,
    /// Represents the Cancelled case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Cancelled,
}

/// Carries Task Status Payload state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStatusPayload {
    /// Stores the task id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub task_id: String,
    /// Stores the state value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub state: TaskState,
    /// Stores the progress percent value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub progress_percent: Option<u8>,
    /// Stores the summary value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub summary: String,
}

/// Carries Task Result Payload state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskResultPayload {
    /// Stores the task id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub task_id: String,
    /// Stores the success value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub success: bool,
    /// Stores the summary value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub summary: String,
    /// Stores the output value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub output: String,
}

/// Carries Queued Envelope state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug)]
pub(super) struct QueuedEnvelope {
    /// Stores the sequence value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) sequence: MessageSequence,
    /// Stores the envelope value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) envelope: super::service::RetainedEnvelope,
    /// Audience resolved from the authenticated sender at acceptance time.
    pub(super) audience: ResolvedMessageAudience,
    /// Exact eligible registrations captured at acceptance, not live selectors.
    pub(super) recipient_bindings: Vec<(AgentId, MessageSequence)>,
    /// Acceptance-time native owners; absent only for legacy/resident records.
    pub(super) native_bindings: Option<super::service::native_binding::NativeBindings>,
    /// Exact guarded recipient namespaces and genuine runtime-only end markers.
    /// Legacy generic snapshots never recreate these allocation observations.
    pub(super) registration_bindings:
        Option<super::service::registration_binding::RegistrationBindings>,
    /// Successful live selection clock high-water per accepted recipient. Slots
    /// are preallocated in immutable binding order within its metadata charge.
    /// The mutex
    /// permits shared read APIs to record offers without mutating any payload,
    /// registration or cursor. Entries cannot outlive this bounded occurrence.
    pub(super) offered_at_ms: Mutex<Vec<Option<u64>>>,
    /// Small weak control blocks protect exact native slots while actual input
    /// owners retain their original source. These never serialize as authority.
    pub(super) native_input_protection: Mutex<Vec<std::sync::Weak<()>>>,
    /// Exact recipient commits in immutable binding order, independent of a
    /// later subscription replacement or recipient retirement.
    pub(super) acknowledged: Mutex<Vec<bool>>,
    /// Pre-reserved terminal slots in the same immutable recipient order.
    /// A terminal recipient can never subsequently become acknowledged.
    pub(super) terminal: Mutex<Vec<Option<MessageDeliveryTerminalSnapshot>>>,
    /// Exact original sender interval; legacy unknown evidence grants no
    /// terminal-receipt consumption rights to a later registration.
    pub(super) sender_registered_after_sequence: Option<MessageSequence>,
    /// Genuine later ACK endpoint selection time that proved this occurrence
    /// expired before an unoffered prefix was skipped. Not a delivery commit or
    /// terminal disposition; retained independently of endpoint replay lifetime.
    pub(super) ack_expiry_observed_at_ms: Mutex<Option<u64>>,
    /// Maximum actual durable horizon-release observation for this source.
    /// Only qualified operation/recovery can set it; saved generic bits cannot.
    pub(super) horizon_observed_at_ms: Mutex<Option<u64>>,
    /// Stores the accepted at ms value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    /// Descriptive original elapsed domain; bytes alone never install a reader.
    pub(super) custody_clock: Option<[u8; 16]>,
    pub(super) accepted_at_ms: u64,
}

/// Retired identity evidence, distinct from any live subscription authority.
/// Generic floors fence reusable owner delivery intervals. Fresh raw floors
/// instead retain exact authored sender versions until those envelopes evict;
/// only their mutable observational objective may differ from the anchor.
#[derive(Debug)]
pub(super) struct RetiredDeliveryFloor {
    /// Authenticated reusable identity, or first retained raw sender version.
    pub(super) identity: SenderIdentity,
    /// Reusable retirement high-water, or maximum retained authored sequence.
    pub(super) last_sequence: MessageSequence,
    /// Exact unique raw sender versions in first authored-occurrence order.
    /// None preserves the existing reusable-owner floor semantics unchanged.
    pub(super) fresh_sender_versions: Option<Vec<SenderIdentity>>,
}

/// Carries Message Service state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug)]
pub struct MessageService {
    /// Charged unpublished occurrence, excluded from every delivery projection.
    pub(super) admission: Option<super::service::PendingMessageAdmission>,
    /// Charged frozen ACK prefix; payload stays in the canonical pending owner.
    pub(super) acknowledgement: Option<super::service::PendingAcknowledgement>,
    /// Exact source/slots awaiting a trusted durable expiry result.
    pub(super) terminal_commit: Option<super::service::PendingTerminal>,

    /// Nonserializable identity of this live owner. Retained acceptance proofs
    /// cannot authenticate against another service or snapshot restoration.
    pub(super) acceptance_runtime: Arc<()>,
    /// One nonserializable identity per currently live registration allocation.
    pub(super) registration_tokens: HashMap<AgentId, Arc<super::service::RegistrationIdentity>>,
    /// Receive-only transport endpoints and their non-routable socket owners.
    /// Neither registration is restorable from a generic layout snapshot.
    pub(super) lease_registrations: std::collections::HashSet<AgentId>,
    /// Trusted live native application owner, never restored from source labels.
    pub(super) native_bindings: HashMap<AgentId, super::service::native_binding::LiveNativeBinding>,
    /// Restored history is not a live acceptance event in this runtime.
    pub(super) acceptance_history_through: MessageSequence,
    /// Bounded, payload-free observations for one in-flight cycle check.
    pub(super) acceptance_reply_watch: HashMap<String, super::service::AcceptanceReplyWatch>,
    /// One-use unpublished cold-recovery capability, never serialized.
    pub(super) native_recovery_available: bool,
    /// Stores the ids value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) ids: IdFactory,
    /// Stores the registered value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) registered: HashMap<AgentId, SenderIdentity>,
    /// Acceptance high-water at insertion of each current registration.
    /// Sparse metadata reconciliation retains this interval; retirement ends it.
    pub(super) registration_floors: HashMap<AgentId, MessageSequence>,
    /// Stores the presence value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) presence: HashMap<AgentId, PresenceRecord>,
    /// Stores the subscriptions value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) subscriptions: HashMap<AgentId, DeliveryCursor>,
    /// Authenticated identity and high-water marks that prevent a retired
    /// runtime identity from replaying retained mail to a later owner.
    pub(super) retired_delivery_floors: HashMap<AgentId, RetiredDeliveryFloor>,
    /// Stores the accepted messages value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) accepted_messages: HashMap<String, AcceptedMessage>,
    /// Stores the queue value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) queue: VecDeque<Arc<QueuedEnvelope>>,
    /// Pending delivery references share the canonical occurrence with replay.
    /// No payload is cloned when its optional replay reference is evicted.
    pub(super) pending: BTreeMap<MessageSequence, Arc<QueuedEnvelope>>,
    /// Exact recipient obligations retired by an ephemeral generic restore.
    /// They remain unacknowledged history, but must never be delivered or offered
    /// without the original acceptance/custody owner.
    pub(super) ephemeral_retired_obligations: HashSet<(AgentId, MessageSequence)>,
    /// Local pressure wake only. Never restored or used as admission authority.
    pub(super) pending_release_generation: u64,
    /// Actor-owned admission policy, never selected by a frame or snapshot.
    pub(super) reserve_dependency_capacity: bool,
    /// Destination-owned custody policy, never supplied by message snapshots.
    pub(super) pending_limits: PendingDeliveryLimits,
    /// Trusted original-root policy and allocation accounting, never serialized.
    pub(super) storage_custody: Option<super::service::StorageCustody>,
    /// Retained messages keyed by sequence for indexed delivery lookup.
    pub(super) queued_by_sequence: BTreeMap<MessageSequence, Arc<QueuedEnvelope>>,
    /// Retained sequence numbers grouped by normalized recipient selector.
    pub(super) queued_by_recipient: HashMap<Recipient, BTreeSet<MessageSequence>>,
    /// Subscription order used to resume fair fanout without sorting.
    pub(super) subscription_order: BTreeMap<String, AgentId>,
    /// Last subscriber considered by bounded fanout.
    pub(super) fanout_after_recipient: Option<String>,
    /// Cumulative bounded-fanout diagnostics.
    pub(super) fanout_diagnostics: MessageFanoutDiagnostics,
    /// Stores the next sequence value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) next_sequence: MessageSequence,
    /// Stores the retention messages value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) retention_messages: usize,
    /// Stores the retention bytes value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) retention_bytes: usize,
    /// Stores the queued bytes value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) queued_bytes: usize,
}

/// Carries Message Connection state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageConnection {
    /// Stores the agent id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub agent_id: Option<AgentId>,
    /// Stores the delivery cursor value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub delivery_cursor: Option<DeliveryCursor>,
}

/// Serializable local message protocol state captured in session snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageServiceSnapshot {
    /// Schema10 cold references; validated data alone never restores live authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_snapshot: Option<super::service::MessageStorageSnapshot>,
    /// Stores the protocol value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub protocol: String,
    /// Stores the schema version value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub schema_version: u32,
    /// Stores the next sequence value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub next_sequence: MessageSequence,
    /// Stores the retention messages value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub retention_messages: usize,
    /// Stores the retention bytes value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub retention_bytes: usize,
    /// Stores the registered agents value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub registered_agents: Vec<MessageIdentitySnapshot>,
    /// Schema5 exact active registration intervals. Legacy absence never
    /// supplies acceptance-time recipient evidence for retained mail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_floors: Option<Vec<MessageRecipientBindingSnapshot>>,
    /// Stores the presence value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub presence: Vec<MessagePresenceSnapshot>,
    /// Stores the subscriptions value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub subscriptions: Vec<MessageDeliveryCursorSnapshot>,
    /// Authenticated delivery floors for identities whose runtime ownership
    /// ended.
    #[serde(default)]
    pub retired_delivery_floors: Vec<MessageRetiredDeliveryFloorSnapshot>,
    /// Schema9 exact historical sender facts, independent of current discovery.
    /// Legacy absence never fabricates original acceptance or socket authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_provenance: Option<Vec<MessageSenderProvenanceSnapshot>>,
    /// Stores the retained messages value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub retained_messages: Vec<MessageQueuedEnvelopeSnapshot>,
    /// Schema7 canonical sources that have pending recipients but no replay
    /// reference. A source appears here OR in retained_messages, never both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody_messages: Option<Vec<MessageQueuedEnvelopeSnapshot>>,
    /// Stores the accepted messages value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub accepted_messages: Vec<MessageAcceptedSnapshot>,
}

impl MessageServiceSnapshot {
    /// Iterates every canonical source once without allocating or cloning mail.
    pub(super) fn canonical_messages(
        &self,
    ) -> impl Iterator<Item = &MessageQueuedEnvelopeSnapshot> {
        self.retained_messages
            .iter()
            .chain(self.custody_messages.iter().flatten())
    }
}

/// Frozen original sender metadata for one retained canonical occurrence.
/// This supplies historical consistency only, never current delivery authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSenderProvenanceSnapshot {
    /// Original accepted occurrence sequence, independent of a reused address.
    pub sequence: MessageSequence,
    /// SHA256 of versioned length-framed original identity fields. The full
    /// identity remains in the canonical envelope, not another payload/index.
    pub sender_sha256: [u8; 32],
    /// Original interval, or explicit legacy unknown; never inferred on restore.
    pub registered_after_sequence: Option<MessageSequence>,
    /// The retained retirement owner is fresh-only, not a reusable identity.
    /// This consistency marker never supplies transport reconnect authority.
    pub fresh_retirement: bool,
}

/// Serializable MMP sender or registered agent identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageIdentitySnapshot {
    /// Stores the agent id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub agent_id: String,
    /// Stores the pane id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub pane_id: Option<String>,
    /// Stores the window id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub window_id: Option<String>,
    /// Stores the role value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub role: Option<String>,
    /// Stores the capabilities value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub capabilities: Vec<String>,
    /// Stores the bounded generated objective value for this data structure.
    ///
    /// The field is additive to the identity snapshot schema: legacy snapshots
    /// without it deserialize to `None` and it is omitted again when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objective: Option<String>,
    /// Opaque trusted project membership retained only in durable routing state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_scope: Option<String>,
}

/// Serializable MMP presence record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagePresenceSnapshot {
    /// Stores the identity value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub identity: MessageIdentitySnapshot,
    /// Stores the status value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub status: String,
    /// Stores the updated at ms value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub updated_at_ms: u64,
}

/// Serializable MMP delivery cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageDeliveryCursorSnapshot {
    /// Stores the recipient value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub recipient: String,
    /// Stores the last sequence value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub last_sequence: MessageSequence,
}

/// Serializable authenticated delivery floor for one retired runtime identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageRetiredDeliveryFloorSnapshot {
    /// Exact trusted identity captured while the runtime owner was live.
    pub identity: MessageIdentitySnapshot,
    /// Reusable owner retirement high-water, or maximum retained authored
    /// sequence for a fresh-only raw provenance record.
    pub last_sequence: MessageSequence,
    /// Schema4-only exact retained raw sender versions, in canonical authored
    /// order. Presence marks fresh-only provenance, never reconnect authority.
    /// Older schemas reject this field when present, including an empty list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_sender_versions: Option<Vec<MessageIdentitySnapshot>>,
}

/// Serializable retained MMP message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageQueuedEnvelopeSnapshot {
    /// Stores the sequence value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub sequence: MessageSequence,
    /// Stores the accepted at ms value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub accepted_at_ms: u64,
    /// Stores the envelope value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub envelope: MessageEnvelopeSnapshot,
    /// Resolved routing audience captured when the message was accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<MessageAudienceSnapshot>,
    /// Schema5 exact eligible registrations captured before acceptance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_bindings: Option<Vec<MessageRecipientBindingSnapshot>>,
    /// Schema6 selected-recipient evidence. Legacy absence requires a fresh
    /// offer before any new ACK; it never infers an offer from acceptance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offered_recipients: Option<Vec<MessageRecipientOfferSnapshot>>,
    /// Schema7 exact committed recipients. Commits require genuine offer
    /// evidence and survive cursor/registration retirement independently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledged_recipients: Option<Vec<String>>,
    /// Schema7 bounded proof that a cumulative ACK legitimately skipped this
    /// expired, unoffered prefix. This is not an offer or recipient commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ack_expiry_observed_at_ms: Option<u64>,
    /// Schema8 terminal slots in immutable recipient-binding order, including
    /// released tombstones while optional replay retains the occurrence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_recipients: Option<Vec<Option<MessageDeliveryTerminalSnapshot>>>,
    /// Schema8 original sender interval; None explicitly means legacy unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_registered_after_sequence: Option<MessageSequence>,
    /// Exact recipient obligations retired by ephemeral generic restore. These
    /// are not ACKs and cannot authorize delivery, but distinguish historical
    /// retired slots from live uncommitted custody for snapshot validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral_retired_recipients: Option<Vec<String>>,
}

/// Private selected-occurrence evidence, not an application commit receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageRecipientOfferSnapshot {
    /// Recipient from this occurrence's immutable acceptance binding set.
    pub recipient: String,
    /// Selection clock used only to exclude expired earlier own occurrences
    /// when validating a cumulative ACK. It grants no lifecycle authority.
    pub observed_at_ms: u64,
}

/// Private snapshot evidence of one exact recipient registration interval.
/// Registrations without intervening accepted mail can share a sequence floor:
/// there is no intervening occurrence to transfer. Older mail always falls at
/// or below a replacement's floor and cannot belong to that replacement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageRecipientBindingSnapshot {
    /// Exact opaque recipient ID, never a selector or display alias.
    pub recipient: String,
    /// Acceptance high-water immediately before registration.
    pub registered_after_sequence: MessageSequence,
}

/// Serializable accepted MMP message idempotency record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageAcceptedSnapshot {
    /// Stores the accepted at ms value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub accepted_at_ms: u64,
    /// Stores the envelope value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub envelope: MessageEnvelopeSnapshot,
    /// Stores the delivery value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub delivery: MessageDeliverySnapshot,
    /// Resolved routing audience captured when the message was accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<MessageAudienceSnapshot>,
}

/// Serializable resolved MMP routing audience.
///
/// The scope identifier is private snapshot routing metadata and is never
/// included in model-visible or MMP transport projections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageAudienceSnapshot {
    /// Audience kind: `project` or `session`.
    pub kind: String,
    /// Opaque trusted project scope for a project audience only.
    pub project_scope: Option<String>,
}

/// Serializable MMP delivery metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageDeliverySnapshot {
    /// Stores the accepted value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub accepted: bool,
    /// Stores the message id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub message_id: String,
    /// Stores the sequence value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub sequence: MessageSequence,
    /// Stores the queued recipients value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub queued_recipients: usize,
    /// Stores the status value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub status: String,
}

/// Serializable MMP envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageEnvelopeSnapshot {
    /// Stores the protocol value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub protocol: String,
    /// Stores the id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub id: String,
    /// Stores the message type value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub message_type: String,
    /// Stores the time value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub time: String,
    /// Stores the sender value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub sender: MessageIdentitySnapshot,
    /// Stores the recipient value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub recipient: MessageRecipientSnapshot,
    /// Stores the correlation id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub correlation_id: Option<String>,
    /// Stores the ttl ms value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub ttl_ms: Option<u64>,
    /// Stores the content type value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub content_type: String,
    /// Stores the payload value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub payload: String,
    /// Stores the extension fields value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub extension_fields: Vec<MessageExtensionFieldSnapshot>,
}

/// Serializable MMP recipient selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageRecipientSnapshot {
    /// Stores the kind value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub kind: String,
    /// Stores the value value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub value: Option<String>,
}

/// Serializable MMP extension field containing raw JSON value text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageExtensionFieldSnapshot {
    /// Stores the key value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub key: String,
    /// Stores the value json value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub value_json: String,
}
