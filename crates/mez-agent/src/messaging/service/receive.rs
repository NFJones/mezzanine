//! Indexed live receive selection over canonical retained envelopes.
//!
//! Queue indexes are projections, not separate delivery authority. Selection
//! preserves occurrence order, TTL, audience and aggregate work budgets without
//! advancing a recipient cursor.

use super::*;

/// One selected batch and its bounded fanout work accounting.
#[derive(Debug)]
pub(super) struct IndexedReceiveSelection {
    pub(super) batch: DeliveryBatch,
    pub(super) sequence_lookups: u64,
    pub(super) payload_bytes: usize,
    /// First eligible occurrence whose existing bytes cannot be acquired.
    pub(super) unavailable: Option<MessageError>,
    /// Exact first missing occurrence, without a delivery/acceptance capability.
    pub(super) missing_sequence: Option<MessageSequence>,
}

/// Selection-only filters; native exclusions borrow already-validated proof
/// and never change delivery authority or the aggregate work budget.
#[derive(Default, Clone, Copy)]
pub(super) struct ReceiveSelectionFilter<'a> {
    /// Recovery projection must not acquire sources beyond its requested end.
    pub(super) through_sequence: Option<MessageSequence>,
    /// Historical reconstruction may inspect already acknowledged rows.
    pub(super) include_committed: bool,
    /// Live native fanout skips canonically committed input awaiting its cursor.
    pub(super) native_commits: Option<&'a HashSet<(AgentId, MessageSequence)>>,
    /// A socket receive must not extend the cumulative ACK range past an
    /// earlier offer that has expired but has not reached a terminal state.
    pub(super) hold_expired_offers: bool,
}

impl MessageService {
    /// Selects live deliveries after an authenticated recipient cursor.
    pub fn receive_after(
        &self,
        cursor: &DeliveryCursor,
        now_ms: u64,
        limit: usize,
    ) -> Result<DeliveryBatch> {
        self.receive_after_with_filter(cursor, now_ms, limit, ReceiveSelectionFilter::default())
    }

    /// Selects the explicit transport response without extending ACK authority
    /// across a previously offered occurrence awaiting expiry settlement.
    pub(in crate::messaging) fn receive_transport_subscribed(
        &self,
        recipient: &AgentId,
        now_ms: u64,
        limit: usize,
    ) -> Result<DeliveryBatch> {
        let cursor = self
            .subscriptions
            .get(recipient)
            .ok_or_else(|| MessageError::forbidden("agent has no delivery subscription"))?;
        self.receive_after_with_filter(
            cursor,
            now_ms,
            limit,
            ReceiveSelectionFilter {
                hold_expired_offers: true,
                ..Default::default()
            },
        )
    }

    fn receive_after_with_filter(
        &self,
        cursor: &DeliveryCursor,
        now_ms: u64,
        limit: usize,
        filter: ReceiveSelectionFilter<'_>,
    ) -> Result<DeliveryBatch> {
        let now_ms = self.custody_now(now_ms)?;
        let identity = self.registered.get(&cursor.recipient).ok_or_else(|| {
            MessageError::forbidden("delivery cursor recipient is not registered")
        })?;
        if !self.recipient_is_available(&identity.agent_id) {
            return Ok(DeliveryBatch {
                cursor: cursor.clone(),
                messages: Vec::new(),
            });
        }
        let selection =
            self.receive_after_indexed(cursor, identity, now_ms, limit, usize::MAX, filter);
        if selection.batch.messages.is_empty()
            && let Some(error) = selection.unavailable
        {
            let waiting = match (self.storage_custody.as_ref(), selection.missing_sequence) {
                (Some(policy), Some(sequence)) => {
                    let row = self
                        .queued_by_sequence
                        .get(&sequence)
                        .ok_or_else(|| error.clone())?;
                    row.envelope.storage_digest(&policy.scope)?;
                    row.envelope.awaiting_payload()?
                }
                _ => false,
            };
            if !waiting {
                return Err(error);
            }
        }
        let batch = selection.batch;
        self.record_delivery_offers(&batch, now_ms)?;
        Ok(batch)
    }

    /// Observes whether this exact recipient's first eligible occurrence needs
    /// bytes. It never offers mail or crosses a resident uncommitted prefix.
    pub fn payload_needed_for(
        &self,
        recipient: &AgentId,
        now_ms: u64,
    ) -> Result<Option<MessageSequence>> {
        let now_ms = self.custody_now(now_ms)?;
        let Some(policy) = &self.storage_custody else {
            return Ok(None);
        };
        let cursor = self
            .subscriptions
            .get(recipient)
            .ok_or_else(|| MessageError::forbidden("agent has no delivery subscription"))?;
        let identity = self
            .registered
            .get(recipient)
            .ok_or_else(|| MessageError::forbidden("delivery recipient is not registered"))?;
        if !self.recipient_is_available(recipient) {
            return Ok(None);
        }
        let selection = self.receive_after_indexed(
            cursor,
            identity,
            now_ms,
            1,
            policy.limits.cache_payload_bytes,
            ReceiveSelectionFilter::default(),
        );
        if let Some(sequence) = selection.missing_sequence {
            let row = self
                .queued_by_sequence
                .get(&sequence)
                .ok_or_else(|| MessageError::invalid_state("MMP cold source is unavailable"))?;
            row.envelope.storage_digest(&policy.scope)?;
            if row.envelope.awaiting_payload()? {
                return Ok(Some(sequence));
            }
        }
        Ok(None)
    }

    /// Merges selector indexes in occurrence order under message and byte limits.
    pub(super) fn receive_after_indexed(
        &self,
        cursor: &DeliveryCursor,
        identity: &SenderIdentity,
        now_ms: u64,
        limit: usize,
        max_payload_bytes: usize,
        filter: ReceiveSelectionFilter<'_>,
    ) -> IndexedReceiveSelection {
        if !self.native_delivery_is_available(&identity.agent_id) {
            return IndexedReceiveSelection {
                batch: DeliveryBatch {
                    cursor: cursor.clone(),
                    messages: Vec::new(),
                },
                sequence_lookups: 0,
                payload_bytes: 0,
                unavailable: None,
                missing_sequence: None,
            };
        }
        let selectors = recipient_selectors(identity);
        let mut next_by_selector = std::collections::BinaryHeap::new();
        for (index, selector) in selectors.iter().enumerate() {
            if let Some(sequence) = self
                .queued_by_recipient
                .get(selector)
                .and_then(|sequences| {
                    sequences
                        .range((
                            std::ops::Bound::Excluded(cursor.last_sequence),
                            std::ops::Bound::Unbounded,
                        ))
                        .next()
                        .copied()
                })
            {
                next_by_selector.push(std::cmp::Reverse((sequence, index)));
            }
        }

        let mut messages = Vec::new();
        let mut sequence_lookups = 0u64;
        let mut payload_bytes = 0usize;
        let mut unavailable = None;
        let mut missing_sequence = None;
        while messages.len() < limit {
            let Some(std::cmp::Reverse((sequence, selector_index))) = next_by_selector.pop() else {
                break;
            };
            if filter
                .through_sequence
                .is_some_and(|through| sequence > through)
            {
                break;
            }
            sequence_lookups = sequence_lookups.saturating_add(1);
            let Some(queued) = self.queued_by_sequence.get(&sequence) else {
                continue;
            };
            let ephemeral_retired = self
                .ephemeral_retired_obligations
                .contains(&(identity.agent_id.clone(), queued.sequence));
            if filter.hold_expired_offers
                && !ephemeral_retired
                && expired(queued, now_ms)
                && self.accepted_recipient(queued, &identity.agent_id)
                && !self.recipient_is_terminal(queued, &identity.agent_id)
                && !self.recipient_has_committed(queued, &identity.agent_id)
            {
                match super::offers::offered_at(queued, &identity.agent_id) {
                    Ok(Some(_)) => break,
                    Ok(None) => {}
                    Err(error) => {
                        unavailable = Some(error);
                        break;
                    }
                }
            }
            let message_bytes = queued.envelope.payload_bytes;
            if !expired(queued, now_ms)
                && !self.acknowledgement_excludes(queued.sequence)
                && !self.recipient_is_terminal(queued, &identity.agent_id)
                && !self.terminal_protects(queued.sequence, &identity.agent_id)
                && !filter.native_commits.is_some_and(|excluded| {
                    excluded.contains(&(identity.agent_id.clone(), queued.sequence))
                })
                && audience_matches(identity, &queued.audience)
                && self.accepted_recipient(queued, &identity.agent_id)
                && !ephemeral_retired
                && (filter.include_committed
                    || !self.recipient_has_committed(queued, &identity.agent_id))
            {
                if payload_bytes.saturating_add(message_bytes) > max_payload_bytes {
                    break;
                }
                let envelope = match queued.envelope.resident() {
                    Ok(envelope) => envelope,
                    Err(error) => {
                        unavailable = Some(error);
                        missing_sequence = Some(sequence);
                        break;
                    }
                };
                payload_bytes = payload_bytes.saturating_add(message_bytes);
                messages.push(SequencedEnvelope { sequence, envelope });
            }
            if let Some(next_sequence) = self
                .queued_by_recipient
                .get(&selectors[selector_index])
                .and_then(|sequences| {
                    sequences
                        .range((
                            std::ops::Bound::Excluded(sequence),
                            std::ops::Bound::Unbounded,
                        ))
                        .next()
                        .copied()
                })
            {
                next_by_selector.push(std::cmp::Reverse((next_sequence, selector_index)));
            }
        }

        IndexedReceiveSelection {
            batch: DeliveryBatch {
                cursor: cursor.clone(),
                messages,
            },
            sequence_lookups,
            payload_bytes,
            unavailable,
            missing_sequence,
        }
    }
}
