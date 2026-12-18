//! Unpublished occurrence reservations and trusted storage completion proofs.
//!
//! One reservation belongs to the existing message owner, not another mailbox.
//! It reserves the original sequence, frozen audience/bindings and current
//! finite memory limits without exposing acceptance or delivery. Existing mail
//! can still drain while an owned blocking worker uses a linear write input.
//! Only the trusted synchronous storage port qualifies completion; serialized
//! records and caller error text never constitute publication capabilities.
//!
//! A joined ambiguous result retains the same input for reconciliation. A
//! definitive refusal releases only that exact reservation. Successful adoption
//! publishes once, including after sender/recipient retirement; it never rechecks
//! mutable selectors to replace the original audience. The product must still
//! implement actual disk policy, worker/join ownership and every ingress gate.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

mod record;
pub(super) use record::source_digest_with_envelope;
mod record_decode;
mod record_reader;
pub use record_decode::{
    MessageAcceptanceDecodeLimits, MessageAcceptanceEnvelope, MessageAcceptanceMetadata,
    MessageAcceptanceMetadataEvidence, MessageAcceptanceSource, decode_message_acceptance,
    decode_message_acceptance_metadata, decode_message_acceptance_metadata_evidence,
};
pub use record_reader::MessagePayloadFingerprint;
/// Computes immutable source integrity on the owned ACK worker, not the actor.
pub(super) fn acknowledgement_source_digest(
    row: &QueuedEnvelope,
) -> std::result::Result<[u8; 32], serde_json::Error> {
    record::source_digest(row)
}

/// Conservative logical headroom for actor attempt escrow and shared controls.
const RECEIPT_TRACKING_BYTES: usize = 256;

/// Conservative logical charge for the compact key, receipt and tree overhead.
pub(super) const RECEIPT_BYTES: usize = 384;

pub(super) fn receipt_key(id: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(id.as_bytes()).into()
}

/// Live, root-local evidence with no source pin or delivery authority.
#[derive(Debug)]
pub(super) struct Receipt {
    registration: uuid::Uuid,
    request: [u8; 32],
    sequence: u64,
    recipients: usize,
    expires: Option<u64>,
    pub(super) expired: bool,
}

/// Live identity of one trusted storage root, never serialized or wire-owned.
/// Each default creates a new allocation; clones name the same original root.
/// Equality compares allocations, so matching labels or reopened stores cannot
/// upgrade another root's cached receipt without actual reconciliation.
#[derive(Clone, Default)]
pub struct MessageStorageScope {
    /// Root allocation remains alive while any qualified cached receipt refers to it.
    identity: Arc<()>,
}

impl PartialEq for MessageStorageScope {
    /// Requires the actual original allocation, not equal unit values or labels.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }
}
impl Eq for MessageStorageScope {}
impl fmt::Debug for MessageStorageScope {
    /// Hides allocation addresses and supplies no persisted authority label.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MessageStorageScope")
            .finish_non_exhaustive()
    }
}

/// Same-runtime, payload-free identity retained by receipts and tickets.
#[derive(Debug)]
struct AdmissionIdentity {
    /// Original service allocation, never reconstructed from snapshot text.
    owner: Arc<()>,
    /// Original future receipt, inaccessible until actor publication succeeds.
    delivery: Delivery,
    /// Optional already-budgeted request evidence, not a scheduling permission.
    proof: Option<Arc<MessageAcceptanceProof>>,
    /// Monotonic actor publication fact; a late duplicate cannot reinsert mail.
    published: AtomicBool,
}

/// Unpublished state in the single message ledger, including its resource charge.
#[derive(Debug)]
pub(in crate::messaging) struct PendingMessageAdmission {
    /// Shared immutable canonical candidate; no delivery index references it yet.
    row: Arc<QueuedEnvelope>,
    /// Exact original allocation, independent of IDs or mutable registration.
    identity: Arc<AdmissionIdentity>,
    /// One issued write attempt. An ambiguous result cannot free this charge.
    attempt: Option<Arc<()>>,
    /// Original issuing root; generic/memory qualification cannot provide it.
    storage_scope: Option<MessageStorageScope>,
    /// Original sender retirement observed during the pending write, if any.
    sender_retired_fresh: Option<bool>,
    receipt: Option<Receipt>,
}

impl PendingMessageAdmission {
    /// Borrows the canonical unpublished source for internal resource accounting.
    pub(super) fn source(&self) -> &QueuedEnvelope {
        &self.row
    }

    /// Returns the original payload reservation without exposing source bytes.
    pub(super) fn payload_bytes(&self) -> usize {
        self.row.envelope.payload_bytes
    }

    /// Supplies the reserved high-water without exposing a future acceptance.
    pub(super) fn sequence(&self) -> MessageSequence {
        self.row.sequence
    }
}

/// Payload-free capability for one unpublished original occurrence.
#[derive(Clone)]
pub struct MessageAcceptanceTicket {
    /// Private live allocation, not caller-constructible or serializable.
    identity: Arc<AdmissionIdentity>,
}

/// Linear worker input for an issued original write. It cannot be cloned.
pub struct MessageAcceptanceWrite {
    /// Exact original allocation shared with the actor's retained reservation.
    identity: Arc<AdmissionIdentity>,
    /// Attempt-local projection, never part of the serialized source or receipt.
    settlement_slots: usize,
    /// Exact issued attempt, preventing late refusals from releasing another one.
    attempt: Arc<()>,
    /// Shared immutable bytes; serialization borrows them without payload copies.
    row: Arc<QueuedEnvelope>,
    /// Original allocation pinned for the complete owned write attempt.
    envelope: Arc<Envelope>,
}

/// Payload-free actor escrow for one issued attempt and its actual join owner.
#[derive(Clone)]
pub struct MessageAcceptanceAttempt {
    /// Original service/reservation identity, never inferred from public IDs.
    identity: Arc<AdmissionIdentity>,
    /// Exact worker attempt whose termination must be observed before recovery.
    attempt: Arc<()>,
}

/// Trusted nonblocking observation of the exact owned worker's termination.
/// A timeout, dropped observer, generic error or matching message ID is not join
/// evidence. The implementation checks its actual retained worker handle and
/// original attempt; it must not wait, perform I/O or call actor/provider code.
pub trait MessageAcceptanceJoin {
    /// Qualifies an already-observed join, without claiming the write was unsent.
    fn qualify_joined(&mut self, attempt: &MessageAcceptanceAttempt) -> Result<()>;
}

/// Exact positive result of the trusted store boundary, without payload custody.
pub struct MessageAcceptanceCommit {
    /// Fingerprint computed on the worker from the exact original source.
    source_digest: [u8; 32],
    /// Positive fact remains attributable after ordinary replay/history evicts.
    identity: Arc<AdmissionIdentity>,
    /// Original joined attempt, not another write with matching public IDs.
    attempt: Arc<()>,
}

/// Joined storage refusal proving this exact attempt committed no acceptance.
pub struct MessageAcceptanceRejected {
    /// Original allocation; no payload is held outside the actor reservation.
    identity: Arc<AdmissionIdentity>,
    /// Exact completed write attempt to be released by the original actor.
    attempt: Arc<()>,
    /// Typed diagnostic, not the source of commit-certainty authority.
    error: MessageError,
}

/// Joined ambiguous write retaining its original linear reconciliation input.
pub struct MessageAcceptanceUncertain {
    /// Same immutable occurrence and attempt, never a newly generated send.
    write: MessageAcceptanceWrite,
    /// Diagnostic only; callers cannot infer absence from this error category.
    error: MessageError,
}

/// Storage disposition, assigned by a trusted adapter rather than error text.
#[derive(Debug)]
pub enum MessageAcceptanceStoreError {
    /// Exact reconciliation proves the original did not commit.
    NotCommitted(MessageError),
    /// Acceptance may have committed; reconcile the same original occurrence.
    Unknown(MessageError),
}

/// Outcome after the synchronous owned storage operation has returned.
#[derive(Debug)]
pub enum MessageAcceptanceWriteOutcome {
    /// Original canonical bytes and receipt have durably committed.
    Committed(MessageAcceptanceCommit),
    /// The original is provably unaccepted and can be released by its owner.
    NotCommitted(MessageAcceptanceRejected),
    /// Retain ownership and reconcile; never fabricate nonexecution.
    Unknown(MessageAcceptanceUncertain),
}

/// Trusted product storage boundary, never implemented by model or wire data.
///
/// The adapter must bind the original store/source, finish owned synchronous I/O
/// before returning, and report success only for an exact idempotent canonical
/// commit. Lost replies reconcile current postimages, not just a saved label.
/// `NotCommitted` requires actual absence/rollback evidence; uncertain I/O is
/// `Unknown`. Implementations must not call the actor or provider. Product
/// offloading, storage/resource limits and backoff remain caller obligations.
pub trait MessageAcceptanceStore {
    /// Commits or reconciles this immutable original before reporting success.
    fn commit(
        &mut self,
        record: &MessageAcceptanceWrite,
    ) -> std::result::Result<(), MessageAcceptanceStoreError>;
}

/// Redacts payloads and avoids displaying an unpublished future receipt as success.
macro_rules! admission_debug {
    ($kind:ty, $($field:ident).+) => {
        impl fmt::Debug for $kind {
            /// Formats only the occurrence identity, never payload or future success.
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                let identity: &AdmissionIdentity = &self.$($field).+;
                formatter.debug_struct(stringify!($kind))
                    .field("message_id", &identity.delivery.message_id)
                    .field("sequence", &identity.delivery.sequence)
                    .finish_non_exhaustive()
            }
        }
    };
}
admission_debug!(MessageAcceptanceTicket, identity);
admission_debug!(MessageAcceptanceWrite, identity);
admission_debug!(MessageAcceptanceCommit, identity);
admission_debug!(MessageAcceptanceAttempt, identity);
admission_debug!(MessageAcceptanceRejected, identity);
admission_debug!(MessageAcceptanceUncertain, write.identity);

impl MessageAcceptanceTicket {
    /// Compares original reservation allocations before a deferred cancellation.
    pub(crate) fn same_reservation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }
    /// Checks the private original allocation before a request owner adopts a fact.
    pub(crate) fn matches_commit(&self, commit: &MessageAcceptanceCommit) -> bool {
        Arc::ptr_eq(&self.identity, &commit.identity)
    }
    /// Checks the private original allocation before releasing request headroom.
    pub(crate) fn matches_rejected(&self, rejected: &MessageAcceptanceRejected) -> bool {
        Arc::ptr_eq(&self.identity, &rejected.identity)
    }
    /// Returns frozen obligation count for caller reservation accounting only.
    pub(crate) fn recipient_count(&self) -> usize {
        self.identity.delivery.queued_recipients
    }
    /// Returns the reserved occurrence sequence, not an acceptance assertion.
    pub fn sequence(&self) -> MessageSequence {
        self.identity.delivery.sequence
    }
    /// Reports reserved proof ownership without exposing a live acceptance proof.
    /// Product request-aware roots use this to require paired owner validation.
    pub fn has_reserved_proof(&self) -> bool {
        self.identity.proof.is_some()
    }

    /// Reports retained receipt/proof metadata for caller-owned pool accounting.
    /// The canonical payload remains charged to the message service, not this ticket.
    pub fn metadata_bytes(&self) -> usize {
        std::mem::size_of::<AdmissionIdentity>()
            + RECEIPT_TRACKING_BYTES
            + 2 * std::mem::size_of::<usize>()
            + self.identity.delivery.message_id.capacity()
            + self.identity.proof.as_ref().map_or(0, |proof| {
                proof.metadata_bytes() + 2 * std::mem::size_of::<usize>()
            })
    }
}

impl MessageAcceptanceAttempt {
    /// Compares nonserializable original allocations, not public source labels.
    pub fn same_attempt(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity) && Arc::ptr_eq(&self.attempt, &other.attempt)
    }
    /// Returns the original occurrence, not a join or acceptance assertion.
    pub fn sequence(&self) -> MessageSequence {
        self.identity.delivery.sequence
    }
}

impl MessageAcceptanceWrite {
    /// Frozen recipient slots of all pending occurrences plus this candidate.
    /// Fully released rows leave this charge on the next issuance. Partial
    /// fanout retains the whole charge, including after cold reconstruction.
    pub fn settlement_slots(&self) -> usize {
        self.settlement_slots
    }

    /// Descriptive immutable clock domain; this is not a clock capability.
    pub fn custody_clock_domain(&self) -> Option<[u8; 16]> {
        self.row.custody_clock
    }

    /// Retains the exact payload-free attempt before an owned worker takes input.
    /// This copies allocation evidence, not a write or publication capability.
    pub fn attempt(&self) -> MessageAcceptanceAttempt {
        MessageAcceptanceAttempt {
            identity: self.identity.clone(),
            attempt: self.attempt.clone(),
        }
    }
    /// Runs this linear original through the trusted port. Completion drops the
    /// worker's payload reference except on ambiguity, when it remains pinned.
    pub fn persist(self, store: &mut impl MessageAcceptanceStore) -> MessageAcceptanceWriteOutcome {
        let source_digest = match record::source_digest_with_envelope(&self.row, &self.envelope) {
            Ok(digest) => digest,
            Err(error) => {
                return MessageAcceptanceWriteOutcome::Unknown(MessageAcceptanceUncertain {
                    write: self,
                    error: MessageError::invalid_state(format!(
                        "MMP source fingerprint unavailable: {error}"
                    )),
                });
            }
        };
        match store.commit(&self) {
            Ok(()) => MessageAcceptanceWriteOutcome::Committed(MessageAcceptanceCommit {
                source_digest,
                identity: self.identity,
                attempt: self.attempt,
            }),
            Err(MessageAcceptanceStoreError::NotCommitted(error)) => {
                MessageAcceptanceWriteOutcome::NotCommitted(MessageAcceptanceRejected {
                    identity: self.identity,
                    attempt: self.attempt,
                    error,
                })
            }
            Err(MessageAcceptanceStoreError::Unknown(error)) => {
                MessageAcceptanceWriteOutcome::Unknown(MessageAcceptanceUncertain {
                    write: self,
                    error,
                })
            }
        }
    }

    /// Returns original borrowed input for trusted streaming/storage adapters.
    /// This data grants no publication or reconnect capability.
    pub fn envelope(&self) -> &Envelope {
        &self.envelope
    }

    /// Returns the originally reserved occurrence sequence.
    pub fn sequence(&self) -> MessageSequence {
        self.row.sequence
    }
}

impl MessageAcceptanceRejected {
    /// Returns the storage diagnostic after a qualified noncommit result.
    pub fn error(&self) -> &MessageError {
        &self.error
    }
}

impl MessageAcceptanceUncertain {
    /// Returns the error without pretending it proves the original was unsent.
    pub fn error(&self) -> &MessageError {
        &self.error
    }
}

impl MessageService {
    /// Returns only an exact live storage-qualified duplicate under the current
    /// authenticated sender/audience. Memory-only or snapshot-restored receipts
    /// cannot qualify durable success. This does no I/O, offers or fresh admission;
    /// a live compact receipt outlasts replay and body retirement.
    pub fn storage_qualified_duplicate(
        &mut self,
        sender: &AgentId,
        envelope: &Envelope,
        storage_scope: &MessageStorageScope,
        scope: MessageScope,
        now_ms: u64,
    ) -> Result<Option<Delivery>> {
        let now_ms = self.custody_now(now_ms)?;
        validate_protocol(envelope.protocol)?;
        validate_message_type(&envelope.message_type)?;
        let identity = self
            .registered
            .get(sender)
            .filter(|_| !self.lease_registrations.contains(sender))
            .ok_or_else(|| MessageError::forbidden("unregistered agent connection"))?;
        if &envelope.sender != identity {
            return Err(MessageError::forbidden(
                "message sender does not match authenticated agent connection",
            ));
        }
        self.require_native_continuity_ready()?;
        let audience = resolve_message_audience(identity, scope)?;
        if self
            .accepted_messages
            .get(&envelope.id)
            .is_some_and(|accepted| !self.native_sender_is_current(&accepted.source))
        {
            return Err(MessageError::forbidden(
                "MMP receipt native sender binding changed",
            ));
        }
        let key = receipt_key(&envelope.id);
        if let Some(policy) = &self.storage_custody {
            if policy.recovered_ids.binary_search(&key).is_ok() {
                return Err(MessageError::conflict(MMP_DUPLICATE_MESSAGE_ID_MESSAGE));
            }
            if let Some(Some(receipt)) = policy.receipts.get(&key)
                && !self
                    .registration_tokens
                    .get(sender)
                    .is_some_and(|live| live.native_namespace == receipt.registration)
            {
                return Err(MessageError::conflict(MMP_DUPLICATE_MESSAGE_ID_MESSAGE));
            }
        }
        let Some(accepted) = self.accepted_messages.get_mut(&envelope.id) else {
            let Some(policy) = &self.storage_custody else {
                return Ok(None);
            };
            let Some(entry) = policy.receipts.get(&key) else {
                return Ok(None);
            };
            let Some(receipt) = entry else {
                return Err(MessageError::conflict(MMP_DUPLICATE_MESSAGE_ID_MESSAGE));
            };
            if &policy.scope != storage_scope
                || receipt.request
                    != record::request_digest(
                        envelope,
                        &audience,
                        self.registration_tokens
                            .get(sender)
                            .ok_or_else(admission_changed)?,
                        self.current_native_owner(sender),
                    )?
            {
                return Err(MessageError::conflict(MMP_DUPLICATE_MESSAGE_ID_MESSAGE));
            }
            let expired = receipt.expired || receipt.expires.is_some_and(|end| end < now_ms);
            let delivery = Delivery {
                accepted: true,
                message_id: envelope.id.clone(),
                sequence: receipt.sequence,
                queued_recipients: receipt.recipients,
                status: if expired {
                    DeliveryStatus::Expired
                } else {
                    DeliveryStatus::Accepted
                },
            };
            if expired
                && let Some(Some(receipt)) = self
                    .storage_custody
                    .as_mut()
                    .and_then(|p| p.receipts.get_mut(&key))
            {
                receipt.expired = true;
            }
            return Ok(Some(delivery));
        };
        if accepted.source.audience != audience {
            return Err(MessageError::conflict(MMP_DUPLICATE_MESSAGE_ID_MESSAGE));
        }
        if accepted.storage_scope.as_ref() != Some(storage_scope) {
            return Err(MessageError::conflict(
                "MMP receipt lacks live storage qualification",
            ));
        }
        // A lost reply can be retried after the cache releases the body. Use
        // the same immutable record and root-bound digest as a payload load,
        // without displacing another message or taking a second storage turn.
        let source = &accepted.source;
        let matches = if let Some(original) = source.envelope.try_resident()? {
            original.as_ref() == envelope
        } else {
            source.envelope.payload_bytes == envelope.payload.len()
                && record::source_digest_with_envelope(source, envelope)
                    .map_err(|_| MessageError::invalid_state("MMP retry fingerprint unavailable"))?
                    == source.envelope.storage_digest(storage_scope)?
        };
        if !matches {
            return Err(MessageError::conflict(MMP_DUPLICATE_MESSAGE_ID_MESSAGE));
        }
        if expired(&accepted.source, now_ms) {
            accepted.delivery.status = DeliveryStatus::Expired;
        }
        Ok(Some(accepted.delivery.clone()))
    }

    /// Reports a retained unpublished original for trusted scheduler admission.
    /// This is neither an acceptance assertion nor permission to cancel I/O.
    pub fn has_unpublished_acceptance(&self) -> bool {
        self.admission.is_some()
    }

    /// Freezes a fresh original without accepting, offering or delivering it.
    ///
    /// One unpublished reservation fits the existing pending payload/count,
    /// recipient and metadata limits. A successful reservation may discard
    /// already-settled optional replay to honor those budgets, never pending
    /// delivery. The sequence is reserved monotonically even after cancellation.
    /// `receipt_budget` covers the external payload-free ticket/fact; optional
    /// proof capacity is supplied independently. Failure changes no state.
    pub fn prepare_acceptance(
        &mut self,
        sender: &AgentId,
        envelope: Envelope,
        scope: MessageScope,
        now_ms: u64,
        receipt_budget: usize,
        proof_budget: Option<MessageAcceptanceReservation>,
    ) -> Result<MessageAcceptanceTicket> {
        self.prepare_with_lane(
            sender,
            envelope,
            scope,
            now_ms,
            (receipt_budget, proof_budget),
            false,
        )
    }

    /// Untracked reverse dependency selected by the trusted native wait owner.
    /// This does not issue a write or bypass normal authorization or quotas.
    pub fn prepare_dependency_reply(
        &mut self,
        sender: &AgentId,
        envelope: Envelope,
        scope: MessageScope,
        now_ms: u64,
        receipt_budget: usize,
    ) -> Result<MessageAcceptanceTicket> {
        self.prepare_with_lane(
            sender,
            envelope,
            scope,
            now_ms,
            (receipt_budget, None),
            true,
        )
    }

    fn prepare_with_lane(
        &mut self,
        sender: &AgentId,
        envelope: Envelope,
        scope: MessageScope,
        now_ms: u64,
        (receipt_budget, proof_budget): (usize, Option<MessageAcceptanceReservation>),
        dependency: bool,
    ) -> Result<MessageAcceptanceTicket> {
        let now_ms = self.custody_now(now_ms)?;
        validate_protocol(envelope.protocol)?;
        validate_message_type(&envelope.message_type)?;
        let identity = self
            .registered
            .get(sender)
            .filter(|_| !self.lease_registrations.contains(sender))
            .ok_or_else(|| MessageError::forbidden("unregistered agent connection"))?;
        if &envelope.sender != identity {
            return Err(MessageError::forbidden(
                "message sender does not match authenticated agent connection",
            ));
        }
        validate_sender_identity(&envelope.sender)?;
        self.require_native_continuity_ready()?;
        if super::auxiliary::envelope_bytes(&envelope) > self.custody_limits().auxiliary_bytes {
            return Err(admission_capacity());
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
        let sender_floor = self
            .registration_floors
            .get(sender)
            .copied()
            .ok_or_else(|| {
                MessageError::invalid_state("MMP admission sender interval unavailable")
            })?;
        let audience = resolve_message_audience(identity, scope)?;
        if self.admission.is_some() {
            return Err(admission_capacity());
        }
        if self.accepted_messages.contains_key(&envelope.id)
            || self.storage_custody.as_ref().is_some_and(|policy| {
                let key = receipt_key(&envelope.id);
                policy.receipts.contains_key(&key)
                    || policy.recovered_ids.binary_search(&key).is_ok()
            })
        {
            return Err(MessageError::conflict(
                "prepared acceptance requires a fresh occurrence",
            ));
        }
        if envelope.payload.len() > self.retention_bytes {
            return Err(MessageError::invalid_args(MMP_PAYLOAD_TOO_LARGE_MESSAGE));
        }
        if expires_before_delivery(&envelope) {
            return Err(MessageError::invalid_state(MMP_EXPIRED_MESSAGE));
        }
        let next = self
            .next_sequence
            .checked_add(1)
            .ok_or_else(|| MessageError::invalid_state("message sequence number exhausted"))?;
        let bindings = self.capture_recipient_bindings(&envelope, &audience)?;
        if bindings.is_empty() {
            return Err(MessageError::new(
                MessageErrorKind::NotFound,
                MMP_UNDELIVERABLE_MESSAGE,
            ));
        }
        self.reserve_pending_delivery(&bindings, envelope.payload.len(), dependency)?;
        self.reserve_pending_recipient_bindings(&bindings)?;
        let native_bindings = self.capture_native_bindings(&envelope, &bindings)?;
        let registration_bindings = self.capture_registration_bindings(&envelope, &bindings)?;
        let attribution_bytes = if self.custody_clock_domain().is_some() {
            super::storage_policy::CLOCK_METADATA_BYTES
        } else {
            0usize
        }
        .saturating_add(
            native_bindings
                .as_ref()
                .map_or(0, |owners| owners.metadata_bytes()),
        )
        .saturating_add(
            registration_bindings
                .as_ref()
                .map_or(0, |owners| owners.metadata_bytes()),
        );
        // Recheck the actual combined attribution after source-only end intents
        // have been retained. The earlier borrowed preflight protects copying;
        // this check prevents a future capture change from bypassing admission.
        self.reserve_storage_metadata(&envelope, &bindings, attribution_bytes)?;
        if registration_bindings.is_some()
            && super::storage_policy::message_metadata_bytes(
                super::auxiliary::envelope_bytes(&envelope),
                &bindings,
            )
            .saturating_add(attribution_bytes)
                > 512 * 1024
        {
            return Err(admission_capacity());
        }

        let metadata = self.pending.values().fold(
            super::auxiliary::envelope_bytes(&envelope),
            |bytes, row| {
                bytes.saturating_add(super::auxiliary::retained_envelope_bytes(&row.envelope))
            },
        );
        if metadata > self.custody_limits().auxiliary_bytes
            || bindings.iter().any(|(id, _)| {
                super::auxiliary::outcome_bytes(&envelope.id, id.as_str())
                    > super::auxiliary::OUTCOME_BYTES
            })
        {
            return Err(admission_capacity());
        }
        let receipt_bytes = std::mem::size_of::<AdmissionIdentity>()
            .saturating_add(RECEIPT_TRACKING_BYTES)
            .saturating_add(2 * std::mem::size_of::<usize>())
            .saturating_add(envelope.id.len());
        if receipt_bytes > receipt_budget {
            return Err(admission_capacity());
        }
        let proof = proof_budget
            .map(|budget| self.reserve_acceptance_proof(&envelope, &bindings, budget))
            .transpose()?
            .map(Arc::new);
        let future = Delivery {
            accepted: true,
            message_id: envelope.id.clone(),
            sequence: self.next_sequence,
            queued_recipients: bindings.len(),
            status: DeliveryStatus::Accepted,
        };
        let actual_receipt_bytes = std::mem::size_of::<AdmissionIdentity>()
            .saturating_add(RECEIPT_TRACKING_BYTES)
            .saturating_add(2 * std::mem::size_of::<usize>())
            .saturating_add(future.message_id.capacity())
            .saturating_add(if proof.is_some() {
                2 * std::mem::size_of::<usize>()
            } else {
                0
            });
        if actual_receipt_bytes > receipt_budget {
            return Err(admission_capacity());
        }
        let allocation = Arc::new(AdmissionIdentity {
            owner: self.acceptance_runtime.clone(),
            delivery: future,
            proof,
            published: AtomicBool::new(false),
        });
        let receipt = if self.storage_custody.is_some() {
            Some(Receipt {
                registration: self
                    .registration_tokens
                    .get(sender)
                    .ok_or_else(admission_changed)?
                    .native_namespace,
                request: record::request_digest(
                    &envelope,
                    &audience,
                    self.registration_tokens
                        .get(sender)
                        .ok_or_else(admission_changed)?,
                    self.current_native_owner(sender),
                )?,
                sequence: self.next_sequence,
                recipients: bindings.len(),
                expires: envelope.ttl_ms.map(|ttl| now_ms.saturating_add(ttl)),
                expired: false,
            })
        } else {
            None
        };
        let reservation = self.reserve_storage_payload(
            self.next_sequence,
            envelope.payload.len(),
            super::storage_policy::message_metadata_bytes(
                super::auxiliary::envelope_bytes(&envelope),
                &bindings,
            )
            .saturating_add(attribution_bytes),
            None,
        )?;
        let envelope = Arc::new(envelope);
        if let Some(reservation) = &reservation {
            reservation.bind(&envelope)?;
        }
        let row = Arc::new(QueuedEnvelope {
            custody_clock: self.custody_clock_domain(),
            native_bindings,
            registration_bindings,
            sequence: self.next_sequence,
            envelope: RetainedEnvelope::new(envelope),
            audience,
            offered_at_ms: std::sync::Mutex::new(vec![None; bindings.len()]),
            acknowledged: std::sync::Mutex::new(vec![false; bindings.len()]),
            terminal: std::sync::Mutex::new(vec![None; bindings.len()]),
            native_input_protection: super::native_input::protection_slots(bindings.len()),
            sender_registered_after_sequence: Some(sender_floor),
            horizon_observed_at_ms: std::sync::Mutex::new(None),
            ack_expiry_observed_at_ms: std::sync::Mutex::new(None),
            recipient_bindings: bindings,
            accepted_at_ms: now_ms,
        });
        self.record_storage_source_lifetime(&row)?;
        self.discard_settled_admission_replay();
        self.next_sequence = next;
        self.admission = Some(PendingMessageAdmission {
            row,
            receipt,
            identity: allocation.clone(),
            attempt: None,
            storage_scope: None,
            sender_retired_fresh: None,
        });
        Ok(MessageAcceptanceTicket {
            identity: allocation,
        })
    }

    /// Issues one linear write input while retaining the actor's full charge.
    /// The caller owns the worker/join until a qualified outcome returns.
    pub fn begin_acceptance_write(
        &mut self,
        ticket: &MessageAcceptanceTicket,
    ) -> Result<MessageAcceptanceWrite> {
        self.issue_acceptance_write(ticket, None)
    }

    /// Issues the same original under its trusted live root allocation. Only
    /// actual adoption can attach this scope to a cached receipt; retries retain
    /// it and snapshot restore never recreates it from serialized data.
    pub fn begin_storage_acceptance_write(
        &mut self,
        ticket: &MessageAcceptanceTicket,
        storage_scope: &MessageStorageScope,
    ) -> Result<MessageAcceptanceWrite> {
        self.issue_acceptance_write(ticket, Some(storage_scope))
    }

    /// A guarded ACK can release older custody between attempts. Recompute
    /// from the bounded live ledger, not the replay queue or a stale ticket.
    fn settlement_slots(&self, identity: &AdmissionIdentity) -> usize {
        self.pending_settlement_slots()
            .saturating_add(identity.delivery.queued_recipients)
    }

    /// Includes every frozen slot until the final recipient releases its row.
    pub(super) fn pending_settlement_slots(&self) -> usize {
        self.pending.values().fold(0usize, |slots, row| {
            slots.saturating_add(row.recipient_bindings.len())
        })
    }

    /// Shares issuance validation; an already-issued original cannot change root.
    fn issue_acceptance_write(
        &mut self,
        ticket: &MessageAcceptanceTicket,
        storage_scope: Option<&MessageStorageScope>,
    ) -> Result<MessageAcceptanceWrite> {
        self.require_storage_scope(storage_scope)?;
        self.require_admission_owner(&ticket.identity)?;
        let settlement_slots = self.settlement_slots(&ticket.identity);
        let pending = self.admission.as_mut().ok_or_else(admission_changed)?;
        if !Arc::ptr_eq(&pending.identity, &ticket.identity) || pending.attempt.is_some() {
            return Err(admission_changed());
        }
        // Pin bytes before changing issuance state: an unavailable source must
        // leave the original reservation/attempt available for recovery.
        let envelope = pending.row.envelope.resident()?;
        let attempt = Arc::new(());
        pending.attempt = Some(attempt.clone());
        pending.storage_scope = storage_scope.cloned();
        Ok(MessageAcceptanceWrite {
            settlement_slots,
            identity: pending.identity.clone(),
            attempt,
            row: pending.row.clone(),
            envelope,
        })
    }

    /// Retains payload-free actor escrow before handing a write to its worker.
    /// This is not a second write capability or proof that the worker joined.
    pub fn acceptance_write_attempt(
        &self,
        ticket: &MessageAcceptanceTicket,
    ) -> Result<MessageAcceptanceAttempt> {
        self.require_admission_owner(&ticket.identity)?;
        let pending = self.admission.as_ref().ok_or_else(admission_changed)?;
        if !Arc::ptr_eq(&pending.identity, &ticket.identity) {
            return Err(admission_changed());
        }
        let attempt = pending.attempt.as_ref().ok_or_else(admission_changed)?;
        Ok(MessageAcceptanceAttempt {
            identity: pending.identity.clone(),
            attempt: attempt.clone(),
        })
    }

    /// Validates the exact current attempt without consuming its retained input.
    /// Product roots use this before transferring an uncertain result on retry;
    /// foreign/stale callers cannot destroy original input by failed adoption.
    pub fn validate_acceptance_attempt(&self, attempt: &MessageAcceptanceAttempt) -> Result<()> {
        self.require_admission_attempt(&attempt.identity, &attempt.attempt)
    }

    /// Authorizes one new reconciliation attempt from a joined uncertain result.
    /// Consuming the old linear input and replacing its nonce prevent a stale
    /// join observation from qualifying this later attempt. Original bytes,
    /// occurrence, proof and resource charges remain unchanged.
    pub fn retry_acceptance_write(
        &mut self,
        unknown: MessageAcceptanceUncertain,
    ) -> Result<MessageAcceptanceWrite> {
        self.require_admission_attempt(&unknown.write.identity, &unknown.write.attempt)?;
        let settlement_slots = self.settlement_slots(&unknown.write.identity);
        let pending = self.admission.as_mut().ok_or_else(admission_changed)?;
        // Pin bytes before changing issuance state: an unavailable source must
        // leave the original reservation/attempt available for recovery.
        let envelope = pending.row.envelope.resident()?;
        let attempt = Arc::new(());
        pending.attempt = Some(attempt.clone());
        Ok(MessageAcceptanceWrite {
            settlement_slots,
            identity: pending.identity.clone(),
            attempt,
            row: pending.row.clone(),
            envelope,
        })
    }

    /// Reconciles a lost worker result only after its exact join is qualified.
    /// A fresh attempt retains the same original bytes/sequence and budget.
    /// Join alone never proves noncommit, so cancellation remains prohibited.
    pub fn recover_joined_acceptance_write(
        &mut self,
        previous: &MessageAcceptanceAttempt,
        joined: &mut impl MessageAcceptanceJoin,
    ) -> Result<MessageAcceptanceWrite> {
        self.require_admission_attempt(&previous.identity, &previous.attempt)?;
        joined.qualify_joined(previous)?;
        let settlement_slots = self.settlement_slots(&previous.identity);
        let pending = self.admission.as_mut().ok_or_else(admission_changed)?;
        // Pin bytes before changing issuance state: an unavailable source must
        // leave the original reservation/attempt available for recovery.
        let envelope = pending.row.envelope.resident()?;
        let attempt = Arc::new(());
        pending.attempt = Some(attempt.clone());
        Ok(MessageAcceptanceWrite {
            settlement_slots,
            identity: pending.identity.clone(),
            attempt,
            row: pending.row.clone(),
            envelope,
        })
    }

    /// Adopts an exact committed original once. Duplicate proof returns only the
    /// original fact, even after ACK/replay eviction; it never reinserts bytes.
    /// Retirement/current selectors cannot rewrite already committed recipients.
    /// A stale-owner error after storage does not mean unaccepted: the product
    /// must retain the committed fact for its original owner, never replay effects.
    pub fn publish_acceptance(
        &mut self,
        commit: &MessageAcceptanceCommit,
    ) -> Result<(Delivery, Option<Arc<MessageAcceptanceProof>>)> {
        self.require_admission_owner(&commit.identity)?;
        if commit.identity.published.load(Ordering::Acquire) {
            return Ok((
                commit.identity.delivery.clone(),
                commit.identity.proof.clone(),
            ));
        }
        self.require_admission_attempt(&commit.identity, &commit.attempt)?;
        let pending = self.admission.as_ref().ok_or_else(admission_changed)?;
        if let Some(scope) = &pending.storage_scope {
            pending
                .row
                .envelope
                .bind_storage(scope, commit.source_digest)?;
        }
        let pending = self.admission.take().ok_or_else(admission_changed)?;
        let row = pending.row;
        if let Some(policy) = &mut self.storage_custody {
            policy.history_charge =
                policy
                    .history_charge
                    .saturating_add(super::storage_policy::history_charge(
                        row.recipient_bindings.len(),
                    ));
            let receipt = pending
                .receipt
                .filter(|_| pending.storage_scope.as_ref() == Some(&policy.scope));
            policy
                .receipts
                .insert(receipt_key(&row.envelope.id), receipt);
        }
        self.install_accepted_row(row.clone());
        self.retain_admission_sender(&row, pending.sender_retired_fresh);
        self.accepted_messages.insert(
            row.envelope.id.clone(),
            AcceptedMessage {
                storage_scope: pending.storage_scope,
                source: row.clone(),
                delivery: commit.identity.delivery.clone(),
            },
        );
        self.prune_accepted_messages_to_retained_queue();
        commit.identity.published.store(true, Ordering::Release);
        Ok((
            commit.identity.delivery.clone(),
            commit.identity.proof.clone(),
        ))
    }

    /// Cancels only a never-issued original. Issued/unknown work stays charged
    /// until its actual joined commit or qualified noncommit result is adopted.
    pub fn cancel_acceptance(&mut self, ticket: &MessageAcceptanceTicket) -> Result<()> {
        self.require_admission_owner(&ticket.identity)?;
        let pending = self.admission.as_ref().ok_or_else(admission_changed)?;
        if !Arc::ptr_eq(&pending.identity, &ticket.identity) || pending.attempt.is_some() {
            return Err(admission_changed());
        }
        self.admission.take();
        Ok(())
    }

    /// Releases only the exact joined refusal, without classifying generic I/O
    /// errors as absence. The refusal contains no external payload reference.
    pub fn release_rejected_acceptance(
        &mut self,
        rejected: &MessageAcceptanceRejected,
    ) -> Result<()> {
        self.require_admission_attempt(&rejected.identity, &rejected.attempt)?;
        self.admission.take();
        Ok(())
    }

    /// Checks same-runtime allocation before consulting mutable public IDs.
    fn require_admission_owner(&self, identity: &AdmissionIdentity) -> Result<()> {
        if Arc::ptr_eq(&self.acceptance_runtime, &identity.owner) {
            Ok(())
        } else {
            Err(admission_changed())
        }
    }

    /// Matches one joined attempt to the retained original reservation.
    fn require_admission_attempt(
        &self,
        identity: &Arc<AdmissionIdentity>,
        attempt: &Arc<()>,
    ) -> Result<()> {
        self.require_admission_owner(identity)?;
        let pending = self.admission.as_ref().ok_or_else(admission_changed)?;
        if Arc::ptr_eq(&pending.identity, identity)
            && pending
                .attempt
                .as_ref()
                .is_some_and(|actual| Arc::ptr_eq(actual, attempt))
        {
            Ok(())
        } else {
            Err(admission_changed())
        }
    }

    /// Disposes only settled optional history after every new budget fits.
    fn discard_settled_admission_replay(&mut self) {
        let mut removed = Vec::new();
        self.queue.retain(|row| {
            if self.pending.contains_key(&row.sequence) {
                true
            } else {
                removed.push(row.clone());
                false
            }
        });
        for row in removed {
            self.remove_queue_indexes(&row);
        }
        self.queued_bytes = self
            .queue
            .iter()
            .map(|row| row.envelope.payload_bytes)
            .sum();
        self.prune_accepted_messages_to_retained_queue();
        self.prune_retired_delivery_floors();
    }

    /// Records retirement only for the originally captured sender interval.
    pub(super) fn mark_admission_sender_retired(
        &mut self,
        sender: &AgentId,
        fresh: bool,
        original_floor: Option<MessageSequence>,
    ) {
        if let Some(pending) = self.admission.as_mut()
            && pending.row.envelope.sender.agent_id == *sender
            && pending.row.sender_registered_after_sequence == original_floor
        {
            pending.sender_retired_fresh = Some(fresh);
        }
    }

    /// Reinstates only real committed sender provenance if its original owner
    /// retired during I/O. This never recreates a registration or subscription.
    fn retain_admission_sender(&mut self, row: &Arc<QueuedEnvelope>, retired: Option<bool>) {
        let sender = &row.envelope.sender;
        if self.registered.contains_key(&sender.agent_id) {
            return;
        }
        let Some(fresh) = retired else { return };
        if let Some(floor) = self.retired_delivery_floors.get_mut(&sender.agent_id) {
            if fresh
                && let Some(versions) = floor.fresh_sender_versions.as_mut()
                && same_immutable_sender(&floor.identity, sender)
            {
                if !versions.contains(sender) {
                    versions.push(sender.clone());
                }
                floor.last_sequence = floor.last_sequence.max(row.sequence);
            }
        } else {
            self.retired_delivery_floors.insert(
                sender.agent_id.clone(),
                RetiredDeliveryFloor {
                    identity: sender.clone(),
                    last_sequence: row.sequence,
                    fresh_sender_versions: fresh.then(|| vec![sender.clone()]),
                },
            );
        }
    }
}

/// Reports bounded temporary admission pressure without an accepted effect.
fn admission_capacity() -> MessageError {
    MessageError::new(
        MessageErrorKind::Capacity,
        "MMP unpublished admission capacity; message not accepted",
    )
}
/// Reports stale/foreign allocations without exposing another owner's data.
fn admission_changed() -> MessageError {
    MessageError::conflict("MMP unpublished admission allocation changed or remains issued")
}

#[cfg(test)]
mod tests;
