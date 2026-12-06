//! Deterministic local-agent messaging protocol and service state.
//!
//! This module owns MMP body contracts, sender and payload validation, JSON
//! dispatch, bounded delivery queues, subscriptions, presence, and snapshot
//! conversion. Product crates retain byte framing, sockets, audit logging,
//! wakeups, and concrete fanout writes.

mod dispatch;
mod error;
mod json;
mod outcomes;
mod pending_limits;
mod requests;
mod service;
mod types;
mod validation;

pub use dispatch::{
    MmpDispatchReply, MmpStoragePreparation, MmpStorageRequest, dispatch_mmp_body,
    dispatch_mmp_body_with_delivery, mmp_acceptance_response, mmp_acknowledgement_request_sequence,
    mmp_acknowledgement_response, mmp_storage_error_response, parse_mmp_storage_request,
};
pub use error::{MessageError, MessageErrorKind, Result};
pub use json::delivery_batch_json;
pub use outcomes::{
    DeliveryTerminalReason, MESSAGE_TERMINAL_HANDOFF_MS, MessageDeliveryOutcome,
    MessageDeliveryTerminalSnapshot, MessageTerminalSettledBy,
};
pub use pending_limits::PendingDeliveryLimits;
pub use requests::{
    MESSAGE_REQUEST_HANDOFF_BYTES, MessageRequestLimits, MessageRequestOrigin,
    MessageRequestReceipt, MessageRequests,
};
pub use service::{
    MESSAGE_PAYLOAD_DEMAND_BYTES, MESSAGE_PAYLOAD_DEMAND_RECIPIENTS,
    MESSAGE_STORAGE_RECOVERY_SCRATCH_METADATA, MESSAGE_TERMINAL_SLOT_LIMIT,
    MessageAcceptanceAttempt, MessageAcceptanceCommit, MessageAcceptanceDecodeLimits,
    MessageAcceptanceEnvelope, MessageAcceptanceJoin, MessageAcceptanceMetadata,
    MessageAcceptanceMetadataEvidence, MessageAcceptanceProof, MessageAcceptanceRejected,
    MessageAcceptanceReservation, MessageAcceptanceSource, MessageAcceptanceStore,
    MessageAcceptanceStoreError, MessageAcceptanceTicket, MessageAcceptanceUncertain,
    MessageAcceptanceWrite, MessageAcceptanceWriteOutcome, MessageAcknowledgementAttempt,
    MessageAcknowledgementCommit, MessageAcknowledgementEntry, MessageAcknowledgementJoin,
    MessageAcknowledgementStore, MessageAcknowledgementTicket, MessageAcknowledgementUncertain,
    MessageAcknowledgementWrite, MessageAcknowledgementWriteOutcome, MessageNativeCheckpoint,
    MessageNativeContinuityRequest, MessageNativeContinuitySnapshot, MessageNativeContinuityStore,
    MessageNativeContinuityVerified, MessageNativeContinuityWrite, MessageNativeIncarnation,
    MessageNativeInputAnchor, MessageNativeInputCommit, MessageNativeInputObservation,
    MessageNativeInputRecord, MessageNativeInputStore, MessageNativeOwner, MessageNativeRecovery,
    MessageNativeRecoveryRecord, MessageNativeRecoveryStore, MessageNativeRegistration,
    MessageNativeRetirementRecord, MessageNativeRetirementWitness, MessagePayloadFingerprint,
    MessagePayloadLoadAttempt, MessagePayloadLoadJoin, MessagePayloadLoadResult,
    MessagePayloadLoadStore, MessagePayloadLoadWrite, MessagePayloadObserver, MessagePayloadUsage,
    MessageRecoveredNativeBinding, MessageRegistrationEndRequest, MessageRegistrationEndSnapshot,
    MessageRegistrationEndStore, MessageRegistrationEndVerified, MessageRegistrationEndWrite,
    MessageSenderRegistration, MessageSourcePreservationReservation, MessageSourceRetirementFence,
    MessageSourceRetirementInspection, MessageStorageBinding, MessageStorageClock,
    MessageStorageLimits, MessageStorageRecoveredRecord, MessageStorageRecovery,
    MessageStorageRecoveryStore, MessageStorageScope, MessageStorageSnapshot,
    MessageStorageSnapshotLease, MessageStorageSnapshotRequest, MessageStorageSnapshotStore,
    MessageStorageSnapshotVerified, MessageStorageSnapshotWrite, MessageStorageSourceSnapshot,
    MessageStorageUsage, MessageTerminalAttempt, MessageTerminalCommit,
    MessageTerminalHandoffAnchor, MessageTerminalHandoffCommit, MessageTerminalHandoffIo,
    MessageTerminalHandoffRecord, MessageTerminalHandoffStore, MessageTerminalJoin,
    MessageTerminalKind, MessageTerminalStore, MessageTerminalTicket, MessageTerminalUncertain,
    MessageTerminalWrite, MessageTerminalWriteOutcome, decode_message_acceptance,
    decode_message_acceptance_metadata, decode_message_acceptance_metadata_evidence,
};
pub use types::{
    AgentPresenceStatus, Delivery, DeliveryBatch, DeliveryCursor, DeliveryStatus, Envelope,
    FanoutBatch, FanoutBudget, MMP_CONTENT_TYPE, MessageAcceptedSnapshot, MessageAudienceSnapshot,
    MessageConnection, MessageDeliveryCursorSnapshot, MessageDeliverySnapshot,
    MessageEnvelopeSnapshot, MessageExtensionFieldSnapshot, MessageFanoutDiagnostics,
    MessageIdentitySnapshot, MessagePresenceSnapshot, MessageQueuedEnvelopeSnapshot,
    MessageRecipientBindingSnapshot, MessageRecipientOfferSnapshot, MessageRecipientSnapshot,
    MessageScope, MessageSenderProvenanceSnapshot, MessageSequence, MessageService,
    MessageServiceSnapshot, PresenceRecord, ProjectMembership, ProjectScopeId, Recipient,
    SenderIdentity, SequencedEnvelope, TaskResultPayload, TaskState, TaskStatusPayload,
};
pub use validation::{
    MMP_OBJECTIVE_MAX_BYTES, MMP_OBJECTIVE_PROMPT_BLOCK_BYTES, MMP_OBJECTIVE_PROMPT_BLOCK_LINES,
    normalize_objective, normalize_optional_objective, objective_spans_prompt_block,
    task_state_name, validate_mmp_payload_metadata,
};

#[doc(hidden)]
pub use json::mmp_error_code;
#[doc(hidden)]
pub use validation::validate_message_type;
