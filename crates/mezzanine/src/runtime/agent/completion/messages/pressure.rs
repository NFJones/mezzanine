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
            .filter(|(index, r)| {
                !sources[..*index]
                    .iter()
                    .any(|earlier| earlier.shares_channel(r))
            })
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

    pub(super) fn accepted(&mut self, dependency: bool, destination: Option<AgentId>) {
        self.burst = if dependency {
            self.burst.saturating_add(1).min(3)
        } else {
            0
        };
        self.after[usize::from(dependency)] = destination;
    }
}

impl RuntimeSessionService {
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
        let reserve = if self.source_unblocks_wait(candidate) {
            0
        } else {
            2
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
            && body <= 4 * 1024 * 1024 - reserve * 16 * 1024
            && meta <= 1024 * 1024 - reserve * 4096
    }

    /// One pressure waiter per turn. Later semantic siblings remain owned
    /// by their original group and may not leapfrog the blocked occurrence.
    pub(super) fn earlier_pressured_send(&self, receipt: &MessageCompletionReceipt) -> bool {
        self.agent
            .completion_settlements
            .messages
            .values()
            .any(|earlier| {
                earlier.phase == Phase::Queued
                    && earlier.pressure.is_some()
                    && earlier.original_order != receipt.original_order
                    && (earlier.turn.turn_id == receipt.turn.turn_id
                        || (earlier.original_order < receipt.original_order
                            && earlier.shares_channel(receipt)))
            })
    }
}
