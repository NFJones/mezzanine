//! Admission policy over the existing semantic receipts. No payload queue,
//! scheduler permit, or delivery authority lives in the rotation state.
use super::*;

#[derive(Default)]
pub(in crate::runtime::agent::completion) struct AdmissionRotation {
    burst: u8,
    after: [Option<AgentId>; 2],
}

impl MessageCompletionReceipt {
    /// Frozen audience vectors use lexical ID order, including fanout.
    fn shares_channel(&self, other: &Self) -> bool {
        self.registration.agent_id() == other.registration.agent_id()
            && self.recipients.iter().any(|a| {
                other
                    .recipients
                    .binary_search_by(|b| b.agent_id().as_str().cmp(a.agent_id().as_str()))
                    .is_ok()
            })
    }
}

impl AdmissionRotation {
    /// Pick the next distinct destination in cyclic order. Sequence breaks
    /// ties within a destination. Observing readiness never burns a turn.
    pub(super) fn select(
        &self,
        sources: &mut [&MessageCompletionReceipt],
        live: impl Fn(&MessageCompletionReceipt) -> bool,
    ) {
        if sources.len() < 2 {
            return;
        }
        let want_reply = self.burst < 3;
        let selected = sources
            .iter()
            .enumerate()
            .min_by_key(|(_, r)| {
                let dependency = live(r);
                let id = r
                    .recipients
                    .first()
                    .map(|t| t.agent_id().as_str())
                    .unwrap_or("");
                let wrapped = self.after[usize::from(dependency)]
                    .as_ref()
                    .is_some_and(|a| id <= a.as_str());
                (dependency != want_reply, wrapped, id, r.sequence)
            })
            .map(|(index, _)| index);
        if let Some(index) = selected {
            sources[..=index].rotate_right(1);
        }
    }

    pub(super) fn yield_destination(&mut self, dependency: bool, destination: Option<AgentId>) {
        self.after[usize::from(dependency)] = destination;
    }

    pub(super) fn accepted(&mut self, dependency: bool, destination: Option<AgentId>) {
        self.burst = if dependency {
            self.burst.saturating_add(1).min(3)
        } else {
            0
        };
        self.yield_destination(dependency, destination);
    }
}

impl RuntimeSessionService {
    /// Defer only receive in the closed-cycle fixture. No synthetic release,
    /// acknowledgement, provider task or wake is injected by the barrier.
    #[cfg(test)]
    pub(crate) fn defer_receive_until_pressured_for_tests(
        &mut self,
        count: usize,
    ) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.agent.completion_settlements.pressure_barrier = Some((count, released.clone()));
        released
    }

    #[cfg(test)]
    pub(in crate::runtime::agent) fn pressure_barrier_closed(&mut self) -> bool {
        let state = &mut self.agent.completion_settlements;
        let Some((count, released)) = &state.pressure_barrier else {
            return false;
        };
        if state
            .messages
            .values()
            .filter(|r| r.phase == Phase::Queued && r.pressure.is_some())
            .count()
            < *count
        {
            return true;
        }
        released.store(true, std::sync::atomic::Ordering::SeqCst);
        state.pressure_barrier = None;
        false
    }

    /// Once a sender parks, subsequent arrivals participate in selection
    /// rather than seizing a just-released slot in the inline path.
    pub(in crate::runtime::agent) fn has_queued_native_sends(&self) -> bool {
        self.agent
            .completion_settlements
            .messages
            .values()
            .any(|r| r.phase == Phase::Queued)
    }

    /// Charge only the transition into pressure wait. Already authorized
    /// siblings and bridge work remain subject to the shared source ceiling.
    pub(super) fn pressure_wait_fits(&self, candidate: &MessageCompletionReceipt) -> bool {
        if candidate.pressure.is_some() {
            return true;
        }
        let state = &self.agent.completion_settlements;
        let reserve = if self.source_unblocks_wait(candidate)
            || self.turn_has_spent_pressure_decision(&candidate.turn.turn_id)
        {
            0
        } else {
            RESERVED_POSITIONS
        };
        let reserved_payload = if reserve == 0 {
            0
        } else {
            RESERVED_PAYLOAD_BYTES
        };
        let reserved_metadata = if reserve == 0 {
            0
        } else {
            RESERVED_METADATA_BYTES
        };
        let mut count = 0;
        let payload = candidate.payload_bytes;
        let bytes = candidate.text_bytes;
        let (body, meta) = state
            .messages
            .values()
            .filter(|r| r.phase == Phase::Queued && r.pressure.is_some())
            .fold((payload, bytes.saturating_sub(payload)), |(p, m), r| {
                count += 1;
                (
                    p.saturating_add(r.payload_bytes),
                    m.saturating_add(r.text_bytes.saturating_sub(r.payload_bytes)),
                )
            });
        count < MAX_SOURCES - reserve
            && body <= MAX_DEFERRED_PAYLOAD_BYTES - reserved_payload
            && meta <= MAX_DEFERRED_METADATA_BYTES - reserved_metadata
    }

    /// Account for all staged sources, including non-head siblings.
    #[cfg(test)]
    pub(crate) fn staged_message_count_for_tests(&self) -> usize {
        self.agent
            .completion_settlements
            .messages
            .values()
            .filter(|r| r.phase == Phase::Queued)
            .count()
    }

    /// Channel heads depend on original order, not mutable budget retry order.
    /// A pressure waiter also holds its own turn's unrelated staged siblings.
    pub(super) fn blocked_by_original_send(&self, receipt: &MessageCompletionReceipt) -> bool {
        self.agent
            .completion_settlements
            .messages
            .values()
            .any(|earlier| {
                matches!(
                    earlier.phase,
                    Phase::Queued | Phase::Prepared | Phase::Issued
                ) && earlier.original_order != receipt.original_order
                    && ((earlier.pressure.is_some()
                        && earlier.turn.turn_id == receipt.turn.turn_id)
                        || (earlier.original_order < receipt.original_order
                            && earlier.shares_channel(receipt)))
            })
    }

    /// A spent recovery timer does not let a stale original pin its charge.
    pub(super) fn pressure_binding_changed(&self, r: &MessageCompletionReceipt) -> bool {
        !self
            .message_service()
            .sender_registration_is_current(&r.registration)
            || !self.request_parent_anchor_is_current(&r.turn, &r.parent_anchor)
            || self
                .agent_shell_store()
                .get(&r.turn.pane_id)
                .is_none_or(|s| {
                    s.session_id != r.turn.conversation_id
                        || s.native_message_incarnation != r.sender_epoch
                })
            || r.recipients
                .iter()
                .zip(&r.native_recipients)
                .any(|(token, expected)| {
                    !self.message_service().sender_registration_is_current(token)
                        || self.native_send_target(token.agent_id())
                            != expected.as_ref().map(|(id, epoch)| (id.as_str(), epoch))
                })
    }

    /// Only an unissued pressure waiter has an independent recovery wake.
    pub(crate) fn next_pressure_check(
        &self,
    ) -> Option<(std::time::Instant, RuntimeMessageActionSource)> {
        if self.message_restore_pending()
            || self.agent.completion_settlements.message_storage_stopping
        {
            return None;
        }
        self.agent
            .completion_settlements
            .messages
            .values()
            .filter_map(|r| Some((r.pressure.as_ref()?.deadline?, r)))
            .filter(|(_, r)| self.stored_message_dispatch_candidate(r))
            .min_by_key(|(at, r)| (*at, r.original_order))
            .map(|(at, r)| (at, r.source.clone()))
    }
}
