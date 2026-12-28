//! Local same-turn recovery for cycles of explicitly parked tracked requests.
//! The graph is projected from canonical receive ownership and live scheduler
//! state. Volatile receipts contain only native identities and digests; they
//! confer no reply, terminal, replay, or disclosure authority.

use super::cycle_walk::{SLICE, Visit, Walk};
use super::*;
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// The retained election ceiling is independent of request ID churn.
const MAX_RECEIPTS: usize = 4096;

/// Election order uses the native agent, conversation and original turn.
type Candidate = (String, String, String);

/// Private decision retained across transient admission failures.
#[derive(Debug)]
struct Election {
    anchor: String,
    owner: String,
    offered: bool,
}

/// Useful output is deduplicated per original turn, not per request ID.
#[derive(Debug, Default)]
struct Progress {
    epoch: u64,
    recent: Vec<[u8; 32]>,
}

/// Accumulates only a digest and candidate election while a ring is emitted.
#[derive(Debug, Default)]
struct Ring {
    key: [u8; 32],
    anchor: Option<String>,
    eligible: Option<Candidate>,
    preempted: bool,
    reply_published: Arc<AtomicBool>,
}

/// Same-runtime scan and decision custody. A revision change drops only scan
/// work, never a spent decision or a still-eligible retained election.
#[derive(Debug, Default)]
pub(super) struct Cycles {
    revision: u64,
    scan_revision: u64,
    scanning: bool,
    recheck: bool,
    walk: Walk,
    ring: Ring,
    ready_ring: Option<Ring>,
    elections: BTreeMap<[u8; 32], Election>,
    progress: BTreeMap<String, Progress>,
    #[cfg(test)]
    successor_checks: std::cell::Cell<usize>,
}

impl Cycles {
    /// Drops traversal work across an actual topology change.
    pub(super) fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.recheck = true;
    }

    /// Rechecks wake eligibility on an independent settlement, not a tick.
    pub(super) fn recheck(&mut self) {
        self.recheck = true;
    }

    /// Records qualified native progress without depending on request IDs.
    pub(super) fn progress(&mut self, turn: &str) {
        let progress = self.progress.entry(turn.to_owned()).or_default();
        progress.epoch = progress.epoch.saturating_add(1);
    }

    /// Advances the epoch only for newly observed useful content on this turn.
    pub(super) fn record_output(&mut self, turn: &str, results: &[[u8; 32]]) -> bool {
        let progress = self.progress.entry(turn.to_owned()).or_default();
        let mut changed = false;
        for digest in results {
            if progress.recent.contains(digest) {
                continue;
            }
            if progress.recent.len() == 16 {
                progress.recent.remove(0);
            }
            progress.recent.push(*digest);
            changed = true;
        }
        if changed {
            self.progress(turn);
        }
        changed
    }

    /// Ends native turn ownership and frees its anchored opaque receipts.
    pub(super) fn retire(&mut self, turn: &str) {
        self.progress.remove(turn);
        self.elections.retain(|_, receipt| receipt.anchor != turn);
    }
}

impl RuntimeSessionService {
    /// True only while a bounded scan needs another actor slice.
    pub(crate) fn request_cycle_scan_pending(&self) -> bool {
        let waits = &self.agent.request_waits;
        waits.cycles.scanning || (waits.edges.len() >= 2 && waits.cycles.recheck)
    }

    /// Invalidates cycle continuations when real scheduler ownership changes.
    pub(in crate::runtime::agent) fn note_request_cycle_topology_change(&mut self) {
        self.agent.request_waits.cycles.invalidate();
    }

    /// Fences a changed wait owner without resetting scans for plain waits.
    pub(in crate::runtime::agent) fn note_request_cycle_turn_change(&mut self, turn: &str) {
        if self.agent.request_waits.edges.contains_key(turn) {
            self.note_request_cycle_topology_change();
        }
    }

    /// Schedules another eligibility pass without discarding traversal work.
    pub(in crate::runtime::agent) fn note_request_cycle_retry(&mut self) {
        self.agent.request_waits.cycles.recheck();
    }

    /// Projects the outgoing edge from the exact accepted send and committed
    /// recipient attempt. Native child capture is not evidence of delivery.
    pub(super) fn request_cycle_successor(&self, id: &str) -> Option<&str> {
        let waits = &self.agent.request_waits;
        #[cfg(test)]
        waits
            .cycles
            .successor_checks
            .set(waits.cycles.successor_checks.get() + 1);
        let turn = self.agent_turn_ledger().turn(id)?;
        let edge = waits.edges.get(id)?;
        self.parked_explicit_wait(turn, edge)?;
        let receipt = waits.requests.receipt(edge.generation)?;
        let recipient = receipt.proof().recipients().nth(edge.recipient)?;
        let ledger = self.message_service();
        if receipt.origin().agent_id.as_str() != turn.agent_id
            || receipt.origin().conversation_id != turn.conversation_id
            || !ledger.acceptance_sender_is_current(receipt.proof())
            || !ledger.acceptance_recipient_is_current(receipt.proof(), recipient)
            || !self.request_parent_anchor_is_current(turn, waits.anchors.get(&edge.generation)?)
        {
            return None;
        }
        let delivery = waits
            .recipients
            .get(&edge.generation)?
            .get(edge.recipient)?
            .delivered_to
            .as_ref()?;
        let target = &delivery.attempt;
        let peer = self.agent_turn_ledger().turn(&target.turn)?;
        if peer.agent_id != recipient.as_str()
            || peer.conversation_id != target.conversation
            || peer.started_at_unix_seconds != target.started
            || peer.turn_id == turn.turn_id
            || self
                .agent_shell_store()
                .get(&peer.pane_id)?
                .native_message_incarnation
                != delivery.incarnation
        {
            return None;
        }
        self.parked_explicit_wait(peer, waits.edges.get(&target.turn)?)?;
        Some(&target.turn)
    }

    /// Genuine outcomes, admitted mail and pending canonical sources take
    /// precedence over a diagnostic for the entire ring.
    fn request_cycle_preempted(&self, turn: &AgentTurnRecord, edge: &Edge, now_ms: u64) -> bool {
        let waits = &self.agent.request_waits;
        waits.recipients[&edge.generation][edge.recipient]
            .outcome
            .is_some()
            || waits
                .requests
                .receipt(edge.generation)
                .is_some_and(|receipt| {
                    let proof = receipt.proof();
                    proof
                        .recipients()
                        .nth(edge.recipient)
                        .is_some_and(|recipient| {
                            self.message_service()
                                .has_pending_acceptance_send(proof, recipient, now_ms)
                        })
                })
            || self.canonical_message_pending_for_conversation(&turn.conversation_id)
            || self
                .agent
                .agent_turn_peer_wait_wake_pending
                .contains(&turn.turn_id)
            || self.owned_child_completion_context_pending(turn)
            || self.owned_child_failure_context_pending_for_turn(turn)
            || self.agent.owned_child_failures.values().any(|receipt| {
                receipt.committed_turn_id.as_deref() == Some(turn.turn_id.as_str())
                    && !receipt.wake_admitted
            })
    }

    /// Adds one revalidated directed edge to the current episode. The digest
    /// is independent of traversal start and individual message IDs.
    fn request_cycle_member(&mut self, ring: &mut Ring, from: &str, to: &str, now_ms: u64) {
        let waits = &self.agent.request_waits;
        if self.request_cycle_successor(from) != Some(to) {
            ring.preempted = true;
            return;
        }
        let turn = self
            .agent_turn_ledger()
            .turn(from)
            .expect("validated cycle turn");
        let edge = &waits.edges[from];
        let mut digest = Sha256::new();
        digest.update(turn.started_at_unix_seconds.to_le_bytes());
        digest.update(
            waits
                .cycles
                .progress
                .get(from)
                .map_or(0, |progress| progress.epoch)
                .to_le_bytes(),
        );
        for field in [&turn.agent_id, &turn.conversation_id, &turn.turn_id, to] {
            digest.update((field.len() as u64).to_le_bytes());
            digest.update(field.as_bytes());
        }
        for (byte, member) in ring.key.iter_mut().zip(digest.finalize()) {
            *byte ^= member;
        }
        if ring.anchor.as_deref().is_none_or(|anchor| from < anchor) {
            ring.anchor = Some(from.into());
        }
        if self.request_cycle_preempted(turn, edge, now_ms) {
            ring.preempted = true;
        }
        if self.explicit_wait_wake_is_eligible(turn, edge) {
            let candidate = (
                turn.agent_id.clone(),
                turn.conversation_id.clone(),
                from.into(),
            );
            if ring
                .eligible
                .as_ref()
                .is_none_or(|current| &candidate < current)
            {
                ring.eligible = Some(candidate);
            }
        }
        if !ring.preempted {
            let receipt = waits
                .requests
                .receipt(edge.generation)
                .expect("validated cycle receipt");
            let proof = receipt.proof();
            let recipient = proof
                .recipients()
                .nth(edge.recipient)
                .expect("validated cycle recipient");
            ring.preempted = !self.control.message_service_mut().watch_acceptance_reply(
                proof,
                recipient,
                &ring.reply_published,
            );
        }
    }

    /// Advances at most one slice. Checkout of the scan state avoids holding
    /// a mutable borrow across live authority checks; nothing is awaited.
    pub(crate) fn advance_request_cycle_scan(&mut self, now_ms: u64) -> Result<bool> {
        #[cfg(test)]
        self.agent.request_waits.cycles.successor_checks.set(0);
        if !self.request_cycle_scan_pending() {
            return Ok(false);
        }
        if self.agent.request_waits.edges.len() < 2 {
            self.control
                .message_service_mut()
                .clear_acceptance_reply_watch();
            let cycles = &mut self.agent.request_waits.cycles;
            cycles.scanning = false;
            cycles.walk = Walk::default();
            cycles.ring = Ring::default();
            cycles.ready_ring = None;
            return Ok(false);
        }
        let cycles = &mut self.agent.request_waits.cycles;
        if !cycles.scanning || cycles.scan_revision != cycles.revision {
            self.control
                .message_service_mut()
                .clear_acceptance_reply_watch();
            cycles.walk = Walk::default();
            cycles.ring = Ring::default();
            cycles.ready_ring = None;
            cycles.scan_revision = cycles.revision;
            cycles.scanning = true;
            cycles.recheck = false;
        }
        let mut walk = std::mem::take(&mut cycles.walk);
        let mut ring = std::mem::take(&mut cycles.ring);
        let mut ready_ring = cycles.ready_ring.take();
        let mut offered = false;
        let mut finished = false;
        let mut remaining = SLICE;
        while remaining > 0 {
            if ready_ring.is_some() {
                // The retained owner and its fallback can each require one
                // live successor check. Defer both rather than overrun a slice.
                if remaining < 2 {
                    break;
                }
                remaining -= 2;
                self.control
                    .message_service_mut()
                    .clear_acceptance_reply_watch();
                if self.offer_request_cycle(ready_ring.take().expect("completed ring"), now_ms)? {
                    offered = true;
                    break;
                }
                continue;
            }
            remaining -= 1;
            let edges = &self.agent.request_waits.edges;
            match walk.advance(
                |after| {
                    match after {
                        Some(after) => edges.range::<str, _>((Excluded(after), Unbounded)).next(),
                        None => edges.first_key_value(),
                    }
                    .map(|(id, _)| id.clone())
                },
                |id| self.request_cycle_successor(id).map(str::to_owned),
            ) {
                Visit::More => {}
                Visit::Finished => {
                    finished = true;
                    break;
                }
                Visit::Member { from, to, last } => {
                    self.request_cycle_member(&mut ring, &from, &to, now_ms);
                    if last {
                        ready_ring = Some(std::mem::take(&mut ring));
                    }
                }
            }
        }
        let cycles = &mut self.agent.request_waits.cycles;
        cycles.walk = walk;
        cycles.ring = ring;
        cycles.ready_ring = ready_ring;
        cycles.scanning = !finished;
        if offered {
            self.note_request_cycle_topology_change();
            self.start_ready_agent_turns()?;
        }
        Ok(offered)
    }

    /// Reports all production successor lookups in the last slice.
    #[cfg(test)]
    pub(crate) fn request_cycle_successor_checks_for_test(&self) -> usize {
        self.agent.request_waits.cycles.successor_checks.get()
    }

    /// Keeps the same eligible election through refusal, commits the receipt
    /// before live scheduler mutation, and never consumes a tracked request.
    fn offer_request_cycle(&mut self, ring: Ring, now_ms: u64) -> Result<bool> {
        if ring.preempted || ring.reply_published.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let Some((_, _, candidate)) = ring.eligible else {
            return Ok(false);
        };
        let waits = &self.agent.request_waits;
        let retained = match waits.cycles.elections.get(&ring.key) {
            Some(receipt) if receipt.offered => return Ok(false),
            Some(receipt) if receipt.owner != candidate => Some(receipt.owner.as_str()),
            None if waits.cycles.elections.len() >= MAX_RECEIPTS => return Ok(false),
            _ => None,
        };
        let checked = retained
            .and_then(|id| {
                self.request_cycle_offer_candidate(id, now_ms)
                    .map(|result| (id, result))
            })
            .or_else(|| {
                self.request_cycle_offer_candidate(&candidate, now_ms)
                    .map(|result| (candidate.as_str(), result))
            });
        let Some((owner, (mut result, generation))) = checked else {
            return Ok(false);
        };
        let owner = owner.to_owned();
        let elections = &mut self.agent.request_waits.cycles.elections;
        let receipt = elections.entry(ring.key).or_insert_with(|| Election {
            anchor: ring.anchor.unwrap_or_else(|| owner.clone()),
            owner: owner.clone(),
            offered: false,
        });
        receipt.owner.clone_from(&owner);
        let mut scheduler = self.agent.agent_scheduler.clone();
        match scheduler.requeue_waiting(&owner) {
            Ok(_) => {}
            Err(error) if error.kind() == mez_agent::SchedulerErrorKind::QueueFull => {
                // Only the admission counter changed; the original wait is
                // still parked and its context has not been touched.
                self.agent.agent_scheduler = scheduler;
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        }
        result.status = ActionStatus::Succeeded;
        result.content = vec![mez_agent::ActionContentBlock::text(
            "Explicit dependency cycle. Reassess your obligation or continue authorized independent work. This is not an answer; do not automatically resend or replay work.",
        )];
        result.structured_content_json = Some(
            serde_json::json!({
                "state": "dependency_cycle", "dependency_generation": generation,
                "dependency_satisfied": false, "progress_witness": false,
            })
            .to_string(),
        );
        if self
            .append_action_result_context_if_absent(&owner, &result)
            .is_err()
        {
            return Ok(false);
        }
        self.agent.agent_scheduler = scheduler;
        let execution = self
            .agent_turn_executions_mut()
            .get_mut(&owner)
            .expect("validated cycle execution");
        let wait = execution
            .action_results
            .iter_mut()
            .find(|wait| wait.action_id == result.action_id)
            .expect("validated cycle wait");
        *wait = result;
        execution.final_turn = false;
        execution.terminal_state = super::super::runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            false,
        );
        self.agent
            .request_waits
            .cycles
            .elections
            .get_mut(&ring.key)
            .expect("reserved cycle receipt")
            .offered = true;
        Ok(true)
    }

    /// Revalidates the elected owner's exact wait and independent admission holds.
    fn request_cycle_offer_candidate(&self, id: &str, now_ms: u64) -> Option<(ActionResult, u64)> {
        self.request_cycle_successor(id)?;
        let turn = self.agent_turn_ledger().turn(id)?;
        let edge = self.agent.request_waits.edges.get(id)?;
        if !self.explicit_wait_wake_is_eligible(turn, edge)
            || self.request_cycle_preempted(turn, edge, now_ms)
        {
            return None;
        }
        Some((
            self.parked_explicit_wait(turn, edge)?.clone(),
            edge.generation,
        ))
    }
}
