//! Payload-free evidence of one authenticated live acceptance occurrence.
//!
//! Trusted adapters capture this evidence before releasing delivery custody.
//! It freezes the original sender and eligible recipient registration intervals
//! without keeping a second payload mailbox or consulting mutable selectors.
//! The opaque runtime token prevents serialized history, another service, or a
//! restored session from recreating live acceptance authority. Callers own the
//! finite reservation and consumption policy for retained proofs; these read
//! APIs neither allocate subscriptions nor acknowledge or offer any mail.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

/// One selected reverse route, bounded by the caller's live graph.
#[derive(Debug)]
pub(in crate::messaging) struct AcceptanceReplyWatch {
    sequence: MessageSequence,
    sender: (AgentId, MessageSequence),
    recipient: (AgentId, MessageSequence),
    changed: Arc<AtomicBool>,
}

/// Trusted headroom reserved for one fresh tracked acceptance transaction.
/// This is local resource policy, never a model, wire, or snapshot field.
#[derive(Debug, Clone, Copy)]
pub struct MessageAcceptanceReservation {
    /// Total remaining metadata bytes, including future recipient handoffs.
    pub metadata_bytes: usize,
    /// Maximum eligible recipients that fit the caller's remaining count units.
    pub recipients: usize,
    /// Additional pre-reserved metadata per recipient for task/outcome handoff.
    pub handoff_bytes_per_recipient: usize,
}

/// Immutable same-runtime acceptance evidence for trusted local adapters.
///
/// This value is deliberately neither serializable nor caller-constructible.
/// It proves an occurrence and frozen audience, not delivery, answer quality,
/// child-task ownership, or permission to schedule a provider continuation.
#[derive(Debug, Clone)]
pub struct MessageAcceptanceProof {
    /// Identity of the live service that actually accepted the occurrence.
    runtime: Arc<()>,
    /// Original occurrence identity, independent of disposable payload replay.
    message_id: String,
    /// Authenticated sender address and exact original registration interval.
    sender: (AgentId, MessageSequence),
    /// Eligible registrations captured by the original acceptance owner.
    recipients: Vec<(AgentId, MessageSequence)>,
    /// Untrusted correlation text, compared only after sender authentication.
    correlation_id: Option<String>,
    /// Sequence orders occurrences within this one live acceptance owner.
    sequence: MessageSequence,
}

impl MessageAcceptanceProof {
    /// Returns the actual accepted message ID, rather than a provider action ID.
    pub fn message_id(&self) -> &str {
        &self.message_id
    }

    /// Returns the accepted occurrence sequence within this proof's runtime.
    pub fn sequence(&self) -> MessageSequence {
        self.sequence
    }

    /// Iterates only acceptance-time eligible recipient addresses in stable order.
    pub fn recipients(&self) -> impl Iterator<Item = &AgentId> {
        self.recipients.iter().map(|(id, _)| id)
    }

    /// Reports a conservative retained metadata charge, including vector slots,
    /// string capacities and the shared runtime allocation. Payload is absent.
    /// Adapters must reserve this metadata in addition to their own outcome slots.
    pub fn metadata_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(2 * std::mem::size_of::<usize>())
            .saturating_add(self.message_id.capacity())
            .saturating_add(self.sender.0.as_str().len())
            .saturating_add(self.correlation_id.as_ref().map_or(0, String::capacity))
            .saturating_add(
                self.recipients
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(AgentId, MessageSequence)>()),
            )
            .saturating_add(self.recipients.iter().fold(0usize, |bytes, (id, _)| {
                bytes.saturating_add(id.as_str().len())
            }))
    }
}

impl MessageService {
    /// Accepts a fresh occurrence and returns its opaque proof in one transaction.
    /// The trusted adapter supplies already reserved metadata headroom. Capacity
    /// or validation failure changes no acceptance state. Existing message IDs
    /// return Conflict; retries must use the adapter's original tracked receipt,
    /// never retroactively upgrade an ordinary send. This enforces only proof
    /// bytes; adapters must also reserve request, recipient and outcome counts.
    pub fn accept_at_with_scope_and_proof(
        &mut self,
        sender: &AgentId,
        envelope: Envelope,
        scope: MessageScope,
        now_ms: u64,
        metadata_budget: usize,
    ) -> Result<(Delivery, MessageAcceptanceProof)> {
        self.accept_at_with_scope_and_reservation(
            sender,
            envelope,
            scope,
            now_ms,
            MessageAcceptanceReservation {
                metadata_bytes: metadata_budget,
                recipients: usize::MAX,
                handoff_bytes_per_recipient: 0,
            },
        )
    }

    /// Accepts only when both frozen-recipient count and measured metadata plus
    /// future handoff reservations fit before enqueue. Errors leave acceptance
    /// state unchanged; ordinary send budgets remain independent. Callers own
    /// consumption of the reserved request/edge/outcome capacity after success.
    pub fn accept_at_with_scope_and_reservation(
        &mut self,
        sender: &AgentId,
        envelope: Envelope,
        scope: MessageScope,
        now_ms: u64,
        reservation: MessageAcceptanceReservation,
    ) -> Result<(Delivery, MessageAcceptanceProof)> {
        let (delivery, proof) = self.accept_with_optional_proof(
            sender,
            envelope,
            scope,
            now_ms,
            Some(reservation),
            false,
        )?;
        // The selected transaction constructs proof before enqueue and has no
        // successful duplicate path. Absence indicates a programming error.
        let proof = proof.ok_or_else(|| {
            MessageError::invalid_state("tracked acceptance proof was not reserved")
        })?;
        Ok((delivery, proof))
    }

    /// Measures immutable metadata before cloning or accepting a tracked source.
    /// Recipient bindings already obey the lower fanout count/byte ceilings.
    /// The candidate uses next_sequence, which enqueue allocates in this same
    /// exclusive transaction; enqueue failure drops the reservation unchanged.
    pub(super) fn reserve_acceptance_proof(
        &self,
        envelope: &Envelope,
        recipients: &[(AgentId, MessageSequence)],
        budget: MessageAcceptanceReservation,
    ) -> Result<MessageAcceptanceProof> {
        let bytes = std::mem::size_of::<MessageAcceptanceProof>()
            .saturating_add(2 * std::mem::size_of::<usize>())
            .saturating_add(envelope.id.len())
            .saturating_add(envelope.sender.agent_id.as_str().len())
            .saturating_add(envelope.correlation_id.as_ref().map_or(0, String::len))
            .saturating_add(std::mem::size_of_val(recipients))
            .saturating_add(recipients.iter().fold(0usize, |bytes, (id, _)| {
                bytes.saturating_add(id.as_str().len())
            }));
        let handoff = recipients
            .len()
            .checked_mul(budget.handoff_bytes_per_recipient);
        if recipients.len() > budget.recipients
            || handoff
                .and_then(|handoff| bytes.checked_add(handoff))
                .is_none_or(|total| total > budget.metadata_bytes)
        {
            return Err(MessageError::new(
                MessageErrorKind::Capacity,
                "tracked acceptance metadata capacity exceeded",
            ));
        }
        let floor = self
            .registration_floors
            .get(&envelope.sender.agent_id)
            .copied()
            .ok_or_else(|| {
                MessageError::invalid_state("sender registration evidence unavailable")
            })?;
        let proof = MessageAcceptanceProof {
            runtime: self.acceptance_runtime.clone(),
            message_id: envelope.id.clone(),
            sender: (envelope.sender.agent_id.clone(), floor),
            recipients: recipients.to_vec(),
            correlation_id: envelope.correlation_id.clone(),
            sequence: self.next_sequence,
        };
        // Check actual owned capacities too, before enqueue. Admission must not
        // depend on an allocator or a String/Vec clone preserving an estimate.
        if handoff
            .and_then(|handoff| proof.metadata_bytes().checked_add(handoff))
            .is_none_or(|total| total > budget.metadata_bytes)
        {
            return Err(MessageError::new(
                MessageErrorKind::Capacity,
                "tracked acceptance metadata capacity exceeded",
            ));
        }
        Ok(proof)
    }

    /// Captures bounded payload-free evidence while the canonical occurrence is
    /// still pending under its exact original sender. Call before ACK/release.
    /// Foreign, retired, restored-history and unavailable occurrences yield None.
    /// A caller must reserve request metadata before accepting tracked work; this
    /// extraction itself does not create a tracking promise or retain a payload.
    pub fn acceptance_proof(
        &self,
        sender: &AgentId,
        sequence: MessageSequence,
    ) -> Option<MessageAcceptanceProof> {
        let row = self.pending.get(&sequence)?;
        let floor = row.sender_registered_after_sequence?;
        if row.envelope.sender.agent_id != *sender
            || self.registration_floors.get(sender) != Some(&floor)
        {
            return None;
        }
        self.live_acceptance_proof(sequence)
    }

    /// Captures a canonical live occurrence for trusted recipient commit owners,
    /// including a genuine response accepted before its sender retired. This
    /// grants no sender ownership, delivery ACK, or scheduling authority. Restored
    /// history and released sources remain unavailable; no replay scan occurs.
    pub fn live_acceptance_proof(
        &self,
        sequence: MessageSequence,
    ) -> Option<MessageAcceptanceProof> {
        if sequence <= self.acceptance_history_through {
            return None;
        }
        let row = self.pending.get(&sequence)?;
        let sender = &row.envelope.sender.agent_id;
        let floor = row.sender_registered_after_sequence?;
        Some(MessageAcceptanceProof {
            runtime: self.acceptance_runtime.clone(),
            message_id: row.envelope.id.clone(),
            sender: (sender.clone(), floor),
            recipients: row.recipient_bindings.clone(),
            correlation_id: row.envelope.correlation_id.clone(),
            sequence,
        })
    }

    /// Previews bounded eligible addresses for a trusted adapter's synchronous
    /// preaccept ownership/resource validation. This is not acceptance evidence:
    /// no sequence, registration interval capability, offer or ACK is returned.
    /// The final acceptance transaction must still authenticate and freeze them.
    pub fn preview_message_recipients(
        &self,
        envelope: &Envelope,
        scope: MessageScope,
    ) -> Result<Vec<AgentId>> {
        let sender = self
            .registered
            .get(&envelope.sender.agent_id)
            .filter(|sender| *sender == &envelope.sender)
            .ok_or_else(|| MessageError::forbidden("message sender is not authenticated"))?;
        let audience = resolve_message_audience(sender, scope)?;
        Ok(self
            .capture_recipient_bindings(envelope, &audience)?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }

    /// Checks whether a frozen recipient registration is still current.
    /// Offline presence and sparse metadata updates do not end a registration;
    /// retirement, same-ID replacement and a different runtime return false.
    /// This is availability evidence only and reveals no private task state.
    pub fn acceptance_recipient_is_current(
        &self,
        proof: &MessageAcceptanceProof,
        recipient: &AgentId,
    ) -> bool {
        Arc::ptr_eq(&self.acceptance_runtime, &proof.runtime)
            && proof.recipients.iter().any(|(id, floor)| {
                id == recipient && self.registration_floors.get(id) == Some(floor)
            })
    }

    /// Checks the original sender interval, preventing a reused address from
    /// inheriting another registration's outstanding request ownership.
    pub fn acceptance_sender_is_current(&self, proof: &MessageAcceptanceProof) -> bool {
        Arc::ptr_eq(&self.acceptance_runtime, &proof.runtime)
            && self.registration_floors.get(&proof.sender.0) == Some(&proof.sender.1)
    }

    /// Checks bounded live pending custody for a qualifying reverse response.
    /// This only defers lifecycle handoff: it neither offers nor commits mail,
    /// retains another payload, acknowledges input, nor grants scheduling proof.
    /// The predicate must mirror the trusted adapter's canonical reply filter.
    /// Released/ACKed, expired, foreign/restored or replaced intervals return
    /// false. An original sender retiring after acceptance preserves the source.
    pub fn has_pending_acceptance_reply(
        &self,
        request: &MessageAcceptanceProof,
        recipient: &AgentId,
        now_ms: u64,
        qualifies: impl Fn(&Envelope) -> bool,
    ) -> bool {
        self.pending_acceptance_send_matches(request, recipient, now_ms, |row| {
            row.envelope
                .resident()
                .is_ok_and(|envelope| qualifies(&envelope))
        })
    }

    /// Checks for an authenticated pending `send` using acceptance metadata
    /// alone. This can defer a diagnostic before hydration, but cannot prove
    /// canonical delivery, dependency settlement, or authority to wake.
    pub fn has_pending_acceptance_send(
        &self,
        request: &MessageAcceptanceProof,
        recipient: &AgentId,
        now_ms: u64,
    ) -> bool {
        self.pending_acceptance_send_matches(request, recipient, now_ms, |_| true)
    }

    /// Watches a selected request during one bounded, possibly multi-slice
    /// validation. Publication signals only an authenticated reverse send;
    /// the caller still checks pending custody when installing the watch.
    pub fn watch_acceptance_reply(
        &mut self,
        request: &MessageAcceptanceProof,
        recipient: &AgentId,
        changed: &Arc<AtomicBool>,
    ) -> bool {
        const MAX_WATCHED_REQUESTS: usize = 4096;
        if !self.acceptance_sender_is_current(request)
            || !self.acceptance_recipient_is_current(request, recipient)
            || self.acceptance_reply_watch.len() >= MAX_WATCHED_REQUESTS
            || self
                .acceptance_reply_watch
                .contains_key(request.message_id())
        {
            return false;
        }
        let Some(recipient) = request.recipients.iter().find(|(id, _)| id == recipient) else {
            return false;
        };
        self.acceptance_reply_watch.insert(
            request.message_id.clone(),
            AcceptanceReplyWatch {
                sequence: request.sequence,
                sender: request.sender.clone(),
                recipient: recipient.clone(),
                changed: changed.clone(),
            },
        );
        true
    }

    /// Releases the single local validation's observations; no message custody
    /// or request outcome is affected.
    pub fn clear_acceptance_reply_watch(&mut self) {
        self.acceptance_reply_watch.clear();
    }

    /// Signals actual publication, never reservation or duplicate adoption.
    pub(super) fn observe_watched_acceptance_reply(&self, row: &QueuedEnvelope) {
        if row.envelope.message_type == "send"
            && let Some(id) = row.envelope.correlation_id.as_deref()
            && let Some(watch) = self.acceptance_reply_watch.get(id)
            && row.sequence > watch.sequence
            && row.envelope.sender.agent_id == watch.recipient.0
            && row.sender_registered_after_sequence == Some(watch.recipient.1)
            && row.recipient_bindings.contains(&watch.sender)
        {
            watch.changed.store(true, Ordering::Relaxed);
        }
    }

    fn pending_acceptance_send_matches(
        &self,
        request: &MessageAcceptanceProof,
        recipient: &AgentId,
        now_ms: u64,
        qualifies: impl Fn(&QueuedEnvelope) -> bool,
    ) -> bool {
        if !self.acceptance_sender_is_current(request) {
            return false;
        }
        let Some(cursor) = self.subscriptions.get(&request.sender.0) else {
            return false;
        };
        self.pending
            .range((
                std::ops::Bound::Excluded(
                    request
                        .sequence
                        .max(cursor.last_sequence)
                        .max(self.acceptance_history_through),
                ),
                std::ops::Bound::Unbounded,
            ))
            .any(|(_, row)| {
                let Some(floor) = row.sender_registered_after_sequence else {
                    return false;
                };
                row.envelope.message_type == "send"
                    && !expired(row, now_ms)
                    && !self.recipient_is_terminal(row, &request.sender.0)
                    && !self.terminal_protects(row.sequence, &request.sender.0)
                    && self.reply_acceptance_fields_match(
                        request,
                        recipient,
                        row.sequence,
                        (&row.envelope.sender.agent_id, floor),
                        &row.recipient_bindings,
                        row.envelope.correlation_id.as_deref(),
                    )
                    && qualifies(row)
            })
    }

    /// Authenticates one later reverse occurrence against a frozen request.
    /// The reply must originate in the selected recipient's original interval,
    /// target the original sender's interval, and correlate to the accepted ID.
    /// No current discovery, payload text or guessed task identity participates.
    /// Later retirement does not erase a genuinely captured earlier response;
    /// product owners separately gate current requester/conversation liveness.
    pub fn acceptance_reply_matches(
        &self,
        request: &MessageAcceptanceProof,
        recipient: &AgentId,
        reply: &MessageAcceptanceProof,
    ) -> bool {
        Arc::ptr_eq(&self.acceptance_runtime, &reply.runtime)
            && self.reply_acceptance_fields_match(
                request,
                recipient,
                reply.sequence,
                (&reply.sender.0, reply.sender.1),
                &reply.recipients,
                reply.correlation_id.as_deref(),
            )
    }

    /// Compares real accepted sequence, correlation and both frozen intervals.
    /// Callers separately establish live-source custody or opaque reply proof.
    fn reply_acceptance_fields_match(
        &self,
        request: &MessageAcceptanceProof,
        recipient: &AgentId,
        sequence: MessageSequence,
        sender: (&AgentId, MessageSequence),
        recipients: &[(AgentId, MessageSequence)],
        correlation: Option<&str>,
    ) -> bool {
        Arc::ptr_eq(&self.acceptance_runtime, &request.runtime)
            && sequence > request.sequence
            && correlation == Some(request.message_id.as_str())
            && sender.0 == recipient
            && request
                .recipients
                .iter()
                .any(|(id, floor)| id == sender.0 && *floor == sender.1)
            && recipients.contains(&request.sender)
    }
}
