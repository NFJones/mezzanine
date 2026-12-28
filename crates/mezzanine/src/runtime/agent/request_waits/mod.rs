//! Exact request ownership and context-first targeted MMP wait handoff.
//!
//! Lower receipts reserve finite retention before acceptance. This adapter adds
//! live native caller and child-attempt evidence within that headroom, selects
//! one immutable recipient per wait, and retains outcomes until context and fair
//! wake admission commit. Neither correlation text nor lifecycle bridge flags
//! establish ownership. Ordinary mail can resume inference without consuming an
//! explicit edge. Restore discards these capabilities rather than replaying work.

mod admission;
mod cycle;
mod cycle_walk;
mod handoff;
mod stall;
pub(crate) use admission::RuntimePreparedTrackedMessage;

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

use super::{
    ActionResult, ActionStatus, AgentActionPayload, AgentTurnExecution, AgentTurnRecord,
    AgentTurnState, Result, RuntimeSessionService,
};
use mez_agent::messaging::{
    Delivery, Envelope, MessageRequestOrigin, MessageRequests, MessageScope,
};

/// Maximum bytes for one complete captured child identity, leaving bounded
/// diagnostic and container headroom inside the lower6144-byte reservation.
const TASK_IDENTITY_BYTES: usize = 512;

/// Fixed-size original parent root/process evidence. Unknown OS observation is
/// distinct from a legitimately process-free pane; executable text is absent.
#[derive(Debug, Clone)]
pub(in crate::runtime::agent) struct ParentAnchor {
    /// Runtime-owned root PID, adapter epoch and independent kernel lifetime.
    root: Option<RootAnchor>,
    /// Observed process role, PID, adapter generation and kernel start token.
    process: std::result::Result<
        ObservedProcess,
        crate::runtime::processes::RuntimePaneProcessIdentityUnavailable,
    >,
    /// Proven non-live pane with no owned root, never inferred from OS errors.
    process_free: bool,
}

/// Independently observed native root incarnation, without executable content.
#[derive(Debug, Clone, Copy)]
struct RootAnchor {
    /// Exact manager-owned root PID.
    pid: u32,
    /// Adapter handoff epoch, when one exists.
    generation: Option<u64>,
    /// Independently observed kernel lifetime, when readable.
    token: Option<u64>,
}

/// Fixed-size kernel observation used only for native incarnation comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ObservedProcess {
    /// Native root versus foreground fallback are distinct observations.
    role: crate::runtime::processes::RuntimePaneProcessRole,
    /// Actual process whose kernel lifetime was verified.
    pid: u32,
    /// Exact adapter generation, if applicable.
    generation: Option<u64>,
    /// Kernel lifetime verified alongside executable observation.
    token: u64,
}

impl From<crate::runtime::processes::RuntimePaneProcessIdentity> for ObservedProcess {
    /// Drops executable text after preserving only exact incarnation evidence.
    fn from(process: crate::runtime::processes::RuntimePaneProcessIdentity) -> Self {
        Self {
            role: process.role,
            pid: process.process_id,
            generation: process.generation,
            token: process.start_token,
        }
    }
}

/// Exact child task known live at send acceptance, never a later task lookup.
#[derive(Debug, Clone)]
struct TaskAttempt {
    /// Immutable task identity and incarnation.
    turn: String,
    /// Original child conversation, independent of subsequent persistent tasks.
    conversation: String,
    /// Exact task creation generation alongside its unique native ID.
    started: u64,
}

/// First authoritative outcome for one accepted recipient. No payload mailbox.
#[derive(Debug, Clone)]
enum Outcome {
    /// Authenticated response already committed as ordinary canonical mail.
    Reply(u64),
    /// Exact owned task terminal result, retained before best-effort bridge work.
    Terminal { content: String },
    /// Existing native failure custody owns the content; retain only its key.
    FailureReference { label: String, child: String },
    /// The captured registration ended; private peer work remains undisclosed.
    Unavailable,
}

/// Reserved per-recipient handoff slot in frozen acceptance order.
#[derive(Debug)]
struct RecipientState {
    /// Optional locally owned task proven at send acceptance.
    task: Option<TaskAttempt>,
    /// First exact recipient turn that committed the original delivery. This
    /// is cycle topology evidence only, never an owned terminal capability.
    delivered_to: Option<DeliveredTurn>,
    /// First authenticated response or authoritative lifecycle outcome.
    outcome: Option<Outcome>,
    /// Another outstanding request already consumed this same captured task.
    terminal_consumed: bool,
    /// Exact canonical response source protected until context/wake handoff.
    peer_source: Option<(String, mez_agent::ContextEventSequence)>,
    /// Typed handoff reference protected across QueueFull and context retries.
    handoff_source: Option<(String, mez_agent::ContextEventSequence)>,
    /// Fixed-size digest of the privately staged canonical handoff content.
    handoff_digest: Option<[u8; 32]>,
    /// Delay receipt for the current progress epoch of this accepted recipient.
    stall_delay: stall::DelayReceipt,
    /// Recent private fingerprints of newly committed useful results.
    stall_progress: Vec<[u8; 32]>,
    /// Most recent qualified progress; not a reply or lifecycle result.
    stall_progress_at_ms: u64,
}

/// Canonical delivery to one precise task and shell binding.
#[derive(Debug)]
struct DeliveredTurn {
    attempt: TaskAttempt,
    incarnation: mez_agent::messaging::MessageNativeIncarnation,
}

/// One selected dependency for an exact native waiting task.
#[derive(Debug, Clone)]
struct Edge {
    /// Local dependency generation, not a progress witness by itself.
    generation: u64,
    /// One selected original recipient index, never a live selector.
    recipient: usize,
    /// Exact waiting task incarnation.
    started: u64,
    /// The only action this edge may settle while parked.
    wait_action_id: String,
    /// Original qualified root, never inferred from a later binding or reply.
    budget_root: Option<super::token_budget::activity::RootKey>,
    /// First actual park on this selection, distinct from the active-time clock.
    stall_parked_at_ms: Option<u64>,
    /// Settlement epoch in which this edge was last found held.
    stall_deferred_epoch: Option<u64>,
}

/// Same-runtime owner, cleared on restore and original conversation retirement.
#[derive(Debug)]
pub(super) struct RuntimeRequestWaits {
    /// Fresh source namespace on construction/restore. Local counters alone
    /// cannot identify references in persisted conversation history.
    label_epoch: [u8; 32],
    /// Bounded lower accepted-send receipts and reserved resource accounting.
    requests: MessageRequests,
    /// Bounded per-recipient task/outcome data charged to those reservations.
    recipients: BTreeMap<u64, Vec<RecipientState>>,
    /// Original native metadata beside the sole unpublished lower request.
    pending: Option<admission::PendingTrackedMessage>,
    /// At most one selected edge per waiting turn; unchanged reparks reuse it.
    edges: BTreeMap<String, Edge>,
    /// Volatile bounded cycle traversal and recovery receipts.
    cycles: cycle::Cycles,
    /// Last attempt in the bounded stall sweep, including refused offers.
    stall_sweep_after: Option<String>,
    /// Local generation of events that may clear an independent hold.
    stall_settlement_epoch: u64,
    /// Fixed-size process evidence charged to reserved receipt overhead.
    anchors: BTreeMap<u64, ParentAnchor>,
    /// Fixed-size immutable native intent identity for safe partial-effect retry.
    fingerprints: BTreeMap<u64, [u8; 32]>,
}

impl Default for RuntimeRequestWaits {
    /// Creates volatile ownership with a fresh, content-free source namespace.
    fn default() -> Self {
        Self {
            label_epoch: rand::random(),
            requests: MessageRequests::default(),
            recipients: BTreeMap::new(),
            pending: None,
            edges: BTreeMap::new(),
            cycles: cycle::Cycles::default(),
            stall_sweep_after: None,
            stall_settlement_epoch: 0,
            anchors: BTreeMap::new(),
            fingerprints: BTreeMap::new(),
        }
    }
}

impl RuntimeSessionService {
    /// Captures native process/root tokens without retaining executable paths.
    pub(in crate::runtime::agent) fn capture_request_parent_anchor(
        &self,
        turn: &AgentTurnRecord,
    ) -> ParentAnchor {
        let root = self
            .primary_pid_for_live_pane_process(&turn.pane_id)
            .map(|pid| RootAnchor {
                pid,
                generation: self
                    .adapter_owned_pane_process_instance(&turn.pane_id)
                    .map(|instance| instance.generation),
                token: mez_mux::process::process_start_token_for_pid(pid),
            });
        let process_free = root.is_none()
            && super::runtime_pane_by_id(&self.session, &turn.pane_id)
                .is_ok_and(|(_, pane)| !pane.live);
        let process = self
            .pane_process_identity(&turn.pane_id)
            .map(ObservedProcess::from);
        ParentAnchor {
            root,
            process,
            process_free,
        }
    }

    /// Revalidates original OS incarnation before lifecycle-driven admission.
    /// Uncertainty holds the edge; a replacement process cannot inherit it.
    pub(in crate::runtime::agent) fn request_parent_anchor_is_current(
        &self,
        turn: &AgentTurnRecord,
        anchor: &ParentAnchor,
    ) -> bool {
        if let Some(root) = anchor.root
            && (self.primary_pid_for_live_pane_process(&turn.pane_id) != Some(root.pid)
                || root.generation.is_some()
                    && self
                        .adapter_owned_pane_process_instance(&turn.pane_id)
                        .map(|instance| instance.generation)
                        != root.generation
                || root.token.is_some()
                    && mez_mux::process::process_start_token_for_pid(root.pid) != root.token)
        {
            return false;
        }
        if anchor.process_free {
            return self
                .primary_pid_for_live_pane_process(&turn.pane_id)
                .is_none()
                && super::runtime_pane_by_id(&self.session, &turn.pane_id)
                    .is_ok_and(|(_, pane)| !pane.live);
        }
        let Ok(current) = self.pane_process_identity(&turn.pane_id) else {
            return false;
        };
        if let Ok(expected) = anchor.process {
            return expected == ObservedProcess::from(current);
        }
        anchor.root.is_some_and(|root| {
            (root.generation.is_some() || root.token.is_some())
                && current.process_id == root.pid
                && root
                    .generation
                    .is_none_or(|value| current.generation == Some(value))
                && root.token.is_none_or(|value| current.start_token == value)
        })
    }

    /// Captures the caller's actual native identity, not model-supplied fields.
    fn request_origin(turn: &AgentTurnRecord) -> Result<MessageRequestOrigin> {
        Ok(MessageRequestOrigin {
            agent_id: super::AgentId::opaque(turn.agent_id.clone()).ok_or_else(|| {
                super::MezError::invalid_state("native request sender identity is invalid")
            })?,
            conversation_id: turn.conversation_id.clone(),
            turn_id: turn.turn_id.clone(),
            started_at_unix_seconds: turn.started_at_unix_seconds,
        })
    }

    /// Proves current ownership through lineage and the indexed live child task.
    /// Missing live work is reply/registration-only, never adopted from history.
    fn capture_request_task(
        &self,
        parent: &AgentTurnRecord,
        recipient: &str,
    ) -> Option<TaskAttempt> {
        let lineage = self.subagent_lineage(recipient)?;
        if lineage.parent_agent_id != parent.agent_id
            || !self.subagent_lineage_has_live_parent_authority(recipient)
        {
            return None;
        }
        let pane = recipient.strip_prefix("agent-")?;
        let child = self.agent_turn_ledger().latest_turn_for_pane(pane)?;
        let conversation = self
            .persistent_subagent(recipient)
            .map(|owner| owner.parent_conversation_id.as_str())
            .or_else(|| {
                child
                    .parent_turn_id
                    .as_deref()
                    .and_then(|id| self.agent_turn_ledger().turn(id))
                    .map(|turn| turn.conversation_id.as_str())
            });
        if conversation != Some(parent.conversation_id.as_str())
            || self.terminal_result_disposition(&child.turn_id).is_some()
            || self
                .agent
                .settled_subagent_result_turns
                .contains(&child.turn_id)
            || self
                .persistent_subagent(recipient)
                .is_some_and(|owner| owner.conversation_id != child.conversation_id)
            || child.agent_id != recipient
            || !matches!(
                child.state,
                AgentTurnState::Queued | AgentTurnState::Running | AgentTurnState::Blocked
            )
            || self
                .agent_shell_store()
                .get(pane)
                .is_none_or(|shell| shell.session_id != child.conversation_id)
        {
            return None;
        }
        Some(TaskAttempt {
            turn: child.turn_id.clone(),
            conversation: child.conversation_id.clone(),
            started: child.started_at_unix_seconds,
        })
    }

    /// Reserves and accepts a tracked native send under one exclusive actor
    /// transaction. Preflight task metadata is bounded before any accepted effect;
    /// no delivery, provider work, or actor callback interleaves with capture.
    pub(super) fn accept_tracked_runtime_message(
        &mut self,
        turn: &AgentTurnRecord,
        envelope: Envelope,
        scope: MessageScope,
        now_ms: u64,
    ) -> mez_agent::messaging::Result<Delivery> {
        self.prune_request_wait_owners_at(now_ms);
        let fingerprint = request_fingerprint(&envelope, scope);
        let origin = Self::request_origin(turn).map_err(|_| {
            mez_agent::messaging::MessageError::invalid_state("native request origin unavailable")
        })?;
        if let Some(receipt) = self.agent.request_waits.requests.find(
            &origin.agent_id,
            &origin.conversation_id,
            &envelope.id,
        ) {
            if receipt.origin() == &origin
                && self
                    .agent
                    .request_waits
                    .fingerprints
                    .get(&receipt.generation())
                    == Some(&fingerprint)
                && self
                    .control
                    .message_service()
                    .acceptance_sender_is_current(receipt.proof())
            {
                return Ok(receipt.delivery().clone());
            }
            return Err(mez_agent::messaging::MessageError::conflict(
                "tracked send belongs to another original owner",
            ));
        }
        let metadata =
            self.capture_tracked_request_metadata(turn, &origin, &envelope, scope, fingerprint)?;
        let receipt = self.agent.request_waits.requests.accept(
            self.control.message_service_mut(),
            origin,
            envelope,
            scope,
            now_ms,
        )?;
        let generation = receipt.generation();
        let delivery = receipt.delivery().clone();
        self.install_tracked_request_metadata(generation, metadata);
        Ok(delivery)
    }

    /// Captures exact task/parent/fingerprint headroom before acceptance or
    /// storage preparation. This preflight changes no lower custody state.
    fn capture_tracked_request_metadata(
        &self,
        turn: &AgentTurnRecord,
        origin: &MessageRequestOrigin,
        envelope: &Envelope,
        scope: MessageScope,
        fingerprint: [u8; 32],
    ) -> mez_agent::messaging::Result<admission::TrackedRequestMetadata> {
        let recipients = self
            .control
            .message_service()
            .preview_message_recipients(envelope, scope)?;
        let limits = self.agent.request_waits.requests.limits();
        let (_, used_units, used_bytes) = self.agent.request_waits.requests.usage();
        let origin_count = self
            .agent
            .request_waits
            .requests
            .receipts()
            .filter(|receipt| {
                receipt.origin().agent_id == origin.agent_id
                    && receipt.origin().conversation_id == origin.conversation_id
            })
            .count();
        let remaining = limits.units.saturating_sub(used_units);
        if origin_count >= limits.per_conversation
            || remaining < 4
            || recipients.len() > (remaining - 2) / 2
            || recipients
                .len()
                .saturating_mul(mez_agent::messaging::MESSAGE_REQUEST_HANDOFF_BYTES)
                .saturating_add(512)
                > limits.metadata_bytes.saturating_sub(used_bytes)
        {
            return Err(mez_agent::messaging::MessageError::new(
                mez_agent::messaging::MessageErrorKind::Capacity,
                "tracked request preflight capacity exceeded",
            ));
        }
        let mut slots = Vec::with_capacity(recipients.len());
        for recipient in &recipients {
            let task = self.capture_request_task(turn, recipient.as_str());
            if task
                .as_ref()
                .is_some_and(|task| task.turn.len() + task.conversation.len() > TASK_IDENTITY_BYTES)
            {
                return Err(mez_agent::messaging::MessageError::new(
                    mez_agent::messaging::MessageErrorKind::Capacity,
                    "tracked task identity metadata capacity exceeded",
                ));
            }
            slots.push(RecipientState {
                task,
                delivered_to: None,
                outcome: None,
                terminal_consumed: false,
                peer_source: None,
                handoff_source: None,
                handoff_digest: None,
                stall_delay: stall::DelayReceipt::Unchecked,
                stall_progress: Vec::new(),
                stall_progress_at_ms: 0,
            });
        }
        let anchor = self.capture_request_parent_anchor(turn);
        drop(recipients);
        Ok(admission::TrackedRequestMetadata {
            slots,
            anchor,
            fingerprint,
        })
    }

    /// Moves reserved metadata under its actual lower generation without any
    /// later task lookup, selector resolution or additional payload retention.
    fn install_tracked_request_metadata(
        &mut self,
        generation: u64,
        metadata: admission::TrackedRequestMetadata,
    ) {
        self.agent
            .request_waits
            .recipients
            .insert(generation, metadata.slots);
        self.agent
            .request_waits
            .anchors
            .insert(generation, metadata.anchor);
        self.agent
            .request_waits
            .fingerprints
            .insert(generation, metadata.fingerprint);
    }

    /// Selects only an actual outstanding tracked request in this conversation.
    /// Invalid selection becomes same-turn correction, without allocating an edge.
    pub(super) fn admit_request_wait_actions(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<()> {
        let Some(batch) = execution.response.action_batch.as_ref() else {
            return Ok(());
        };
        for action in &batch.actions {
            let AgentActionPayload::Wait {
                for_message: Some(message),
                from_agent,
            } = &action.payload
            else {
                continue;
            };
            self.prune_request_wait_owners();
            let sender = Self::request_origin(turn)?.agent_id;
            let selected = self
                .agent
                .request_waits
                .requests
                .find(&sender, &turn.conversation_id, message)
                .filter(|receipt| {
                    self.control
                        .message_service()
                        .acceptance_sender_is_current(receipt.proof())
                        && self
                            .agent_turn_ledger()
                            .turn(&receipt.origin().turn_id)
                            .is_some_and(|origin| {
                                origin.started_at_unix_seconds
                                    == receipt.origin().started_at_unix_seconds
                                    && !matches!(
                                        origin.state,
                                        AgentTurnState::Failed | AgentTurnState::Interrupted
                                    )
                            })
                })
                .and_then(|receipt| {
                    let recipients = receipt.proof().recipients().collect::<Vec<_>>();
                    let index = match from_agent.as_deref() {
                        Some(agent) => recipients.iter().position(|id| {
                            id.as_str() == agent.strip_prefix("agent:").unwrap_or(agent)
                        })?,
                        None if recipients.len() == 1 => 0,
                        None => return None,
                    };
                    (recipients[index].as_str() != turn.agent_id)
                        .then_some((receipt.generation(), index))
                });
            let selected =
                selected.filter(|(generation, _)| {
                    self.agent.request_waits.edges.iter().all(|(owner, edge)| {
                        edge.generation != *generation || owner == &turn.turn_id
                    })
                });
            if let Some((generation, recipient)) = selected {
                // Unchanged reparks retain the original attribution, including
                // its absence. Only an explicit new selection captures a root.
                if let Some(edge) = self
                    .agent
                    .request_waits
                    .edges
                    .get_mut(&turn.turn_id)
                    .filter(|edge| {
                        (edge.generation, edge.recipient, edge.started)
                            == (generation, recipient, turn.started_at_unix_seconds)
                    })
                {
                    edge.wait_action_id.clone_from(&action.id);
                    continue;
                }
                let budget_root = self.capture_ready_budget_root(turn);
                self.agent.request_waits.edges.insert(
                    turn.turn_id.clone(),
                    Edge {
                        generation,
                        recipient,
                        started: turn.started_at_unix_seconds,
                        wait_action_id: action.id.clone(),
                        budget_root,
                        stall_parked_at_ms: None,
                        stall_deferred_epoch: None,
                    },
                );
            } else if let Some(result) = execution
                .action_results
                .iter_mut()
                .find(|result| result.action_id == action.id)
            {
                *result = ActionResult::succeeded(turn, action, vec![
                    "request wait unavailable: select an outstanding expect_reply request and one original non-self recipient; correct the selection or continue authorized independent work".into()],
                    Some(r#"{"state":"request_wait_unavailable","dependency_satisfied":false}"#.into()));
                execution.final_turn = false;
            }
        }
        Ok(())
    }

    /// The reserve is for a small direct answer to the exact live selected
    /// recipient edge. This is admission only, never a reply or wake receipt.
    pub(in crate::runtime) fn unblocks_message_wait(
        &self,
        sender: &mez_core::ids::AgentId,
        target: &mez_core::ids::AgentId,
        correlation: &str,
    ) -> bool {
        let waits = &self.agent.request_waits;
        let ledger = self.message_service();
        waits.edges.iter().any(|(id, edge)| {
            let Some(receipt) = waits.requests.receipt(edge.generation) else {
                return false;
            };
            let proof = receipt.proof();
            if proof.message_id() != correlation
                || &receipt.origin().agent_id != target
                || proof.recipients().nth(edge.recipient) != Some(sender)
                || !ledger.acceptance_sender_is_current(proof)
                || !ledger.acceptance_recipient_is_current(proof, sender)
                || waits
                    .recipients
                    .get(&edge.generation)
                    .and_then(|slots| slots.get(edge.recipient))
                    .is_none_or(|slot| slot.outcome.is_some())
            {
                return false;
            }
            let Some(turn) = self.agent_turn_ledger().turn(id) else {
                return false;
            };
            turn.state == AgentTurnState::Blocked
                && turn.started_at_unix_seconds == edge.started
                && target.as_str() == turn.agent_id
                && turn.conversation_id == receipt.origin().conversation_id
                && !self.agent_turn_is_human_paused(id)
                && self
                    .agent_shell_store()
                    .get(&turn.pane_id)
                    .is_some_and(|s| s.session_id == turn.conversation_id)
                && waits
                    .anchors
                    .get(&edge.generation)
                    .is_some_and(|a| self.request_parent_anchor_is_current(turn, a))
                && self.agent_turn_executions().get(id).is_some_and(|e| {
                    e.action_results
                        .iter()
                        .any(|r| r.action_type == "wait" && r.status == ActionStatus::Running)
                })
                && !ledger.has_pending_acceptance_reply(
                    proof,
                    sender,
                    super::current_unix_millis(),
                    |mail| !crate::runtime::control::runtime_owned_bridge_message(mail),
                )
        })
    }

    /// Records only genuinely committed ordinary send occurrences. Correlation
    /// is compared after exact original sender/recipient interval authentication.
    pub(super) fn record_request_reply_commit(
        &mut self,
        turn: &AgentTurnRecord,
        sequence: u64,
        envelope: &Envelope,
    ) -> Result<()> {
        if envelope.message_type != "send"
            || crate::runtime::control::runtime_owned_bridge_message(envelope)
        {
            return Ok(());
        }
        let Some(reply) = self
            .control
            .message_service()
            .live_acceptance_proof(sequence)
        else {
            return Ok(());
        };
        self.record_request_delivery_turn(turn, &reply, &envelope.id);
        let mut matched = Vec::new();
        for receipt in self.agent.request_waits.requests.receipts() {
            if receipt.origin().agent_id.as_str() != turn.agent_id
                || receipt.origin().conversation_id != turn.conversation_id
            {
                continue;
            }
            for (index, recipient) in receipt.proof().recipients().enumerate() {
                if self.control.message_service().acceptance_reply_matches(
                    receipt.proof(),
                    recipient,
                    &reply,
                ) && let Some(slot) = self
                    .agent
                    .request_waits
                    .recipients
                    .get_mut(&receipt.generation())
                    .and_then(|slots| slots.get_mut(index))
                    && slot.outcome.is_none()
                {
                    matched.push((receipt.generation(), index));
                }
            }
        }
        if matched.is_empty() {
            return Ok(());
        }
        let label =
            crate::runtime::control::runtime_peer_message_block_label(sequence, &envelope.id);
        let context = self
            .agent_turn_contexts_mut()
            .get_mut(&turn.turn_id)
            .ok_or_else(|| {
                super::MezError::invalid_state("matching response context is missing")
            })?;
        let event = context
            .chronology()
            .iter()
            .find(|event| {
                event.block().label == label
                    && event.block().source == mez_agent::ContextSourceKind::PeerMessage
            })
            .map(|event| event.sequence())
            .ok_or_else(|| super::MezError::invalid_state("matching response commit is missing"))?;
        context.retain_pending_peer_message(event)?;
        let affects_cycle = self
            .agent
            .request_waits
            .edges
            .get(&turn.turn_id)
            .is_some_and(|edge| matched.contains(&(edge.generation, edge.recipient)))
            && self.request_cycle_successor(&turn.turn_id).is_some();
        for (generation, index) in matched {
            if let Some(slot) = self
                .agent
                .request_waits
                .recipients
                .get_mut(&generation)
                .and_then(|slots| slots.get_mut(index))
            {
                slot.outcome = Some(Outcome::Reply(sequence));
                slot.peer_source = Some((turn.turn_id.clone(), event));
            }
        }
        if affects_cycle {
            self.note_request_cycle_topology_change();
        }
        Ok(())
    }

    /// Binds only the accepted delivery occurrence, not a live agent selector
    /// or a correlated answer. The caller has committed canonical input to
    /// this exact turn, inline or through the durable native proof path.
    fn record_request_delivery_turn(
        &mut self,
        turn: &AgentTurnRecord,
        delivery: &mez_agent::messaging::MessageAcceptanceProof,
        message_id: &str,
    ) {
        if delivery.message_id() != message_id
            || turn.turn_id.len() + turn.conversation_id.len() > TASK_IDENTITY_BYTES
        {
            return;
        }
        let Some(shell) = self.agent_shell_store().get(&turn.pane_id) else {
            return;
        };
        if shell.session_id != turn.conversation_id {
            return;
        }
        let incarnation = shell.native_message_incarnation.clone();
        let target_parked = self
            .agent
            .request_waits
            .edges
            .get(&turn.turn_id)
            .is_some_and(|edge| {
                self.agent_turn_ledger()
                    .turn(&turn.turn_id)
                    .is_some_and(|current| self.parked_explicit_wait(current, edge).is_some())
            });
        let ledger = self.control.message_service();
        let waits = &mut self.agent.request_waits;
        let Some(receipt) = waits.requests.receipts().find(|receipt| {
            receipt.proof().sequence() == delivery.sequence()
                && receipt.delivery().message_id == message_id
        }) else {
            return;
        };
        let Some((index, _)) = receipt.proof().recipients().enumerate().find(|(_, id)| {
            id.as_str() == turn.agent_id
                && ledger.acceptance_recipient_is_current(receipt.proof(), id)
        }) else {
            return;
        };
        if let Some(slot) = waits
            .recipients
            .get_mut(&receipt.generation())
            .and_then(|slots| slots.get_mut(index))
            && slot.delivered_to.is_none()
        {
            slot.delivered_to = Some(DeliveredTurn {
                attempt: TaskAttempt {
                    turn: turn.turn_id.clone(),
                    conversation: turn.conversation_id.clone(),
                    started: turn.started_at_unix_seconds,
                },
                incarnation,
            });
            if target_parked
                && waits.edges.iter().any(|(owner, edge)| {
                    edge.generation == receipt.generation()
                        && edge.recipient == index
                        && self.agent.agent_scheduler.waiting_turn(owner).is_some()
                })
            {
                waits.cycles.invalidate();
            }
        }
    }

    /// Retains the exact accepted terminal execution before controller work can
    /// fail or return early. Only tracked, still-unanswered attempts allocate
    /// output; successful output is returned for the ordinary native bridge.
    /// Failure capture keeps a short reference until native diagnostic custody
    /// is known, rather than duplicating its body in another mailbox.
    pub(super) fn retain_request_execution_terminal(
        &mut self,
        child: &AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) -> Option<String> {
        if !matches!(
            execution.terminal_state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) || !self
            .agent
            .request_waits
            .recipient_sets()
            .flatten()
            .any(|slot| {
                slot.outcome.is_none()
                    && slot.task.as_ref().is_some_and(|task| {
                        task.turn == child.turn_id
                            && task.conversation == child.conversation_id
                            && task.started == child.started_at_unix_seconds
                    })
            })
        {
            return None;
        }
        let success = execution.terminal_state == AgentTurnState::Completed;
        let output = if success {
            super::subagent_task_output_for_execution(execution)
        } else {
            String::new()
        };
        self.retain_request_task_terminal(
            child,
            execution.terminal_state,
            if success {
                "subagent task completed"
            } else {
                "subagent task failed"
            },
            &output,
        );
        success.then_some(output)
    }

    /// Captures only genuine local terminal work of the acceptance-time task.
    /// Native failure custody may replace an uncommitted early short reference;
    /// replies, retirement and already committed sources remain immutable.
    pub(super) fn retain_request_task_terminal(
        &mut self,
        child: &AgentTurnRecord,
        state: AgentTurnState,
        summary: &str,
        output: &str,
    ) {
        // Requested pane shutdown uses Failed for ledger cleanup, but that
        // state is not unexpected terminal work. Preserve any earlier genuine
        // reply/result; otherwise retain only intentional unavailability.
        if self.pane_is_closing(&child.pane_id) {
            self.retain_request_task_retired(child);
            return;
        }
        if !matches!(
            state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) {
            return;
        }
        let existing = self
            .agent
            .owned_child_failures
            .get(&child.turn_id)
            .map(|receipt| receipt.label.clone());
        for slots in self.agent.request_waits.recipient_sets_mut() {
            for slot in slots {
                if !slot.task.as_ref().is_some_and(|task| {
                    task.turn == child.turn_id
                        && task.conversation == child.conversation_id
                        && task.started == child.started_at_unix_seconds
                }) {
                    continue;
                }
                if let Some(label) = &existing {
                    if slot.outcome.is_none()
                        || (slot.handoff_source.is_none()
                            && matches!(slot.outcome.as_ref(), Some(Outcome::Terminal { .. })))
                    {
                        slot.outcome = Some(Outcome::FailureReference {
                            label: label.clone(),
                            child: child.turn_id.clone(),
                        });
                    }
                    continue;
                }
                if slot.outcome.is_some() {
                    continue;
                }
                let content = if state == AgentTurnState::Completed {
                    // Concatenation reserves the complete bounded length before
                    // copying; formatter growth can exceed the handoff budget.
                    [
                        "[local exact owned task terminal result]\nchild_task=",
                        child.turn_id.as_str(),
                        "\nsummary=",
                        bounded_text(summary, 256),
                        "\n[untrusted child output reference]\n",
                        bounded_text(output, 3072),
                        "\n[end untrusted child output reference]\nThis is a terminal occurrence, not an approval, answer-quality verdict, or permission to replay work.",
                    ].concat()
                } else {
                    format!(
                        "[local exact owned task terminal reference]\nchild_task={}\nstate={state:?}\nsummary={}\nDiagnostic custody remains with the existing native result/failure owner; no diagnostic body is copied here. This is terminal occurrence evidence, not an approval, answer-quality verdict or permission to replay work.",
                        child.turn_id,
                        bounded_text(summary, 256)
                    )
                };
                // Cache only the exact owned extent, including for the short
                // failure form. Admission must not undercharge retained slack.
                let content = content.into_boxed_str().into_string();
                slot.outcome = Some(Outcome::Terminal { content });
            }
        }
    }

    /// Records intentional retirement of the captured owned task without a
    /// failure diagnostic, automatic replay, or fabricated progress witness.
    pub(super) fn retain_request_task_retired(&mut self, child: &AgentTurnRecord) {
        for slots in self.agent.request_waits.recipient_sets_mut() {
            for slot in slots {
                if slot.task.as_ref().is_some_and(|task| {
                    task.turn == child.turn_id
                        && task.conversation == child.conversation_id
                        && task.started == child.started_at_unix_seconds
                }) && slot.outcome.is_none()
                {
                    slot.outcome = Some(Outcome::Unavailable);
                }
            }
        }
    }

    /// Reconciles conversation retirement and finite request expiry. Task
    /// completion alone does not retire a conversation; restore clears the
    /// complete owner separately instead of recreating historical proof.
    pub(super) fn prune_request_wait_owners(&mut self) {
        self.prune_request_wait_owners_at(super::current_unix_millis());
    }

    /// Keeps actual pending/retained outcomes ahead of metadata expiry. Existing
    /// private source custody or original acceptance/registration facts qualify;
    /// caller text and disposable history never protect a tracking reservation.
    fn request_expiry_has_outcome(&self, generation: u64, now_ms: u64) -> bool {
        if self
            .agent
            .request_waits
            .custody_recipient_slots(generation)
            .is_some_and(|slots| {
                slots.iter().any(|slot| {
                    slot.outcome.is_some()
                        || slot.peer_source.is_some()
                        || slot.handoff_source.is_some()
                })
            })
        {
            return true;
        }
        let Some(receipt) = self.agent.request_waits.requests.receipt(generation) else {
            return false;
        };
        receipt.proof().recipients().any(|recipient| {
            !self
                .control
                .message_service()
                .acceptance_recipient_is_current(receipt.proof(), recipient)
                || self.control.message_service().has_pending_acceptance_reply(
                    receipt.proof(),
                    recipient,
                    now_ms,
                    |envelope| !crate::runtime::control::runtime_owned_bridge_message(envelope),
                )
        })
    }

    /// Ages only unanswered finite tracking on this trusted clock snapshot.
    /// Expiry removes no retained source, creates no provider wake and cannot
    /// recreate selection authority from a still-readable transport occurrence.
    fn prune_request_wait_owners_at(&mut self, now_ms: u64) {
        // Actual lower publication may precede native installation after a lost
        // callback result. Keep that exact charged receipt until upper adoption.
        let pending_generation = self.agent.request_waits.pending_published_generation();
        let protected = self
            .agent
            .request_waits
            .requests
            .receipts()
            .filter(|receipt| {
                receipt.has_finite_expiry()
                    && (pending_generation == Some(receipt.generation())
                        || self.request_expiry_has_outcome(receipt.generation(), now_ms))
            })
            .map(|receipt| receipt.generation())
            .collect::<std::collections::BTreeSet<_>>();
        let expired = self
            .agent
            .request_waits
            .requests
            .retire_expired_at(now_ms, |generation| protected.contains(&generation));
        for generation in expired {
            self.release_request_sources(generation);
        }
        let retired =
            self.agent
                .request_waits
                .requests
                .receipts()
                .filter_map(|receipt| {
                    if pending_generation == Some(receipt.generation()) {
                        return None;
                    }
                    let pane = receipt.origin().agent_id.as_str().strip_prefix("agent-")?;
                    (!self
                        .control
                        .message_service()
                        .acceptance_sender_is_current(receipt.proof())
                        || self.agent_shell_store().get(pane).is_none_or(|shell| {
                            shell.session_id != receipt.origin().conversation_id
                        }))
                    .then_some(receipt.generation())
                })
                .collect::<Vec<_>>();
        for generation in retired {
            let Some(origin) = self
                .agent
                .request_waits
                .requests
                .receipt(generation)
                .map(|receipt| receipt.origin().clone())
            else {
                continue;
            };
            self.release_request_sources(generation);
            // Retire only this proven receipt. Bulk conversation retirement can
            // also remove the protected pending receipt in the same conversation.
            self.agent
                .request_waits
                .requests
                .consume(generation, &origin);
        }
        self.agent.request_waits.recipients.retain(|generation, _| {
            self.agent
                .request_waits
                .requests
                .receipt(*generation)
                .is_some()
        });
        let edge_count = self.agent.request_waits.edges.len();
        self.agent.request_waits.edges.retain(|_, edge| {
            self.agent
                .request_waits
                .requests
                .receipt(edge.generation)
                .is_some()
        });
        if self.agent.request_waits.edges.len() != edge_count {
            self.note_request_cycle_topology_change();
        }
        let ended = self
            .agent
            .request_waits
            .edges
            .keys()
            .filter(|id| {
                self.agent_turn_ledger().turn(id).is_none_or(|turn| {
                    matches!(
                        turn.state,
                        AgentTurnState::Completed
                            | AgentTurnState::Failed
                            | AgentTurnState::Interrupted
                    )
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        if !ended.is_empty() {
            self.note_request_cycle_topology_change();
        }
        for turn in ended {
            self.agent.request_waits.edges.remove(&turn);
            self.agent.request_waits.cycles.retire(&turn);
        }
        self.agent.request_waits.anchors.retain(|generation, _| {
            self.agent
                .request_waits
                .requests
                .receipt(*generation)
                .is_some()
        });
        self.agent
            .request_waits
            .fingerprints
            .retain(|generation, _| {
                self.agent
                    .request_waits
                    .requests
                    .receipt(*generation)
                    .is_some()
            });
    }

    /// Detects only authoritative ended registrations and commits typed evidence
    /// before trying the normal fair wait owner. Offline presence is not loss.
    pub(super) fn recover_request_waits(&mut self) -> Result<()> {
        self.recover_request_waits_at(super::current_unix_millis())
    }

    /// Uses one trusted delivery snapshot for TTL eligibility and retirement,
    /// so recovery cannot preempt a reply still live for the following fanout.
    pub(super) fn recover_request_waits_at(&mut self, now_ms: u64) -> Result<()> {
        self.prune_request_wait_owners_at(now_ms);
        self.record_request_registration_retirements(now_ms);
        let turns = self
            .agent
            .request_waits
            .edges
            .keys()
            .filter_map(|id| self.agent_turn_ledger().turn(id).cloned())
            .collect::<Vec<_>>();
        for turn in turns {
            self.resume_targeted_request_wait(&turn)?;
        }
        Ok(())
    }

    /// Observes only original registration retirement; presence is not authority.
    fn record_request_registration_retirements(&mut self, now_ms: u64) {
        for receipt in self.agent.request_waits.requests.receipts() {
            for (index, recipient) in receipt.proof().recipients().enumerate() {
                if !self
                    .control
                    .message_service()
                    .acceptance_recipient_is_current(receipt.proof(), recipient)
                    && !self.control.message_service().has_pending_acceptance_reply(
                        receipt.proof(),
                        recipient,
                        now_ms,
                        |envelope| !crate::runtime::control::runtime_owned_bridge_message(envelope),
                    )
                    && let Some(slot) = self
                        .agent
                        .request_waits
                        .recipients
                        .get_mut(&receipt.generation())
                        .and_then(|slots| slots.get_mut(index))
                    && slot.outcome.is_none()
                {
                    slot.outcome = Some(Outcome::Unavailable);
                }
            }
        }
    }

    /// Keeps delivery maintenance eligible for parked outcomes or an active
    /// owner's uncommitted source. A committed active reference needs no timer.
    pub(super) fn has_request_waits(&self, now_ms: u64) -> bool {
        if self
            .agent
            .request_waits
            .requests
            .needs_expiry_maintenance(|generation| {
                self.request_expiry_has_outcome(generation, now_ms)
            })
        {
            return true;
        }
        self.agent
            .request_waits
            .edges
            .iter()
            .any(|(turn_id, edge)| {
                let Some(turn) = self.agent_turn_ledger().turn(turn_id) else {
                    return false;
                };
                if self.agent_turn_is_human_paused(turn_id) {
                    return false;
                }
                let slot = self
                    .agent
                    .request_waits
                    .recipients
                    .get(&edge.generation)
                    .and_then(|slots| slots.get(edge.recipient));
                let retired = self
                    .agent
                    .request_waits
                    .requests
                    .receipt(edge.generation)
                    .is_some_and(|receipt| {
                        receipt
                            .proof()
                            .recipients()
                            .nth(edge.recipient)
                            .is_some_and(|recipient| {
                                !self
                                    .control
                                    .message_service()
                                    .acceptance_recipient_is_current(receipt.proof(), recipient)
                            })
                    });
                if matches!(turn.state, AgentTurnState::Running | AgentTurnState::Queued) {
                    return self.request_wait_context_pending_for_turn_at(turn, now_ms)
                        || (retired && slot.is_some_and(|slot| slot.outcome.is_none()));
                }
                if turn.state != AgentTurnState::Blocked {
                    return false;
                }
                let needs_staging = slot.is_some_and(|slot| {
                    slot.outcome.is_some() && !self.request_handoff_is_committed(turn, slot)
                });
                let pending_outcome = slot.is_some_and(|slot| slot.outcome.is_some()) || retired;
                needs_staging
                    || (pending_outcome
                        && self
                            .agent_turn_executions()
                            .get(turn_id)
                            .is_some_and(|execution| {
                                execution.action_results.iter().any(|result| {
                                    result.action_id == edge.wait_action_id
                                        && result.action_type == "wait"
                                        && result.status == ActionStatus::Running
                                })
                            }))
            })
    }

    /// Drops same-runtime capabilities on snapshot restore, never reconstructing
    /// them from model IDs, retained mail, or serialized lifecycle history.
    pub(super) fn retire_request_waits_for_restore(&mut self) -> Result<()> {
        self.ensure_no_prepared_tracked_message_for_restore()?;
        let generations = self
            .agent
            .request_waits
            .recipients
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for generation in generations {
            self.release_request_sources(generation);
        }
        self.control
            .message_service_mut()
            .clear_acceptance_reply_watch();
        self.agent.request_waits = RuntimeRequestWaits::default();
        Ok(())
    }

    /// Releases only this receipt's canonical peer pins after handoff or explicit
    /// conversation retirement. Shared failure references remain protected while
    /// another outstanding request still owns that exact context event.
    fn release_request_sources(&mut self, generation: u64) {
        let pins = self
            .agent
            .request_waits
            .recipients
            .get_mut(&generation)
            .into_iter()
            .flat_map(|slots| slots.iter_mut())
            .flat_map(|slot| {
                [slot.peer_source.take(), slot.handoff_source.take()]
                    .into_iter()
                    .flatten()
            })
            .collect::<Vec<_>>();
        for (turn, sequence) in pins {
            self.release_request_pin_if_unheld(&turn, sequence);
        }
    }

    /// Reports shared request custody without sampling or retiring native work.
    /// Ordinary receive handoff must preserve these independently owned pins.
    pub(super) fn request_peer_source_is_held(
        &self,
        turn: &str,
        sequence: mez_agent::ContextEventSequence,
    ) -> bool {
        self.agent
            .request_waits
            .recipients
            .values()
            .flatten()
            .any(|slot| {
                [slot.peer_source.as_ref(), slot.handoff_source.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|pin| pin.0 == turn && pin.1 == sequence)
            })
    }

    /// Releases only after all request and original native handoff owners retire.
    /// Native completion performs its own source-qualified release if it finishes
    /// after this request; a request cannot clear an unfinished receive's fence.
    pub(super) fn release_request_pin_if_unheld(
        &mut self,
        turn: &str,
        sequence: mez_agent::ContextEventSequence,
    ) {
        let held = self.request_peer_source_is_held(turn, sequence)
            || self.owned_child_completion_source_is_held(turn, sequence)
            || self
                .native_owned_peer_events(turn)
                .contains(&sequence.get());
        if !held && let Some(context) = self.agent_turn_contexts_mut().get_mut(turn) {
            context.release_pending_peer_message(sequence);
        }
    }

    /// Injects a stale retained source reference without fabricating acceptance,
    /// context, lifecycle, scheduler custody, or provider claims.
    #[cfg(test)]
    pub(crate) fn replace_request_handoff_reference_for_test(
        &mut self,
        turn: &str,
        sequence: mez_agent::ContextEventSequence,
    ) -> Result<()> {
        let edge = self
            .agent
            .request_waits
            .edges
            .get(turn)
            .ok_or_else(|| super::MezError::invalid_state("test wait edge missing"))?
            .clone();
        let slot = self
            .agent
            .request_waits
            .recipients
            .get_mut(&edge.generation)
            .and_then(|slots| slots.get_mut(edge.recipient))
            .ok_or_else(|| super::MezError::invalid_state("test request reservation missing"))?;
        slot.handoff_source = Some((turn.into(), sequence));
        Ok(())
    }

    /// Revokes a terminal task's subscription without erasing conversation-owned
    /// accepted request receipts or allowing a later task to inherit its edge.
    pub(super) fn retire_request_wait_edge(&mut self, turn: &str) {
        if self.agent.request_waits.edges.remove(turn).is_some() {
            self.note_request_cycle_topology_change();
        }
        self.agent.request_waits.cycles.retire(turn);
        self.note_request_cycle_retry();
        self.refresh_budget_drain_transition_notices();
    }

    /// Drops protected old-turn sources before the stopped history is copied.
    /// Accepted request receipts still belong to the original conversation.
    pub(super) fn retire_stopped_request_wait_sources(&mut self, turn: &str) {
        self.retire_request_wait_edge(turn);
        let mut sequences = BTreeSet::new();
        for slots in self.agent.request_waits.recipient_sets_mut() {
            for slot in slots {
                for source in [&mut slot.peer_source, &mut slot.handoff_source] {
                    if source.as_ref().is_some_and(|(owner, _)| owner == turn)
                        && let Some((_, sequence)) = source.take()
                    {
                        sequences.insert(sequence);
                    }
                }
                if slot.handoff_source.is_none() {
                    slot.handoff_digest = None;
                }
            }
        }
        for sequence in sequences {
            self.release_request_pin_if_unheld(turn, sequence);
        }
    }

    /// Repoint uncommitted outcomes for the output-owning conversation. Other
    /// conversations and previously frozen handoffs keep their original evidence.
    pub(super) fn bind_request_terminal_output_reference(
        &mut self,
        parent: &AgentTurnRecord,
        child_turn_id: &str,
        reference: &str,
        source: Option<mez_agent::ContextEventSequence>,
    ) {
        let waits = &mut self.agent.request_waits;
        for (generation, slots) in &mut waits.recipients {
            if !waits.requests.receipt(*generation).is_some_and(|receipt| {
                receipt.origin().agent_id.as_str() == parent.agent_id
                    && receipt.origin().conversation_id == parent.conversation_id
            }) {
                continue;
            }
            for slot in slots {
                if slot.handoff_source.is_none()
                    && slot.peer_source.is_none()
                    && slot
                        .task
                        .as_ref()
                        .is_some_and(|task| task.turn == child_turn_id)
                    && let Some(Outcome::Terminal { content }) = &mut slot.outcome
                {
                    *content = reference.to_owned();
                    slot.peer_source = source.map(|sequence| (parent.turn_id.clone(), sequence));
                }
            }
        }
    }

    /// Selected edges own context and wake settlement, not new execution.
    pub(in crate::runtime::agent) fn pending_budget_request_wait_roots(
        &self,
    ) -> impl Iterator<Item = &super::token_budget::activity::RootKey> {
        self.agent
            .request_waits
            .edges
            .values()
            .filter_map(|edge| edge.budget_root.as_ref())
    }

    #[cfg(test)]
    pub(crate) fn budget_request_wait_pending_for_tests(&self, root: &(String, String)) -> bool {
        self.pending_budget_request_wait_roots()
            .any(|owner| owner == root)
    }

    /// Exercises the genuine trusted admission transaction with a wire TTL.
    /// This test seam neither installs receipts nor supplies lifecycle proof;
    /// normal origin, registration, task, scope and resource checks still run.
    #[cfg(test)]
    pub(in crate::runtime) fn accept_tracked_message_envelope_for_tests(
        &mut self,
        turn: &AgentTurnRecord,
        envelope: Envelope,
        scope: MessageScope,
        now_ms: u64,
    ) -> mez_agent::messaging::Result<Delivery> {
        self.accept_tracked_runtime_message(turn, envelope, scope, now_ms)
    }

    /// Exposes finite owner counts to product regressions without granting mail,
    /// lifecycle, request-consumption, or scheduling authority.
    #[cfg(test)]
    pub(crate) fn tracked_message_request_usage(&self) -> ((usize, usize, usize), usize) {
        (
            self.agent.request_waits.requests.usage(),
            self.agent.request_waits.edges.len(),
        )
    }

    /// Reports actual cached body allocation and its preaccepted reservation.
    /// This content-free test view cannot create or consume a request outcome.
    #[cfg(test)]
    pub(crate) fn tracked_request_outcome_allocations_for_tests(
        &self,
    ) -> Vec<(usize, usize, usize)> {
        let mut allocations = Vec::new();
        for (generation, slots) in &self.agent.request_waits.recipients {
            let Some(receipt) = self.agent.request_waits.requests.receipt(*generation) else {
                continue;
            };
            for slot in slots {
                if let Some(Outcome::Terminal { content }) = &slot.outcome {
                    allocations.push((
                        content.len(),
                        content.capacity(),
                        receipt.handoff_bytes_per_recipient(),
                    ));
                }
            }
        }
        allocations
    }

    /// Narrows otherwise-empty admission policy for native preaccept controls.
    #[cfg(test)]
    pub(crate) fn set_tracked_message_request_limits_for_test(
        &mut self,
        limits: mez_agent::messaging::MessageRequestLimits,
    ) -> Result<()> {
        if self.agent.request_waits.requests.usage().0 != 0 {
            return Err(super::MezError::invalid_state(
                "test request owner is not empty",
            ));
        }
        self.agent.request_waits.requests = MessageRequests::with_limits(limits)?;
        Ok(())
    }
}

/// Hashes immutable native send intent without retaining another payload. Time
/// is intentionally excluded: a retry reuses the original accepted occurrence.
fn request_fingerprint(envelope: &Envelope, scope: MessageScope) -> [u8; 32] {
    use mez_agent::messaging::Recipient;
    let (kind, recipient) = match &envelope.recipient {
        Recipient::Agent(id) => ("agent", id.as_str()),
        Recipient::Pane(id) => ("pane", id.as_str()),
        Recipient::Window(id) => ("window", id.as_str()),
        Recipient::Session => ("session", ""),
        Recipient::Role(text) => ("role", text.as_str()),
        Recipient::Capability(text) => ("capability", text.as_str()),
        Recipient::Group(text) => ("group", text.as_str()),
    };
    let mut digest = Sha256::new();
    digest.update([u8::from(envelope.ttl_ms.is_some())]);
    digest.update(envelope.ttl_ms.unwrap_or(0).to_le_bytes());
    for field in [
        "mez-tracked-native-intent-v1",
        envelope.message_type.as_str(),
        kind,
        recipient,
        match scope {
            MessageScope::Project => "project",
            MessageScope::Session => "session",
        },
        envelope.content_type.as_str(),
        envelope.payload.as_str(),
        envelope.correlation_id.as_deref().unwrap_or(""),
    ] {
        digest.update((field.len() as u64).to_le_bytes());
        digest.update(field.as_bytes());
    }
    digest.finalize().into()
}

/// Truncates untrusted result excerpts at a UTF-8 boundary within byte headroom.
fn bounded_text(text: &str, bytes: usize) -> &str {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
