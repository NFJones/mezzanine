//! Single-state facade for in-memory MMP identity and message delivery.
//!
//! Identity and discovery, durable snapshot conversion/validation, subscriptions,
//! indexed receive, fair fanout, and retention live in focused child modules.
//! Every component operates on the same `MessageService`: none owns a second
//! registry, queue, acknowledgement cursor, or audience authority. Acceptance
//! authenticates sender provenance and freezes project/session membership before
//! queueing; all delivery paths use the predicates defined here. Snapshot restore
//! validates that same state before it becomes available to callers.
//! Unpublished storage reservations share this owner's finite budgets but remain
//! outside delivery/receipt indexes until exact qualified actor adoption. The
//! product owns actual off-actor storage, joins and any durable runtime mode.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use mez_core::ids::{AgentId, IdFactory, PaneId, StableId, WindowId};

use super::error::{MessageError, MessageErrorKind, Result};
use super::outcomes::{
    DeliveryTerminalReason, MESSAGE_TERMINAL_HANDOFF_MS, MessageDeliveryOutcome,
    MessageDeliveryTerminalSnapshot, MessageTerminalSettledBy,
};
use super::pending_limits::PendingDeliveryLimits;

use super::types::{
    AcceptedMessage, AgentPresenceStatus, Delivery, DeliveryBatch, DeliveryCursor, DeliveryStatus,
    Envelope, FanoutBatch, FanoutBudget, MMP_DUPLICATE_MESSAGE_ID_MESSAGE, MMP_EXPIRED_MESSAGE,
    MMP_PAYLOAD_TOO_LARGE_MESSAGE, MMP_PROTOCOL, MMP_UNDELIVERABLE_MESSAGE,
    MessageAcceptedSnapshot, MessageAudienceSnapshot, MessageDeliveryCursorSnapshot,
    MessageDeliverySnapshot, MessageEnvelopeSnapshot, MessageExtensionFieldSnapshot,
    MessageFanoutDiagnostics, MessageIdentitySnapshot, MessagePresenceSnapshot,
    MessageQueuedEnvelopeSnapshot, MessageRecipientBindingSnapshot, MessageRecipientOfferSnapshot,
    MessageRecipientSnapshot, MessageRetiredDeliveryFloorSnapshot, MessageScope,
    MessageSenderProvenanceSnapshot, MessageSequence, MessageService, MessageServiceSnapshot,
    PresenceRecord, ProjectScopeId, QueuedEnvelope, Recipient, ResolvedMessageAudience,
    RetiredDeliveryFloor, SenderIdentity, SequencedEnvelope,
};
use super::validation::{
    normalize_objective, normalize_optional_objective, validate_message_type, validate_protocol,
    validate_sender_identity,
};

mod terminal_handoff;
pub use terminal_handoff::{
    MessageTerminalHandoffAnchor, MessageTerminalHandoffCommit, MessageTerminalHandoffIo,
    MessageTerminalHandoffRecord, MessageTerminalHandoffStore,
};
mod terminal_custody;
pub(super) use terminal_custody::PendingTerminal;
pub use terminal_custody::{
    MESSAGE_TERMINAL_SLOT_LIMIT, MessageTerminalAttempt, MessageTerminalCommit,
    MessageTerminalJoin, MessageTerminalKind, MessageTerminalStore, MessageTerminalTicket,
    MessageTerminalUncertain, MessageTerminalWrite, MessageTerminalWriteOutcome,
};
mod acknowledgement;
pub(super) use acknowledgement::PendingAcknowledgement;
pub use acknowledgement::{
    MessageAcknowledgementAttempt, MessageAcknowledgementCommit, MessageAcknowledgementEntry,
    MessageAcknowledgementJoin, MessageAcknowledgementStore, MessageAcknowledgementTicket,
    MessageAcknowledgementUncertain, MessageAcknowledgementWrite,
    MessageAcknowledgementWriteOutcome,
};
mod acceptance_proof;
mod admission;
pub(super) use admission::PendingMessageAdmission;
pub use admission::{
    MessageAcceptanceAttempt, MessageAcceptanceCommit, MessageAcceptanceDecodeLimits,
    MessageAcceptanceEnvelope, MessageAcceptanceJoin, MessageAcceptanceMetadata,
    MessageAcceptanceMetadataEvidence, MessageAcceptanceRejected, MessageAcceptanceSource,
    MessageAcceptanceStore, MessageAcceptanceStoreError, MessageAcceptanceTicket,
    MessageAcceptanceUncertain, MessageAcceptanceWrite, MessageAcceptanceWriteOutcome,
    MessagePayloadFingerprint, MessageStorageScope, decode_message_acceptance,
    decode_message_acceptance_metadata, decode_message_acceptance_metadata_evidence,
};
mod discovery;
pub(super) use acceptance_proof::AcceptanceReplyWatch;
pub use acceptance_proof::{MessageAcceptanceProof, MessageAcceptanceReservation};
pub(super) mod native_binding;
pub use native_binding::{MessageNativeIncarnation, MessageNativeOwner, MessageNativeRegistration};
mod identity;
pub(super) mod registration_binding;
pub use identity::MessageSenderRegistration;
pub(super) use identity::RegistrationIdentity;
mod payload_budget;
pub use payload_budget::{MessagePayloadObserver, MessagePayloadUsage};
mod storage_policy;
pub(super) use storage_policy::StorageCustody;
pub use storage_policy::{
    MESSAGE_PAYLOAD_DEMAND_BYTES, MESSAGE_PAYLOAD_DEMAND_RECIPIENTS, MessageStorageClock,
    MessageStorageLimits, MessageStorageUsage,
};
mod payload_load;
mod recipient_binding;
mod sender_provenance;
pub use payload_load::{
    MessagePayloadLoadAttempt, MessagePayloadLoadJoin, MessagePayloadLoadResult,
    MessagePayloadLoadStore, MessagePayloadLoadWrite,
};
mod source;
pub(super) use source::RetainedEnvelope;
mod source_lifetimes;
pub use source_lifetimes::{
    MessageSourcePreservationReservation, MessageSourceRetirementFence,
    MessageSourceRetirementInspection,
};
mod checkpoint;
pub use checkpoint::{
    MessageNativeCheckpoint, MessageStorageBinding, MessageStorageSnapshot,
    MessageStorageSnapshotLease, MessageStorageSnapshotRequest, MessageStorageSnapshotStore,
    MessageStorageSnapshotVerified, MessageStorageSnapshotWrite, MessageStorageSourceSnapshot,
};
mod recovery;
mod snapshot;
pub use recovery::{
    MESSAGE_STORAGE_RECOVERY_SCRATCH_METADATA, MessageStorageRecoveredRecord,
    MessageStorageRecovery, MessageStorageRecoveryStore,
};
mod snapshot_codec;
mod snapshot_validation;
use recipient_binding::validate_recipient_bindings;
use snapshot_codec::*;
mod auxiliary;
mod fanout;
mod native_commits;
mod native_continuity;
mod native_input;
mod native_recovery;
mod registration_end;
pub use native_continuity::{
    MessageNativeContinuityRequest, MessageNativeContinuitySnapshot, MessageNativeContinuityStore,
    MessageNativeContinuityVerified, MessageNativeContinuityWrite,
};
pub use native_input::{
    MessageNativeInputAnchor, MessageNativeInputCommit, MessageNativeInputObservation,
    MessageNativeInputRecord, MessageNativeInputStore, MessageNativeRetirementRecord,
    MessageNativeRetirementWitness,
};
pub use native_recovery::{
    MessageNativeRecovery, MessageNativeRecoveryRecord, MessageNativeRecoveryStore,
    MessageRecoveredNativeBinding,
};
pub use registration_end::{
    MessageRegistrationEndRequest, MessageRegistrationEndSnapshot, MessageRegistrationEndStore,
    MessageRegistrationEndVerified, MessageRegistrationEndWrite,
};
mod offers;
mod pending;
mod receive;
mod retention;
mod subscriptions;
mod terminal_outcomes;

/// Compares immutable sender provenance without conflating mutable objective
/// telemetry with project membership, native association or capability identity.
/// This also detects live authority changes that invalidate unissued source
/// tokens; ordinary registered and reusable snapshot comparisons remain exact.
fn same_immutable_sender(left: &SenderIdentity, right: &SenderIdentity) -> bool {
    left.agent_id == right.agent_id
        && left.project_scope == right.project_scope
        && left.pane_id == right.pane_id
        && left.window_id == right.window_id
        && left.role == right.role
        && left.capabilities == right.capabilities
}

impl Default for MessageService {
    /// Runs the default operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn default() -> Self {
        Self::with_limits(1000, 1024 * 1024)
    }
}

impl MessageService {
    /// Runs the with limits operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn with_limits(retention_messages: usize, retention_bytes: usize) -> Self {
        Self {
            admission: None,
            acknowledgement: None,
            terminal_commit: None,
            acceptance_runtime: Arc::new(()),
            registration_tokens: HashMap::new(),
            lease_registrations: HashSet::new(),
            native_bindings: HashMap::new(),
            acceptance_history_through: 0,
            acceptance_reply_watch: HashMap::new(),
            native_recovery_available: false,
            ids: IdFactory::default(),
            registered: HashMap::new(),
            registration_floors: HashMap::new(),
            presence: HashMap::new(),
            subscriptions: HashMap::new(),
            retired_delivery_floors: HashMap::new(),
            accepted_messages: HashMap::new(),
            queue: VecDeque::new(),
            pending: Default::default(),
            ephemeral_retired_obligations: HashSet::new(),
            pending_release_generation: 0,
            reserve_dependency_capacity: false,
            pending_limits: PendingDeliveryLimits::default(),
            storage_custody: None,
            queued_by_sequence: Default::default(),
            queued_by_recipient: HashMap::new(),
            subscription_order: Default::default(),
            fanout_after_recipient: None,
            fanout_diagnostics: MessageFanoutDiagnostics::default(),
            next_sequence: 1,
            retention_messages: retention_messages.max(1),
            retention_bytes: retention_bytes.max(1),
            queued_bytes: 0,
        }
    }

    /// Constructs independent replay and narrowed custody budgets.
    ///
    /// Replay limits retain the existing minimum of one. Pending limits must be
    /// positive and cannot exceed production ceilings; invalid policy returns
    /// `InvalidArgs` before constructing state. This is a trusted construction
    /// API, not a wire/config setting. Supply the same policy explicitly when
    /// restoring snapshots into a narrowed destination.
    pub fn with_pending_limits(
        retention_messages: usize,
        retention_bytes: usize,
        pending_limits: PendingDeliveryLimits,
    ) -> Result<Self> {
        let pending_limits = pending_limits.validate()?;
        let mut service = Self::with_limits(retention_messages, retention_bytes);
        service.pending_limits = pending_limits;
        Ok(service)
    }

    /// Runs the accept operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn accept(&mut self, connection_agent: &AgentId, envelope: Envelope) -> Result<Delivery> {
        self.accept_at(connection_agent, envelope, 0)
    }

    /// Runs the accept at operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn accept_at(
        &mut self,
        connection_agent: &AgentId,
        envelope: Envelope,
        now_ms: u64,
    ) -> Result<Delivery> {
        self.accept_at_with_scope(connection_agent, envelope, MessageScope::Project, now_ms)
    }

    /// Accepts one authenticated envelope after resolving its requested audience.
    pub fn accept_at_with_scope(
        &mut self,
        connection_agent: &AgentId,
        envelope: Envelope,
        scope: MessageScope,
        now_ms: u64,
    ) -> Result<Delivery> {
        self.accept_with_optional_proof(connection_agent, envelope, scope, now_ms, None, false)
            .map(|(delivery, _)| delivery)
    }

    /// Trusted native adapter only, after checking the exact waiting owner.
    /// A frame or an envelope correlation alone cannot select this route.
    pub fn accept_dependency_reply(
        &mut self,
        sender: &AgentId,
        envelope: Envelope,
        scope: MessageScope,
        now_ms: u64,
    ) -> Result<Delivery> {
        self.accept_with_optional_proof(sender, envelope, scope, now_ms, None, true)
            .map(|(delivery, _)| delivery)
    }

    /// Runs the common authenticated acceptance transaction. A proof budget
    /// selects fresh tracked acceptance: reserve its complete metadata before
    /// enqueue, and never turn an existing untracked occurrence into a request.
    /// Ordinary acceptance retains its existing idempotent duplicate behavior.
    fn accept_with_optional_proof(
        &mut self,
        connection_agent: &AgentId,
        envelope: Envelope,
        scope: MessageScope,
        now_ms: u64,
        proof_budget: Option<MessageAcceptanceReservation>,
        dependency: bool,
    ) -> Result<(Delivery, Option<MessageAcceptanceProof>)> {
        self.require_storage_scope(None)?;
        validate_protocol(envelope.protocol)?;
        validate_message_type(&envelope.message_type)?;

        let registered = self
            .registered
            .get(connection_agent)
            .filter(|_| !self.lease_registrations.contains(connection_agent))
            .ok_or_else(|| MessageError::forbidden("unregistered agent connection"))?;

        if &envelope.sender != registered {
            return Err(MessageError::forbidden(
                "message sender does not match authenticated agent connection",
            ));
        }
        // Reject an envelope that cannot fit before parsing its extension JSON.
        if auxiliary::envelope_bytes(&envelope) > self.custody_limits().auxiliary_bytes {
            return Err(auxiliary::auxiliary_delivery_capacity());
        }
        validate_envelope_metadata(
            &envelope.id,
            &envelope.time,
            &envelope.content_type,
            envelope
                .extension_fields
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        )?;
        let audience = resolve_message_audience(registered, scope)?;
        if let Some(accepted) = self.accepted_messages.get_mut(&envelope.id) {
            if proof_budget.is_some() {
                return Err(MessageError::conflict(
                    "tracked acceptance requires a fresh message occurrence",
                ));
            }
            if accepted.source.envelope.resident()?.as_ref() == &envelope
                && accepted.source.audience == audience
            {
                if expired(&accepted.source, now_ms) {
                    accepted.delivery.status = DeliveryStatus::Expired;
                }
                return Ok((accepted.delivery.clone(), None));
            }
            return Err(MessageError::conflict(MMP_DUPLICATE_MESSAGE_ID_MESSAGE));
        }

        if self.admission.is_some() {
            return Err(MessageError::new(
                MessageErrorKind::Capacity,
                "MMP unpublished admission in progress; message not accepted",
            ));
        }
        let recipient_bindings = self.capture_recipient_bindings(&envelope, &audience)?;
        let queued_recipients = recipient_bindings.len();
        if queued_recipients == 0 {
            return Err(MessageError::new(
                MessageErrorKind::NotFound,
                MMP_UNDELIVERABLE_MESSAGE,
            ));
        }
        if expires_before_delivery(&envelope) {
            return Err(MessageError::invalid_state(MMP_EXPIRED_MESSAGE));
        }
        let proof = proof_budget
            .map(|budget| self.reserve_acceptance_proof(&envelope, &recipient_bindings, budget))
            .transpose()?;
        let source = self.enqueue(
            Arc::new(envelope),
            audience,
            recipient_bindings,
            now_ms,
            dependency,
        )?;

        let sequence = source.sequence;
        let message_id = source.envelope.id.clone();
        let delivery = Delivery {
            accepted: true,
            message_id: message_id.clone(),
            sequence,
            queued_recipients,
            status: DeliveryStatus::Accepted,
        };
        self.accepted_messages.insert(
            message_id,
            AcceptedMessage {
                storage_scope: None,
                source,
                delivery: delivery.clone(),
            },
        );
        self.prune_accepted_messages_to_retained_queue();
        Ok((delivery, proof))
    }

    /// Counts queued local messages whose recipient is scoped to `window_id`.
    ///
    /// This is a delivery-queue view used by runtime status surfaces. It does
    /// not claim durable read receipts; it only reports messages that remain in
    /// the in-memory queue for the exact window recipient.
    pub fn queued_window_message_count(&self, window_id: &WindowId) -> usize {
        self.queue
            .iter()
            .filter(|queued| matches!(&queued.envelope.recipient, Recipient::Window(id) if id == window_id))
            .count()
    }

    /// Retires a caller-owned fresh identity that cannot reconnect or rebind.
    /// Shared envelopes, acceptance receipts and other recipients are unchanged.
    /// Only retained authored mail needs sender provenance: its final authored
    /// sequence bounds that floor's FIFO lifetime. Non-senders leave no floor.
    /// Absence is idempotent; pane/window binding or immutable sender changes
    /// fail before mutation. Exact sent objective versions are retained; an
    /// unsent current objective is not reconstructed as historical evidence.
    /// Reusable identities must use the ordinary
    /// retirement methods instead, preserving their delivery-interval fences.
    pub fn retire_fresh_observational_identity(&mut self, agent_id: &AgentId) -> Result<bool> {
        let Some(identity) = self.registered.get(agent_id) else {
            return Ok(false);
        };
        if identity.pane_id.is_some() || identity.window_id.is_some() {
            return Err(MessageError::invalid_state(
                "fresh MMP identity ownership changed",
            ));
        }
        let mut last_authored: Option<MessageSequence> = None;
        let mut versions = Vec::new();
        let mut objectives = HashSet::new();
        for queued in self.queued_by_sequence.values() {
            if queued.envelope.sender.agent_id == *agent_id {
                if !same_immutable_sender(&queued.envelope.sender, identity) {
                    return Err(MessageError::invalid_state(
                        "fresh MMP retained sender provenance changed",
                    ));
                }
                last_authored = Some(last_authored.unwrap_or(0).max(queued.sequence));
                if objectives.insert(&queued.envelope.sender.objective) {
                    versions.push(queued.envelope.sender.clone());
                }
            }
        }
        drop(objectives);
        let original_floor = self.registration_floors.get(agent_id).copied();
        self.retire_observational_identity(agent_id);
        self.mark_admission_sender_retired(agent_id, true, original_floor);
        if let Some(sequence) = last_authored {
            self.retired_delivery_floors.insert(
                agent_id.clone(),
                RetiredDeliveryFloor {
                    identity: versions[0].clone(),
                    last_sequence: sequence,
                    fresh_sender_versions: Some(versions),
                },
            );
        } else {
            self.retired_delivery_floors.remove(agent_id);
        }
        Ok(true)
    }

    /// Retires an observational identity without deleting shared envelopes or
    /// acceptance receipts. The delivery floor prevents a reused identity from
    /// consuming its former interval; unrelated recipients retain their mail.
    pub fn retire_observational_identity(&mut self, agent_id: &AgentId) -> bool {
        let original_floor = self.registration_floors.get(agent_id).copied();
        self.mark_admission_sender_retired(agent_id, false, original_floor);
        let identity = self.registered.remove(agent_id);
        self.lease_registrations.remove(agent_id);
        if let Some(registration) = self.registration_tokens.remove(agent_id) {
            registration.end_at(self.next_sequence.saturating_sub(1));
        }
        self.native_bindings.remove(agent_id);
        self.registration_floors.remove(agent_id);
        self.presence.remove(agent_id);
        self.subscriptions.remove(agent_id);
        self.subscription_order.remove(agent_id.as_str());
        if self.fanout_after_recipient.as_deref() == Some(agent_id.as_str()) {
            self.fanout_after_recipient = None;
        }
        if let Some(identity) = identity {
            self.retired_delivery_floors.insert(
                agent_id.clone(),
                RetiredDeliveryFloor {
                    identity,
                    last_sequence: self.last_sequence(),
                    fresh_sender_versions: None,
                },
            );
            self.prune_retired_delivery_floors();
            true
        } else {
            false
        }
    }

    /// Retires one agent identity and its delivery subscription.
    ///
    /// Ending a registration does not delete a shared accepted occurrence,
    /// change another recipient's cursor, or forget its acceptance receipt.
    /// The reusable delivery floor and frozen registration bindings prevent a
    /// later owner of this opaque id from acquiring old live or historical mail.
    /// Replay and pending custody retain source independently; this transition
    /// does not supply a terminal delivery disposition.
    pub fn retire_agent_identity(&mut self, agent_id: &AgentId) -> bool {
        self.retire_observational_identity(agent_id)
    }

    /// Returns the sequence reserved for the next original occurrence.
    ///
    /// Runtime-authored envelopes use this durable, monotonically increasing
    /// value as an occurrence identity. Because snapshots preserve the sequence,
    /// generated message ids cannot collide with accepted pre-restart traffic.
    /// Reservation gaps are not acceptance evidence; producers must select the
    /// actual admission slot before constructing sequence-derived message IDs.
    pub fn next_message_sequence(&self) -> MessageSequence {
        self.next_sequence
    }

    /// Commits only an offered own occurrence, without skipping an unoffered
    /// live own prefix. Duplicate/regressive ACKs are inert. Global sequence
    /// knowledge, acceptance, and another recipient's offer grant no authority.
    pub fn advance_subscription(
        &mut self,
        recipient: &AgentId,
        sequence: MessageSequence,
    ) -> Result<DeliveryCursor> {
        if sequence > self.last_sequence() {
            return Err(MessageError::invalid_args(
                "delivery cursor cannot advance past the latest accepted message",
            ));
        }
        let cursor = self
            .subscriptions
            .get(recipient)
            .ok_or_else(|| MessageError::forbidden("agent has no delivery subscription"))?;
        if sequence <= cursor.last_sequence {
            return Ok(cursor.clone());
        }
        if self
            .acknowledgement
            .as_ref()
            .is_some_and(|pending| pending.recipient() == recipient)
        {
            return Err(MessageError::new(
                MessageErrorKind::Capacity,
                "MMP acknowledgement already reserved",
            ));
        }
        self.require_storage_scope(None)?;
        let after = cursor.last_sequence;
        self.validate_delivery_ack(recipient, after, sequence)?;
        self.commit_pending_ack(recipient, after, sequence)?;
        // Validation above proves this exact subscription exists; no mutation
        // or callback intervenes before the actor-owned cursor commit.
        let cursor = self
            .subscriptions
            .get_mut(recipient)
            .ok_or_else(|| MessageError::forbidden("agent has no delivery subscription"))?;
        cursor.last_sequence = cursor.last_sequence.max(sequence);
        Ok(cursor.clone())
    }

    /// Returns optional unsequenced replay history, not the pending inbox.
    /// Cache misses are omitted from this optional replay view. Use sequenced
    /// receive/fanout for delivery and its exact offer evidence; those paths
    /// stop at an unavailable unread payload instead of skipping it.
    pub fn receive_for(&self, recipient: &AgentId, now_ms: u64) -> Vec<Envelope> {
        let Ok(now_ms) = self.custody_now(now_ms) else {
            return Vec::new();
        };
        self.queue
            .iter()
            .filter(|queued| {
                !expired(queued, now_ms) && !self.acknowledgement_excludes(queued.sequence)
            })
            .filter(|queued| {
                self.registered.get(recipient).is_some_and(|identity| {
                    self.recipient_is_available(&identity.agent_id)
                        && !self.recipient_is_terminal(queued, recipient)
                        && !self.terminal_protects(queued.sequence, recipient)
                        && self.accepted_recipient(queued, recipient)
                        && recipient_matches(identity, &queued.envelope.recipient)
                        && audience_matches(identity, &queued.audience)
                        && !self
                            .ephemeral_retired_obligations
                            .contains(&(recipient.clone(), queued.sequence))
                })
            })
            .filter_map(|queued| {
                queued
                    .envelope
                    .resident()
                    .ok()
                    .map(|value| value.as_ref().clone())
            })
            .collect()
    }

    /// Runs the responses for operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn responses_for(
        &self,
        recipient: &AgentId,
        correlation_id: &str,
        now_ms: u64,
    ) -> Vec<Envelope> {
        self.receive_for(recipient, now_ms)
            .into_iter()
            .filter(|envelope| envelope.correlation_id.as_deref() == Some(correlation_id))
            .collect()
    }

    /// Checks exact acceptance membership and the still-live registration
    /// interval. Mutable selector metadata never grants old delivery rights.
    fn accepted_recipient(&self, queued: &QueuedEnvelope, recipient: &AgentId) -> bool {
        self.native_recipient_is_current(queued, recipient)
            && self
                .registration_floors
                .get(recipient)
                .is_some_and(|floor| {
                    queued.sequence > *floor
                        && queued
                            .recipient_bindings
                            .iter()
                            .any(|(id, accepted_floor)| id == recipient && accepted_floor == floor)
                })
    }

    /// Runs the recipient is available operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn recipient_is_available(&self, agent_id: &AgentId) -> bool {
        self.native_admission_is_available(agent_id)
            && self
                .presence
                .get(agent_id)
                .is_some_and(|presence| presence.status != AgentPresenceStatus::Offline)
    }

    /// Returns the settled allocation high-water, excluding the current
    /// unpublished original so a tail subscription cannot skip its later commit.
    /// Cancelled allocation gaps do not constitute acceptance or delivery.
    fn last_sequence(&self) -> MessageSequence {
        self.admission.as_ref().map_or_else(
            || self.next_sequence.saturating_sub(1),
            |pending| pending.sequence().saturating_sub(1),
        )
    }
}

/// Runs the recipient matches operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn recipient_matches(identity: &SenderIdentity, recipient: &Recipient) -> bool {
    match recipient {
        Recipient::Agent(agent_id) => &identity.agent_id == agent_id,
        Recipient::Pane(pane_id) => identity.pane_id.as_ref() == Some(pane_id),
        Recipient::Window(window_id) => identity.window_id.as_ref() == Some(window_id),
        Recipient::Session => true,
        Recipient::Role(role) => identity.role.as_ref() == Some(role),
        Recipient::Capability(capability) => {
            identity.capabilities.iter().any(|cap| cap == capability)
        }
        Recipient::Group(group) => {
            group == "session" || identity.capabilities.iter().any(|cap| cap == group)
        }
    }
}

/// Resolves a caller-selected scope into the immutable audience recorded for
/// one accepted message.
fn resolve_message_audience(
    sender: &SenderIdentity,
    scope: MessageScope,
) -> Result<ResolvedMessageAudience> {
    match scope {
        MessageScope::Project => sender
            .project_scope
            .clone()
            .map(ResolvedMessageAudience::Project)
            .ok_or_else(|| MessageError::not_found(MMP_UNDELIVERABLE_MESSAGE)),
        MessageScope::Session => Ok(ResolvedMessageAudience::Session),
    }
}

/// Returns whether an available recipient belongs to one accepted audience.
fn audience_matches(identity: &SenderIdentity, audience: &ResolvedMessageAudience) -> bool {
    match audience {
        ResolvedMessageAudience::Project(scope) => identity.project_scope.as_ref() == Some(scope),
        ResolvedMessageAudience::Session => true,
    }
}

/// Builds the deduplicated selectors used by the shared delivery index.
///
/// Keep these selectors equivalent to `recipient_matches`; indexes accelerate
/// matching but must never create a separate interpretation of recipient scope.
fn recipient_selectors(identity: &SenderIdentity) -> Vec<Recipient> {
    let mut selectors = Vec::new();
    let mut seen = HashSet::new();
    push_recipient_selector(
        &mut selectors,
        &mut seen,
        Recipient::Agent(identity.agent_id.clone()),
    );
    push_recipient_selector(&mut selectors, &mut seen, Recipient::Session);
    push_recipient_selector(
        &mut selectors,
        &mut seen,
        Recipient::Group("session".to_string()),
    );
    if let Some(pane_id) = identity.pane_id.as_ref() {
        push_recipient_selector(&mut selectors, &mut seen, Recipient::Pane(pane_id.clone()));
    }
    if let Some(window_id) = identity.window_id.as_ref() {
        push_recipient_selector(
            &mut selectors,
            &mut seen,
            Recipient::Window(window_id.clone()),
        );
    }
    if let Some(role) = identity.role.as_ref() {
        push_recipient_selector(&mut selectors, &mut seen, Recipient::Role(role.clone()));
    }
    for capability in &identity.capabilities {
        push_recipient_selector(
            &mut selectors,
            &mut seen,
            Recipient::Capability(capability.clone()),
        );
        push_recipient_selector(
            &mut selectors,
            &mut seen,
            Recipient::Group(capability.clone()),
        );
    }
    selectors
}

/// Appends a selector once without changing first-occurrence traversal order.
fn push_recipient_selector(
    selectors: &mut Vec<Recipient>,
    seen: &mut HashSet<Recipient>,
    selector: Recipient,
) {
    if seen.insert(selector.clone()) {
        selectors.push(selector);
    }
}

/// Runs the expired operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn expired(queued: &QueuedEnvelope, now_ms: u64) -> bool {
    queued
        .envelope
        .ttl_ms
        .is_some_and(|ttl| queued.accepted_at_ms.saturating_add(ttl) < now_ms)
}

/// Returns true when an envelope cannot remain live long enough to be delivered.
fn expires_before_delivery(envelope: &Envelope) -> bool {
    envelope.ttl_ms == Some(0)
}

/// Checks the fields that must round-trip through a typed snapshot without
/// normalizing any accepted string or extension JSON.
fn validate_envelope_metadata<'a>(
    id: &str,
    time: &str,
    content_type: &str,
    extensions: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<()> {
    if id.is_empty()
        || time.is_empty()
        || content_type.is_empty()
        || extensions.into_iter().any(|(key, value)| {
            key.is_empty() || serde_json::from_str::<serde_json::Value>(value).is_err()
        })
    {
        return Err(MessageError::invalid_args(
            "MMP envelope fields must be valid and non-empty",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    mod acceptance_proof;
    mod acknowledgements;
    mod auxiliary;
    mod delivery_lease;
    mod fresh_retirement;
    mod objectives;
    mod payload_residency;
    mod pending;
    mod pending_limits;
    mod recipient_binding;
    mod sender_restore;
    mod shared_retirement;
    mod terminal_outcomes;

    mod retirement {
        use super::*;

        /// Retiring a runtime-owned child removes every MMP surface that could
        /// otherwise leave a rolled-back or closed child reusable.
        #[test]
        fn retired_agent_identity_is_not_discoverable_or_subscribed() {
            let mut service = MessageService::default();
            let identity = service
                .register_agent_with_objective(
                    None,
                    None,
                    "worker",
                    vec!["subagent".to_string()],
                    Some("Handle peer work"),
                )
                .unwrap();
            service
                .subscribe_from_retained_start(&identity.agent_id)
                .unwrap();

            assert!(service.retire_agent_identity(&identity.agent_id));
            assert!(service.registered_identity(&identity.agent_id).is_none());
            assert!(service.subscription(&identity.agent_id).is_none());
            assert!(service.presence().is_empty());
            assert!(
                service
                    .discover_agents_filtered_session_wide(None, None, None, None, None, &[])
                    .is_empty()
            );
            assert!(!service.retire_agent_identity(&identity.agent_id));
        }

        /// A retired runtime identity must not replay retained session-scoped mail
        /// to a later owner of the same pane-derived opaque id, even after the
        /// message service is restored from a durable snapshot.
        #[test]
        fn retired_identity_delivery_floor_survives_snapshot_restore() {
            let mut service = MessageService::default();
            let sender = service.register_agent(None, None, "agent", Vec::new());
            let sender_agent_id = sender.agent_id.clone();
            let retired = SenderIdentity {
                agent_id: AgentId::opaque("agent-%1").unwrap(),
                project_scope: None,
                pane_id: Some(PaneId::parse('%', "%1").unwrap()),
                window_id: Some(WindowId::parse('@', "@1").unwrap()),
                role: Some("agent".to_string()),
                capabilities: Vec::new(),
                objective: None,
            };
            service.ensure_agent_identity(retired.clone(), 0).unwrap();
            service
                .accept_at_with_scope(
                    &sender.agent_id,
                    Envelope {
                        protocol: MMP_PROTOCOL,
                        id: "retired-session-message".to_string(),
                        message_type: "send".to_string(),
                        time: "runtime:0".to_string(),
                        sender: sender.clone(),
                        recipient: Recipient::Session,
                        correlation_id: None,
                        ttl_ms: None,
                        content_type: "text/plain; charset=utf-8".to_string(),
                        payload: "must not replay".to_string(),
                        extension_fields: Vec::new(),
                    },
                    MessageScope::Session,
                    0,
                )
                .unwrap();
            service
                .accept_at_with_scope(
                    &retired.agent_id,
                    Envelope {
                        protocol: MMP_PROTOCOL,
                        id: "retired-outbound-message".to_string(),
                        message_type: "send".to_string(),
                        time: "runtime:0".to_string(),
                        sender: retired.clone(),
                        recipient: Recipient::Agent(sender.agent_id.clone()),
                        correlation_id: None,
                        ttl_ms: None,
                        content_type: "text/plain; charset=utf-8".to_string(),
                        payload: "must retire with the sender".to_string(),
                        extension_fields: Vec::new(),
                    },
                    MessageScope::Session,
                    0,
                )
                .unwrap();
            assert!(service.retire_agent_identity(&retired.agent_id));

            let snapshot = service.snapshot_state().unwrap();
            assert!(snapshot.accepted_messages.iter().any(|message| {
                message.envelope.id == "retired-outbound-message"
                    && message.envelope.sender.agent_id == retired.agent_id.as_str()
            }));
            let mut forged = snapshot.clone();
            forged.retired_delivery_floors[0].identity.agent_id = "agent-forged".to_string();
            assert!(MessageService::from_snapshot_state(&forged).is_err());

            let mut duplicate_floor = snapshot.clone();
            duplicate_floor
                .retired_delivery_floors
                .push(duplicate_floor.retired_delivery_floors[0].clone());
            assert!(MessageService::from_snapshot_state(&duplicate_floor).is_err());

            let mut active_floor = snapshot.clone();
            active_floor
                .registered_agents
                .push(active_floor.retired_delivery_floors[0].identity.clone());
            assert!(MessageService::from_snapshot_state(&active_floor).is_err());

            let mut out_of_range_floor = snapshot.clone();
            out_of_range_floor.retired_delivery_floors[0].last_sequence =
                out_of_range_floor.next_sequence;
            assert!(MessageService::from_snapshot_state(&out_of_range_floor).is_err());

            let mut lowered_floor = snapshot.clone();
            lowered_floor.retired_delivery_floors[0].last_sequence = 0;
            let mut lowered_restored = MessageService::from_snapshot_state(&lowered_floor).unwrap();
            lowered_restored
                .ensure_agent_identity(retired.clone(), 1)
                .unwrap();
            lowered_restored
                .subscribe_from_retained_start(&retired.agent_id)
                .unwrap();
            assert!(
                lowered_restored
                    .receive_subscribed(&retired.agent_id, 1, usize::MAX)
                    .unwrap()
                    .messages
                    .is_empty()
            );

            let mut legacy_floor = snapshot.clone();
            legacy_floor.schema_version = 2;
            legacy_floor.sender_provenance = None;
            assert!(MessageService::from_snapshot_state(&legacy_floor).is_err());

            let mut restored = MessageService::from_snapshot_state(&snapshot).unwrap();
            restored.ensure_agent_identity(retired.clone(), 1).unwrap();
            restored
                .subscribe_from_retained_start(&retired.agent_id)
                .unwrap();
            assert!(
                restored
                    .receive_subscribed(&retired.agent_id, 1, usize::MAX)
                    .unwrap()
                    .messages
                    .is_empty()
            );

            restored
                .accept_at_with_scope(
                    &sender_agent_id,
                    Envelope {
                        protocol: MMP_PROTOCOL,
                        id: "replacement-session-message".to_string(),
                        message_type: "send".to_string(),
                        time: "runtime:1".to_string(),
                        sender,
                        recipient: Recipient::Session,
                        correlation_id: None,
                        ttl_ms: None,
                        content_type: "text/plain; charset=utf-8".to_string(),
                        payload: "belongs to the replacement".to_string(),
                        extension_fields: Vec::new(),
                    },
                    MessageScope::Session,
                    1,
                )
                .unwrap();
            let messages = restored
                .receive_subscribed(&retired.agent_id, 1, usize::MAX)
                .unwrap()
                .messages;
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].envelope.payload, "belongs to the replacement");
        }
    }

    mod objective_refresh;

    mod objective_snapshot;

    mod identity_reconciliation;

    mod audience {
        use super::*;

        /// Project-default delivery excludes cross-project direct recipients while
        /// an explicit session audience deliberately widens the same selector.
        #[test]
        fn project_audience_isolates_direct_recipients_and_session_scope_widens() {
            let mut service = MessageService::default();
            let alpha = ProjectScopeId::from_canonical_root_bytes(b"/workspace/alpha");
            let beta = ProjectScopeId::from_canonical_root_bytes(b"/workspace/beta");
            let sender = SenderIdentity {
                agent_id: AgentId::opaque("agent-alpha").unwrap(),
                project_scope: Some(alpha),
                pane_id: None,
                window_id: None,
                role: Some("agent".to_string()),
                capabilities: Vec::new(),
                objective: None,
            };
            let target = SenderIdentity {
                agent_id: AgentId::opaque("agent-beta").unwrap(),
                project_scope: Some(beta),
                pane_id: None,
                window_id: None,
                role: Some("agent".to_string()),
                capabilities: Vec::new(),
                objective: None,
            };
            service.ensure_agent_identity(sender.clone(), 0).unwrap();
            service.ensure_agent_identity(target.clone(), 0).unwrap();
            service
                .subscribe_from_retained_start(&target.agent_id)
                .unwrap();
            let envelope = |id: &str| Envelope {
                protocol: MMP_PROTOCOL,
                id: id.to_string(),
                message_type: "send".to_string(),
                time: "runtime:0".to_string(),
                sender: sender.clone(),
                recipient: Recipient::Agent(target.agent_id.clone()),
                correlation_id: None,
                ttl_ms: None,
                content_type: "text/plain; charset=utf-8".to_string(),
                payload: "scope test".to_string(),
                extension_fields: Vec::new(),
            };

            assert_eq!(
                service
                    .accept_at(&sender.agent_id, envelope("project"), 0)
                    .unwrap_err()
                    .message(),
                MMP_UNDELIVERABLE_MESSAGE
            );
            assert!(service.receive_for(&target.agent_id, 0).is_empty());
            service
                .accept_at_with_scope(
                    &sender.agent_id,
                    envelope("session"),
                    MessageScope::Session,
                    0,
                )
                .unwrap();
            assert_eq!(service.receive_for(&target.agent_id, 0).len(), 1);
            assert_eq!(
                service
                    .receive_subscribed(&target.agent_id, 0, 10)
                    .unwrap()
                    .messages
                    .len(),
                1
            );
            assert_eq!(service.fanout_ready(0, 10).len(), 1);
        }

        /// Schema-v2 snapshots preserve private trusted memberships and resolved
        /// delivery audiences without widening restored project traffic.
        #[test]
        fn snapshot_v2_preserves_project_membership_and_resolved_audiences() {
            let mut service = MessageService::default();
            let alpha = ProjectScopeId::from_canonical_root_bytes(b"/workspace/alpha");
            let sender = SenderIdentity {
                agent_id: AgentId::opaque("agent-snapshot-alpha").unwrap(),
                project_scope: Some(alpha.clone()),
                pane_id: None,
                window_id: None,
                role: Some("agent".to_string()),
                capabilities: Vec::new(),
                objective: None,
            };
            let target = SenderIdentity {
                agent_id: AgentId::opaque("agent-snapshot-target").unwrap(),
                project_scope: Some(alpha),
                pane_id: None,
                window_id: None,
                role: Some("agent".to_string()),
                capabilities: Vec::new(),
                objective: None,
            };
            service.ensure_agent_identity(sender.clone(), 0).unwrap();
            service.ensure_agent_identity(target.clone(), 0).unwrap();
            service
                .subscribe_from_retained_start(&target.agent_id)
                .unwrap();
            let envelope = |id: &str| Envelope {
                protocol: MMP_PROTOCOL,
                id: id.to_string(),
                message_type: "send".to_string(),
                time: "runtime:0".to_string(),
                sender: sender.clone(),
                recipient: Recipient::Agent(target.agent_id.clone()),
                correlation_id: None,
                ttl_ms: None,
                content_type: "text/plain; charset=utf-8".to_string(),
                payload: "snapshot audience".to_string(),
                extension_fields: Vec::new(),
            };
            service
                .accept_at(&sender.agent_id, envelope("project"), 0)
                .unwrap();
            service
                .accept_at_with_scope(
                    &sender.agent_id,
                    envelope("session"),
                    MessageScope::Session,
                    0,
                )
                .unwrap();

            let snapshot = service.snapshot_state().unwrap();
            assert_eq!(snapshot.schema_version, 11);
            assert!(
                snapshot
                    .registered_agents
                    .iter()
                    .all(|identity| identity.project_scope.is_some())
            );
            assert!(
                snapshot
                    .retained_messages
                    .iter()
                    .all(|message| message.audience.is_some())
            );
            assert!(
                snapshot
                    .accepted_messages
                    .iter()
                    .all(|message| message.audience.is_some())
            );

            let restored = MessageService::from_snapshot_state(&snapshot).unwrap();
            assert_eq!(restored.snapshot_state().unwrap(), snapshot);
            assert_eq!(restored.receive_for(&target.agent_id, 0).len(), 2);
        }

        /// Schema-v2 snapshots reject missing or inconsistent resolved-audience
        /// metadata instead of widening restored traffic.
        #[test]
        fn snapshot_v2_rejects_missing_and_inconsistent_audience_metadata() {
            let mut service = MessageService::default();
            let project = ProjectScopeId::from_canonical_root_bytes(b"/workspace/snapshot-invalid");
            let sender = SenderIdentity {
                agent_id: AgentId::opaque("agent-snapshot-invalid-sender").unwrap(),
                project_scope: Some(project.clone()),
                pane_id: None,
                window_id: None,
                role: Some("agent".to_string()),
                capabilities: Vec::new(),
                objective: None,
            };
            let target = SenderIdentity {
                agent_id: AgentId::opaque("agent-snapshot-invalid-target").unwrap(),
                project_scope: Some(project),
                pane_id: None,
                window_id: None,
                role: Some("agent".to_string()),
                capabilities: Vec::new(),
                objective: None,
            };
            service.ensure_agent_identity(sender.clone(), 0).unwrap();
            service.ensure_agent_identity(target.clone(), 0).unwrap();
            service
                .subscribe_from_retained_start(&target.agent_id)
                .unwrap();
            service
                .accept_at(
                    &sender.agent_id,
                    Envelope {
                        protocol: MMP_PROTOCOL,
                        id: "snapshot-invalid-audience".to_string(),
                        message_type: "send".to_string(),
                        time: "runtime:0".to_string(),
                        sender: sender.clone(),
                        recipient: Recipient::Agent(target.agent_id),
                        correlation_id: None,
                        ttl_ms: None,
                        content_type: "text/plain; charset=utf-8".to_string(),
                        payload: "snapshot validation".to_string(),
                        extension_fields: Vec::new(),
                    },
                    0,
                )
                .unwrap();

            let snapshot = service.snapshot_state().unwrap();
            let mut missing = snapshot.clone();
            missing.retained_messages[0].audience = None;
            assert!(MessageService::from_snapshot_state(&missing).is_err());

            let mut inconsistent = snapshot;
            inconsistent.accepted_messages[0].audience = Some(MessageAudienceSnapshot {
                kind: "session".to_string(),
                project_scope: None,
            });
            assert!(MessageService::from_snapshot_state(&inconsistent).is_err());

            let mut duplicate = service.snapshot_state().unwrap();
            let mut duplicate_record = duplicate.accepted_messages[0].clone();
            duplicate_record.audience = Some(MessageAudienceSnapshot {
                kind: "session".to_string(),
                project_scope: None,
            });
            duplicate.accepted_messages.push(duplicate_record);
            assert!(MessageService::from_snapshot_state(&duplicate).is_err());

            let mut malformed_scope = service.snapshot_state().unwrap();
            malformed_scope.registered_agents[0].project_scope = Some("not-a-scope-id".to_string());
            assert!(MessageService::from_snapshot_state(&malformed_scope).is_err());

            let valid = service.snapshot_state().unwrap();
            let mut retargeted = valid.clone();
            let replacement_scope = ProjectScopeId::from_canonical_root_bytes(b"/workspace/other")
                .snapshot_value()
                .to_string();
            retargeted.retained_messages[0]
                .audience
                .as_mut()
                .unwrap()
                .project_scope = Some(replacement_scope.clone());
            retargeted.accepted_messages[0]
                .audience
                .as_mut()
                .unwrap()
                .project_scope = Some(replacement_scope);
            assert!(MessageService::from_snapshot_state(&retargeted).is_err());

            let mut unscoped_sender = valid.clone();
            for identity in &mut unscoped_sender.registered_agents {
                identity.project_scope = None;
            }
            for presence in &mut unscoped_sender.presence {
                presence.identity.project_scope = None;
            }
            unscoped_sender.retained_messages[0]
                .envelope
                .sender
                .project_scope = None;
            unscoped_sender.accepted_messages[0]
                .envelope
                .sender
                .project_scope = None;
            assert!(MessageService::from_snapshot_state(&unscoped_sender).is_err());

            let mut duplicate_presence = valid.clone();
            duplicate_presence
                .presence
                .push(duplicate_presence.presence[0].clone());
            assert!(MessageService::from_snapshot_state(&duplicate_presence).is_err());

            let mut missing_presence = valid.clone();
            missing_presence.presence.pop();
            assert!(MessageService::from_snapshot_state(&missing_presence).is_err());

            let mut duplicate_subscription = valid.clone();
            duplicate_subscription
                .subscriptions
                .push(duplicate_subscription.subscriptions[0].clone());
            assert!(MessageService::from_snapshot_state(&duplicate_subscription).is_err());

            let mut unknown_subscription = valid.clone();
            unknown_subscription.subscriptions[0].recipient = "agent-unknown".to_string();
            assert!(MessageService::from_snapshot_state(&unknown_subscription).is_err());

            let mut advanced_cursor = valid.clone();
            advanced_cursor.subscriptions[0].last_sequence = advanced_cursor.next_sequence;
            assert!(MessageService::from_snapshot_state(&advanced_cursor).is_err());

            let mut duplicate_sequence = valid.clone();
            let mut duplicate_retained = duplicate_sequence.retained_messages[0].clone();
            duplicate_retained.envelope.id = "snapshot-invalid-duplicate-sequence".to_string();
            duplicate_sequence
                .retained_messages
                .push(duplicate_retained);
            assert!(MessageService::from_snapshot_state(&duplicate_sequence).is_err());

            let mut orphan_accepted = valid.clone();
            orphan_accepted.retained_messages.clear();
            assert!(MessageService::from_snapshot_state(&orphan_accepted).is_err());

            let mut retained_without_accepted = valid.clone();
            retained_without_accepted.accepted_messages.clear();
            assert!(MessageService::from_snapshot_state(&retained_without_accepted).is_err());

            let mut mismatched_sequence = valid.clone();
            mismatched_sequence.accepted_messages[0].delivery.sequence = 9;
            assert!(MessageService::from_snapshot_state(&mismatched_sequence).is_err());

            let mut mismatched_acceptance_time = valid;
            mismatched_acceptance_time.accepted_messages[0].accepted_at_ms = 9;
            assert!(MessageService::from_snapshot_state(&mismatched_acceptance_time).is_err());
        }

        /// Schema-v1 records lacked resolved audiences, so retained traffic is
        /// discarded rather than being reinterpreted as session or project traffic.
        #[test]
        fn snapshot_v1_discards_audience_less_retained_and_accepted_messages() {
            let mut service = MessageService::default();
            let project = ProjectScopeId::from_canonical_root_bytes(b"/workspace/legacy");
            let sender = SenderIdentity {
                agent_id: AgentId::opaque("agent-legacy-sender").unwrap(),
                project_scope: Some(project.clone()),
                pane_id: None,
                window_id: None,
                role: Some("agent".to_string()),
                capabilities: Vec::new(),
                objective: None,
            };
            let target = SenderIdentity {
                agent_id: AgentId::opaque("agent-legacy-target").unwrap(),
                project_scope: Some(project),
                pane_id: None,
                window_id: None,
                role: Some("agent".to_string()),
                capabilities: Vec::new(),
                objective: None,
            };
            service.ensure_agent_identity(sender.clone(), 0).unwrap();
            service.ensure_agent_identity(target.clone(), 0).unwrap();
            service
                .subscribe_from_retained_start(&target.agent_id)
                .unwrap();
            service
                .accept_at(
                    &sender.agent_id,
                    Envelope {
                        protocol: MMP_PROTOCOL,
                        id: "legacy-message".to_string(),
                        message_type: "send".to_string(),
                        time: "runtime:0".to_string(),
                        sender: sender.clone(),
                        recipient: Recipient::Agent(target.agent_id.clone()),
                        correlation_id: None,
                        ttl_ms: None,
                        content_type: "text/plain; charset=utf-8".to_string(),
                        payload: "must not replay".to_string(),
                        extension_fields: Vec::new(),
                    },
                    0,
                )
                .unwrap();

            let mut legacy = service.snapshot_state().unwrap();
            legacy.schema_version = 1;
            legacy.sender_provenance = None;
            legacy.custody_messages = None;
            legacy.registration_floors = None;
            for identity in &mut legacy.registered_agents {
                identity.project_scope = None;
            }
            for presence in &mut legacy.presence {
                presence.identity.project_scope = None;
            }
            for message in &mut legacy.retained_messages {
                message.audience = None;
                message.recipient_bindings = None;
                message.offered_recipients = None;
                message.terminal_recipients = None;
                message.sender_registered_after_sequence = None;
                message.acknowledged_recipients = None;
                message.envelope.sender.project_scope = None;
            }
            for message in &mut legacy.accepted_messages {
                message.audience = None;
                message.envelope.sender.project_scope = None;
            }
            legacy.retained_messages[0].envelope.message_type = "invalid legacy type".to_string();
            legacy.accepted_messages[0].delivery.status = "invalid legacy status".to_string();

            let restored = MessageService::from_snapshot_state(&legacy).unwrap();
            assert!(restored.receive_for(&target.agent_id, 0).is_empty());
            assert!(
                restored
                    .snapshot_state()
                    .unwrap()
                    .retained_messages
                    .is_empty()
            );
            assert!(
                restored
                    .snapshot_state()
                    .unwrap()
                    .accepted_messages
                    .is_empty()
            );
            assert!(
                restored
                    .registered_identity(&target.agent_id)
                    .is_some_and(|identity| identity.project_scope.is_none())
            );
        }

        /// Scope-less acceptance is always project-scoped: matching membership
        /// succeeds while an unscoped sender fails closed instead of widening.
        #[test]
        fn default_acceptance_requires_sender_project_membership() {
            let mut service = MessageService::default();
            let project = ProjectScopeId::from_canonical_root_bytes(b"/workspace/alpha");
            let sender = SenderIdentity {
                agent_id: AgentId::opaque("agent-alpha-sender").unwrap(),
                project_scope: Some(project.clone()),
                pane_id: None,
                window_id: None,
                role: Some("agent".to_string()),
                capabilities: Vec::new(),
                objective: None,
            };
            let target = SenderIdentity {
                agent_id: AgentId::opaque("agent-alpha-target").unwrap(),
                project_scope: Some(project),
                pane_id: None,
                window_id: None,
                role: Some("agent".to_string()),
                capabilities: Vec::new(),
                objective: None,
            };
            service.ensure_agent_identity(sender.clone(), 0).unwrap();
            service.ensure_agent_identity(target.clone(), 0).unwrap();
            let envelope = |id: &str, sender: SenderIdentity| Envelope {
                protocol: MMP_PROTOCOL,
                id: id.to_string(),
                message_type: "send".to_string(),
                time: "runtime:0".to_string(),
                sender,
                recipient: Recipient::Agent(target.agent_id.clone()),
                correlation_id: None,
                ttl_ms: None,
                content_type: "text/plain; charset=utf-8".to_string(),
                payload: "scope test".to_string(),
                extension_fields: Vec::new(),
            };
            assert!(
                service
                    .accept_at(
                        &sender.agent_id,
                        envelope("same-project", sender.clone()),
                        0
                    )
                    .is_ok()
            );

            let unscoped = service.register_agent(None, None, "agent", Vec::new());
            assert_eq!(
                service
                    .accept(
                        &unscoped.agent_id,
                        envelope("unscoped-accept", unscoped.clone())
                    )
                    .unwrap_err()
                    .message(),
                MMP_UNDELIVERABLE_MESSAGE
            );
            assert_eq!(
                service
                    .accept_at(
                        &unscoped.agent_id,
                        envelope("unscoped-accept-at", unscoped.clone()),
                        0,
                    )
                    .unwrap_err()
                    .message(),
                MMP_UNDELIVERABLE_MESSAGE
            );
            assert_eq!(service.receive_for(&target.agent_id, 0).len(), 1);
        }

        /// Project discovery exposes only the requester and trusted same-project
        /// peers, while an explicit session scope widens that visibility.
        #[test]
        fn requester_scoped_discovery_isolates_projects_and_unscoped_peers() {
            let mut service = MessageService::default();
            let alpha = ProjectScopeId::from_canonical_root_bytes(b"/workspace/alpha");
            let beta = ProjectScopeId::from_canonical_root_bytes(b"/workspace/beta");
            let identity = |agent_id: &str, project_scope: Option<ProjectScopeId>| SenderIdentity {
                agent_id: AgentId::opaque(agent_id).unwrap(),
                project_scope,
                pane_id: None,
                window_id: None,
                role: Some("agent".to_string()),
                capabilities: Vec::new(),
                objective: None,
            };
            let requester = identity("agent-alpha", Some(alpha.clone()));
            let same_project = identity("agent-alpha-peer", Some(alpha));
            let other_project = identity("agent-beta", Some(beta));
            let unscoped = identity("agent-unscoped", None);
            for candidate in [
                requester.clone(),
                same_project.clone(),
                other_project.clone(),
                unscoped.clone(),
            ] {
                service.ensure_agent_identity(candidate, 0).unwrap();
            }

            let project = service.discover_agents_filtered_for_requester(
                &requester.agent_id,
                MessageScope::Project,
                None,
                None,
                None,
                None,
                None,
                &[],
            );
            assert_eq!(
                project
                    .iter()
                    .map(|identity| identity.agent_id.as_str())
                    .collect::<Vec<_>>(),
                vec!["agent-alpha", "agent-alpha-peer"]
            );
            let session = service.discover_agents_filtered_for_requester(
                &requester.agent_id,
                MessageScope::Session,
                None,
                None,
                None,
                None,
                None,
                &[],
            );
            assert_eq!(session.len(), 4);
            let unscoped_project = service.discover_agents_filtered_for_requester(
                &unscoped.agent_id,
                MessageScope::Project,
                None,
                None,
                None,
                None,
                None,
                &[],
            );
            assert_eq!(unscoped_project, vec![unscoped]);
        }

        /// Trusted lifecycle rebinding changes only project membership, retaining
        /// the registered objective, presence status, and delivery subscription.
        #[test]
        fn lifecycle_project_scope_rebind_preserves_identity_delivery_state() {
            let mut service = MessageService::default();
            let identity = service
                .register_agent_with_objective(None, None, "agent", Vec::new(), Some("Keep state"))
                .unwrap();
            service
                .subscribe_from_retained_start(&identity.agent_id)
                .unwrap();
            service
                .update_presence(&identity.agent_id, AgentPresenceStatus::Busy, 42)
                .unwrap();
            let scope = ProjectScopeId::from_canonical_root_bytes(b"/workspace/rebound");

            let rebound = service
                .rebind_agent_project_scope(&identity.agent_id, Some(scope.clone()))
                .unwrap();

            assert_eq!(rebound.project_scope, Some(scope));
            assert_eq!(rebound.objective.as_deref(), Some("Keep state"));
            assert!(service.subscription(&identity.agent_id).is_some());
            assert_eq!(service.presence()[0].status, AgentPresenceStatus::Busy);
            assert_eq!(service.presence()[0].updated_at_ms, 42);
        }
    }
}
