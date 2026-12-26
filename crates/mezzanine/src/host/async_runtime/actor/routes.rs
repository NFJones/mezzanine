//! Typed ownership for runtime side-effect delivery.

use super::receipt_frontier::{MAX_OWNERS, OrdinaryOwner};
use crate::host::async_runtime::VecDeque;
use crate::host::async_runtime::actor_types::{LiveTranscriptReceipt, TranscriptReceiptAcceptance};
use crate::runtime::{
    AsyncHookEvent, HookCompletionReceipt, PaneProcessInstance, PersistenceEvent,
    RenderInvalidationReason, RuntimeSideEffect, TranscriptWriteFailureEvidence,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

/// Bounds selection checks, not just the number of work items returned.
pub(in crate::host::async_runtime) const BOOKKEEPING_SCAN_LIMIT: usize = 64;

/// One unstarted worker offer. Dropping it before `begin` proves no child
/// was issued. Retained prompts extend that proof through authorization.
#[derive(Debug)]
pub(in crate::host::async_runtime) struct ProgramHookOffer {
    work: Option<(HookCompletionReceipt, RuntimeSideEffect)>,
    unstarted_drop: Arc<AtomicBool>,
    launch_authority: Arc<AtomicBool>,
    delivery: Option<HookDelivery>,
}

type HookReply = crate::Result<crate::runtime::RuntimeEventIngressReport>;
type HookReturn = (AsyncHookEvent, tokio::sync::oneshot::Sender<HookReply>);

/// One return path for this serial claim. Publication is synchronous; only
/// observation of the actor's reply is cancellable. No task owns a retry.
#[derive(Debug)]
pub(in crate::host::async_runtime) struct HookDelivery {
    sender: Option<tokio::sync::oneshot::Sender<HookReturn>>,
    wake: Arc<tokio::sync::Notify>,
    issued: Option<HookCompletionReceipt>,
}

impl HookDelivery {
    pub(in crate::host::async_runtime) fn issued(&mut self, receipt: HookCompletionReceipt) {
        self.issued = Some(receipt);
    }

    pub(in crate::host::async_runtime) fn publish(
        mut self,
        event: AsyncHookEvent,
    ) -> crate::Result<tokio::sync::oneshot::Receiver<HookReply>> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.issued = None;
        self.sender
            .take()
            .expect("single hook return")
            .send((event, reply))
            .map_err(|_| {
                crate::MezError::invalid_state("hook actor lost before result delivery")
            })?;
        self.wake.notify_one();
        Ok(result)
    }
}

impl Drop for HookDelivery {
    fn drop(&mut self) {
        // After launch, dropping a worker proves neither a result nor reap.
        if let Some(receipt) = self.issued.take()
            && let Some(sender) = self.sender.take()
        {
            let (reply, _) = tokio::sync::oneshot::channel();
            let _ = sender.send((
                AsyncHookEvent::ProgramRetirementUnproven {
                    receipt,
                    error: "hook worker lost after issuance".into(),
                },
                reply,
            ));
            self.wake.notify_one();
        }
    }
}

/// A retained worker may be dropped while awaiting its one-shot grant.
/// Once it commits to spawn, only an authenticated outcome may retire it.
pub(in crate::host::async_runtime) struct RetainedHookPrelaunch(Option<Arc<AtomicBool>>);

impl RetainedHookPrelaunch {
    pub(in crate::host::async_runtime) fn commit_issuance(&mut self) {
        self.0 = None;
    }
}

impl Drop for RetainedHookPrelaunch {
    fn drop(&mut self) {
        if let Some(unstarted) = &self.0 {
            unstarted.store(true, Ordering::Release);
        }
    }
}

impl ProgramHookOffer {
    pub(in crate::host::async_runtime) fn take_delivery(&mut self) -> HookDelivery {
        self.delivery
            .take()
            .expect("hook offer owns one return path")
    }

    #[cfg(test)]
    pub(in crate::host::async_runtime) fn receipt_for_test(&self) -> Option<HookCompletionReceipt> {
        self.work.as_ref().map(|(receipt, _)| receipt.clone())
    }

    pub(in crate::host::async_runtime) fn launch_authority(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.launch_authority)
    }

    pub(in crate::host::async_runtime) fn retain_prelaunch_proof(&self) -> RetainedHookPrelaunch {
        let unstarted = matches!(
            self.work.as_ref(),
            Some((
                _,
                RuntimeSideEffect::RunProgramHook {
                    continuation: Some(
                        crate::runtime::ProgramHookContinuation::RetainedPrompt { .. }
                    ),
                    ..
                }
            ))
        )
        .then(|| Arc::clone(&self.unstarted_drop));
        RetainedHookPrelaunch(unstarted)
    }

    pub(in crate::host::async_runtime) fn begin(
        mut self,
    ) -> Option<(HookCompletionReceipt, RuntimeSideEffect)> {
        self.work.take()
    }
}

impl Drop for ProgramHookOffer {
    fn drop(&mut self) {
        if self.work.is_some() {
            self.unstarted_drop.store(true, Ordering::Release);
        }
    }
}

#[derive(Debug)]
struct ClaimedProgramHook {
    receipt: HookCompletionReceipt,
    effect: RuntimeSideEffect,
    returned: tokio::sync::oneshot::Receiver<HookReturn>,
    unstarted_drop: Arc<AtomicBool>,
    launch_authority: Arc<AtomicBool>,
    prompt_observation_started: bool,
    prompt_launch: Option<Arc<AtomicBool>>,
}

/// One ordered persistence effect; recovered claims keep their original owner.
#[derive(Clone, Debug)]
struct QueuedPersistence {
    effect: RuntimeSideEffect,
    retained_audit_restore: bool,
    enqueued_at: std::time::Instant,
    queue_order: u64,
    recovered_claim: Option<u64>,
    claim_id: Option<u64>,
    history_write_id: Option<u64>,
    receipt_held: bool,
    receipt_failed: bool,
    /// The original admission is terminal; no new receipt or append is offered.
    receipt_terminal_refusal: bool,
    /// The refusal belongs only to reuse and does not prove nonpublication.
    receipt_reuse_quarantine: bool,
    receipt: TranscriptReceiptAcceptance,
    direct_submission: bool,
    /// Sticky across explicit failed-receipt recovery, even before redispatch.
    receipt_recovery_requested: bool,
}

/// One worker-owned transcript claim and its permanent-failure fence.
#[derive(Debug)]
struct ClaimedTranscript {
    id: u64,
    effect: RuntimeSideEffect,
    receipt: TranscriptReceiptAcceptance,
    direct_submission: bool,
    blocked: bool,
    attempt: Option<TranscriptWriteAttemptState>,
    /// This recovered claim already had a lateral offer in the current round.
    parallel_retry_offered: bool,
    /// Sticky uncertainty across failed or unobserved physical dispatches.
    prior_raw_possible: bool,
    /// First authenticated failure of this logical claim, not of its latest dispatch.
    first_write_failure: Option<crate::MezError>,
    completion_archive_write_failures: u8,
}

#[derive(Debug)]
struct TranscriptWriteAttemptState {
    occurrence: std::sync::Arc<()>,
    physical: std::sync::Weak<()>,
    observed: bool,
    offered_at: tokio::time::Instant,
    verification: Option<(tokio::time::Instant, tokio::sync::oneshot::Receiver<bool>)>,
    no_replay: bool,
    /// An ordered offer cannot subsequently be treated as a lateral offer.
    parallel: bool,
    /// Once all publishers have retired, a failed attempt remains for the
    /// replacement writer instead of cycling through the final drain.
    final_drain: bool,
}

impl ClaimedTranscript {
    /// A terminal refusal has no live worker or possible RAW mutation, but
    /// retains its original receipt and all potentially aliased dependencies.
    fn parked_ordinary_name(&self) -> Option<String> {
        if self.blocked
            && !self.prior_raw_possible
            && self.first_write_failure.is_some()
            && self
                .attempt
                .as_ref()
                .is_some_and(|attempt| attempt.observed && !attempt.final_drain)
        {
            OrdinaryOwner::from_effect(&self.effect)?;
            RuntimeSideEffectRouter::transcript_mutation_conversation(&self.effect)
                .map(str::to_ascii_lowercase)
        } else {
            None
        }
    }
}

#[derive(Debug)]
struct ClaimedHistoryWrite {
    owner: HistoryWriteOwner,
    occurrence: Arc<()>,
    physical: std::sync::Weak<()>,
    original: Option<Box<QueuedPersistence>>,
    custody: Arc<HistoryWriteCustody>,
}

/// Shared by all descriptors in a physical history batch. An issued write
/// without an exact outcome keeps its original fence.
#[derive(Debug, Default)]
pub(in crate::host::async_runtime) struct HistoryWriteCustody {
    pub(in crate::host::async_runtime) started: AtomicBool,
    pub(in crate::host::async_runtime) parked: AtomicBool,
    /// Deny even the recovery-capable conversation lock for this presentation.
    pub(in crate::host::async_runtime) reuse_presentation_refused: AtomicBool,
    /// Folded conversation IDs a checkpoint may validate but not recover or change.
    pub(in crate::host::async_runtime) checkpoint_protected: BTreeSet<String>,
    /// Reject a previously queued saved-session operation without entering storage.
    pub(in crate::host::async_runtime) reuse_archive_refused: bool,
    // A replay descriptor owns an attempt pin. The writer drops the spare
    // reference on issuance; only its actual attempt can keep the pin live.
    replay_offer: std::sync::Mutex<Option<Box<QueuedPersistence>>>,
    /// Retention and presentation publish results before the blocking guard drops.
    pub(in crate::host::async_runtime) outcome: OnceLock<PersistenceEvent>,
    /// Recorded before blocking dispatch, so even loss of both the callback
    /// and its waiter leaves an authenticated recovery route.
    pub(in crate::host::async_runtime) presentation: OnceLock<(
        mez_transcript_store::store::PresentationAttempt,
        Vec<u64>,
        usize,
    )>,
}

#[derive(Debug)]
enum HistoryWriteScope {
    Conversation(String),
    Conversations(std::collections::BTreeSet<String>),
    Shared,
    /// Retention skips these names before quarantine or taking a recovery-capable lock.
    Retention(std::collections::BTreeSet<String>),
}

#[derive(Debug)]
enum HistoryWriteOwner {
    Archive(String, crate::runtime::SessionArchiveOperation),
    Retention(bool),
    ReplayEpoch(crate::runtime::RuntimeReplayEpochPublication, u8),
    Metadata(String, u64, std::path::PathBuf),
    Presentation(String, std::path::PathBuf, u64, usize),
    Steering(String, std::path::PathBuf, u64),
}

/// An in-memory witness for one physical dispatch, not a receipt generation.
#[derive(Debug)]
pub(in crate::host::async_runtime) struct TranscriptWriteAttempt {
    pub(in crate::host::async_runtime) claim_id: u64,
    pub(in crate::host::async_runtime) occurrence: std::sync::Arc<()>,
    /// Transferred into the blocking closure; the actor has only a weak handle.
    pub(in crate::host::async_runtime) physical: std::sync::Arc<()>,
    /// The admitted physical journal, shared with the original logical claim.
    pub(in crate::host::async_runtime) receipt: Option<Arc<LiveTranscriptReceipt>>,
    /// The actor selected this attempt for the concurrent ordinary lane.
    pub(in crate::host::async_runtime) parallel: bool,
    pub(in crate::host::async_runtime) history: Option<Arc<HistoryWriteCustody>>,
    /// A reuse terminal append may be verified, but never written twice.
    pub(in crate::host::async_runtime) no_replay: bool,
}

impl TranscriptWriteAttempt {
    /// Mark a history offer before entering work that could mutate storage.
    pub(in crate::host::async_runtime) fn begin_history_write(&self) {
        if let Some(custody) = &self.history {
            custody.started.store(true, Ordering::Release);
            custody
                .replay_offer
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
        }
    }
}

/// One ordered persistence effect and its optional transcript claim identity.
#[cfg(test)]
pub(in crate::host::async_runtime) type PersistenceClaim = (RuntimeSideEffect, Option<u64>);

/// One production writer effect and its optional transcript dispatch witness.
pub(in crate::host::async_runtime) type PersistenceAttempt =
    (RuntimeSideEffect, Option<TranscriptWriteAttempt>);

/// Offers and the actor's shutdown-drain verdict at the same observation point.
pub(in crate::host::async_runtime) type PersistenceDrain = (Vec<PersistenceAttempt>, bool);

/// Dedicated worker-owned work that can be drained without inspecting the
/// compatibility queue used by unrelated runtime services.
#[derive(Debug, Default)]
pub(crate) struct RuntimeSideEffectRouter {
    clipboard: VecDeque<RuntimeSideEffect>,
    hooks: VecDeque<RuntimeSideEffect>,
    claimed_hook: Option<ClaimedProgramHook>,
    /// Adoption can retire the claim before reconciliation and any transcript
    /// admission have replied. Keep the serial slot fenced through that reply.
    hook_reconciliation: Option<crate::Result<tokio::sync::oneshot::Receiver<HookReply>>>,
    hook_application_error: Option<crate::MezError>,
    hook_receipt_failure: Option<Arc<OnceLock<crate::MezError>>>,
    #[cfg(test)]
    pub(in crate::host::async_runtime) overflow_joined_hook_for_test: bool,
    #[cfg(test)]
    pub(in crate::host::async_runtime) joined_hook_transcript_for_test: Option<RuntimeSideEffect>,
    #[cfg(test)]
    pub(in crate::host::async_runtime) hold_duplicate_for_test: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    render_order: VecDeque<crate::host::async_runtime::ClientId>,
    renders: HashMap<crate::host::async_runtime::ClientId, RenderInvalidationReason>,
    flush_order: VecDeque<crate::host::async_runtime::ClientId>,
    flushes: HashMap<crate::host::async_runtime::ClientId, RuntimeSideEffect>,
    pane_processes: BTreeMap<PaneProcessInstance, VecDeque<RuntimeSideEffect>>,
    persistence: VecDeque<QueuedPersistence>,
    /// Last audit-bearing batch removed from the queue. A lost observer is
    /// not proof that all of its original writes returned.
    audit_batch_finished: Option<Arc<AtomicBool>>,
    audit_predecessor_unproven: bool,
    /// A checked prefix of held or dependent ordinary appends. Mutations that
    /// can change its eligibility discard the prefix before the next offer.
    parallel_append_scan: (usize, Vec<OrdinaryOwner>, Option<usize>),
    /// Ordered transcript effects claimed by a worker but not yet acknowledged.
    claimed_transcripts: VecDeque<ClaimedTranscript>,
    /// Terminal pre-RAW claims still own their original effects and fences but
    /// have no worker or retry to consider in the active scan.
    parked_transcripts: BTreeMap<u64, ClaimedTranscript>,
    parked_transcript_names: BTreeSet<String>,
    /// Deny-only mirror of live history quarantine, including issued reads.
    reuse_quarantined_names: BTreeSet<String>,
    /// Earliest in-queue terminal admission fence per potentially aliased name.
    terminal_receipt_fences: BTreeMap<String, u64>,
    /// Contiguous refusal prefix, whether it spans handles, and whether it
    /// includes any refusal subject to the existing native or MCP policy.
    terminal_prefix: (usize, bool, bool),
    /// One count per queued mutation or original claim. A recovered queue
    /// entry borrows its original claim's fence rather than adding another.
    transcript_fences: HashMap<String, usize>,
    /// Only the single supervised reader can own a lateral offer. Do not
    /// retain it after its issuance and returned evidence have been dropped.
    independent_read: Option<(String, std::sync::Weak<AtomicBool>)>,
    bookkeeping_reader_cursor: usize,
    /// Continue only across a prefix already examined by the ordered writer.
    bookkeeping_writer_cursor: usize,
    next_transcript_claim_id: u64,
    next_persistence_queue_order: u64,
    /// Only a never-started history offer can return to the queue.
    claimed_history_writes: HashMap<u64, ClaimedHistoryWrite>,
    /// Pending occurrences from enqueue through authenticated settlement. The
    /// watermark is the last receipt queued before this write.
    history_write_fences: BTreeMap<u64, (u64, HistoryWriteScope)>,
    /// Process-local history write occurrences never allocate durable receipt IDs.
    next_history_write_id: u64,
    /// Fresh or explicitly retried receipts awaiting off-actor enrollment.
    /// The queued descriptor remains held until the exact receipt settles.
    unscheduled_transcript_receipts: BTreeMap<u64, RuntimeSideEffect>,
    /// The current in-process admission dispatch for each issued receipt claim.
    transcript_receipt_dispatches: BTreeMap<u64, Arc<()>>,
    /// A held ordinary claim retains its reservation across a failed admission.
    /// A successful callback transfers custody to the selected journal instead.
    receipt_admission_slots: BTreeMap<u64, Arc<tokio::sync::OwnedSemaphorePermit>>,
    /// No-slot admissions in claim order. None awaits authenticated refusal;
    /// Some retains the original service proposal for a writer-driven retry.
    receipt_capacity_waiters: BTreeMap<u64, Option<RuntimeSideEffect>>,
    commands: VecDeque<RuntimeSideEffect>,
    provider: VecDeque<RuntimeSideEffect>,
    status: VecDeque<RuntimeSideEffect>,
    timers: VecDeque<RuntimeSideEffect>,
}

impl RuntimeSideEffectRouter {
    /// Returns the number of worker-owned clipboard reads waiting for delivery.
    pub(super) fn len(&self) -> usize {
        self.clipboard
            .len()
            .saturating_add(self.hooks.len())
            .saturating_add(self.renders.len())
            .saturating_add(self.flushes.len())
            .saturating_add(
                self.pane_processes
                    .values()
                    .map(VecDeque::len)
                    .sum::<usize>(),
            )
            .saturating_add(self.persistence.len())
            .saturating_add(self.commands.len())
            .saturating_add(self.provider.len())
            .saturating_add(self.status.len())
            .saturating_add(self.timers.len())
    }

    /// Returns queued work competing for the shared transient admission bound.
    ///
    /// Persistence owns a dedicated worker lane and cannot be dropped or
    /// replayed after an actor event applies, so it is intentionally excluded
    /// from the transient dispatch budget.
    pub(super) fn non_persistence_len(&self) -> usize {
        self.len().saturating_sub(self.persistence.len())
    }

    /// Returns whether no dedicated worker-owned work remains.
    pub(super) fn is_empty(&self) -> bool {
        self.clipboard.is_empty()
            && self.hooks.is_empty()
            && self.renders.is_empty()
            && self.flushes.is_empty()
            && self.pane_processes.values().all(VecDeque::is_empty)
            && self.persistence.is_empty()
            && self.commands.is_empty()
            && self.provider.is_empty()
            && self.status.is_empty()
            && self.timers.is_empty()
    }

    /// Summarizes every routed family for aggregate capacity diagnostics.
    pub(super) fn kind_summary(&self) -> String {
        let mut counts = BTreeMap::<&'static str, usize>::new();
        let mut record = |effect: &RuntimeSideEffect| {
            let kind = super::coalesce::runtime_side_effect_kind(effect);
            *counts.entry(kind).or_default() = counts
                .get(kind)
                .copied()
                .unwrap_or_default()
                .saturating_add(1);
        };
        for lane in [
            &self.clipboard,
            &self.commands,
            &self.hooks,
            &self.provider,
            &self.status,
            &self.timers,
        ] {
            for effect in lane {
                record(effect);
            }
        }
        for queued in &self.persistence {
            record(&queued.effect);
        }
        for lane in self.pane_processes.values() {
            for effect in lane {
                record(effect);
            }
        }
        if !self.renders.is_empty() {
            counts.insert("render-client", self.renders.len());
        }
        if !self.flushes.is_empty() {
            counts.insert("flush-client-output", self.flushes.len());
        }
        if counts.is_empty() {
            return "none".to_string();
        }
        counts
            .into_iter()
            .map(|(kind, count)| format!("{kind}:{count}"))
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Enqueues one bounded host clipboard read for its sole owning worker.
    pub(super) fn push_clipboard(&mut self, effect: RuntimeSideEffect) {
        debug_assert!(matches!(
            effect,
            RuntimeSideEffect::ReadHostClipboard { .. }
        ));
        self.clipboard.push_back(effect);
    }

    /// Enqueues one program hook for its sole owning worker.
    pub(super) fn push_hook(&mut self, effect: RuntimeSideEffect) {
        debug_assert!(matches!(effect, RuntimeSideEffect::RunProgramHook { .. }));
        self.hooks.push_back(effect);
    }

    /// Coalesces one render invalidation into the newest pending request for
    /// the exact client while preserving first-admission order between clients.
    pub(super) fn push_render(
        &mut self,
        client_id: crate::host::async_runtime::ClientId,
        reason: RenderInvalidationReason,
    ) -> bool {
        if let Some(queued_reason) = self.renders.get_mut(&client_id) {
            *queued_reason =
                super::coalesce::coalesce_render_invalidation_reason(*queued_reason, reason);
            return true;
        }
        self.render_order.push_back(client_id.clone());
        self.renders.insert(client_id, reason);
        false
    }

    /// Replaces a pending full client-output frame for the exact client while
    /// retaining the client's original worker-admission position.
    pub(super) fn push_flush(&mut self, effect: RuntimeSideEffect) -> bool {
        let RuntimeSideEffect::FlushClientOutput { client_id, .. } = &effect else {
            debug_assert!(false, "flush route received a non-flush effect");
            return false;
        };
        let client_id = client_id.clone();
        if self.flushes.insert(client_id.clone(), effect).is_some() {
            return true;
        }
        self.flush_order.push_back(client_id);
        false
    }

    /// Merges an incoming render invalidation only when this client already
    /// owns a pending routed request. Same-batch coalescing remains with the
    /// enqueue transaction so rejected work is not admitted prematurely.
    pub(super) fn coalesce_pending_render(
        &mut self,
        client_id: &crate::host::async_runtime::ClientId,
        reason: RenderInvalidationReason,
    ) -> bool {
        let Some(queued_reason) = self.renders.get_mut(client_id) else {
            return false;
        };
        *queued_reason =
            super::coalesce::coalesce_render_invalidation_reason(*queued_reason, reason);
        true
    }

    /// Returns whether one exact client has a pending render invalidation.
    pub(super) fn has_pending_render(
        &self,
        client_id: &crate::host::async_runtime::ClientId,
    ) -> bool {
        self.renders.contains_key(client_id)
    }

    /// Replaces an incoming full frame only when this client already owns a
    /// pending routed frame. The replacement is safe because full frames are
    /// level-triggered presentation snapshots.
    pub(super) fn coalesce_pending_flush(&mut self, effect: RuntimeSideEffect) -> bool {
        let RuntimeSideEffect::FlushClientOutput { client_id, .. } = &effect else {
            debug_assert!(false, "flush coalescing received a non-flush effect");
            return false;
        };
        let Some(queued) = self.flushes.get_mut(client_id) else {
            return false;
        };
        *queued = effect;
        true
    }

    /// Replaces a pending registry update for the same registry session while
    /// preserving its original persistence-worker admission position.
    pub(super) fn coalesce_pending_registry(
        &mut self,
        registry: &crate::storage::registry::SessionRegistry,
        session_id: &str,
        effect: &mut Option<RuntimeSideEffect>,
    ) -> bool {
        self.persistence.iter_mut().any(|queued| {
            let RuntimeSideEffect::PersistRegistry {
                registry: queued_registry,
                update,
            } = &mut queued.effect
            else {
                return false;
            };
            if queued_registry != registry
                || super::coalesce::registry_update_session_id(update) != session_id
            {
                return false;
            }
            let Some(replacement) = effect.take() else {
                return false;
            };
            queued.effect = replacement;
            true
        })
    }

    /// Removes one pending repaint request so bounded overflow can retain the
    /// existing compensation contract after client work moved out of the
    /// compatibility queue.
    pub(super) fn pop_droppable_repaint(&mut self) -> Option<RuntimeSideEffect> {
        if let Some(client_id) = self.render_order.pop_front()
            && let Some(reason) = self.renders.remove(&client_id)
        {
            return Some(RuntimeSideEffect::RenderClient { client_id, reason });
        }
        if let Some(client_id) = self.flush_order.pop_front() {
            return self.flushes.remove(&client_id);
        }
        None
    }

    /// Enqueues one exact-process operation in its owning worker's FIFO.
    pub(super) fn push_pane_process(&mut self, effect: RuntimeSideEffect) {
        let RuntimeSideEffect::PaneProcessIo {
            instance,
            effect: pane_effect,
        } = &effect
        else {
            debug_assert!(false, "exact pane route received a non-pane effect");
            return;
        };
        let queue = self.pane_processes.entry(instance.clone()).or_default();
        if matches!(
            pane_effect,
            crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery } if delivery.priority
        ) {
            queue.push_front(effect);
        } else {
            queue.push_back(effect);
        }
    }

    /// Cancels one exact-process shell delivery before it reaches its worker.
    pub(super) fn cancel_pane_process_shell_input(
        &mut self,
        instance: &PaneProcessInstance,
        delivery_id: &str,
        exact_process: bool,
        effect: RuntimeSideEffect,
    ) {
        let queue = self.pane_processes.entry(instance.clone()).or_default();
        queue.retain(|queued| {
            !matches!(
                queued,
                RuntimeSideEffect::PaneProcessIo {
                    instance: queued_instance,
                    effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
                } if queued_instance == instance
                    && delivery.delivery_id.as_deref() == Some(delivery_id)
                    && (!exact_process || delivery.write_failure_marker().is_some())
            )
        });
        queue.push_front(effect);
    }

    /// Retracts a matching control and any still-queued marked writes, leaving
    /// ordinary input and all lease controls in their existing order. A cancel
    /// still at the service source must retract actor-owned writes as well.
    pub(super) fn take_exact_shell_input_cancellation(
        &mut self,
        instance: &PaneProcessInstance,
        marker: &str,
        source_cancelled: bool,
    ) -> (bool, usize) {
        use crate::runtime::PaneProcessIoEffect::{CancelShellInput, WriteShellInput};
        let Some(queue) = self.pane_processes.get_mut(instance) else {
            return (source_cancelled, 0);
        };
        let is_cancel = |queued: &RuntimeSideEffect| {
            matches!(queued, RuntimeSideEffect::PaneProcessIo {
                instance: target,
                effect: CancelShellInput { delivery_id, exact_process: true },
            } if target == instance && delivery_id == marker)
        };
        if !source_cancelled && !queue.iter().any(is_cancel) {
            return (false, 0);
        }
        let before = queue.len();
        queue.retain(|queued| {
            !is_cancel(queued)
                && !matches!(queued, RuntimeSideEffect::PaneProcessIo {
                instance: target,
                effect: WriteShellInput { delivery },
            } if target == instance && delivery.write_failure_marker() == Some(marker))
        });
        let removed = before - queue.len();
        if queue.is_empty() {
            self.pane_processes.remove(instance);
        }
        (true, removed)
    }

    /// Takes one exact-process FIFO for actor-owned lease arbitration.
    pub(super) fn take_pane_process(
        &mut self,
        instance: &PaneProcessInstance,
    ) -> VecDeque<RuntimeSideEffect> {
        self.pane_processes.remove(instance).unwrap_or_default()
    }

    /// Takes queues for the pane-ID compatibility adapter. A queue carrying
    /// an exact shell write or cancel stays intact for its generation-bound worker;
    /// the compatibility drain cannot consume its lease controls either.
    pub(super) fn take_pane_processes_for_pane(
        &mut self,
        pane_id: &str,
    ) -> VecDeque<RuntimeSideEffect> {
        let instances = self
            .pane_processes
            .iter()
            .filter(|(instance, queue)| {
                instance.pane_id == pane_id
                    && !queue.iter().any(|effect| {
                        matches!(effect, RuntimeSideEffect::PaneProcessIo {
                            effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
                            ..
                        } if delivery.exact_write_failure)
                            || matches!(effect, RuntimeSideEffect::PaneProcessIo {
                                effect: crate::runtime::PaneProcessIoEffect::CancelShellInput { exact_process: true, .. },
                                ..
                            })
                    })
            })
            .map(|(instance, _)| instance.clone())
            .collect::<Vec<_>>();
        let mut effects = VecDeque::new();
        for instance in instances {
            effects.extend(self.take_pane_process(&instance));
        }
        effects
    }

    /// Restores retained exact-process work after actor-owned arbitration.
    pub(super) fn restore_pane_process(
        &mut self,
        instance: PaneProcessInstance,
        effects: VecDeque<RuntimeSideEffect>,
    ) {
        if !effects.is_empty() {
            self.pane_processes.insert(instance, effects);
        }
    }

    /// Enqueues one durable persistence operation for its sole owning worker.
    /// Returns whether an unissued history fence was superseded.
    pub(super) fn push_persistence(&mut self, effect: RuntimeSideEffect) -> bool {
        debug_assert!(matches!(
            effect,
            RuntimeSideEffect::Persist { .. }
                | RuntimeSideEffect::PersistConfig { .. }
                | RuntimeSideEffect::MaintainRevokedHomes { .. }
                | RuntimeSideEffect::PersistAuditLog { .. }
                | RuntimeSideEffect::PersistTrackedAuditLog { .. }
                | RuntimeSideEffect::PersistTranscriptEntries { .. }
                | RuntimeSideEffect::PersistInitialTranscript { .. }
                | RuntimeSideEffect::PersistReplayEpoch { .. }
                | RuntimeSideEffect::PersistAgentSessionMetadata { .. }
                | RuntimeSideEffect::PersistPresentationEntries { .. }
                | RuntimeSideEffect::PersistSteeringPresentation { .. }
                | RuntimeSideEffect::PersistSessionArchive { .. }
                | RuntimeSideEffect::PersistSavedSessionRetention { .. }
                | RuntimeSideEffect::PersistPromptHistory { .. }
                | RuntimeSideEffect::PersistCommandPromptHistory { .. }
                | RuntimeSideEffect::PersistTokenUsage { .. }
                | RuntimeSideEffect::PersistExternalSourceRetirement { .. }
                | RuntimeSideEffect::PersistExternalSourceRenewal { .. }
                | RuntimeSideEffect::SettleAgentProviderPersistence { .. }
                | RuntimeSideEffect::PersistRegistry { .. }
        ));
        let mut superseded_history_write = false;
        if let RuntimeSideEffect::PersistAgentSessionMetadata {
            mezzanine_session_id,
            generation,
            ..
        } = &effect
            && let Some((position, queued_generation)) = self
                .persistence
                .iter()
                .enumerate()
                .find_map(|(position, queued)| match &queued.effect {
                    RuntimeSideEffect::PersistAgentSessionMetadata {
                        mezzanine_session_id: queued_session_id,
                        generation: queued_generation,
                        ..
                    } if queued_session_id == mezzanine_session_id => {
                        Some((position, *queued_generation))
                    }
                    _ => None,
                })
        {
            if queued_generation >= *generation {
                return false;
            }
            if let Some(id) = self
                .remove_queued_persistence(position)
                .and_then(|queued| queued.history_write_id)
            {
                self.history_write_fences.remove(&id);
                superseded_history_write = true;
            }
        }
        let claim_id = if matches!(
            effect,
            RuntimeSideEffect::PersistTranscriptEntries { .. }
                | RuntimeSideEffect::PersistInitialTranscript { .. }
        ) {
            if self.next_transcript_claim_id == 0 {
                use rand::RngExt;
                self.next_transcript_claim_id = rand::rng().random_range(1..=u64::MAX / 2);
            }
            self.next_transcript_claim_id = self
                .next_transcript_claim_id
                .checked_add(1)
                .expect("transcript claim id exhausted");
            Some(self.next_transcript_claim_id)
        } else {
            None
        };
        if let Some(conversation) = Self::transcript_mutation_conversation(&effect) {
            self.bookkeeping_writer_cursor = 0;
            if let Some((target, witness)) = &self.independent_read
                && target == conversation
                && let Some(witness) = witness.upgrade()
            {
                witness.store(true, Ordering::Release);
            }
            *self
                .transcript_fences
                .entry(conversation.to_owned())
                .or_default() += 1;
        }
        if let Some(id) = claim_id {
            self.unscheduled_transcript_receipts
                .insert(id, effect.clone());
        }
        let scope = match &effect {
            RuntimeSideEffect::PersistSessionArchive {
                store,
                conversation_id,
                ..
            } => Some(Self::history_write_scope(store, conversation_id)),
            RuntimeSideEffect::PersistSavedSessionRetention {
                protected_conversation_ids,
                ..
            } => Some(HistoryWriteScope::Retention(
                protected_conversation_ids
                    .iter()
                    .map(|id| id.to_ascii_lowercase())
                    .collect(),
            )),
            RuntimeSideEffect::PersistReplayEpoch { attempt } => attempt
                .work()
                .storage_conversation()
                .map(|(store, id)| Self::history_write_scope(store, id)),
            RuntimeSideEffect::PersistAgentSessionMetadata { store, records, .. } => {
                if records
                    .iter()
                    .any(|record| store.conversation_uses_shared_namespace(&record.conversation_id))
                {
                    Some(HistoryWriteScope::Shared)
                } else {
                    Some(HistoryWriteScope::Conversations(
                        records
                            .iter()
                            .map(|record| record.conversation_id.to_ascii_lowercase())
                            .collect(),
                    ))
                }
            }
            RuntimeSideEffect::PersistPresentationEntries { store, entries, .. } => entries
                .first()
                .map(|entry| Self::history_write_scope(store, &entry.conversation_id)),
            RuntimeSideEffect::PersistSteeringPresentation { store, entry, .. } => {
                Some(Self::history_write_scope(store, &entry.conversation_id))
            }
            _ => None,
        };
        let history_write_id = scope.map(|scope| {
            self.next_history_write_id = self
                .next_history_write_id
                .checked_add(1)
                .expect("history write occurrence id exhausted");
            let id = self.next_history_write_id;
            self.history_write_fences
                .insert(id, (self.next_transcript_claim_id, scope));
            id
        });
        self.next_persistence_queue_order = self
            .next_persistence_queue_order
            .checked_add(1)
            .expect("persistence queue order exhausted");
        self.persistence.push_back(QueuedPersistence {
            effect,
            retained_audit_restore: false,
            enqueued_at: std::time::Instant::now(),
            queue_order: self.next_persistence_queue_order,
            recovered_claim: None,
            claim_id,
            history_write_id,
            receipt_held: claim_id.is_some(),
            receipt_failed: false,
            receipt_terminal_refusal: false,
            receipt_reuse_quarantine: false,
            receipt: None,
            direct_submission: false,
            receipt_recovery_requested: false,
        });
        superseded_history_write
    }

    #[cfg(test)]
    pub(super) fn inspect_queued_persistence_for_tests(
        &self,
        limit: usize,
    ) -> Vec<RuntimeSideEffect> {
        self.persistence
            .iter()
            .take(limit)
            .map(|queued| queued.effect.clone())
            .collect()
    }

    /// Observes the first descriptor after the retained refusal prefix.
    #[cfg(test)]
    pub(super) fn first_nonrefused_persistence_for_tests(&self) -> Option<&RuntimeSideEffect> {
        self.persistence
            .iter()
            .find(|queued| !queued.receipt_terminal_refusal)
            .map(|queued| &queued.effect)
    }

    /// Reports only the ordered queue head, not the eligibility of lateral offers.
    pub(super) fn persistence_queue_head(&self) -> Option<(u64, &'static str)> {
        let head = self.persistence.front()?;
        let state = if head.receipt_held {
            if head.receipt_failed {
                "receipt_refused"
            } else {
                "receipt_pending"
            }
        } else {
            "queued"
        };
        let age_ms = u64::try_from(head.enqueued_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        Some((age_ms, state))
    }

    /// Mark the last admission before yielding. The exact descriptor remains
    /// at this position until joined, even if a drained batch is dropped.
    pub(super) fn retain_audit_restore(
        &mut self,
        receipt: &crate::security::audit::AuditAppendReceipt,
    ) {
        let queued = self
            .persistence
            .iter_mut()
            .rev()
            .find(|queued| {
                matches!(&queued.effect, RuntimeSideEffect::PersistTrackedAuditLog { work }
                    if work.receipt().as_ref().is_ok_and(|original| original == receipt))
            })
            .expect("the exact audit work was queued before retention");
        queued.retained_audit_restore = true;
    }

    pub(super) fn remove_audit_restore(
        &mut self,
        receipt: &crate::security::audit::AuditAppendReceipt,
    ) {
        if let Some(index) = self.persistence.iter().position(|queued| {
            queued.retained_audit_restore
                && matches!(&queued.effect, RuntimeSideEffect::PersistTrackedAuditLog { work }
                        if work.receipt().as_ref().is_ok_and(|original| original == receipt))
        }) {
            self.remove_queued_persistence(index);
        }
    }

    /// An unresolved live batch may still return. Once the sole consumer
    /// drops it without proof, do not infer completion or replay its writes.
    pub(super) fn audit_predecessor_unproven(&self) -> bool {
        self.audit_predecessor_unproven
            || self.audit_batch_finished.as_ref().is_some_and(|batch| {
                Arc::strong_count(batch) == 1 && !batch.load(Ordering::Acquire)
            })
    }

    fn audit_predecessor_finished(&self) -> bool {
        !self.audit_predecessor_unproven
            && self
                .audit_batch_finished
                .as_ref()
                .is_none_or(|batch| batch.load(Ordering::Acquire))
    }

    fn is_audit_write(effect: &RuntimeSideEffect) -> bool {
        matches!(
            effect,
            RuntimeSideEffect::PersistAuditLog { .. }
                | RuntimeSideEffect::PersistTrackedAuditLog { .. }
        )
    }

    /// Direct submissions have no service-owned sequence ledger to retain on rejection.
    pub(super) fn mark_direct_transcript_claims_after(&mut self, previous_id: u64) {
        for queued in &mut self.persistence {
            if queued.claim_id.is_some_and(|id| id > previous_id) {
                queued.direct_submission = true;
            }
        }
    }

    /// Reports real receipt inhibition to directly driven actor workflow tests.
    /// This read-only view cannot release a claim or fabricate worker evidence.
    #[cfg(test)]
    pub(super) fn has_held_transcript_receipts(&self) -> bool {
        self.persistence.iter().any(|queued| queued.receipt_held)
    }

    /// Observes one held ordinary receipt without mutating its queue or retry state.
    #[cfg(test)]
    pub(super) fn held_transcript_receipt_for_tests(
        &self,
        id: u64,
        path: &std::path::Path,
    ) -> Option<(&crate::storage::transcript::TranscriptAppendBatch, bool)> {
        self.persistence.iter().find_map(|queued| {
            if queued.claim_id == Some(id)
                && queued.receipt_held
                && !queued.direct_submission
                && let RuntimeSideEffect::PersistTranscriptEntries {
                    path: target,
                    batch,
                    ..
                } = &queued.effect
                && target == path
            {
                Some((batch, queued.receipt_failed))
            } else {
                None
            }
        })
    }

    /// Holds an exact unclaimed append for the route-level admission regression.
    #[cfg(test)]
    pub(super) fn hold_transcript_receipt(&mut self, id: u64) -> bool {
        let Some(queued) = self
            .persistence
            .iter_mut()
            .find(|queued| queued.claim_id == Some(id) && queued.recovered_claim.is_none())
        else {
            return false;
        };
        queued.receipt_held = true;
        self.bookkeeping_writer_cursor = 0;
        self.parallel_append_scan = Default::default();
        true
    }

    /// Consumes only the issued dispatch, not a scalar ID or an older retry.
    /// Returns whether it was a first ordinary service-owned admission. This
    /// is routing provenance, not evidence about writes made by the store.
    pub(super) fn finish_dispatched_transcript_receipt(
        &mut self,
        id: u64,
        dispatch: Option<&Arc<()>>,
        accepted: bool,
        receipt: TranscriptReceiptAcceptance,
        capacity_refused: bool,
    ) -> Option<bool> {
        if !self
            .transcript_receipt_dispatches
            .get(&id)
            .zip(dispatch)
            .is_some_and(|(expected, actual)| Arc::ptr_eq(expected, actual))
        {
            return None;
        }
        let first_service_admission = self.persistence.iter().any(|queued| {
            queued.claim_id == Some(id)
                && queued.receipt_held
                && !queued.direct_submission
                && !queued.receipt_recovery_requested
                && matches!(
                    queued.effect,
                    RuntimeSideEffect::PersistTranscriptEntries { .. }
                )
        });
        self.transcript_receipt_dispatches.remove(&id);
        self.finish_transcript_receipt_with_selection(id, accepted, receipt, capacity_refused)
            .then_some(first_service_admission)
    }

    /// Parks an authenticated journal result without offering the RAW append.
    /// The descriptor and durable journal remain fenced; no live slot is owed
    /// once the receipt worker has returned and no append may be issued.
    pub(super) fn park_admitted_reuse_receipt(&mut self, id: u64) -> bool {
        let Some(queued) = self.persistence.iter_mut().find(|queued| {
            queued.claim_id == Some(id)
                && !queued.receipt_held
                && queued.recovered_claim.is_none()
                && Self::transcript_mutation_conversation(&queued.effect).is_some_and(|name| {
                    self.reuse_quarantined_names
                        .contains(&name.to_ascii_lowercase())
                })
        }) else {
            return false;
        };
        queued.receipt_held = true;
        queued.receipt = None;
        self.retain_reuse_receipt_quarantine(id);
        true
    }

    /// Releases an exact fsynced receipt; a failed service append stays held
    /// with its sequence owner until explicit worker-recovery admission.
    #[cfg(test)]
    pub(super) fn finish_transcript_receipt(&mut self, id: u64, accepted: bool) -> bool {
        self.finish_transcript_receipt_with_selection(id, accepted, None, false)
    }

    fn finish_transcript_receipt_with_selection(
        &mut self,
        id: u64,
        accepted: bool,
        receipt: TranscriptReceiptAcceptance,
        capacity_refused: bool,
    ) -> bool {
        let was_waiting_for_capacity = self.receipt_capacity_waiters.remove(&id).is_some();
        let Some(position) = self
            .persistence
            .iter()
            .position(|queued| queued.claim_id == Some(id) && queued.receipt_held)
        else {
            return false;
        };
        self.unscheduled_transcript_receipts.remove(&id);
        if accepted {
            self.receipt_admission_slots.remove(&id);
            // Only a change inside the examined prefix can invalidate it.
            if position < self.parallel_append_scan.0 {
                self.parallel_append_scan = Default::default();
            }
            self.persistence[position].receipt = receipt;
            self.persistence[position].receipt_held = false;
            self.persistence[position].receipt_failed = false;
        } else if self.persistence[position].direct_submission {
            let queued = self
                .remove_queued_persistence(position)
                .expect("located receipt owner");
            self.release_transcript_fence(&queued.effect);
        } else {
            self.persistence[position].receipt_failed = true;
            if capacity_refused && was_waiting_for_capacity {
                self.receipt_capacity_waiters
                    .insert(id, Some(self.persistence[position].effect.clone()));
            }
        }
        true
    }

    /// Borrows the exact failed proposal after its dispatch was authenticated.
    pub(super) fn refused_service_receipt(&self, id: u64) -> Option<&RuntimeSideEffect> {
        self.persistence
            .iter()
            .find(|queued| {
                queued.claim_id == Some(id)
                    && queued.receipt_held
                    && queued.receipt_failed
                    && !queued.direct_submission
                    && !queued.receipt_recovery_requested
            })
            .map(|queued| &queued.effect)
    }

    /// Retains a pre-publication refusal with existing native and MCP policy.
    pub(super) fn retain_original_receipt_refusal(&mut self, id: u64) {
        self.retain_terminal_receipt(id, false);
    }

    /// Retains an uncertain original reuse admission without authorizing retry.
    pub(super) fn retain_reuse_receipt_quarantine(&mut self, id: u64) {
        self.retain_terminal_receipt(id, true);
    }

    fn retain_terminal_receipt(&mut self, id: u64, reuse_only: bool) {
        if let Some(queued) = self
            .persistence
            .iter_mut()
            .find(|queued| queued.claim_id == Some(id))
        {
            queued.receipt_terminal_refusal = true;
            queued.receipt_reuse_quarantine = reuse_only;
            self.terminal_prefix = Default::default();
            self.receipt_admission_slots.remove(&id);
            if let Some(owner) = OrdinaryOwner::refused(&queued.effect) {
                let first = self
                    .terminal_receipt_fences
                    .entry(owner.folded_conversation().to_owned())
                    .or_insert(queued.queue_order);
                *first = (*first).min(queued.queue_order);
                self.parallel_append_scan = Default::default();
            }
        }
    }

    /// Makes failed service-owned receipts eligible for one explicit recovery attempt.
    /// Never releases them to the persistence worker without a successful sync.
    pub(super) fn retry_failed_transcript_receipts(&mut self) -> usize {
        let mut count = 0;
        for queued in &mut self.persistence {
            if queued.receipt_held
                && queued.receipt_failed
                && !queued.receipt_terminal_refusal
                && queued.receipt.is_none()
                && let Some(id) = queued.claim_id
                && !self.receipt_capacity_waiters.contains_key(&id)
                && !self.transcript_receipt_dispatches.contains_key(&id)
            {
                queued.receipt_failed = false;
                queued.receipt_recovery_requested = true;
                self.unscheduled_transcript_receipts
                    .insert(id, queued.effect.clone());
                count += 1;
            }
        }
        count
    }

    /// Later proposals cannot reserve a slot ahead of a pending capacity
    /// refusal, even when its callback has not reached the actor yet.
    pub(super) fn reserve_receipt_slot(
        &mut self,
        id: u64,
        slots: &Arc<tokio::sync::Semaphore>,
        unreserved_predecessor: bool,
    ) -> Option<Arc<tokio::sync::OwnedSemaphorePermit>> {
        if let Some(permit) = self.receipt_admission_slots.get(&id) {
            return Some(permit.clone());
        }
        if !unreserved_predecessor
            && self
                .receipt_capacity_waiters
                .first_key_value()
                .is_none_or(|(first, _)| id < *first)
            && let Ok(permit) = slots.clone().try_acquire_owned()
        {
            let permit = Arc::new(permit);
            self.receipt_admission_slots.insert(id, permit.clone());
            return Some(permit);
        }
        self.receipt_capacity_waiters.insert(id, None);
        None
    }

    pub(super) fn are_direct_receipts(&self, receipts: &[(u64, RuntimeSideEffect)]) -> bool {
        receipts.iter().all(|(id, _)| {
            self.persistence.iter().any(|queued| {
                queued.claim_id == Some(*id) && queued.receipt_held && queued.direct_submission
            })
        })
    }

    pub(super) fn has_reserved_receipt_slot(&self, id: u64) -> bool {
        self.receipt_admission_slots.contains_key(&id)
    }

    /// Selects one proven pre-I/O refusal in queue order. The caller must have
    /// a free slot and dispatch this exact proposal before returning to ingress.
    pub(super) fn take_receipt_capacity_retry(
        &mut self,
        first_unreserved_deferred: Option<u64>,
    ) -> Option<(u64, RuntimeSideEffect)> {
        let (&first, proposal) = self.receipt_capacity_waiters.first_key_value()?;
        proposal.as_ref()?;
        if first_unreserved_deferred.is_some_and(|deferred| deferred < first) {
            return None;
        }
        let (id, effect) = self.receipt_capacity_waiters.pop_first()?;
        let queued = self.persistence.iter_mut().find(|queued| {
            queued.claim_id == Some(id)
                && queued.receipt_held
                && queued.receipt_failed
                && queued.receipt.is_none()
        })?;
        if self.transcript_receipt_dispatches.contains_key(&id) {
            return None;
        }
        queued.receipt_failed = false;
        Some((id, effect?))
    }

    /// Captures newly enqueued transcript claims for off-actor receipt admission.
    /// All fresh claims start held, including claims installed during construction.
    pub(super) fn hold_transcript_receipts_after(
        &mut self,
        previous_id: u64,
    ) -> Vec<(u64, RuntimeSideEffect)> {
        let Some(first) = previous_id.checked_add(1) else {
            return Vec::new();
        };
        if self
            .unscheduled_transcript_receipts
            .last_key_value()
            .is_none_or(|(id, _)| *id < first)
        {
            return Vec::new();
        }
        self.unscheduled_transcript_receipts
            .split_off(&first)
            .into_iter()
            .collect()
    }

    /// Returns the latest assigned transcript claim before a new enqueue.
    pub(super) fn next_transcript_claim_id(&self) -> u64 {
        self.next_transcript_claim_id
    }

    fn history_write_scope(
        store: &crate::storage::transcript::AgentTranscriptStore,
        conversation: &str,
    ) -> HistoryWriteScope {
        if store.conversation_uses_shared_namespace(conversation) {
            HistoryWriteScope::Shared
        } else {
            HistoryWriteScope::Conversation(conversation.to_owned())
        }
    }

    /// Admission can recover prior history even while its own append is held.
    /// An earlier writer of that history must settle before admission starts.
    pub(super) fn receipt_waits_for_history_write(
        &self,
        id: u64,
        effect: &RuntimeSideEffect,
    ) -> bool {
        let conversation = match effect {
            RuntimeSideEffect::PersistTranscriptEntries { store, batch, .. }
            | RuntimeSideEffect::PersistInitialTranscript { store, batch, .. }
                if !store.conversation_uses_shared_namespace(batch.conversation_id()) =>
            {
                Some(batch.conversation_id())
            }
            _ => None,
        };
        self.history_write_fences
            .values()
            .any(|(watermark, scope)| {
                *watermark < id
                    && match scope {
                        HistoryWriteScope::Shared => true,
                        HistoryWriteScope::Conversation(target) => {
                            conversation.is_none_or(|name| name.eq_ignore_ascii_case(target))
                        }
                        HistoryWriteScope::Conversations(targets) => conversation
                            .is_none_or(|name| targets.contains(&name.to_ascii_lowercase())),
                        HistoryWriteScope::Retention(protected) => conversation
                            .is_none_or(|name| !protected.contains(&name.to_ascii_lowercase())),
                    }
            })
    }

    /// Only contiguous ordinary appends in the same admission phase may split.
    /// The classifier bounds the run check. An explicit retry of receipts
    /// that were never admitted still needs the original admission checks.
    pub(super) fn can_split_receipt_group(&self, receipts: &[(u64, RuntimeSideEffect)]) -> bool {
        if !super::receipt_frontier::can_split_receipt_group(receipts) {
            return false;
        }
        let last_id = receipts.last().map(|(id, _)| *id);
        let mut run = self
            .persistence
            .iter()
            .rev()
            .skip_while(|queued| queued.claim_id != last_id || !queued.receipt_held);
        let Some(last) = run.next() else {
            return false;
        };
        receipts.iter().rev().skip(1).all(|(id, _)| {
            run.next().is_some_and(|queued| {
                queued.claim_id == Some(*id)
                    && queued.receipt_held
                    && queued.receipt_recovery_requested == last.receipt_recovery_requested
            })
        })
    }

    /// Freezes a worker dispatch against every exact claim it carries.
    pub(super) fn register_transcript_receipt_dispatch(
        &mut self,
        receipts: &[(u64, RuntimeSideEffect)],
        dispatch: &Arc<()>,
    ) {
        for (id, _) in receipts {
            self.transcript_receipt_dispatches
                .insert(*id, dispatch.clone());
        }
    }

    #[cfg(test)]
    pub(super) fn dispatch_transcript_receipts_after(
        &mut self,
        previous_id: u64,
        dispatch: &Arc<()>,
    ) -> Vec<(u64, RuntimeSideEffect)> {
        let receipts = self.hold_transcript_receipts_after(previous_id);
        self.register_transcript_receipt_dispatch(&receipts, dispatch);
        receipts
    }

    /// Enqueues one deferred interactive command for its dedicated worker.
    pub(super) fn push_command(&mut self, effect: RuntimeSideEffect) {
        debug_assert!(matches!(
            effect,
            RuntimeSideEffect::DispatchAgentCommand { .. }
        ));
        self.commands.push_back(effect);
    }

    /// Enqueues one provider-service dispatch for its sole owning worker.
    pub(super) fn push_provider(&mut self, effect: RuntimeSideEffect) {
        debug_assert!(matches!(
            effect,
            RuntimeSideEffect::DispatchAgentProvider { .. }
                | RuntimeSideEffect::DispatchApprovedExternalAction { .. }
                | RuntimeSideEffect::DispatchNativeShellAction { .. }
                | RuntimeSideEffect::DispatchNativeFilesystemAction { .. }
                | RuntimeSideEffect::DispatchRecordBrowserRefresh { .. }
                | RuntimeSideEffect::DispatchAgentCompaction { .. }
                | RuntimeSideEffect::DispatchAgentRemember { .. }
                | RuntimeSideEffect::DispatchAgentSessionTitle { .. }
                | RuntimeSideEffect::DispatchAgentPresentationResize { .. }
        ));
        self.provider.push_back(effect);
    }

    /// Enqueues one status refresh or provider-preparation request for the
    /// dedicated status worker.
    pub(super) fn push_status(&mut self, effect: RuntimeSideEffect) {
        debug_assert!(matches!(
            effect,
            RuntimeSideEffect::RefreshStatusPill { .. }
                | RuntimeSideEffect::PreparePaneStatusProviders
                | RuntimeSideEffect::RefreshPaneStatusProvider { .. }
        ));
        self.status.push_back(effect);
    }

    /// Enqueues one timer schedule or cancellation in its original actor
    /// emission order for the dedicated timer worker.
    pub(super) fn push_timer(&mut self, effect: RuntimeSideEffect) {
        debug_assert!(matches!(
            effect,
            RuntimeSideEffect::ScheduleTimer { .. }
                | RuntimeSideEffect::ScheduleTimerAt { .. }
                | RuntimeSideEffect::CancelTimer { .. }
        ));
        self.timers.push_back(effect);
    }

    /// Drains bounded clipboard work in FIFO order without scanning unrelated
    /// render, pane, provider, persistence, timer, hook, or status effects.
    pub(super) fn drain_clipboard(&mut self, limit: usize) -> Vec<RuntimeSideEffect> {
        self.clipboard
            .drain(..limit.min(self.clipboard.len()))
            .collect()
    }

    /// Drains bounded program hooks in enqueue order without inspecting other
    /// worker-owned or compatibility-queue effects.
    #[cfg(test)]
    pub(super) fn drain_hooks(&mut self, limit: usize) -> Vec<RuntimeSideEffect> {
        self.hooks.drain(..limit.min(self.hooks.len())).collect()
    }

    /// Retains the original effect outside the evictable queue. An unstarted
    /// unrevoked drop gets a fresh receipt; an issued child is never offered again.
    pub(super) fn offer_program_hook(
        &mut self,
        launch_authority: Arc<AtomicBool>,
        wake: Arc<tokio::sync::Notify>,
    ) -> (Option<ProgramHookOffer>, bool) {
        let newly_drained = self.claimed_hook.is_none();
        if let Some(claim) = &self.claimed_hook
            && (!claim.unstarted_drop.load(Ordering::Acquire)
                || !claim.launch_authority.load(Ordering::SeqCst)
                || self.retained_prompt_hook_owner(&claim.receipt).is_some())
        {
            // A concurrent drop may become visible after the actor checked
            // for retirement. Never replace a retained or audit-revoked
            // receipt on that poll.
            return (None, false);
        }
        let (effect, launch_authority) = if let Some(claim) = self.claimed_hook.take() {
            (claim.effect, claim.launch_authority)
        } else if let Some(effect) = self.hooks.pop_front() {
            (effect, launch_authority)
        } else {
            return (None, false);
        };
        let receipt = HookCompletionReceipt::default();
        let unstarted_drop = Arc::new(AtomicBool::new(false));
        let (sender, returned) = tokio::sync::oneshot::channel();
        let offer = ProgramHookOffer {
            delivery: Some(HookDelivery {
                sender: Some(sender),
                wake,
                issued: None,
            }),
            work: Some((receipt.clone(), effect.clone())),
            unstarted_drop: Arc::clone(&unstarted_drop),
            launch_authority: Arc::clone(&launch_authority),
        };
        self.claimed_hook = Some(ClaimedProgramHook {
            receipt,
            effect,
            returned,
            unstarted_drop,
            launch_authority,
            prompt_observation_started: false,
            prompt_launch: None,
        });
        (Some(offer), newly_drained)
    }

    /// Only a joined completion re-enters ingress without a waiting worker.
    pub(super) fn begin_hook_reconciliation(&mut self) -> tokio::sync::oneshot::Sender<HookReply> {
        let (reply, result) = tokio::sync::oneshot::channel();
        debug_assert!(self.hook_reconciliation.is_none());
        self.hook_reconciliation = Some(Ok(result));
        reply
    }

    /// Physical retirement and joined application are mutually exclusive:
    /// the latter takes the pending audit before applying the continuation.
    pub(super) fn record_hook_retirement_failure(&mut self, error: crate::MezError) {
        debug_assert!(self.hook_reconciliation.is_none());
        self.hook_reconciliation = Some(Err(error));
    }

    pub(super) fn retain_hook_application(
        &mut self,
        result: &HookReply,
    ) -> Arc<OnceLock<crate::MezError>> {
        self.hook_application_error = result.as_ref().err().cloned();
        let failure = Arc::new(OnceLock::new());
        self.hook_receipt_failure = Some(failure.clone());
        failure
    }

    /// Leave an empty slot in place until the original workers have joined.
    pub(super) fn take_hook_receipt_failure(&mut self) -> Option<crate::MezError> {
        let error = self.hook_receipt_failure.as_ref()?.get()?.clone();
        self.hook_receipt_failure = None;
        Some(error)
    }

    pub(super) fn finish_hook_reconciliation(&mut self) -> crate::Result<()> {
        let result = match self.hook_reconciliation_ready() {
            Ok(true) => return Ok(()),
            Ok(false) => self.hook_application_error.clone().unwrap_or_else(|| {
                crate::MezError::invalid_state("runtime stopped before hook reconciliation settled")
            }),
            Err(error) => error,
        };
        if let Some(error) = self.take_hook_receipt_failure() {
            let mut errors = crate::error::TeardownErrors::default();
            errors.record("hook reconciliation", result);
            errors.record("hook transcript receipt", error);
            return errors.finish();
        }
        Err(result)
    }

    /// A deferred receipt reply cannot block the actor that must deliver it.
    /// Propagate a consumed failure to the supervised worker on its next poll
    /// and retain it for shutdown even if that poll is cancelled.
    pub(super) fn hook_reconciliation_ready(&mut self) -> crate::Result<bool> {
        use tokio::sync::oneshot::error::TryRecvError;
        let Some(pending) = self.hook_reconciliation.as_mut() else {
            return Ok(true);
        };
        let error = match pending.as_mut().map_err(|error| error.clone())?.try_recv() {
            Ok(Ok(_)) => {
                self.hook_reconciliation = None;
                self.hook_receipt_failure = None;
                self.hook_application_error = None;
                return Ok(true);
            }
            Ok(Err(error)) => {
                // A delivered reply already includes any admission failure.
                self.hook_receipt_failure = None;
                error
            }
            Err(TryRecvError::Empty) => return Ok(false),
            Err(TryRecvError::Closed) => self.hook_application_error.clone().unwrap_or_else(|| {
                crate::MezError::invalid_state("hook reconciliation reply lost")
            }),
        };
        *pending = Err(error.clone());
        Err(error)
    }

    /// Consume the return only once, even when the worker has lost its reply.
    pub(super) fn take_hook_return(&mut self, closing: bool) -> Option<HookReturn> {
        let returned = &mut self.claimed_hook.as_mut()?.returned;
        if closing {
            // Close first: a racing publication either belongs to this drain
            // or sees a closed receiver, never a successful discarded send.
            returned.close();
        }
        returned.try_recv().ok()
    }

    /// Once the return channel is closed, absence of a result proves nothing
    /// about a child. Only an unstarted drop permits a nonissuance disposition.
    pub(super) fn shutdown_hook_retirement(&self) -> Option<AsyncHookEvent> {
        let claim = self.claimed_hook.as_ref()?;
        if claim.unstarted_drop.load(Ordering::Acquire) {
            return self.dropped_program_hook_retirement();
        }
        Some(AsyncHookEvent::ProgramRetirementUnproven {
            receipt: claim.receipt.clone(),
            error: "runtime stopped before hook retirement was proven".into(),
        })
    }

    /// A dropped offer proves no spawn was issued. Retained prompts settle
    /// that exact reservation; ordinary unrevoked hooks keep their reoffer path.
    pub(super) fn dropped_program_hook_retirement(&self) -> Option<AsyncHookEvent> {
        let claim = self.claimed_hook.as_ref()?;
        if !claim.unstarted_drop.load(Ordering::Acquire) {
            return None;
        }
        if !claim.launch_authority.load(Ordering::SeqCst) {
            Some(AsyncHookEvent::ProgramLaunchRefused {
                receipt: claim.receipt.clone(),
            })
        } else if self.retained_prompt_hook_owner(&claim.receipt).is_some() {
            Some(AsyncHookEvent::RetainedPromptHookNotIssued {
                receipt: claim.receipt.clone(),
            })
        } else {
            None
        }
    }

    /// A receipt alone does not substitute a new plan or continuation for the
    /// one originally issued. Non-program diagnostics use their own path.
    pub(super) fn matches_program_hook_claim(&self, event: &AsyncHookEvent) -> bool {
        let Some(claim) = &self.claimed_hook else {
            return false;
        };
        match (event, &claim.effect) {
            (
                AsyncHookEvent::ProgramCompleted {
                    receipt,
                    plan,
                    result,
                    triggering_event_completed,
                    continuation,
                },
                RuntimeSideEffect::RunProgramHook {
                    plan: original_plan,
                    triggering_event_completed: original_completed,
                    continuation: original_continuation,
                },
            ) => {
                *receipt == claim.receipt
                    && plan == original_plan
                    && result.hook_id == plan.hook_id
                    && result.event == plan.event
                    && triggering_event_completed == original_completed
                    && continuation == original_continuation
            }
            (
                AsyncHookEvent::ProgramCancelled { receipt }
                | AsyncHookEvent::ProgramRetirementUnproven { receipt, .. },
                _,
            ) => *receipt == claim.receipt,
            (AsyncHookEvent::RetainedPromptHookNotIssued { receipt }, _) => {
                self.retained_prompt_hook_owner(receipt).is_some()
            }
            (AsyncHookEvent::ProgramLaunchRefused { receipt }, _) => {
                *receipt == claim.receipt && !claim.launch_authority.load(Ordering::SeqCst)
            }
            _ => false,
        }
    }

    /// Resolve only the original retained-prompt offer, never a continuation
    /// supplied independently by the worker.
    pub(super) fn retained_prompt_hook_owner(
        &self,
        receipt: &HookCompletionReceipt,
    ) -> Option<&crate::runtime::ProgramHookContinuation> {
        let claim = self.claimed_hook.as_ref()?;
        if &claim.receipt != receipt {
            return None;
        }
        match &claim.effect {
            RuntimeSideEffect::RunProgramHook {
                continuation:
                    Some(owner @ crate::runtime::ProgramHookContinuation::RetainedPrompt { .. }),
                ..
            } => Some(owner),
            _ => None,
        }
    }

    /// Start at most one policy observation for this physical offer.
    pub(super) fn begin_retained_hook_observation(
        &mut self,
        receipt: &HookCompletionReceipt,
    ) -> bool {
        let Some(claim) = self.claimed_hook.as_mut() else {
            return false;
        };
        if claim.receipt != *receipt || claim.prompt_observation_started {
            return false;
        }
        claim.prompt_observation_started = true;
        true
    }

    /// Issue a single grant for this claim. Consuming the grant immediately
    /// before spawn competes with actor-side revocation of the same permit.
    pub(super) fn grant_retained_hook_launch(
        &mut self,
        receipt: &HookCompletionReceipt,
    ) -> Option<Arc<AtomicBool>> {
        let claim = self.claimed_hook.as_mut()?;
        if claim.receipt != *receipt
            || !claim.prompt_observation_started
            || claim.prompt_launch.is_some()
            || !claim.launch_authority.load(Ordering::SeqCst)
        {
            return None;
        }
        let permit = Arc::new(AtomicBool::new(true));
        claim.prompt_launch = Some(Arc::clone(&permit));
        Some(permit)
    }

    /// Revoke only an unconsumed prompt permit. The route keeps the claim
    /// until the worker proves non-issuance, reap, or audited completion.
    pub(super) fn reconcile_retained_hook_launch(
        &self,
        still_current: impl FnOnce(&crate::runtime::ProgramHookContinuation) -> bool,
    ) {
        if let Some(claim) = self.claimed_hook.as_ref()
            && let Some(permit) = claim.prompt_launch.as_ref()
            && permit.load(Ordering::SeqCst)
            && let Some(owner) = self.retained_prompt_hook_owner(&claim.receipt)
            && !still_current(owner)
        {
            permit.store(false, Ordering::SeqCst);
        }
    }

    /// Release the slot only after append acceptance or proven non-issuance/reap.
    pub(super) fn retire_program_hook_claim(&mut self, retired_without_result: bool) {
        if retired_without_result
            || self
                .claimed_hook
                .as_ref()
                .is_some_and(|claim| claim.receipt.is_adopted())
        {
            self.claimed_hook = None;
        }
    }

    fn ready_persistence_count(&self, limit: usize) -> usize {
        self.persistence
            .iter()
            .take(limit)
            .take_while(|queued| !queued.receipt_held)
            .count()
    }

    fn transcript_mutation_conversation(effect: &RuntimeSideEffect) -> Option<&str> {
        match effect {
            RuntimeSideEffect::PersistTranscriptEntries { batch, .. }
            | RuntimeSideEffect::PersistInitialTranscript { batch, .. } => {
                Some(batch.conversation_id())
            }
            RuntimeSideEffect::PersistSessionArchive {
                conversation_id, ..
            } => Some(conversation_id.as_str()),
            _ => None,
        }
    }

    fn release_transcript_fence(&mut self, effect: &RuntimeSideEffect) {
        if let Some(conversation) = Self::transcript_mutation_conversation(effect) {
            self.release_conversation_fence(conversation);
        }
    }

    fn release_conversation_fence(&mut self, conversation: &str) {
        self.parallel_append_scan = Default::default();
        let count = self
            .transcript_fences
            .get_mut(conversation)
            .expect("original mutation fence");
        *count -= 1;
        if *count == 0 {
            self.transcript_fences.remove(conversation);
        }
    }

    fn independent_bookkeeping(
        &self,
        effect: &RuntimeSideEffect,
        service: &crate::runtime::RuntimeSessionService,
    ) -> bool {
        let RuntimeSideEffect::SettleAgentProviderPersistence { work } = effect else {
            return false;
        };
        !self
            .transcript_fences
            .contains_key(&work.turn.conversation_id)
            && service.provider_bookkeeping_can_read_independently(work)
    }

    /// Only the supervised reader uses this lateral extraction. Held unrelated
    /// write receipts remain in place, as do all same-conversation dependencies.
    pub(super) fn take_provider_bookkeeping(
        &mut self,
        service: &crate::runtime::RuntimeSessionService,
    ) -> Option<Box<crate::runtime::RuntimeAgentProviderPersistenceWork>> {
        let len = self.persistence.len();
        if self.bookkeeping_reader_cursor >= len {
            self.bookkeeping_reader_cursor = 0;
        }
        let start = self.bookkeeping_reader_cursor;
        let end = start.saturating_add(BOOKKEEPING_SCAN_LIMIT).min(len);
        let index = self
            .persistence
            .range(start..end)
            .position(|queued| self.independent_bookkeeping(&queued.effect, service))
            .map(|offset| start + offset);
        self.bookkeeping_reader_cursor = index.unwrap_or(end);
        let index = index?;
        let queued = self.remove_queued_persistence(index)?;
        match queued.effect {
            RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
            _ => unreachable!("bookkeeping selection checked its effect kind"),
        }
    }

    fn remove_queued_persistence(&mut self, index: usize) -> Option<QueuedPersistence> {
        let queued = self.persistence.remove(index)?;
        if index < self.terminal_prefix.0 {
            self.terminal_prefix = Default::default();
        }
        if let Some(id) = queued.claim_id {
            self.receipt_capacity_waiters.remove(&id);
            self.receipt_admission_slots.remove(&id);
        }
        // A removal in the unexamined suffix leaves the cursor, held
        // owners, and any deferred retry index in the prefix intact.
        if index < self.parallel_append_scan.0 {
            self.parallel_append_scan = Default::default();
        }
        self.bookkeeping_reader_cursor -= usize::from(index < self.bookkeeping_reader_cursor);
        self.bookkeeping_writer_cursor -= usize::from(index < self.bookkeeping_writer_cursor);
        Some(queued)
    }

    /// Install only after successful delivery. Actor serialization prevents
    /// the receiver's settlement from overtaking this registration.
    pub(super) fn note_independent_read(
        &mut self,
        conversation: String,
        witness: &Arc<AtomicBool>,
    ) {
        self.independent_read = Some((conversation, Arc::downgrade(witness)));
    }

    /// Failed reply delivery proves no worker received this descriptor. It has
    /// no writer claim and eligibility will be checked again before dispatch.
    pub(super) fn restore_provider_bookkeeping(
        &mut self,
        work: Box<crate::runtime::RuntimeAgentProviderPersistenceWork>,
    ) {
        self.push_persistence(RuntimeSideEffect::SettleAgentProviderPersistence { work });
    }

    /// Reads only the prefix the writer can drain, not held or claimed work.
    #[cfg(test)]
    pub(super) fn has_ready_transcript_append_for_tests(
        &self,
        limit: usize,
        matches: &dyn Fn(&mez_agent::transcript::TranscriptEntry) -> bool,
    ) -> bool {
        self.persistence
            .iter()
            .take(self.ready_persistence_count(limit))
            .any(|queued| {
                queued.claim_id.is_some()
                    && matches!(&queued.effect, RuntimeSideEffect::PersistTranscriptEntries { batch, .. }
                        if batch.entries().iter().any(matches))
            })
    }

    /// Drains bounded persistence work with its exact transcript claim identity.
    /// Non-transcript operations have no claim id; worker replay retains the
    /// original id instead of allocating another one.
    pub(super) fn drain_persistence_claims(
        &mut self,
        limit: usize,
    ) -> Vec<(RuntimeSideEffect, Option<u64>)> {
        let effects = self.drain_persistence_claims_inner(limit, false, None, false, false);
        self.audit_predecessor_unproven |= effects
            .iter()
            .any(|queued| Self::is_audit_write(&queued.effect));
        effects
            .into_iter()
            .map(|queued| (queued.effect, queued.claim_id))
            .collect()
    }

    /// The production fallback must retire an ordinary/initial append before
    /// taking subsequent work. Compatibility drains intentionally expose raw
    /// attempts to fixtures that exercise acknowledgement ordering.
    fn is_ordered_writer_boundary(queued: &QueuedPersistence) -> bool {
        queued.claim_id.is_some() || queued.history_write_id.is_some()
    }

    fn presentation_batch_key(
        effect: &RuntimeSideEffect,
    ) -> Option<(
        &crate::storage::transcript::AgentTranscriptStore,
        &std::path::Path,
        &str,
        bool,
    )> {
        let RuntimeSideEffect::PersistPresentationEntries {
            store,
            path,
            entries,
            ..
        } = effect
        else {
            return None;
        };
        Some((
            store,
            path,
            &entries.first()?.conversation_id,
            store.records_presentation_batch(entries),
        ))
    }

    fn can_batch_presentation(first: &QueuedPersistence, next: &QueuedPersistence) -> bool {
        let Some(key) = Self::presentation_batch_key(&first.effect) else {
            return false;
        };
        Some(key) == Self::presentation_batch_key(&next.effect)
    }

    /// Only skip the contiguous terminal refusal prefix. A reuse refusal may
    /// have published a journal; any checkpoint crossing it must preserve
    /// the protected history. No unresolved receipt or physical write can pass.
    fn write_after_receipt_refusals(&mut self) -> Option<usize> {
        let head = self.persistence.front()?;
        if !head.receipt_terminal_refusal {
            return None;
        }
        let first = OrdinaryOwner::refused(&head.effect)?;
        let start = self.terminal_prefix.0;
        let end = start
            .saturating_add(BOOKKEEPING_SCAN_LIMIT)
            .min(self.persistence.len());
        // Inspect the next descriptor after a full window so final drain
        // cannot miss a ready barrier exactly at the window boundary.
        for index in start..=end {
            let queued = self.persistence.get(index)?;
            if queued.receipt_terminal_refusal {
                if index == end {
                    return None;
                }
                let owner = OrdinaryOwner::refused(&queued.effect)?;
                self.terminal_prefix = (
                    index + 1,
                    self.terminal_prefix.1 || !first.same_store(&owner),
                    self.terminal_prefix.2 || !queued.receipt_reuse_quarantine,
                );
                continue;
            }
            if queued.receipt_held || !self.ordered_writer_can_take(queued, true) {
                return None;
            }
            let independent = match &queued.effect {
                RuntimeSideEffect::PersistTranscriptEntries { .. }
                | RuntimeSideEffect::PersistInitialTranscript { .. } => {
                    !self.terminal_prefix.1
                        && !self.terminal_prefix.2
                        && OrdinaryOwner::serial_destination(&queued.effect).is_some_and(|owner| {
                            first.same_store(&owner)
                                && !self
                                    .terminal_receipt_fences
                                    .contains_key(owner.folded_conversation())
                        })
                }
                RuntimeSideEffect::PersistPromptHistory { .. }
                | RuntimeSideEffect::PersistCommandPromptHistory { .. }
                | RuntimeSideEffect::PersistTokenUsage { .. }
                | RuntimeSideEffect::PersistSavedSessionRetention { .. }
                | RuntimeSideEffect::PersistAuditLog { .. }
                | RuntimeSideEffect::PersistTrackedAuditLog { .. } => true,
                // Native source metadata uses its own exact source slot, not
                // the transcript namespace or this receipt's recovery path.
                RuntimeSideEffect::PersistExternalSourceRenewal { .. } => true,
                RuntimeSideEffect::PersistRegistry { .. }
                | RuntimeSideEffect::PersistConfig { .. } => !self.terminal_prefix.2,
                RuntimeSideEffect::PersistSessionArchive {
                    store,
                    conversation_id,
                    ..
                } => {
                    !self.terminal_prefix.1
                        && !self.terminal_prefix.2
                        && first.uses_store(store)
                        && !store.conversation_uses_shared_namespace(conversation_id)
                        && (self
                            .reuse_quarantined_names
                            .contains(&conversation_id.to_ascii_lowercase())
                            || !self
                                .terminal_receipt_fences
                                .contains_key(&conversation_id.to_ascii_lowercase()))
                }
                RuntimeSideEffect::PersistAgentSessionMetadata { store, .. } => {
                    !self.terminal_prefix.1
                        && !self.terminal_prefix.2
                        && first.uses_store(store)
                        && matches!(
                            queued
                                .history_write_id
                                .and_then(|id| self.history_write_fences.get(&id)),
                            Some((_, HistoryWriteScope::Conversations(_)))
                        )
                }
                RuntimeSideEffect::SettleAgentProviderPersistence { work } => {
                    !self.terminal_prefix.1
                        && !self.terminal_prefix.2
                        && self.disjoint_provider_phase(work, Some(&first))
                }
                RuntimeSideEffect::PersistReplayEpoch { attempt } => {
                    let work = attempt.work();
                    if work.is_memory_only() {
                        !self.terminal_prefix.1 && !self.terminal_prefix.2
                    } else {
                        work.storage_conversation()
                            .is_some_and(|(store, conversation)| {
                                self.disjoint_history_after_reuse_refusals(
                                    &first,
                                    store,
                                    conversation,
                                )
                            })
                    }
                }
                RuntimeSideEffect::PersistSteeringPresentation {
                    store, path, entry, ..
                } => {
                    let conversation = &entry.conversation_id;
                    store.presentation_path(conversation).ok().as_ref() == Some(path)
                        && (self.disjoint_history_after_reuse_refusals(&first, store, conversation)
                            || (!self.terminal_prefix.1
                                && !self.terminal_prefix.2
                                && first.uses_store(store)
                                && self
                                    .reuse_quarantined_names
                                    .contains(&conversation.to_ascii_lowercase())))
                }
                RuntimeSideEffect::PersistPresentationEntries {
                    store,
                    path,
                    entries,
                    ..
                } => {
                    let conversation = &entries.first()?.conversation_id;
                    matches!(
                        queued.history_write_id.and_then(|id| self.history_write_fences.get(&id)),
                        Some((_, HistoryWriteScope::Conversation(target))) if target == conversation
                    ) && store.presentation_path(conversation).ok().as_ref() == Some(path)
                        && entries
                            .iter()
                            .all(|entry| &entry.conversation_id == conversation)
                        && !self.terminal_prefix.1
                        && first.uses_store(store)
                        && (!self.terminal_prefix.2
                            || self
                                .terminal_receipt_fences
                                .get(&conversation.to_ascii_lowercase())
                                .is_none_or(|order| *order >= queued.queue_order))
                }
                _ => false,
            };
            return independent.then_some(index);
        }
        None
    }

    /// Qualifies a single captured destination behind the entire retired reuse
    /// refusal prefix. The normal writer still owns issuance and observation.
    fn disjoint_history_after_reuse_refusals(
        &self,
        first: &OrdinaryOwner,
        store: &crate::storage::transcript::AgentTranscriptStore,
        conversation: &str,
    ) -> bool {
        let name = conversation.to_ascii_lowercase();
        !self.terminal_prefix.1
            && !self.terminal_prefix.2
            && first.uses_store(store)
            && !store.conversation_uses_shared_namespace(conversation)
            && !self.reuse_quarantined_names.contains(&name)
            && !self.parked_transcript_names.contains(&name)
            && !self.terminal_receipt_fences.contains_key(&name)
    }

    fn ordered_writer_can_take(&self, queued: &QueuedPersistence, first: bool) -> bool {
        if queued.claim_id.is_none() {
            // These effects still execute in queue order. A returned, terminal
            // pre-RAW refusal owes no physical write that they could overtake.
            // Retention additionally excludes the parked conversation below.
            let after_terminal_refusal = matches!(
                queued.effect,
                RuntimeSideEffect::PersistSavedSessionRetention { .. }
                    | RuntimeSideEffect::PersistAuditLog { .. }
                    | RuntimeSideEffect::PersistTrackedAuditLog { .. }
            );
            return self.claimed_transcripts.is_empty()
                && (after_terminal_refusal || self.can_pass_reuse_quarantine(queued))
                && (first || !Self::is_ordered_writer_boundary(queued));
        }
        let Some(conversation) = Self::transcript_mutation_conversation(&queued.effect) else {
            return false;
        };
        // Serial fallback has no evidence of independent storage. It may
        // retry the original claim in order, but cannot bypass an unresolved
        // predecessor just because the queued append has a different name.
        first
            && !self
                .reuse_quarantined_names
                .contains(&conversation.to_ascii_lowercase())
            && !self
                .parked_transcript_names
                .contains(&conversation.to_ascii_lowercase())
            && self.parked_transcripts.iter().all(|(&id, claim)| {
                if claim
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.no_replay)
                {
                    OrdinaryOwner::serial_destination(&queued.effect).is_some_and(|next| {
                        OrdinaryOwner::refused(&claim.effect)
                            .is_some_and(|old| old.same_store(&next))
                    })
                } else {
                    queued
                        .recovered_claim
                        .is_some_and(|recovered| id >= recovered)
                }
            })
            && !self.claimed_transcripts.iter().any(|claim| {
                Some(claim.id) != queued.recovered_claim
                    && (queued.recovered_claim.is_none_or(|id| claim.id < id)
                        || Self::transcript_mutation_conversation(&claim.effect)
                            .is_some_and(|old| old.eq_ignore_ascii_case(conversation)))
            })
    }

    /// Copies newly installed deny-only fences before another writer offer.
    pub(super) fn refresh_reuse_quarantine(
        &mut self,
        service: &crate::runtime::RuntimeSessionService,
    ) {
        let before = self.reuse_quarantined_names.len();
        self.reuse_quarantined_names
            .extend(service.reuse_quarantined_conversations().cloned());
        if before != self.reuse_quarantined_names.len() {
            self.parallel_append_scan = Default::default();
            // These descriptors have returned from receipt admission but have
            // never been offered for RAW publication. Do not move or consume
            // an already-issued claim, including a recovered append offer.
            for queued in &mut self.persistence {
                if queued.receipt_held
                    || queued.recovered_claim.is_some()
                    || queued.claim_id.is_none()
                {
                    continue;
                }
                let Some(owner) = OrdinaryOwner::refused(&queued.effect) else {
                    continue;
                };
                let name = owner.folded_conversation();
                if self.reuse_quarantined_names.contains(name) {
                    queued.receipt_held = true;
                    queued.receipt = None;
                    queued.receipt_terminal_refusal = true;
                    queued.receipt_reuse_quarantine = true;
                    self.terminal_prefix = Default::default();
                    self.terminal_receipt_fences
                        .entry(name.to_owned())
                        .and_modify(|first| *first = (*first).min(queued.queue_order))
                        .or_insert(queued.queue_order);
                }
            }
        }
    }

    /// Retired reuse claims fence their own history, not an independently
    /// qualified destination. Shared and unclassified work remains ordered.
    fn can_pass_reuse_quarantine(&self, queued: &QueuedPersistence) -> bool {
        if self.parked_transcripts.is_empty() {
            return true;
        }
        if !self.parked_transcripts.values().all(|claim| {
            claim
                .attempt
                .as_ref()
                .is_some_and(|attempt| attempt.no_replay)
        }) {
            return false;
        }
        match &queued.effect {
            RuntimeSideEffect::PersistPromptHistory { .. }
            | RuntimeSideEffect::PersistCommandPromptHistory { .. }
            | RuntimeSideEffect::PersistRegistry { .. }
            | RuntimeSideEffect::PersistConfig { .. }
            | RuntimeSideEffect::PersistExternalSourceRenewal { .. }
            | RuntimeSideEffect::PersistTokenUsage { .. } => true,
            RuntimeSideEffect::PersistSessionArchive {
                conversation_id, ..
            } if self
                .reuse_quarantined_names
                .contains(&conversation_id.to_ascii_lowercase()) =>
            {
                true
            }
            RuntimeSideEffect::PersistAgentSessionMetadata { store, .. } => {
                matches!(
                    queued
                        .history_write_id
                        .and_then(|id| self.history_write_fences.get(&id)),
                    Some((_, HistoryWriteScope::Conversations(_)))
                ) && self.parked_transcripts.values().all(|claim| {
                    OrdinaryOwner::refused(&claim.effect)
                        .is_some_and(|owner| owner.uses_store(store))
                })
            }
            RuntimeSideEffect::SettleAgentProviderPersistence { work } => {
                self.disjoint_provider_phase(work, None)
            }
            RuntimeSideEffect::PersistReplayEpoch { attempt }
                if attempt.work().is_memory_only() =>
            {
                true
            }
            RuntimeSideEffect::PersistSteeringPresentation { entry, .. }
                if self
                    .reuse_quarantined_names
                    .contains(&entry.conversation_id.to_ascii_lowercase()) =>
            {
                true
            }
            RuntimeSideEffect::PersistPresentationEntries { entries, .. }
                if entries.first().is_some_and(|entry| {
                    self.parked_transcript_names
                        .contains(&entry.conversation_id.to_ascii_lowercase())
                }) =>
            {
                true
            }
            _ => match queued
                .history_write_id
                .and_then(|id| self.history_write_fences.get(&id))
            {
                Some((_, HistoryWriteScope::Conversation(name))) => !self
                    .parked_transcript_names
                    .contains(&name.to_ascii_lowercase()),
                Some((_, HistoryWriteScope::Conversations(names))) => {
                    self.parked_transcript_names.is_disjoint(names)
                }
                _ => false,
            },
        }
    }

    /// Worker-local SQLite and fork inputs can cross a retired quarantine in
    /// writer order. A fork must qualify the captured source, which may be a
    /// different conversation from the owner of the provider turn.
    fn disjoint_provider_phase(
        &self,
        work: &crate::runtime::RuntimeAgentProviderPersistenceWork,
        refusal: Option<&OrdinaryOwner>,
    ) -> bool {
        let unfenced = |name: &str| {
            let name = name.to_ascii_lowercase();
            !self.reuse_quarantined_names.contains(&name)
                && !self.parked_transcript_names.contains(&name)
                && !self.terminal_receipt_fences.contains_key(&name)
        };
        let disjoint_storage = |store: &crate::storage::transcript::AgentTranscriptStore,
                                name: &str| {
            unfenced(name)
                && !store.conversation_uses_shared_namespace(name)
                && refusal.is_none_or(|owner| owner.uses_store(store))
                && self.parked_transcripts.values().all(|claim| {
                    OrdinaryOwner::refused(&claim.effect)
                        .is_some_and(|owner| owner.uses_store(store))
                })
        };
        if !unfenced(&work.turn.conversation_id) || work.bookkeeping_read.is_some() {
            return false;
        }
        if work.is_actor_phase() {
            return work.is_metadata_phase()
                && work.budget_claim.is_some()
                && (work.issuance.fork_spawn_route().is_some_and(|route| {
                    disjoint_storage(&route.store, &work.turn.conversation_id)
                        && route
                            .source
                            .as_deref()
                            .is_none_or(|source| disjoint_storage(&route.store, source))
                        && disjoint_storage(&route.store, &route.child)
                }) || work.issuance.local_metadata_route().is_some_and(|route| {
                    work.execution
                        .response
                        .action_batch
                        .as_ref()
                        .is_some_and(|batch| {
                            batch.actions.iter().any(|action| route.matches(action))
                        })
                }));
        }
        work.fork_read
            .as_ref()
            .and_then(|fork| fork.read.storage_source())
            .is_none_or(|(store, source)| disjoint_storage(store, source))
    }

    fn drain_persistence_claims_inner(
        &mut self,
        limit: usize,
        witnessed: bool,
        reader: Option<&crate::runtime::RuntimeSessionService>,
        ordered_writer: bool,
        can_offer_restore: bool,
    ) -> Vec<QueuedPersistence> {
        let mut ready = if reader.is_none() {
            self.ready_persistence_count(limit)
        } else {
            0
        };
        if !witnessed {
            // Keep the ordered prefix intact. Archives and retries that
            // already used the witnessed path need an exact acknowledgement.
            ready = self
                .persistence
                .iter()
                .take(ready)
                .take_while(|queued| {
                    queued.history_write_id.is_none()
                        && !queued.recovered_claim.is_some_and(|id| {
                            self.claimed_transcripts
                                .iter()
                                .any(|claim| claim.id == id && claim.attempt.is_some())
                        })
                })
                .count();
        }
        let mut restoration = None;
        if ordered_writer && reader.is_none() {
            let mut prefix = 0;
            let mut boundary = None;
            for queued in self.persistence.iter().take(ready) {
                if !boundary.map_or_else(
                    || self.ordered_writer_can_take(queued, prefix == 0),
                    |first| Self::can_batch_presentation(first, queued),
                ) {
                    break;
                }
                prefix += 1;
                if boundary.is_none() && Self::is_ordered_writer_boundary(queued) {
                    boundary = Some(queued);
                }
            }
            ready = prefix;
        }
        let effects = if let Some(service) = reader {
            // Keep eligible reads actor-visible, even when several arrive in
            // the same drain. A writer blocked on its first effect cannot
            // return later descriptors from its private batch to the reader.
            let len = self.persistence.len();
            let start = self.bookkeeping_writer_cursor.min(len);
            let end = start.saturating_add(BOOKKEEPING_SCAN_LIMIT).min(len);
            let mut indices = Vec::new();
            // A held receipt or the end closes this pass. A full window of
            // eligible reads must not strand an unrelated later write while
            // the single reader is contended.
            self.bookkeeping_writer_cursor = 0;
            let mut reached_end = true;
            let mut boundary = None;
            for (offset, queued) in self.persistence.range(start..end).enumerate() {
                if queued.receipt_held {
                    reached_end = false;
                    break;
                }
                if queued.retained_audit_restore {
                    if can_offer_restore
                        && indices.is_empty()
                        && self.ordered_writer_can_take(queued, true)
                    {
                        restoration = Some(queued.clone());
                    }
                    reached_end = false;
                    break;
                }
                if let Some(first) = boundary {
                    if !Self::can_batch_presentation(first, queued) {
                        break;
                    }
                    indices.push(start + offset);
                    if indices.len() == limit {
                        break;
                    }
                    continue;
                }
                if !self.independent_bookkeeping(&queued.effect, service) {
                    if ordered_writer && !self.ordered_writer_can_take(queued, indices.is_empty()) {
                        reached_end = false;
                        break;
                    }
                    indices.push(start + offset);
                    if indices.len() == limit {
                        break;
                    }
                    if ordered_writer && Self::is_ordered_writer_boundary(queued) {
                        boundary = Some(queued);
                    }
                }
            }
            if indices.is_empty() && reached_end && end < len {
                self.bookkeeping_writer_cursor = end;
            }
            let mut effects = indices
                .into_iter()
                .rev()
                .filter_map(|index| self.remove_queued_persistence(index))
                .collect::<Vec<_>>();
            effects.reverse();
            effects
        } else {
            if let Some(index) = self
                .persistence
                .iter()
                .take(ready)
                .position(|queued| queued.retained_audit_restore)
            {
                if can_offer_restore && index == 0 {
                    restoration = Some(self.persistence[index].clone());
                }
                ready = index;
            }
            self.bookkeeping_writer_cursor = 0;
            self.bookkeeping_reader_cursor = self.bookkeeping_reader_cursor.saturating_sub(ready);
            if ready != 0 {
                self.parallel_append_scan = Default::default();
            }
            self.persistence.drain(..ready).collect::<Vec<_>>()
        };
        let mut effects = self.claim_persistence_effects(effects);
        effects.extend(restoration);
        effects
    }

    fn claim_persistence_effects(
        &mut self,
        mut effects: Vec<QueuedPersistence>,
    ) -> Vec<QueuedPersistence> {
        for queued in &mut effects {
            if let RuntimeSideEffect::PersistSavedSessionRetention {
                protected_conversation_ids,
                ..
            } = &mut queued.effect
            {
                // Include possibly aliased store handles. Protection is deny-only.
                protected_conversation_ids.extend(self.parked_transcript_names.iter().cloned());
                protected_conversation_ids.extend(self.terminal_receipt_fences.keys().cloned());
            }
            if let Some(id) = queued.claim_id
                && queued.recovered_claim.is_none()
            {
                self.claimed_transcripts.push_back(ClaimedTranscript {
                    id,
                    effect: queued.effect.clone(),
                    receipt: queued.receipt.take(),
                    direct_submission: queued.direct_submission,
                    blocked: false,
                    attempt: None,
                    parallel_retry_offered: false,
                    prior_raw_possible: false,
                    first_write_failure: None,
                    completion_archive_write_failures: 0,
                });
            }
        }
        effects
    }

    #[cfg(test)]
    pub(super) fn drain_persistence_attempts(
        &mut self,
        limit: usize,
        reader: Option<&crate::runtime::RuntimeSessionService>,
        ordered_writer: bool,
    ) -> Vec<PersistenceAttempt> {
        self.drain_persistence_attempts_observed(limit, reader, ordered_writer, None)
    }

    /// Drains ordered persistence work with a fresh in-memory writer witness.
    pub(super) fn drain_persistence_attempts_observed(
        &mut self,
        limit: usize,
        reader: Option<&crate::runtime::RuntimeSessionService>,
        ordered_writer: bool,
        audit_batch_finished: Option<Arc<AtomicBool>>,
    ) -> Vec<PersistenceAttempt> {
        // An empty writer-local set is not proof of actor settlement: the
        // writer may have returned physically with its callback still owed.
        if ordered_writer
            && (self.parallel_append_scan.2.is_some()
                || !self.claimed_history_writes.is_empty()
                || self.claimed_transcripts.iter().any(|claim| {
                    claim
                        .attempt
                        .as_ref()
                        .is_some_and(|attempt| !attempt.observed)
                }))
        {
            return Vec::new();
        }
        let can_offer_restore =
            ordered_writer && audit_batch_finished.is_some() && self.audit_predecessor_finished();
        let effects = if ordered_writer
            && limit != 0
            && let Some(index) = self.write_after_receipt_refusals()
        {
            // Keep restoration queued until its own joined observation. All
            // other eligible effects still use the common claim/witness path.
            if self.persistence[index].retained_audit_restore {
                if !can_offer_restore {
                    return Vec::new();
                }
                vec![self.persistence[index].clone()]
            } else {
                let Some(queued) = self.remove_queued_persistence(index) else {
                    return Vec::new();
                };
                self.parallel_append_scan = Default::default();
                self.claim_persistence_effects(vec![queued])
            }
        } else {
            self.drain_persistence_claims_inner(
                limit,
                true,
                reader,
                ordered_writer,
                can_offer_restore,
            )
        };
        // The retained restoration has a separate physical join witness.
        if effects
            .iter()
            .any(|queued| !queued.retained_audit_restore && Self::is_audit_write(&queued.effect))
        {
            self.audit_predecessor_unproven |=
                !self.audit_predecessor_finished() || audit_batch_finished.is_none();
            self.audit_batch_finished = audit_batch_finished;
        }
        self.witness_persistence_effects(effects, false)
    }

    /// A final empty offer can be transient while the receipt worker still
    /// owes a result. Non-runnable retained work is not a successful drain.
    pub(super) fn final_writer_drain_ready(&self) -> crate::Result<bool> {
        if !self.transcript_receipt_dispatches.is_empty()
            || !self.unscheduled_transcript_receipts.is_empty()
            || self.claimed_transcripts.iter().any(|claim| {
                !claim.blocked && claim.attempt.as_ref().is_some_and(|attempt| {
                    attempt.no_replay && !attempt.observed && attempt.physical.strong_count() == 0
                })
            })
            // A lost history result blocks both probes. A cursor cannot
            // make progress past that claim, so report it below instead.
            || (self.claimed_history_writes.is_empty()
                && (self.parallel_append_scan.0 != 0
                    || self.persistence.get(self.terminal_prefix.0)
                        .is_some_and(|q| q.receipt_terminal_refusal)))
        {
            return Ok(false);
        }
        // A restoration can be queued behind a writer that still owes its
        // original audit batch observation. If that observation is lost,
        // the actor must refuse the original request and remove its marker.
        if !self.audit_predecessor_finished()
            && self
                .persistence
                .iter()
                .any(|queued| queued.retained_audit_restore)
        {
            return Ok(false);
        }
        if !self.persistence.is_empty()
            || !self.claimed_transcripts.is_empty()
            || !self.parked_transcripts.is_empty()
            || !self.claimed_history_writes.is_empty()
        {
            return Err(crate::MezError::invalid_state(format!(
                "persistence writer cannot finish with unresolved retained work (queued={}, transcript_claims={}, history_writes={})",
                self.persistence.len(),
                self.claimed_transcripts.len() + self.parked_transcripts.len(),
                self.claimed_history_writes.len(),
            )));
        }
        Ok(true)
    }

    /// Selects from the small ordinary prefix only. A held or issued owner
    /// fences its followers, and a different active store or other effect ends
    /// the scan. Only an authenticated permanent pre-RAW refusal can be parked
    /// outside the active cohort; it still fences aliases and ordered work.
    pub(super) fn drain_parallel_append(&mut self) -> Option<PersistenceAttempt> {
        // A cancelled writer can leave the exact archive mutation in custody
        // after its queue descriptor is gone. It is still a shared barrier.
        // Keep a bounded dependency check even when completed failures have
        // accumulated. At saturation the ordered writer still owns recovery;
        // neither a claim nor its fence can be dropped to free scan capacity.
        if !self.claimed_history_writes.is_empty()
            || self.claimed_transcripts.len() >= BOOKKEEPING_SCAN_LIMIT
        {
            self.parallel_append_scan = Default::default();
            return None;
        }
        let mut active_attempts = 0;
        let mut seen = Vec::new();
        for claim in &self.claimed_transcripts {
            let attempt = claim.attempt.as_ref();
            // Observing a failed ordered attempt returns its physical slot,
            // not its ordering fence. Retry it on the ordered path.
            if attempt.is_none_or(|attempt| !attempt.parallel) {
                self.parallel_append_scan = Default::default();
                return None;
            }
            let awaiting_observation = attempt.is_some_and(|attempt| !attempt.observed);
            // A completed refusal still fences its source, but does not
            // occupy a physical writer slot after the result is observed.
            if awaiting_observation {
                active_attempts += 1;
                if active_attempts >= MAX_OWNERS {
                    return None;
                }
            }
            seen.push((OrdinaryOwner::from_effect(&claim.effect)?, Some(claim.id)));
        }
        let (start, mut held_owners, mut deferred_retry) =
            std::mem::take(&mut self.parallel_append_scan);
        // Both writer probes run this scan. A replacement can inherit a
        // half-finished round. Never restart behind the ordered writer's
        // proven inert prefix, or two empty probes can cycle indefinitely.
        let start = start.max(self.terminal_prefix.0);
        let end = start
            .saturating_add(BOOKKEEPING_SCAN_LIMIT)
            .min(self.persistence.len());
        let mut reached_barrier = false;
        for (position, queued) in self.persistence.range(start..end).enumerate() {
            // No receipt or writer can be issued for this refusal. Leave its
            // queue position and the shared barriers intact, but do not add
            // it to the live cohort. The index also fences reopened aliases.
            if queued.receipt_terminal_refusal {
                continue;
            }
            let Some(owner) = OrdinaryOwner::from_effect(&queued.effect) else {
                reached_barrier = true;
                break;
            };
            if seen.iter().any(|(old, _)| !old.same_store(&owner))
                || held_owners.iter().any(|old| !old.same_store(&owner))
            {
                reached_barrier = true;
                break;
            }
            if self
                .parked_transcript_names
                .contains(owner.folded_conversation())
                || self
                    .reuse_quarantined_names
                    .contains(owner.folded_conversation())
                || self
                    .terminal_receipt_fences
                    .get(owner.folded_conversation())
                    .is_some_and(|&order| order < queued.queue_order)
                || held_owners.iter().any(|old| old.same_lane(&owner))
                || seen.iter().any(|(old, id)| {
                    old.same_lane(&owner) && (id.is_none() || *id != queued.recovered_claim)
                })
            {
                continue;
            }
            if !queued.receipt_held {
                let index = start + position;
                if queued.recovered_claim.is_some_and(|id| {
                    self.claimed_transcripts
                        .iter()
                        .any(|claim| claim.id == id && claim.parallel_retry_offered)
                }) {
                    deferred_retry.get_or_insert(index);
                    continue;
                }
                return self.offer_parallel_append(index, queued.recovered_claim.is_none());
            }
            // A large cohort of distinct held stores/conversations is a
            // conservative ordering boundary, not unbounded scan state.
            if held_owners.len() == BOOKKEEPING_SCAN_LIMIT {
                reached_barrier = true;
                break;
            }
            held_owners.push(owner);
        }
        if !reached_barrier && end < self.persistence.len() {
            self.parallel_append_scan = (end, held_owners, deferred_retry);
        } else if let Some(index) = deferred_retry {
            // No ready fresh sibling or unoffered retry before the barrier.
            // Start the next round with the first deferred original claim.
            return self.offer_parallel_append(index, true);
        }
        None
    }

    fn offer_parallel_append(
        &mut self,
        index: usize,
        start_retry_round: bool,
    ) -> Option<PersistenceAttempt> {
        let queued = self.remove_queued_persistence(index)?;
        for claim in &mut self.claimed_transcripts {
            if queued.recovered_claim == Some(claim.id) {
                claim.parallel_retry_offered = true;
            } else if start_retry_round {
                claim.parallel_retry_offered = false;
            }
        }
        let effects = self.claim_persistence_effects(vec![queued]);
        self.witness_persistence_effects(effects, true).pop()
    }

    fn witness_persistence_effects(
        &mut self,
        effects: Vec<QueuedPersistence>,
        parallel: bool,
    ) -> Vec<PersistenceAttempt> {
        let mut presentation_batch = None;
        effects
            .into_iter()
            .map(|queued| {
                let key = Self::presentation_batch_key(&queued.effect);
                match key {
                    Some((store, path, conversation, recorded)) => {
                        let batch = presentation_batch.get_or_insert_with(|| {
                            (
                                (
                                    store.clone(),
                                    path.to_owned(),
                                    conversation.to_owned(),
                                    recorded,
                                ),
                                Arc::new(()),
                                Arc::new(()),
                                Arc::new(HistoryWriteCustody::default()),
                            )
                        });
                        if (
                            &batch.0.0,
                            batch.0.1.as_path(),
                            batch.0.2.as_str(),
                            batch.0.3,
                        ) != (store, path, conversation, recorded)
                        {
                            *batch = (
                                (
                                    store.clone(),
                                    path.to_owned(),
                                    conversation.to_owned(),
                                    recorded,
                                ),
                                Arc::new(()),
                                Arc::new(()),
                                Arc::new(HistoryWriteCustody::default()),
                            );
                        }
                    }
                    None => presentation_batch = None,
                }
                let attempt = if let Some(claim_id) = queued.history_write_id {
                    let owner = match &queued.effect {
                        RuntimeSideEffect::PersistSessionArchive {
                            conversation_id,
                            operation,
                            ..
                        } => HistoryWriteOwner::Archive(conversation_id.clone(), *operation),
                        RuntimeSideEffect::PersistSavedSessionRetention {
                            schedule_next, ..
                        } => HistoryWriteOwner::Retention(*schedule_next),
                        RuntimeSideEffect::PersistReplayEpoch { attempt } => {
                            HistoryWriteOwner::ReplayEpoch(attempt.work().clone(), attempt.number())
                        }
                        RuntimeSideEffect::PersistAgentSessionMetadata {
                            store,
                            mezzanine_session_id,
                            generation,
                            ..
                        } => HistoryWriteOwner::Metadata(
                            mezzanine_session_id.clone(),
                            *generation,
                            store.agent_session_metadata_checkpoint_file(mezzanine_session_id),
                        ),
                        RuntimeSideEffect::PersistPresentationEntries {
                            path,
                            attempt,
                            entries,
                            ..
                        } => HistoryWriteOwner::Presentation(
                            entries[0].conversation_id.clone(),
                            path.clone(),
                            *attempt,
                            entries.len(),
                        ),
                        RuntimeSideEffect::PersistSteeringPresentation {
                            path,
                            generation,
                            entry,
                            ..
                        } => HistoryWriteOwner::Steering(
                            entry.conversation_id.clone(),
                            path.clone(),
                            *generation,
                        ),
                        _ => unreachable!("history write id belongs to a fenced effect"),
                    };
                    let custody = presentation_batch.as_ref().map_or_else(
                        || {
                            let checkpoint_protected =
                                if matches!(owner, HistoryWriteOwner::Metadata(..)) {
                                    let mut protected = self.parked_transcript_names.clone();
                                    protected.extend(self.reuse_quarantined_names.iter().cloned());
                                    protected.extend(
                                        self.terminal_receipt_fences
                                            .iter()
                                            .filter(|&(_, order)| *order < queued.queue_order)
                                            .map(|(name, _)| name.clone()),
                                    );
                                    protected
                                } else {
                                    BTreeSet::new()
                                };
                            Arc::new(HistoryWriteCustody {
                                checkpoint_protected,
                                reuse_archive_refused: matches!(&owner, HistoryWriteOwner::Archive(name, _)
                                    if self.reuse_quarantined_names.contains(&name.to_ascii_lowercase())),
                                ..Default::default()
                            })
                        },
                        |(_, _, _, custody)| custody.clone(),
                    );
                    if let HistoryWriteOwner::Presentation(conversation, ..)
                    | HistoryWriteOwner::Steering(conversation, ..) = &owner
                    {
                        let name = conversation.to_ascii_lowercase();
                        if self.reuse_quarantined_names.contains(&name)
                            || (matches!(owner, HistoryWriteOwner::Presentation(..))
                                && (self.parked_transcript_names.contains(&name)
                                    || self.terminal_receipt_fences.get(&name).is_some_and(|order| {
                                        *order < queued.queue_order && !self.terminal_prefix.2
                                    })))
                        {
                            custody
                                .reuse_presentation_refused
                                .store(true, Ordering::Release);
                        }
                    }
                    let original = Box::new(queued.clone());
                    let original = if matches!(owner, HistoryWriteOwner::ReplayEpoch(..)) {
                        *custody
                            .replay_offer
                            .lock()
                            .unwrap_or_else(|error| error.into_inner()) = Some(original);
                        None
                    } else {
                        Some(original)
                    };
                    let token = TranscriptWriteAttempt {
                        claim_id,
                        occurrence: presentation_batch
                            .as_ref()
                            .map_or_else(|| Arc::new(()), |(_, token, _, _)| token.clone()),
                        physical: presentation_batch
                            .as_ref()
                            .map_or_else(|| Arc::new(()), |(_, _, physical, _)| physical.clone()),
                        receipt: None,
                        parallel: false,
                        history: Some(custody.clone()),
                        no_replay: false,
                    };
                    self.claimed_history_writes.insert(
                        claim_id,
                        ClaimedHistoryWrite {
                            owner,
                            occurrence: token.occurrence.clone(),
                            physical: Arc::downgrade(&token.physical),
                            original,
                            custody,
                        },
                    );
                    Some(token)
                } else {
                    queued.claim_id.map(|claim_id| {
                        let claim = self
                            .claimed_transcripts
                            .iter_mut()
                            .find(|claim| claim.id == claim_id)
                            .expect("drained transcript claim has an original owner");
                        let token = TranscriptWriteAttempt {
                            claim_id,
                            occurrence: std::sync::Arc::new(()),
                            physical: std::sync::Arc::new(()),
                            receipt: claim.receipt.clone(),
                            parallel,
                            history: None,
                            no_replay: false,
                        };
                        claim.attempt = Some(TranscriptWriteAttemptState {
                            occurrence: token.occurrence.clone(),
                            physical: std::sync::Arc::downgrade(&token.physical),
                            observed: false,
                            offered_at: tokio::time::Instant::now(),
                            verification: None,
                            no_replay: false,
                            parallel,
                            final_drain: false,
                        });
                        token
                    })
                };
                (queued.effect, attempt)
            })
            .collect()
    }

    /// Release only the physically returned, exact archive occurrence.
    pub(super) fn settle_archive_attempt(
        &mut self,
        id: u64,
        occurrence: &Arc<()>,
        conversation: &str,
        operation: crate::runtime::SessionArchiveOperation,
    ) -> bool {
        if !self.settle_history_write(id, occurrence, |owner| {
            matches!(owner, HistoryWriteOwner::Archive(name, op)
                if name == conversation && *op == operation)
        }) {
            return false;
        }
        self.release_conversation_fence(conversation);
        true
    }

    pub(super) fn settle_retention_attempt(
        &mut self,
        id: u64,
        occurrence: &Arc<()>,
        schedule_next: bool,
    ) -> bool {
        self.settle_history_write(id, occurrence, |owner| {
            matches!(owner, HistoryWriteOwner::Retention(schedule) if *schedule == schedule_next)
        })
    }

    pub(super) fn settle_metadata_attempt(
        &mut self,
        id: u64,
        occurrence: &Arc<()>,
        session: &str,
        generation: u64,
        path: &std::path::Path,
    ) -> bool {
        self.settle_history_write(id, occurrence, |owner| {
            matches!(owner, HistoryWriteOwner::Metadata(name, expected, target)
                if name == session && *expected == generation && target == path)
        })
    }

    pub(super) fn settle_presentation_batch(
        &mut self,
        id: u64,
        occurrence: &Arc<()>,
        conversation: &str,
        path: &std::path::Path,
        attempts: &[u64],
        entries: usize,
    ) -> bool {
        let mut batch = self
            .claimed_history_writes
            .iter()
            .filter(|(_, claim)| Arc::ptr_eq(&claim.occurrence, occurrence))
            .collect::<Vec<_>>();
        batch.sort_unstable_by_key(|(id, _)| **id);
        if batch.first().is_none_or(|(first, _)| **first != id)
            || batch.len() != attempts.len()
            || batch.iter().filter_map(|(_, claim)| match &claim.owner {
                HistoryWriteOwner::Presentation(_, _, _, count) => Some(*count),
                _ => None,
            }).try_fold(0usize, usize::checked_add) != Some(entries)
            || !batch.iter().zip(attempts).all(|((_, claim), attempt)| {
                claim.physical.strong_count() == 0
                    && matches!(&claim.owner, HistoryWriteOwner::Presentation(name, target, expected, _)
                        if name == conversation && target == path && expected == attempt)
            })
        {
            return false;
        }
        let ids = batch.into_iter().map(|(&id, _)| id).collect::<Vec<_>>();
        for id in ids {
            self.claimed_history_writes.remove(&id);
            self.history_write_fences.remove(&id);
        }
        true
    }

    pub(super) fn settle_steering_attempt(
        &mut self,
        id: u64,
        occurrence: &Arc<()>,
        conversation: &str,
        path: &std::path::Path,
        generation: u64,
    ) -> bool {
        self.settle_history_write(id, occurrence, |owner| {
            matches!(owner, HistoryWriteOwner::Steering(name, target, expected)
                if name == conversation && target == path && *expected == generation)
        })
    }

    pub(super) fn settle_replay_epoch_attempt(
        &mut self,
        id: u64,
        occurrence: &Arc<()>,
        completion: &crate::runtime::RuntimeReplayEpochCompletion,
    ) -> bool {
        self.settle_history_write(id, occurrence, |owner| {
            matches!(owner, HistoryWriteOwner::ReplayEpoch(work, attempt)
                if work == completion.publication()
                    && *attempt == completion.attempt_number())
        })
    }

    /// The replay worker retains its exact result before returning. A timer can
    /// observe it even when the event carrying our writer witness was lost.
    pub(super) fn observe_retained_replay_result(&mut self, pane: &str, generation: u64) -> bool {
        let Some((&id, claim)) = self.claimed_history_writes.iter().find(|(_, claim)| {
            matches!(&claim.owner, HistoryWriteOwner::ReplayEpoch(work, _)
                if work.pane() == pane && work.generation() == generation)
        }) else {
            return false;
        };
        let HistoryWriteOwner::ReplayEpoch(work, _) = &claim.owner else {
            unreachable!("selected a replay publication")
        };
        let occurrence = claim.occurrence.clone();
        let Some(completion) = work.completed() else {
            return false;
        };
        self.settle_replay_epoch_attempt(id, &occurrence, &completion)
    }

    /// The service watchdog cannot adopt or retry past an actor-owned writer
    /// occurrence, even if the service's own attempt guard has already dropped.
    pub(super) fn has_claimed_replay_write(&self, pane: &str, generation: u64) -> bool {
        self.claimed_history_writes.values().any(|claim| {
            matches!(&claim.owner, HistoryWriteOwner::ReplayEpoch(work, _)
                if work.pane() == pane && work.generation() == generation)
        })
    }

    fn settle_history_write(
        &mut self,
        id: u64,
        occurrence: &Arc<()>,
        matches: impl FnOnce(&HistoryWriteOwner) -> bool,
    ) -> bool {
        if !self.claimed_history_writes.get(&id).is_some_and(|claim| {
            matches(&claim.owner)
                && Arc::ptr_eq(&claim.occurrence, occurrence)
                && claim.physical.strong_count() == 0
        }) {
            return false;
        }
        self.claimed_history_writes.remove(&id);
        self.history_write_fences.remove(&id);
        true
    }

    /// Accepts only the current physical writer, or an exact compatibility claim.
    pub(super) fn observe_transcript_attempt(
        &mut self,
        id: u64,
        occurrence: Option<&std::sync::Arc<()>>,
    ) -> bool {
        let Some(claim) = self
            .claimed_transcripts
            .iter_mut()
            .find(|claim| claim.id == id && !claim.blocked)
        else {
            return false;
        };
        let Some(attempt) = claim.attempt.as_mut() else {
            return occurrence.is_none();
        };
        if attempt.observed
            || attempt.physical.strong_count() != 0
            || !occurrence
                .is_some_and(|occurrence| std::sync::Arc::ptr_eq(&attempt.occurrence, occurrence))
        {
            return false;
        }
        attempt.observed = true;
        true
    }

    /// Records a failure only after the actor has authenticated its exact
    /// physical occurrence. Returns uncertainty predating this dispatch and
    /// the retained cause; an unobserved dispatch adds no diagnostic cause.
    pub(super) fn record_transcript_attempt_failure(
        &mut self,
        id: u64,
        evidence: Option<TranscriptWriteFailureEvidence>,
        error: &str,
    ) -> (bool, crate::MezError) {
        let claim = self
            .claimed_transcripts
            .iter_mut()
            .find(|claim| claim.id == id)
            .expect("authenticated transcript attempt has a retained claim");
        let previous = claim.prior_raw_possible;
        claim.prior_raw_possible |=
            evidence.is_none_or(TranscriptWriteFailureEvidence::may_have_entered_raw);
        let first = claim.first_write_failure.get_or_insert_with(|| {
            if evidence == Some(TranscriptWriteFailureEvidence::VerifiedReceiptOverlapMismatch) {
                crate::MezError::conflict(error)
            } else {
                crate::MezError::invalid_state(format!(
                    "terminal transcript append failed: {error}"
                ))
            }
        });
        (previous, first.clone())
    }

    /// Drains ordered persistence effects for compatibility callers that do
    /// not consume claim identities.
    pub(super) fn drain_persistence(&mut self, limit: usize) -> Vec<RuntimeSideEffect> {
        self.drain_persistence_claims(limit)
            .into_iter()
            .map(|(effect, _)| effect)
            .collect()
    }

    /// Whether any production dispatch still owns its blocking write reservation.
    pub(super) fn has_live_transcript_write(&self) -> bool {
        self.claimed_history_writes
            .values()
            .any(|claim| claim.physical.strong_count() != 0)
            || self.claimed_transcripts.iter().any(|claim| {
                claim
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.physical.strong_count() != 0)
            })
    }

    /// Restores retired, provably unstarted history offers at their original
    /// queue position, including behind any independent read skipped by the
    /// writer. Retention outcomes use normal event ingress; unknown writes
    /// keep their original fence.
    pub(super) fn recover_retention_writes(&mut self) -> Vec<PersistenceEvent> {
        let mut unstarted = Vec::new();
        let mut outcomes = Vec::new();
        for (&id, claim) in &self.claimed_history_writes {
            if claim.physical.strong_count() != 0 {
                continue;
            }
            if claim.custody.outcome.get().is_none()
                && let HistoryWriteOwner::Presentation(cid, path, member, _) = &claim.owner
                && let Some((receipt, attempts, entries)) = claim.custody.presentation.get()
                && attempts.first() == Some(member)
            {
                let _ = claim
                    .custody
                    .outcome
                    .set(PersistenceEvent::PresentationFailed {
                        conversation_id: cid.clone(),
                        path: path.clone(),
                        attempts: attempts.clone(),
                        entries: *entries,
                        stage: crate::runtime::PresentationAppendFailureStage::Uncertain,
                        evidence: receipt.pending().map(|pending| {
                            crate::runtime::PresentationFailureEvidence::recorded(attempts, pending)
                        }),
                        error: "presentation worker retired without returning its outcome".into(),
                    });
            }
            if let Some(outcome) = claim.custody.outcome.get() {
                // A physical presentation batch shares one outcome. Only its
                // original first claim can present the entire ordered result.
                if let HistoryWriteOwner::Presentation(_, _, member, _) = &claim.owner {
                    let (PersistenceEvent::PresentationCompleted { attempts, .. }
                    | PersistenceEvent::PresentationFailed { attempts, .. }) = outcome
                    else {
                        continue;
                    };
                    if attempts.first() != Some(member) {
                        continue;
                    }
                }
                outcomes.push((
                    id,
                    PersistenceEvent::TranscriptClaim {
                        claim_id: id,
                        attempt: Some(claim.occurrence.clone()),
                        outcome: Box::new(outcome.clone()),
                    },
                ));
            } else if !claim.custody.started.load(Ordering::Acquire) {
                unstarted.push(id);
            }
        }
        unstarted.sort_unstable();
        for id in unstarted {
            let claim = self
                .claimed_history_writes
                .remove(&id)
                .expect("located unstarted history offer");
            let queued = *claim
                .original
                .or_else(|| {
                    // The physical guard has retired, so no writer can still
                    // access this unstarted offer's slot.
                    claim
                        .custody
                        .replay_offer
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .take()
                })
                .expect("unstarted history offer retains its original descriptor");
            let position = self
                .persistence
                .iter()
                .position(|later| later.queue_order > queued.queue_order)
                .unwrap_or(self.persistence.len());
            self.persistence.insert(position, queued);
            self.terminal_prefix = Default::default();
            self.bookkeeping_writer_cursor = 0;
            self.bookkeeping_reader_cursor = 0;
            self.parallel_append_scan = Default::default();
        }
        outcomes.sort_unstable_by_key(|(id, _)| *id);
        outcomes.into_iter().map(|(_, event)| event).collect()
    }

    /// After physical retirement, verify only exact reuse archive receipts.
    /// One bounded verifier per occurrence; it has no append authority. A normal
    /// acknowledgement can win the race without waiting for the verifier.
    pub(super) fn reconcile_reuse_archive_claims(
        &mut self,
        service: &crate::runtime::RuntimeSessionService,
    ) -> Vec<PersistenceEvent> {
        let mut outcomes = Vec::new();
        for claim in &mut self.claimed_transcripts {
            let RuntimeSideEffect::PersistTranscriptEntries { store, path, batch } = &claim.effect
            else {
                continue;
            };
            let Some(attempt) = &mut claim.attempt else {
                continue;
            };
            if claim.blocked
                || attempt.observed
                || attempt.physical.strong_count() != 0
                || !service.is_reuse_archive_append(store, path, batch)
            {
                continue;
            }
            if let Some((deadline, task)) = &mut attempt.verification {
                let verified = if tokio::time::Instant::now() >= *deadline {
                    false
                } else {
                    match task.try_recv() {
                        Ok(verified) => verified,
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => continue,
                        Err(tokio::sync::oneshot::error::TryRecvError::Closed) => false,
                    }
                };
                outcomes.push(PersistenceEvent::TranscriptClaim {
                    claim_id: claim.id,
                    attempt: Some(attempt.occurrence.clone()),
                    outcome: Box::new(Self::reuse_archive_verification_outcome(
                        path.clone(),
                        batch.clone(),
                        verified,
                    )),
                });
            } else if attempt.offered_at.elapsed() >= std::time::Duration::from_secs(2) {
                let (store, batch, selection, id) = (
                    store.clone(),
                    batch.clone(),
                    claim
                        .receipt
                        .as_ref()
                        .map(|receipt| receipt.selection.clone()),
                    claim.id,
                );
                let (send, receive) = tokio::sync::oneshot::channel();
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                attempt.verification = Some((deadline, receive));
                tokio::task::spawn_blocking(move || {
                    // Verification owns the original selection, not its writer permit.
                    let verified = selection.is_some_and(|selection| {
                        for delay_ms in [10, 50, 200, 0] {
                            if send.is_closed() || tokio::time::Instant::now() >= deadline {
                                return false;
                            }
                            match store.verify_retired_ordinary_receipt(&batch, id, &selection) {
                                Ok(()) => return true,
                                Err(error)
                                    if delay_ms != 0
                                        && error.io_kind()
                                            == Some(std::io::ErrorKind::WouldBlock) =>
                                {
                                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                                }
                                Err(_) => return false,
                            }
                        }
                        false
                    });
                    let _ = send.send(verified);
                });
            }
        }
        outcomes
    }

    /// Build only the original claim's acknowledgement, never a writer offer.
    fn reuse_archive_verification_outcome(
        path: std::path::PathBuf,
        batch: crate::storage::transcript::TranscriptAppendBatch,
        verified: bool,
    ) -> PersistenceEvent {
        let conversation_id = batch.conversation_id().to_owned();
        let first_sequence = batch.first_sequence();
        if verified {
            PersistenceEvent::TranscriptCompleted {
                conversation_id,
                first_sequence,
                batch,
                path,
                bytes: 0,
            }
        } else {
            PersistenceEvent::TranscriptFailed {
                conversation_id, first_sequence, batch, path,
                error: "original reuse archive receipt could not be verified; start a fresh conversation".into(),
                evidence: Some(TranscriptWriteFailureEvidence::JoinUncertain),
                retryable: false,
            }
        }
    }

    /// Restores claimed transcript writes ahead of later queued work after a
    /// persistence worker is known to have stopped. The store checks any
    /// committed prefix under its conversation lock before writing again.
    pub(super) fn recover_claimed_transcripts(&mut self) -> usize {
        self.requeue_claimed_transcripts(None)
    }

    /// Marks the matching original dispatch before it leaves actor ownership.
    pub(super) fn prohibit_append_replay(&mut self, offer: &mut TranscriptWriteAttempt) {
        if let Some(attempt) = self
            .claimed_transcripts
            .iter_mut()
            .find(|claim| claim.id == offer.claim_id)
            .and_then(|claim| claim.attempt.as_mut())
            .filter(|attempt| Arc::ptr_eq(&attempt.occurrence, &offer.occurrence))
        {
            attempt.no_replay = true;
            offer.no_replay = true;
        }
    }

    /// Retries one completed attempt without disturbing other physical workers.
    pub(super) fn retry_claimed_transcript_id(&mut self, id: u64) {
        if self.claimed_transcripts.iter().any(|claim| {
            claim.id == id
                && claim
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.final_drain)
        }) {
            // The descriptor has already left the queue. Keep the original
            // claim and fence; only replacement startup may reoffer it.
            return;
        }
        self.requeue_claimed_transcripts(Some(id));
    }

    /// Marks only the exact attempts being offered after publisher retirement.
    pub(super) fn mark_final_drain_attempts(&mut self, attempts: &[PersistenceAttempt]) {
        for (_, token) in attempts {
            if let Some(token) = token
                && let Some(attempt) = self
                    .claimed_transcripts
                    .iter_mut()
                    .find(|claim| claim.id == token.claim_id)
                    .and_then(|claim| claim.attempt.as_mut())
                && Arc::ptr_eq(&attempt.occurrence, &token.occurrence)
            {
                attempt.final_drain = true;
            }
        }
    }

    /// Counts authenticated failed dispatches for an owned completion archive.
    /// Requeue never resets this count or the original claim.
    pub(super) fn completion_archive_write_retry_exhausted(&mut self, id: u64) -> bool {
        const MAX_FAILED_DISPATCHES: u8 = 3;
        let claim = self
            .claimed_transcripts
            .iter_mut()
            .find(|claim| claim.id == id)
            .expect("validated completion archive write claim disappeared");
        claim.completion_archive_write_failures =
            claim.completion_archive_write_failures.saturating_add(1);
        claim.completion_archive_write_failures >= MAX_FAILED_DISPATCHES
    }

    /// Resolves a legacy untagged failure to the same first owner as settlement.
    pub(super) fn retry_claimed_transcript(
        &mut self,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) {
        if let Some(id) = self.claimed_transcripts.iter().find_map(|claim| {
            (!claim.blocked && matches!(&claim.effect, RuntimeSideEffect::PersistTranscriptEntries { batch, path: claimed_path, .. } if batch == entries && claimed_path == path)).then_some(claim.id)
        }) {
            self.retry_claimed_transcript_id(id);
        }
    }

    fn requeue_claimed_transcripts(&mut self, only_id: Option<u64>) -> usize {
        let mut count = 0;
        for claim in self.claimed_transcripts.iter_mut().rev() {
            if claim.blocked
                || only_id.is_some_and(|id| claim.id != id)
                || claim
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.no_replay)
            {
                continue;
            }
            if let Some(attempt) = &mut claim.attempt {
                // Explicit recovery can abandon an attempt whose callback was
                // lost. Its stopped reservation does not prove no disk effects.
                claim.prior_raw_possible |= !attempt.observed;
                attempt.observed = true;
            }
            if !self
                .persistence
                .iter()
                .any(|queued| queued.recovered_claim == Some(claim.id))
            {
                // Recovered claims precede fresh work, but must not overtake
                // earlier claims already queued for retry.
                let position = self
                    .persistence
                    .iter()
                    .position(|queued| queued.recovered_claim.is_none_or(|id| id > claim.id))
                    .unwrap_or(self.persistence.len());
                self.persistence.insert(
                    position,
                    QueuedPersistence {
                        effect: claim.effect.clone(),
                        retained_audit_restore: false,
                        enqueued_at: std::time::Instant::now(),
                        // Exact claimed append retries precede fresh offers.
                        queue_order: 0,
                        recovered_claim: Some(claim.id),
                        claim_id: Some(claim.id),
                        history_write_id: None,
                        receipt_held: false,
                        receipt_failed: false,
                        receipt_terminal_refusal: false,
                        receipt_reuse_quarantine: false,
                        receipt: None,
                        direct_submission: false,
                        receipt_recovery_requested: true,
                    },
                );
                self.bookkeeping_writer_cursor = 0;
                self.bookkeeping_reader_cursor = 0;
                self.terminal_prefix = Default::default();
                self.parallel_append_scan = Default::default();
                count += 1;
            }
        }
        count
    }

    /// Stops replaying an exact permanently rejected claim without hiding its logical rows.
    pub(super) fn block_claimed_transcript(
        &mut self,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) {
        if !self.owns_claimed_transcript(entries, path) {
            return;
        }
        if let Some(claim) = self.claimed_transcripts.iter_mut().find(|claim| {
            !claim.blocked && matches!(&claim.effect, RuntimeSideEffect::PersistTranscriptEntries { batch: claimed, path: claimed_path, .. } if claimed == entries && claimed_path == path)
        }) {
            claim.blocked = true;
            claim.receipt = None;
            if let Some(position) = self.persistence.iter().position(|queued| queued.recovered_claim == Some(claim.id)) {
                self.remove_queued_persistence(position);
            }
        }
    }

    /// Retires only the exact immutable transcript write acknowledged by a worker.
    pub(super) fn settle_claimed_transcript(
        &mut self,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) -> bool {
        let Some(position) = self.claimed_transcripts.iter().position(|claim| {
            !claim.blocked && matches!(&claim.effect, RuntimeSideEffect::PersistTranscriptEntries { batch: claimed, path: claimed_path, .. } if claimed == entries && claimed_path == path)
        }) else { return false; };
        let Some(claim) = self.claimed_transcripts.remove(position) else {
            return false;
        };
        self.release_transcript_fence(&claim.effect);
        if let Some(position) = self
            .persistence
            .iter()
            .position(|queued| queued.recovered_claim == Some(claim.id))
        {
            self.remove_queued_persistence(position);
        }
        true
    }

    /// Resolves a physical callback's immutable proposal to the store the
    /// actor actually issued. The caller must still authenticate the attempt.
    pub(super) fn physical_transcript_claim_store(
        &self,
        id: u64,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) -> Option<(crate::storage::transcript::AgentTranscriptStore, bool)> {
        let claim = self
            .claimed_transcripts
            .iter()
            .find(|claim| claim.id == id && !claim.blocked && claim.attempt.is_some())?;
        match &claim.effect {
            RuntimeSideEffect::PersistTranscriptEntries {
                store,
                path: owned_path,
                batch: owned,
            } if owned_path == path && owned.shares_ordinary_proposal(batch) => {
                Some((store.clone(), claim.direct_submission))
            }
            _ => None,
        }
    }

    /// Reports whether a worker event still names an exact claimed append.
    pub(super) fn owns_claimed_transcript_id(
        &self,
        id: u64,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) -> bool {
        id != 0 && self.claimed_transcripts.iter().any(|claim| {
            claim.id == id && !claim.blocked && matches!(&claim.effect, RuntimeSideEffect::PersistTranscriptEntries { batch: claimed, path: claimed_path, .. } if claimed == entries && claimed_path == path)
        })
    }

    /// Blocks only the exact claimed append named by a worker failure.
    pub(super) fn block_claimed_transcript_id(
        &mut self,
        id: u64,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) {
        if !self.owns_claimed_transcript_id(id, entries, path) {
            return;
        }
        if let Some(position) = self
            .claimed_transcripts
            .iter()
            .position(|claim| claim.id == id)
        {
            let claim = &mut self.claimed_transcripts[position];
            claim.blocked = true;
            // Blocked claims never receive another writer offer. Preserve the
            // logical fence and on-disk journal, not a permanently pinned slot.
            claim.receipt = None;
            if let Some(name) = claim.parked_ordinary_name() {
                let claim = self
                    .claimed_transcripts
                    .remove(position)
                    .expect("located claim");
                self.parked_transcript_names.insert(name);
                self.parked_transcripts.insert(id, claim);
            }
        }
        self.parallel_append_scan = Default::default();
        self.remove_recovered_persistence(id);
    }

    /// Quarantines a reuse append after authenticated physical retirement.
    /// Its original effect and alias fence remain parked, including when RAW
    /// may have changed. Parking here is not a pre-RAW refusal classification.
    pub(super) fn quarantine_reuse_archive_claim(&mut self, id: u64) {
        let Some(position) = self.claimed_transcripts.iter().position(|claim| {
            claim.id == id
                && claim
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.observed && attempt.physical.strong_count() == 0)
        }) else {
            return;
        };
        let Some(owner) = OrdinaryOwner::refused(&self.claimed_transcripts[position].effect) else {
            return;
        };
        let mut claim = self
            .claimed_transcripts
            .remove(position)
            .expect("located reuse claim");
        claim.blocked = true;
        claim.receipt = None;
        if let Some(attempt) = claim.attempt.as_mut() {
            attempt.verification = None;
        }
        self.parked_transcript_names
            .insert(owner.folded_conversation().to_owned());
        self.parked_transcripts.insert(id, claim);
        self.parallel_append_scan = Default::default();
        self.remove_recovered_persistence(id);
    }

    /// Retires only the exact claimed append named by a worker completion.
    pub(super) fn settle_claimed_transcript_id(
        &mut self,
        id: u64,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) -> bool {
        if !self.owns_claimed_transcript_id(id, entries, path) {
            return false;
        }
        let position = self
            .claimed_transcripts
            .iter()
            .position(|claim| claim.id == id)
            .expect("validated claim owner");
        let claim = self
            .claimed_transcripts
            .remove(position)
            .expect("located claim owner");
        self.release_transcript_fence(&claim.effect);
        self.remove_recovered_persistence(id);
        true
    }

    /// Reports whether a worker event still names an exact claimed append.
    pub(super) fn owns_claimed_transcript(
        &self,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) -> bool {
        self.claimed_transcripts.iter().any(|claim| {
            !claim.blocked && matches!(&claim.effect, RuntimeSideEffect::PersistTranscriptEntries { batch: claimed, path: claimed_path, .. } if claimed == entries && claimed_path == path)
        })
    }

    /// Observes retention of an exact append, including held admission and
    /// blocked writer claims. Neither stage alone proves full retirement.
    #[cfg(test)]
    pub(super) fn retains_transcript_claim_for_tests(
        &self,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) -> bool {
        self.claimed_transcripts
            .iter()
            .chain(self.parked_transcripts.values())
            .map(|claim| &claim.effect)
            .chain(self.persistence.iter().map(|queued| &queued.effect))
            .any(|effect| {
                matches!(effect, RuntimeSideEffect::PersistTranscriptEntries { batch: claimed, path: claimed_path, .. } if claimed == entries && claimed_path == path)
            })
    }

    /// Untagged compatibility outcomes cannot settle a production writer claim.
    pub(super) fn requires_transcript_attempt(
        &self,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) -> bool {
        self.claimed_transcripts.iter().any(|claim| {
            !claim.blocked && claim.attempt.is_some() && matches!(&claim.effect, RuntimeSideEffect::PersistTranscriptEntries { batch: claimed, path: claimed_path, .. } if claimed == entries && claimed_path == path)
        })
    }

    /// Matches exact initial payload, path and mandatory physical claim id.
    pub(super) fn owns_claimed_initial_transcript(
        &self,
        id: u64,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) -> bool {
        self.claimed_transcripts.iter().any(|claim| !claim.blocked
            && id != 0 && claim.id == id
            && matches!(&claim.effect, RuntimeSideEffect::PersistInitialTranscript {batch: owned,path: owned_path,..} if owned == batch && owned_path == path))
    }

    /// Retires one exact completed initial owner, including metadata-only work.
    pub(super) fn settle_claimed_initial_transcript(
        &mut self,
        id: u64,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) -> bool {
        if !self.owns_claimed_initial_transcript(id, batch, path) {
            return false;
        }
        let Some(position) = self.claimed_transcripts.iter().position(|claim| !claim.blocked
            && claim.id == id
            && matches!(&claim.effect, RuntimeSideEffect::PersistInitialTranscript {batch: owned,path: owned_path,..} if owned == batch && owned_path == path)) else {return false;};
        let Some(claim) = self.claimed_transcripts.remove(position) else {
            return false;
        };
        self.release_transcript_fence(&claim.effect);
        self.remove_recovered_persistence(claim.id);
        true
    }

    /// Keeps a permanently rejected initial owner visible without worker replay.
    pub(super) fn block_claimed_initial_transcript(
        &mut self,
        id: u64,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) {
        if !self.owns_claimed_initial_transcript(id, batch, path) {
            return;
        }
        if let Some(claim) = self.claimed_transcripts.iter_mut().find(|claim| !claim.blocked
            && claim.id == id
            && matches!(&claim.effect, RuntimeSideEffect::PersistInitialTranscript {batch: owned,path: owned_path,..} if owned == batch && owned_path == path)) {
            claim.blocked = true;
            let id = claim.id;
            self.remove_recovered_persistence(id);
        }
    }

    fn remove_recovered_persistence(&mut self, id: u64) {
        if let Some(position) = self
            .persistence
            .iter()
            .position(|queued| queued.recovered_claim == Some(id))
        {
            self.remove_queued_persistence(position);
        }
    }

    /// Retires exact persistence work that no worker has claimed yet.
    pub(super) fn retire_queued_provider_settlement(&mut self, turn_id: &str, generation: u64) {
        let len = self.persistence.len();
        self.persistence.retain(|queued| {
            !matches!(&queued.effect, RuntimeSideEffect::SettleAgentProviderPersistence { work }
                if work.turn.turn_id == turn_id && work.generation == generation)
        });
        if self.persistence.len() != len {
            self.bookkeeping_writer_cursor = 0;
            self.bookkeeping_reader_cursor = 0;
            self.parallel_append_scan = Default::default();
        }
    }

    /// Drains deferred interactive commands without inspecting provider work.
    pub(super) fn drain_commands(&mut self, limit: usize) -> Vec<RuntimeSideEffect> {
        self.commands
            .drain(..limit.min(self.commands.len()))
            .collect()
    }

    /// Withdraws only descriptors being recovered from their actual filesystem
    /// source. Other families and authoritative payload custody remain untouched.
    pub(super) fn withdraw_filesystem_offers(&mut self) {
        self.provider.retain(|effect| {
            !matches!(
                effect,
                RuntimeSideEffect::DispatchNativeFilesystemAction { .. }
            )
        });
    }

    /// Drains provider-service work in FIFO order without inspecting unrelated
    /// clipboard, hook, persistence, status, timer, or compatibility effects.
    pub(super) fn drain_provider(&mut self, limit: usize) -> Vec<RuntimeSideEffect> {
        self.provider
            .drain(..limit.min(self.provider.len()))
            .collect()
    }

    /// Transfers already-admitted, read-only attachment refreshes while
    /// completion admission is fenced. All other offers stay in FIFO order.
    pub(super) fn drain_provider_browser_refreshes(
        &mut self,
        limit: usize,
    ) -> Vec<RuntimeSideEffect> {
        let mut drained = Vec::new();
        self.provider.retain(|effect| {
            if drained.len() < limit
                && matches!(
                    effect,
                    RuntimeSideEffect::DispatchRecordBrowserRefresh { .. }
                )
            {
                drained.push(effect.clone());
                false
            } else {
                true
            }
        });
        drained
    }

    /// An inference claim can fence new work. Leave everything after the
    /// first such offer in the actor until its claim outcome is known.
    pub(super) fn drain_provider_through_inference(
        &mut self,
        limit: usize,
    ) -> Vec<RuntimeSideEffect> {
        let limit = self
            .provider
            .iter()
            .take(limit)
            .position(|effect| matches!(effect, RuntimeSideEffect::DispatchAgentProvider { .. }))
            .map_or(limit, |index| index + 1);
        self.drain_provider(limit)
    }

    /// Drains coalesced client render invalidations in first-admission order.
    pub(super) fn drain_renders(&mut self, limit: usize) -> Vec<RuntimeSideEffect> {
        let mut drained = Vec::new();
        while drained.len() < limit {
            let Some(client_id) = self.render_order.pop_front() else {
                break;
            };
            if let Some(reason) = self.renders.remove(&client_id) {
                drained.push(RuntimeSideEffect::RenderClient { client_id, reason });
            }
        }
        drained
    }

    /// Drains one client's coalesced render invalidation without inspecting
    /// other client routes.
    pub(super) fn drain_render_for_client(
        &mut self,
        client_id: &crate::host::async_runtime::ClientId,
    ) -> Option<RuntimeSideEffect> {
        let reason = self.renders.remove(client_id)?;
        self.render_order.retain(|queued| queued != client_id);
        Some(RuntimeSideEffect::RenderClient {
            client_id: client_id.clone(),
            reason,
        })
    }

    /// Drains latest complete output frames for either every client or one
    /// exact client without scanning unrelated side-effect families.
    pub(super) fn drain_flushes(
        &mut self,
        client_id: Option<&crate::host::async_runtime::ClientId>,
        limit: usize,
    ) -> Vec<RuntimeSideEffect> {
        let mut drained = Vec::new();
        if let Some(client_id) = client_id {
            if limit > 0
                && let Some(effect) = self.flushes.remove(client_id)
            {
                self.flush_order.retain(|queued| queued != client_id);
                drained.push(effect);
            }
            return drained;
        }
        while drained.len() < limit {
            let Some(client_id) = self.flush_order.pop_front() else {
                break;
            };
            if let Some(effect) = self.flushes.remove(&client_id) {
                drained.push(effect);
            }
        }
        drained
    }

    /// Returns whether queued provider-service work satisfies one ownership
    /// predicate without scanning unrelated worker routes.
    pub(super) fn any_provider(&self, predicate: impl FnMut(&RuntimeSideEffect) -> bool) -> bool {
        self.provider.iter().any(predicate)
    }

    #[cfg(test)]
    pub(super) fn queued_provider_turns_for_tests(&self) -> Vec<String> {
        self.provider
            .iter()
            .filter_map(|effect| match effect {
                RuntimeSideEffect::DispatchAgentProvider { turn_id, .. } => Some(turn_id.clone()),
                _ => None,
            })
            .collect()
    }

    /// Drains status refresh work in FIFO order without inspecting unrelated
    /// clipboard, hook, persistence, or compatibility-queue effects.
    pub(super) fn drain_status(&mut self, limit: usize) -> Vec<RuntimeSideEffect> {
        self.status.drain(..limit.min(self.status.len())).collect()
    }

    /// Drains timer operations in actor emission order without inspecting
    /// clipboard, hook, persistence, status, or compatibility-queue effects.
    pub(super) fn drain_timers(&mut self, limit: usize) -> Vec<RuntimeSideEffect> {
        self.timers.drain(..limit.min(self.timers.len())).collect()
    }

    /// Drains dedicated worker lanes for the test-only generic adapter after
    /// it has consumed compatibility-queue work. Production workers always
    /// claim their exact lane directly; this bounded helper keeps existing
    /// generic test probes able to observe queued effects.
    #[cfg(test)]
    pub(super) fn drain_compat(&mut self, limit: usize) -> Vec<RuntimeSideEffect> {
        let mut drained = Vec::new();
        drained.extend(self.drain_renders(limit));
        drained.extend(self.drain_flushes(None, limit.saturating_sub(drained.len())));
        for lane in [&mut self.clipboard, &mut self.hooks] {
            let remaining = limit.saturating_sub(drained.len());
            if remaining == 0 {
                break;
            }
            drained.extend(lane.drain(..remaining.min(lane.len())));
        }
        let remaining = limit.saturating_sub(drained.len());
        for _ in 0..remaining.min(self.persistence.len()) {
            if self
                .persistence
                .front()
                .is_some_and(|queued| queued.history_write_id.is_some())
            {
                break;
            }
            let queued = self
                .remove_queued_persistence(0)
                .expect("bounded compatibility drain");
            if queued.recovered_claim.is_none() {
                if let Some(id) = queued.claim_id {
                    self.unscheduled_transcript_receipts.remove(&id);
                    self.transcript_receipt_dispatches.remove(&id);
                }
                self.release_transcript_fence(&queued.effect);
            }
            drained.push(queued.effect);
        }
        for lane in [
            &mut self.commands,
            &mut self.provider,
            &mut self.status,
            &mut self.timers,
        ] {
            let remaining = limit.saturating_sub(drained.len());
            if remaining == 0 {
                break;
            }
            drained.extend(lane.drain(..remaining.min(lane.len())));
        }
        for lane in self.pane_processes.values_mut() {
            let remaining = limit.saturating_sub(drained.len());
            if remaining == 0 {
                break;
            }
            drained.extend(lane.drain(..remaining.min(lane.len())));
        }
        self.pane_processes.retain(|_, lane| !lane.is_empty());
        drained
    }
}

#[cfg(test)]
mod transcript_claim_tests {
    use super::*;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    #[test]
    fn parallel_append_passes_terminal_admission_refusals_without_passing_aliases_or_barriers() {
        let store = crate::storage::transcript::AgentTranscriptStore::new(std::env::temp_dir());
        let reopened = crate::storage::transcript::AgentTranscriptStore::new(store.root());
        let mut route = RuntimeSideEffectRouter::default();
        let push = |route: &mut RuntimeSideEffectRouter,
                    store: &crate::storage::transcript::AgentTranscriptStore,
                    name: &str| {
            let row = TranscriptEntry {
                conversation_id: name.into(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: TranscriptRole::User,
                turn_id: "turn-1".into(),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: "generated append".into(),
            };
            route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
                path: store.transcript_path(name).unwrap(),
                store: store.clone(),
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                    .unwrap(),
            });
            route.next_transcript_claim_id()
        };
        // Replacement inherits a lateral scan stopped just before a barrier.
        // An alias splits the inert prefix. The single final ordered probe
        // must observe exhaustion without restarting or offering the alias.
        let mut replacement = RuntimeSideEffectRouter::default();
        for i in 0..BOOKKEEPING_SCAN_LIMIT {
            let id = push(&mut replacement, &store, &format!("refused-{i}"));
            assert!(replacement.finish_transcript_receipt(id, false));
            replacement.retain_original_receipt_refusal(id);
            if i == 0 {
                let alias = push(&mut replacement, &reopened, "REFUSED-0");
                assert!(replacement.finish_transcript_receipt(alias, true));
            }
        }
        replacement.push_persistence(RuntimeSideEffect::PersistSavedSessionRetention {
            store: store.clone(),
            now_unix_seconds: 1,
            protected_conversation_ids: Default::default(),
            schedule_next: false,
        });
        assert!(
            replacement
                .drain_persistence_attempts(8, None, true)
                .is_empty()
        );
        assert!(replacement.drain_parallel_append().is_none());
        assert_eq!(
            replacement.parallel_append_scan.0,
            BOOKKEEPING_SCAN_LIMIT + 1
        );
        replacement.recover_claimed_transcripts();
        assert_eq!(replacement.retry_failed_transcript_receipts(), 0);
        assert!(replacement.drain_parallel_append().is_none());
        assert!(
            replacement
                .drain_persistence_attempts(8, None, true)
                .is_empty()
        );
        assert!(replacement.final_writer_drain_ready().is_err());
        assert_eq!(replacement.persistence.len(), BOOKKEEPING_SCAN_LIMIT + 2);

        for i in 0..=BOOKKEEPING_SCAN_LIMIT {
            let id = push(&mut route, &store, &format!("refused-{i}"));
            assert!(route.finish_transcript_receipt(id, false));
            route.retain_original_receipt_refusal(id);
        }
        let alias = push(&mut route, &reopened, "REFUSED-0");
        assert!(route.finish_transcript_receipt(alias, true));
        let sibling = push(&mut route, &reopened, "independent");
        assert!(route.finish_transcript_receipt(sibling, true));
        route.push_persistence(RuntimeSideEffect::Persist {
            target: crate::runtime::PersistenceTarget::AuditLog,
            path: std::env::temp_dir().join("unexecuted-refusal-barrier"),
            bytes: Vec::new(),
            mode: crate::runtime::PersistenceWriteMode::Append,
        });
        let later = push(&mut route, &reopened, "after-barrier");
        assert!(route.finish_transcript_receipt(later, true));
        assert_eq!(route.retry_failed_transcript_receipts(), 0);
        assert!(route.drain_parallel_append().is_none());
        let (effect, attempt) = route
            .drain_parallel_append()
            .expect("independent ready append");
        let attempt = attempt.unwrap();
        assert_eq!(attempt.claim_id, sibling);
        let RuntimeSideEffect::PersistTranscriptEntries { batch, path, .. } = effect else {
            panic!("expected original sibling append");
        };
        drop(attempt.physical);
        assert!(route.observe_transcript_attempt(sibling, Some(&attempt.occurrence)));
        assert!(route.settle_claimed_transcript_id(sibling, &batch, &path));
        assert!(route.drain_parallel_append().is_none());
        assert!(route.drain_parallel_append().is_none());
        assert!(route.drain_persistence_attempts(8, None, true).is_empty());
        assert!(!route.final_writer_drain_ready().unwrap());
        assert!(route.drain_persistence_attempts(8, None, true).is_empty());
        assert!(route.final_writer_drain_ready().is_err());
    }

    /// A held owner with a long train of followers cannot hide the first
    /// independent ready append beyond one bounded inspection window.
    #[test]
    fn parallel_append_resumes_scan_past_dependent_followers() {
        let store = crate::storage::transcript::AgentTranscriptStore::new(std::env::temp_dir());
        let mut route = RuntimeSideEffectRouter::default();
        for index in 0..=BOOKKEEPING_SCAN_LIMIT + 1 {
            let row = TranscriptEntry {
                conversation_id: match index {
                    BOOKKEEPING_SCAN_LIMIT => "independent".into(),
                    index if index > BOOKKEEPING_SCAN_LIMIT => "later".into(),
                    _ => "held".into(),
                },
                sequence: index as u64 + 1,
                created_at_unix_seconds: 1,
                role: TranscriptRole::User,
                turn_id: "turn-1".into(),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: "generated append".into(),
            };
            route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
                path: store.transcript_path(&row.conversation_id).unwrap(),
                store: store.clone(),
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                    .unwrap(),
            });
            if (1..=BOOKKEEPING_SCAN_LIMIT).contains(&index) {
                assert!(route.finish_transcript_receipt(route.next_transcript_claim_id(), true));
            }
        }
        let ready = route.persistence[BOOKKEEPING_SCAN_LIMIT].claim_id.unwrap();
        assert!(route.drain_parallel_append().is_none());
        assert_eq!(route.parallel_append_scan.0, BOOKKEEPING_SCAN_LIMIT);
        assert!(!route.final_writer_drain_ready().unwrap());
        // A callback for an unexamined tail entry must not send the scan
        // back across the same held owner and all of its followers.
        assert!(route.finish_transcript_receipt(route.next_transcript_claim_id(), true));
        route.push_persistence(RuntimeSideEffect::Persist {
            target: crate::runtime::PersistenceTarget::AuditLog,
            path: std::env::temp_dir().join("unexecuted-tail-barrier"),
            bytes: Vec::new(),
            mode: crate::runtime::PersistenceWriteMode::Append,
        });
        // Removing an unexamined entry cannot change the checked prefix.
        assert!(
            route
                .remove_queued_persistence(BOOKKEEPING_SCAN_LIMIT + 2)
                .is_some()
        );
        let (_, attempt) = route.drain_parallel_append().unwrap();
        assert_eq!(attempt.unwrap().claim_id, ready);
        assert_eq!(route.persistence.len(), BOOKKEEPING_SCAN_LIMIT + 1);
    }

    /// A returned failure keeps its source fenced but frees a writer slot only
    /// after the actor authenticates the original result.
    #[test]
    fn parallel_append_capacity_counts_unobserved_attempts_not_retained_failures() {
        let store = crate::storage::transcript::AgentTranscriptStore::new(std::env::temp_dir());
        let mut route = RuntimeSideEffectRouter::default();
        let mut ids = Vec::new();
        for index in 0..=MAX_OWNERS {
            let row = TranscriptEntry {
                conversation_id: format!("parallel-owner-{index}"),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: TranscriptRole::User,
                turn_id: "turn-1".into(),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: "generated append".into(),
            };
            route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
                path: store.transcript_path(&row.conversation_id).unwrap(),
                store: store.clone(),
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                    .unwrap(),
            });
            let id = route.next_transcript_claim_id();
            assert!(route.finish_transcript_receipt(id, true));
            ids.push(id);
        }
        let mut issued = Vec::new();
        for id in &ids[..MAX_OWNERS] {
            let (effect, attempt) = route.drain_parallel_append().unwrap();
            let attempt = attempt.unwrap();
            assert_eq!(attempt.claim_id, *id);
            issued.push((effect, attempt));
        }
        assert!(route.drain_parallel_append().is_none());

        let (effect, attempt) = issued.remove(0);
        let RuntimeSideEffect::PersistTranscriptEntries { batch, path, .. } = effect else {
            unreachable!("fixture issued only ordinary appends");
        };
        let TranscriptWriteAttempt {
            claim_id,
            occurrence,
            physical,
            ..
        } = attempt;
        drop(physical);
        assert!(route.drain_parallel_append().is_none());
        assert!(route.observe_transcript_attempt(claim_id, Some(&occurrence)));
        route.block_claimed_transcript_id(claim_id, &batch, &path);
        assert!(route.retains_transcript_claim_for_tests(&batch, &path));
        let (_, next) = route.drain_parallel_append().unwrap();
        assert_eq!(next.unwrap().claim_id, ids[MAX_OWNERS]);
    }

    /// A retry reuses its claim ID but must not take every offer while a
    /// ready independent conversation is queued before the shared barrier.
    #[test]
    fn parallel_append_gives_ready_sibling_a_turn_after_retry() {
        use crate::storage::transcript::{AgentTranscriptStore, TranscriptAppendBatch};

        let store = AgentTranscriptStore::new(std::env::temp_dir());
        let push = |route: &mut RuntimeSideEffectRouter, cid: &str, sequence| {
            let row = TranscriptEntry {
                conversation_id: cid.into(),
                sequence,
                created_at_unix_seconds: 1,
                role: TranscriptRole::User,
                turn_id: "turn-1".into(),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: "generated append".into(),
            };
            let path = store.transcript_path(cid).unwrap();
            let batch = TranscriptAppendBatch::owned_rows(vec![row]).unwrap();
            route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: path.clone(),
                batch: batch.clone(),
            });
            let id = route.next_transcript_claim_id();
            assert!(route.finish_transcript_receipt(id, true));
            (id, batch, path)
        };
        let mut route = RuntimeSideEffectRouter::default();
        let (id, batch, path) = push(&mut route, "retrying", 1);
        let (other, other_batch, other_path) = push(&mut route, "also-retrying", 1);
        let mut initial = Vec::new();
        for expected in [id, other] {
            let (_, attempt) = route.drain_parallel_append().unwrap();
            let attempt = attempt.unwrap();
            assert_eq!(attempt.claim_id, expected);
            initial.push(attempt);
        }
        let (follower, _, _) = push(&mut route, "retrying", 2);
        push(&mut route, "also-retrying", 2);
        for sequence in 3..=BOOKKEEPING_SCAN_LIMIT as u64 + 1 {
            push(&mut route, "retrying", sequence);
        }
        let (sibling, sibling_batch, sibling_path) = push(&mut route, "ready", 1);
        route.push_persistence(RuntimeSideEffect::Persist {
            target: crate::runtime::PersistenceTarget::AuditLog,
            path: std::env::temp_dir().join("unexecuted-retry-barrier"),
            bytes: Vec::new(),
            mode: crate::runtime::PersistenceWriteMode::Append,
        });
        let _ = push(&mut route, "behind-audit", 1);

        let fail = |route: &mut RuntimeSideEffectRouter, attempt: TranscriptWriteAttempt| {
            drop(attempt.physical);
            assert!(route.observe_transcript_attempt(attempt.claim_id, Some(&attempt.occurrence)));
            route.retry_claimed_transcript_id(attempt.claim_id);
        };
        for attempt in initial {
            fail(&mut route, attempt);
        }
        for expected in [id, other] {
            let (_, attempt) = route.drain_parallel_append().unwrap();
            let attempt = attempt.unwrap();
            assert_eq!(attempt.claim_id, expected);
            fail(&mut route, attempt);
        }

        assert!(route.drain_parallel_append().is_none());
        assert!(route.drain_persistence_attempts(8, None, true).is_empty());
        assert!(!route.final_writer_drain_ready().unwrap());
        let (_, attempt) = route.drain_parallel_append().unwrap();
        let attempt = attempt.unwrap();
        assert_eq!(attempt.claim_id, sibling);
        drop(attempt.physical);
        assert!(route.observe_transcript_attempt(sibling, Some(&attempt.occurrence)));
        assert!(route.settle_claimed_transcript_id(sibling, &sibling_batch, &sibling_path));
        assert!(route.retains_transcript_claim_for_tests(&batch, &path));
        assert!(route.retains_transcript_claim_for_tests(&other_batch, &other_path));
        let (_, attempt) = route.drain_parallel_append().unwrap();
        assert_eq!(attempt.unwrap().claim_id, id);
        let (_, attempt) = route.drain_parallel_append().unwrap();
        assert_eq!(attempt.unwrap().claim_id, other);
        assert!(route.drain_parallel_append().is_none());
        assert_eq!(route.persistence.front().unwrap().claim_id, Some(follower));
    }

    /// Even after the blocking worker returns, the ordered fallback cannot
    /// cross an unobserved append to take a shared write at the queue head.
    #[test]
    fn ordered_writer_waits_for_original_append_observation() {
        assert_ordered_writer_preserves_original_append(false);
    }

    /// A serial append to a different logical name is not proof that its
    /// storage is independent of an earlier, unresolved claim.
    #[test]
    fn ordered_writer_keeps_unqualified_append_behind_retained_claim() {
        assert_ordered_writer_preserves_original_append(true);
    }

    fn assert_ordered_writer_preserves_original_append(ordinary_follower: bool) {
        let store = crate::storage::transcript::AgentTranscriptStore::new(std::env::temp_dir());
        let row = TranscriptEntry {
            conversation_id: "unobserved-append".into(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".into(),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: "generated append".into(),
        };
        let batch =
            crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()])
                .unwrap();
        let path = store.transcript_path(batch.conversation_id()).unwrap();
        let mut route = RuntimeSideEffectRouter::default();
        route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
            store: store.clone(),
            path: path.clone(),
            batch: batch.clone(),
        });
        let id = route.next_transcript_claim_id();
        assert!(route.finish_transcript_receipt(id, true));
        let (_, attempt) = route.drain_parallel_append().unwrap();
        let TranscriptWriteAttempt {
            occurrence,
            physical,
            ..
        } = attempt.unwrap();
        let successor = if ordinary_follower {
            let row = TranscriptEntry {
                conversation_id: "unqualified-successor".into(),
                ..row
            };
            route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
                path: store.transcript_path(&row.conversation_id).unwrap(),
                store,
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                    .unwrap(),
            });
            let id = route.next_transcript_claim_id();
            assert!(route.finish_transcript_receipt(id, true));
            Some(id)
        } else {
            route.push_persistence(RuntimeSideEffect::Persist {
                target: crate::runtime::PersistenceTarget::AuditLog,
                path: std::env::temp_dir().join("unexecuted-after-append"),
                bytes: Vec::new(),
                mode: crate::runtime::PersistenceWriteMode::Append,
            });
            None
        };
        assert!(route.drain_persistence_attempts(8, None, true).is_empty());
        drop(physical);
        assert!(route.drain_persistence_attempts(8, None, true).is_empty());
        assert!(!route.observe_transcript_attempt(id, Some(&Arc::new(()))));
        assert!(route.observe_transcript_attempt(id, Some(&occurrence)));
        assert!(route.drain_persistence_attempts(8, None, true).is_empty());
        assert!(route.final_writer_drain_ready().is_err());
        route.retry_claimed_transcript_id(id);
        let mut retry = route.drain_persistence_attempts(8, None, true);
        assert_eq!(retry.len(), 1);
        let (_, Some(retry)) = retry.pop().unwrap() else {
            panic!("original retry has no attempt witness");
        };
        assert_eq!(retry.claim_id, id);
        drop(retry.physical);
        assert!(!route.observe_transcript_attempt(id, Some(&occurrence)));
        assert!(route.observe_transcript_attempt(id, Some(&retry.occurrence)));
        assert!(route.settle_claimed_transcript_id(id, &batch, &path));
        let next = route.drain_persistence_attempts(8, None, true);
        match (successor, next.as_slice()) {
            (Some(id), [(RuntimeSideEffect::PersistTranscriptEntries { .. }, Some(attempt))]) => {
                assert_eq!(attempt.claim_id, id);
            }
            (None, [(RuntimeSideEffect::Persist { .. }, None)]) => {}
            _ => panic!("ordered writer did not release the successor after exact settlement"),
        }
    }

    /// Only an independent same-store append before the first shared barrier
    /// may pass a held owner. Case variants can name one physical lane.
    #[test]
    fn parallel_append_does_not_pass_a_case_alias_or_shared_barrier() {
        let root = std::env::temp_dir().join("mez-route-parallel-append");
        let store = crate::storage::transcript::AgentTranscriptStore::new(&root);
        let mut route = RuntimeSideEffectRouter::default();
        let mut push_append = |conversation: &str, ready: bool| {
            let row = TranscriptEntry {
                conversation_id: conversation.into(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: TranscriptRole::User,
                turn_id: "turn-1".into(),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: "generated append".into(),
            };
            route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: store.transcript_path(conversation).unwrap(),
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                    .unwrap(),
            });
            let id = route.next_transcript_claim_id();
            if ready {
                assert!(route.finish_transcript_receipt(id, true));
            }
            id
        };
        let held = push_append("held", false);
        let alias = push_append("HELD", true);
        let independent = push_append("independent", true);
        route.push_persistence(RuntimeSideEffect::Persist {
            target: crate::runtime::PersistenceTarget::AuditLog,
            path: root.join("audit.jsonl"),
            bytes: Vec::new(),
            mode: crate::runtime::PersistenceWriteMode::Append,
        });
        let row = TranscriptEntry {
            conversation_id: "behind-barrier".into(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".into(),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: "generated append".into(),
        };
        route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
            path: store.transcript_path(&row.conversation_id).unwrap(),
            store,
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                .unwrap(),
        });
        let behind_barrier = route.next_transcript_claim_id();
        let receipts = route.hold_transcript_receipts_after(0);
        assert_eq!(
            receipts.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [held, behind_barrier]
        );
        assert!(super::super::receipt_frontier::can_split_receipt_group(
            &receipts
        ));
        assert!(!route.can_split_receipt_group(&receipts));
        assert!(route.finish_transcript_receipt(behind_barrier, true));

        let (_, attempt) = route.drain_parallel_append().unwrap();
        assert_eq!(attempt.unwrap().claim_id, independent);
        assert!(route.drain_parallel_append().is_none());
        assert!(route.drain_persistence_attempts(8, None, true).is_empty());

        assert!(route.finish_transcript_receipt(held, true));
        let (_, attempt) = route.drain_parallel_append().unwrap();
        assert_eq!(attempt.unwrap().claim_id, held);
        assert!(route.drain_parallel_append().is_none());
        assert!(route.drain_persistence_attempts(8, None, true).is_empty());
        assert_eq!(route.persistence.front().unwrap().claim_id, Some(alias));
    }

    /// A parked pre-RAW refusal does not grant authority to advance an alias
    /// or pass a shared barrier. An uncertain dispatch cannot park at all.
    #[test]
    fn parallel_append_parks_only_authenticated_pre_raw_refusals() {
        for uncertain in [false, true] {
            assert_parallel_append_parking(uncertain, 1);
        }
    }

    #[test]
    fn parallel_append_parking_does_not_exhaust_active_scan() {
        assert_parallel_append_parking(false, BOOKKEEPING_SCAN_LIMIT);
    }

    fn assert_parallel_append_parking(uncertain: bool, retained: usize) {
        let root = std::env::temp_dir().join("mez-route-parked-append");
        let original = crate::storage::transcript::AgentTranscriptStore::new(&root);
        let replacement = crate::storage::transcript::AgentTranscriptStore::new(&root);
        let mut route = RuntimeSideEffectRouter::default();
        let push = |route: &mut RuntimeSideEffectRouter,
                    store: &crate::storage::transcript::AgentTranscriptStore,
                    conversation: &str| {
            let batch = crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                TranscriptEntry {
                    conversation_id: conversation.into(),
                    sequence: 1,
                    created_at_unix_seconds: 1,
                    role: TranscriptRole::User,
                    turn_id: "turn-1".into(),
                    agent_id: "agent-%1".into(),
                    pane_id: "%1".into(),
                    content: "generated append".into(),
                },
            ])
            .unwrap();
            let path = store.transcript_path(conversation).unwrap();
            route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: path.clone(),
                batch: batch.clone(),
            });
            let id = route.next_transcript_claim_id();
            assert!(route.finish_transcript_receipt(id, true));
            (id, batch, path)
        };
        let mut originals = Vec::new();
        for index in 0..retained {
            let (failed, batch, path) = push(&mut route, &original, &format!("parked-{index}"));
            let Some((_, Some(attempt))) = route.drain_parallel_append() else {
                panic!("expected the original write attempt at index {index}");
            };
            drop(attempt.physical);
            if uncertain {
                // Startup may reoffer a physically retired attempt with a
                // lost callback; a subsequent pre-RAW refusal proves nothing
                // about whether that earlier attempt changed the archive.
                assert_eq!(route.recover_claimed_transcripts(), 1);
            }
            let occurrence = if uncertain {
                let Some((_, Some(attempt))) =
                    route.drain_persistence_attempts(8, None, true).pop()
                else {
                    panic!("expected an exact ordered retry");
                };
                drop(attempt.physical);
                attempt.occurrence
            } else {
                attempt.occurrence
            };
            assert!(route.observe_transcript_attempt(failed, Some(&occurrence)));
            route.record_transcript_attempt_failure(
                failed,
                Some(TranscriptWriteFailureEvidence::Store {
                    first: Some(
                        mez_transcript_store::OrdinaryAppendFailureStage::BeforeRawReconciliation,
                    ),
                    retry: None,
                    recovered_prior_history: false,
                }),
                "generated pre-RAW refusal",
            );
            route.block_claimed_transcript_id(failed, &batch, &path);
            originals.push((batch, path));
        }

        let (alias, _, _) = push(&mut route, &replacement, "PARKED-0");
        let (sibling, sibling_batch, sibling_path) = push(&mut route, &replacement, "sibling");
        route.push_persistence(RuntimeSideEffect::Persist {
            target: crate::runtime::PersistenceTarget::AuditLog,
            path: root.join("audit.jsonl"),
            bytes: Vec::new(),
            mode: crate::runtime::PersistenceWriteMode::Append,
        });
        let (later, _, _) = push(&mut route, &replacement, "after-barrier");
        if !uncertain {
            let Some((_, Some(attempt))) = route.drain_parallel_append() else {
                panic!("expected the independent write before the barrier");
            };
            assert_eq!(attempt.claim_id, sibling);
            drop(attempt.physical);
            assert!(route.observe_transcript_attempt(sibling, Some(&attempt.occurrence)));
            assert!(route.settle_claimed_transcript_id(sibling, &sibling_batch, &sibling_path));
        }
        assert!(route.drain_parallel_append().is_none());
        assert!(route.drain_persistence_attempts(8, None, true).is_empty());
        for (batch, path) in originals {
            assert!(route.retains_transcript_claim_for_tests(&batch, &path));
        }
        assert!(route.final_writer_drain_ready().is_err());
        assert_eq!(route.persistence.front().unwrap().claim_id, Some(alias));
        assert_eq!(route.persistence.back().unwrap().claim_id, Some(later));
    }

    /// A serial offer remains a barrier even when its payload would otherwise
    /// qualify for the parallel route. Returning from disk is not settlement.
    #[test]
    fn parallel_append_waits_for_serial_attempt_settlement() {
        let store = crate::storage::transcript::AgentTranscriptStore::new(std::env::temp_dir());
        let mut route = RuntimeSideEffectRouter::default();
        let mut append = |conversation: &str| {
            let row = TranscriptEntry {
                conversation_id: conversation.into(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: TranscriptRole::User,
                turn_id: "turn-1".into(),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: "generated append".into(),
            };
            let batch =
                crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row]).unwrap();
            let path = store.transcript_path(conversation).unwrap();
            route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: path.clone(),
                batch: batch.clone(),
            });
            let id = route.next_transcript_claim_id();
            assert!(route.finish_transcript_receipt(id, true));
            (id, batch, path)
        };
        let (id, batch, path) = append("serial-owner");
        let (sibling, _, _) = append("ready-sibling");
        let mut offered = route.drain_persistence_attempts(2, None, true);
        assert_eq!(offered.len(), 1);
        let Some((_, Some(attempt))) = offered.pop() else {
            panic!("serial write was not witnessed");
        };
        assert_eq!(attempt.claim_id, id);
        assert!(route.drain_parallel_append().is_none());
        drop(attempt.physical);
        assert!(route.drain_parallel_append().is_none());
        assert!(!route.observe_transcript_attempt(id, Some(&Arc::new(()))));
        assert!(route.drain_parallel_append().is_none());
        assert!(route.observe_transcript_attempt(id, Some(&attempt.occurrence)));
        route.retry_claimed_transcript_id(id);
        assert!(route.drain_parallel_append().is_none());
        let mut retry = route.drain_persistence_attempts(2, None, true);
        let Some((_, Some(retry))) = retry.pop() else {
            panic!("serial retry was not witnessed");
        };
        assert_eq!(retry.claim_id, id);
        drop(retry.physical);
        assert!(!route.observe_transcript_attempt(id, Some(&attempt.occurrence)));
        assert!(route.observe_transcript_attempt(id, Some(&retry.occurrence)));
        assert!(route.settle_claimed_transcript_id(id, &batch, &path));
        let (_, attempt) = route.drain_parallel_append().unwrap();
        assert_eq!(attempt.unwrap().claim_id, sibling);
    }

    /// Retention is a shared history write, even for conversations not bound
    /// to a live pane. Its exact settlement releases only its own occurrence.
    #[test]
    fn retention_fence_survives_dispatch_and_requires_exact_acknowledgement() {
        let mut route = RuntimeSideEffectRouter::default();
        let store = crate::storage::transcript::AgentTranscriptStore::new(std::env::temp_dir());
        let conversation = "retention-follower";
        let effect = RuntimeSideEffect::PersistTranscriptEntries {
            store: store.clone(),
            path: store.transcript_path(conversation).unwrap(),
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                TranscriptEntry {
                    conversation_id: conversation.into(),
                    sequence: 1,
                    created_at_unix_seconds: 1,
                    role: TranscriptRole::User,
                    turn_id: "turn-1".into(),
                    agent_id: "agent-%1".into(),
                    pane_id: "%1".into(),
                    content: "generated append".into(),
                },
            ])
            .unwrap(),
        };
        for schedule_next in [false, true] {
            route.push_persistence(RuntimeSideEffect::PersistSavedSessionRetention {
                store: store.clone(),
                now_unix_seconds: 2,
                protected_conversation_ids: if schedule_next {
                    Default::default()
                } else {
                    [conversation.to_ascii_uppercase()].into()
                },
                schedule_next,
            });
        }
        route.push_persistence(effect.clone());
        let id = route.next_transcript_claim_id();
        assert!(route.receipt_waits_for_history_write(id, &effect));
        assert!(!route.receipt_waits_for_history_write(0, &effect));
        assert!(route.drain_persistence(8).is_empty());
        for schedule_next in [false, true] {
            let mut offers = route.drain_persistence_attempts(8, None, true);
            assert_eq!(offers.len(), 1);
            let (_, Some(attempt)) = offers.pop().unwrap() else {
                panic!("retention must carry a writer witness");
            };
            assert!(route.receipt_waits_for_history_write(id, &effect));
            assert!(!route.settle_retention_attempt(
                attempt.claim_id,
                &attempt.occurrence,
                schedule_next
            ));
            drop(attempt.physical);
            assert!(!route.settle_retention_attempt(
                attempt.claim_id,
                &Arc::new(()),
                schedule_next
            ));
            assert!(!route.settle_retention_attempt(
                attempt.claim_id,
                &attempt.occurrence,
                !schedule_next
            ));
            assert!(route.receipt_waits_for_history_write(id, &effect));
            assert!(route.settle_retention_attempt(
                attempt.claim_id,
                &attempt.occurrence,
                schedule_next
            ));
            assert_eq!(
                route.receipt_waits_for_history_write(id, &effect),
                !schedule_next
            );
        }
        route.push_persistence(RuntimeSideEffect::PersistSavedSessionRetention {
            store,
            now_unix_seconds: 2,
            protected_conversation_ids: [conversation.to_ascii_uppercase()].into(),
            schedule_next: false,
        });
        route.push_persistence(effect.clone());
        assert!(!route.receipt_waits_for_history_write(route.next_transcript_claim_id(), &effect));
    }

    /// Replacement may recover an exact result or an unstarted descriptor,
    /// but cannot infer either from the loss of the physical guard alone.
    #[test]
    fn retention_recovery_preserves_original_fence_and_outcome() {
        let store = crate::storage::transcript::AgentTranscriptStore::new(std::env::temp_dir());
        let mut route = RuntimeSideEffectRouter::default();
        let effect = RuntimeSideEffect::PersistSavedSessionRetention {
            store,
            now_unix_seconds: 2,
            protected_conversation_ids: Default::default(),
            schedule_next: true,
        };
        route.push_persistence(effect.clone());
        let (_, first) = route
            .drain_persistence_attempts(1, None, true)
            .pop()
            .unwrap();
        let first = first.unwrap();
        let id = first.claim_id;
        let old_occurrence = first.occurrence.clone();
        assert!(route.recover_retention_writes().is_empty());
        assert!(route.persistence.is_empty());
        drop(first);
        assert!(route.recover_retention_writes().is_empty());
        assert_eq!(route.history_write_fences.len(), 1);
        let (_, second) = route
            .drain_persistence_attempts(1, None, true)
            .pop()
            .unwrap();
        let second = second.unwrap();
        assert_eq!(second.claim_id, id);
        assert!(!Arc::ptr_eq(&second.occurrence, &old_occurrence));
        let outcome = PersistenceEvent::SavedSessionRetentionFailed {
            error: "original retention failure".into(),
            schedule_next: true,
        };
        let retained = second.history.as_ref().unwrap();
        retained.started.store(true, Ordering::Release);
        retained.outcome.set(outcome.clone()).unwrap();
        assert!(route.recover_retention_writes().is_empty());
        drop(second.physical);
        let recovered = route.recover_retention_writes();
        assert_eq!(
            recovered,
            [PersistenceEvent::TranscriptClaim {
                claim_id: id,
                attempt: Some(second.occurrence.clone()),
                outcome: Box::new(outcome),
            }]
        );
        assert!(!route.settle_retention_attempt(id, &old_occurrence, true));
        assert!(route.settle_retention_attempt(id, &second.occurrence, true));
        assert!(route.recover_retention_writes().is_empty());
        assert!(route.history_write_fences.is_empty());

        route.push_persistence(effect);
        let (_, unknown) = route
            .drain_persistence_attempts(1, None, true)
            .pop()
            .unwrap();
        let unknown = unknown.unwrap();
        unknown
            .history
            .as_ref()
            .unwrap()
            .started
            .store(true, Ordering::Release);
        drop(unknown);
        assert!(route.recover_retention_writes().is_empty());
        assert!(route.drain_persistence_attempts(1, None, true).is_empty());
        assert_eq!(route.history_write_fences.len(), 1);
        assert!(route.final_writer_drain_ready().is_err());
    }

    /// Neither parallel-append byte limits nor the first scan window can
    /// hide ordered work. The first unexamined barrier still goes first.
    #[test]
    fn ordered_retention_resumes_after_large_terminal_prefix() {
        use crate::storage::transcript::{AgentTranscriptStore, TranscriptAppendBatch};
        let store = AgentTranscriptStore::new(std::env::temp_dir());
        for count in [BOOKKEEPING_SCAN_LIMIT, BOOKKEEPING_SCAN_LIMIT + 1] {
            let mut route = RuntimeSideEffectRouter::default();
            for index in 0..count {
                let name = format!("large-refusal-{index}");
                let batch = TranscriptAppendBatch::owned_rows(vec![TranscriptEntry {
                    conversation_id: name.clone(),
                    sequence: 1,
                    created_at_unix_seconds: 1,
                    role: TranscriptRole::User,
                    turn_id: "turn-1".into(),
                    agent_id: "agent-%1".into(),
                    pane_id: "%1".into(),
                    content: "x".repeat(if index == 0 { 1024 * 1024 } else { 1 }),
                }])
                .unwrap();
                let effect = RuntimeSideEffect::PersistTranscriptEntries {
                    store: store.clone(),
                    path: store.transcript_path(&name).unwrap(),
                    batch,
                };
                assert_eq!(OrdinaryOwner::from_effect(&effect).is_none(), index == 0);
                route.push_persistence(effect);
                let id = route.next_transcript_claim_id();
                assert!(route.finish_transcript_receipt(id, false));
                route.retain_original_receipt_refusal(id);
            }
            // Lose the writer between the lateral probe and ordered fallback.
            // Replacement polls probe twice before consulting final drain.
            assert!(route.drain_parallel_append().is_none());
            route.recover_claimed_transcripts();
            assert_eq!(route.retry_failed_transcript_receipts(), 0);
            for poll in 0..2 {
                assert!(route.drain_parallel_append().is_none());
                assert!(route.drain_parallel_append().is_none());
                assert!(route.drain_persistence_attempts(8, None, true).is_empty());
                if poll == 0 && count > BOOKKEEPING_SCAN_LIMIT {
                    assert!(!route.final_writer_drain_ready().unwrap());
                } else {
                    assert!(route.final_writer_drain_ready().is_err());
                }
            }
            // Restart the ordered probe to test the barrier at both edges.
            route.terminal_prefix = Default::default();
            route.push_persistence(RuntimeSideEffect::PersistSavedSessionRetention {
                store: store.clone(),
                now_unix_seconds: 1,
                protected_conversation_ids: Default::default(),
                schedule_next: false,
            });
            if count > BOOKKEEPING_SCAN_LIMIT {
                assert!(route.drain_persistence_attempts(8, None, true).is_empty());
                assert!(!route.final_writer_drain_ready().unwrap());
            }
            let offers = route.drain_persistence_attempts(8, None, true);
            assert!(matches!(offers.as_slice(),
            [(RuntimeSideEffect::PersistSavedSessionRetention { protected_conversation_ids, .. }, Some(_))]
            if protected_conversation_ids.len() == count
                && protected_conversation_ids.contains("large-refusal-0")));
            assert!(route.final_writer_drain_ready().is_err());
        }
    }

    /// The serial writer may pass only the retained refusal, not an active
    /// receipt or an intervening retention operation. Presentation must still
    /// name a single independent destination in the original store.
    #[test]
    fn refused_original_receipt_only_yields_to_independent_presentation() {
        use crate::storage::transcript::{AgentTranscriptStore, TranscriptAppendBatch};

        let store = AgentTranscriptStore::new(std::env::temp_dir());
        let original = "refused-presentation-owner";
        let sibling = "independent-presentation-owner";
        let path = store.transcript_path(original).unwrap();
        let batch = TranscriptAppendBatch::owned_rows(vec![TranscriptEntry {
            conversation_id: original.into(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".into(),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: "retained proposal".into(),
        }])
        .unwrap();
        for case in [
            "independent",
            "lost-result",
            "active",
            "alias",
            "unknown-store",
            "mixed",
            "wrong-path",
            "retention",
            "audit",
        ] {
            let mut route = RuntimeSideEffectRouter::default();
            route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: path.clone(),
                batch: batch.clone(),
            });
            let id = route.next_transcript_claim_id();
            let dispatch = Arc::new(());
            assert_eq!(
                route.dispatch_transcript_receipts_after(0, &dispatch)[0].0,
                id
            );
            if case != "active" {
                assert_eq!(
                    route.finish_dispatched_transcript_receipt(
                        id,
                        Some(&dispatch),
                        false,
                        None,
                        false
                    ),
                    Some(true)
                );
                route.retain_original_receipt_refusal(id);
                assert_eq!(route.retry_failed_transcript_receipts(), 0);
            }
            if case == "audit" {
                route.push_persistence(RuntimeSideEffect::PersistAuditLog {
                    path: store.root().join("inert-audit"),
                    bytes: b"required audit".to_vec(),
                    retention: crate::security::audit::AuditRetentionPolicy::default(),
                });
                let finished = Arc::new(AtomicBool::new(false));
                let offer = route.drain_persistence_attempts_observed(
                    8,
                    None,
                    true,
                    Some(finished.clone()),
                );
                assert!(matches!(
                    offer.as_slice(),
                    [(RuntimeSideEffect::PersistAuditLog { .. }, _)]
                ));
                assert!(!route.audit_predecessor_finished());
                finished.store(true, Ordering::Release);
                assert!(route.audit_predecessor_finished());
                assert!(route.retains_transcript_claim_for_tests(&batch, &path));
                continue;
            }
            if case == "retention" {
                route.push_persistence(RuntimeSideEffect::PersistSavedSessionRetention {
                    store: store.clone(),
                    now_unix_seconds: 1,
                    protected_conversation_ids: Default::default(),
                    schedule_next: false,
                });
            }
            let entry = crate::storage::transcript::AgentPresentationEntry {
                conversation_id: if case == "alias" {
                    original.to_ascii_uppercase()
                } else {
                    sibling.into()
                },
                sequence: 0,
                created_at_unix_seconds: 1,
                presentation: None,
                pane_id: "%2".into(),
                turn_id: None,
                terminal_width: 80,
                style_names: Vec::new(),
                display_lines: vec!["generated presentation".into()],
                copy_lines: Vec::new(),
                ansi_text: None,
                source_text: None,
                source_content_type: None,
            };
            let destination = if case == "wrong-path" {
                store.presentation_path(original).unwrap()
            } else {
                store.presentation_path(&entry.conversation_id).unwrap()
            };
            let entries = if case == "mixed" {
                let mut alias = entry.clone();
                alias.conversation_id = original.into();
                vec![entry, alias]
            } else {
                vec![entry]
            };
            route.push_persistence(RuntimeSideEffect::PersistPresentationEntries {
                store: if case == "unknown-store" {
                    AgentTranscriptStore::new(store.root())
                } else {
                    store.clone()
                },
                path: destination.clone(),
                attempt: 7,
                screen_owner: None,
                entries,
            });
            let mut offer = route.drain_persistence_attempts(8, None, true);
            if case == "lost-result" {
                // The write started but returned no usable result. A new
                // writer with a cold cursor must neither retry nor spin.
                let attempt = offer.pop().unwrap().1.unwrap();
                attempt
                    .history
                    .as_ref()
                    .unwrap()
                    .started
                    .store(true, Ordering::Release);
                drop(attempt);
                route.terminal_prefix = Default::default();
                assert!(route.recover_retention_writes().is_empty());
                assert!(route.drain_parallel_append().is_none());
                assert!(route.drain_persistence_attempts(8, None, true).is_empty());
                assert!(route.final_writer_drain_ready().is_err());
            } else if case == "independent" {
                assert_eq!(offer.len(), 1);
                let (effect, attempt) = offer.pop().unwrap();
                assert!(
                    matches!(effect, RuntimeSideEffect::PersistPresentationEntries { path, .. } if path == destination)
                );
                let attempt = attempt.unwrap();
                assert!(route.drain_persistence_attempts(8, None, true).is_empty());
                drop(attempt.physical);
                assert!(route.settle_presentation_batch(
                    attempt.claim_id,
                    &attempt.occurrence,
                    sibling,
                    &destination,
                    &[7],
                    1
                ));
                assert!(route.final_writer_drain_ready().is_err());
            } else if case == "retention" {
                assert!(matches!(offer.as_slice(),
                    [(RuntimeSideEffect::PersistSavedSessionRetention { protected_conversation_ids, .. }, Some(_))]
                    if protected_conversation_ids.contains(original)));
                assert!(route.drain_persistence_attempts(8, None, true).is_empty());
            } else {
                assert!(offer.is_empty(), "unexpected offer for {case}");
            }
            assert!(route.retains_transcript_claim_for_tests(&batch, &path));
        }
    }

    #[test]
    fn presentation_batch_fences_alias_receipt_until_whole_batch_settles() {
        let store = crate::storage::transcript::AgentTranscriptStore::new(std::env::temp_dir());
        let mut route = RuntimeSideEffectRouter::default();
        let path = store.presentation_path("presentation-fence").unwrap();
        for attempt in [7, 8] {
            route.push_persistence(RuntimeSideEffect::PersistPresentationEntries {
                store: store.clone(),
                path: path.clone(),
                attempt,
                screen_owner: None,
                entries: vec![crate::storage::transcript::AgentPresentationEntry {
                    conversation_id: "presentation-fence".into(),
                    sequence: 0,
                    created_at_unix_seconds: 1,
                    presentation: None,
                    pane_id: "%1".into(),
                    turn_id: None,
                    terminal_width: 80,
                    style_names: Vec::new(),
                    display_lines: vec!["generated presentation".into()],
                    copy_lines: Vec::new(),
                    ansi_text: None,
                    source_text: None,
                    source_content_type: None,
                }],
            });
        }
        let append = |conversation: &str| RuntimeSideEffect::PersistTranscriptEntries {
            store: store.clone(),
            path: store.transcript_path(conversation).unwrap(),
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                TranscriptEntry {
                    conversation_id: conversation.into(),
                    sequence: 1,
                    created_at_unix_seconds: 1,
                    role: TranscriptRole::User,
                    turn_id: "turn-1".into(),
                    agent_id: "agent-%1".into(),
                    pane_id: "%1".into(),
                    content: "generated append".into(),
                },
            ])
            .unwrap(),
        };
        let alias = append("PRESENTATION-FENCE");
        route.push_persistence(alias.clone());
        let receipt_id = route.next_transcript_claim_id();
        assert!(route.receipt_waits_for_history_write(receipt_id, &alias));
        assert!(!route.receipt_waits_for_history_write(receipt_id, &append("unrelated")));

        let mut offered = route.drain_persistence_attempts(8, None, true).into_iter();
        let first = offered.next().unwrap().1.unwrap();
        let second = offered.next().unwrap().1.unwrap();
        assert!(offered.next().is_none());
        assert!(Arc::ptr_eq(&first.occurrence, &second.occurrence));
        assert!(Arc::ptr_eq(&first.physical, &second.physical));
        let id = first.claim_id;
        let token = first.occurrence.clone();
        drop(first);
        let settle = |route: &mut RuntimeSideEffectRouter, attempts: &[u64], entries| {
            route.settle_presentation_batch(
                id,
                &token,
                "presentation-fence",
                &path,
                attempts,
                entries,
            )
        };
        assert!(!settle(&mut route, &[7, 8], 2));
        drop(second);
        assert!(!settle(&mut route, &[7], 1));
        assert!(!settle(&mut route, &[8, 7], 2));
        assert!(!settle(&mut route, &[7, 8], 1));
        assert!(route.receipt_waits_for_history_write(receipt_id, &alias));
        assert!(settle(&mut route, &[7, 8], 2));
        assert!(!settle(&mut route, &[7, 8], 2));
        assert!(!route.receipt_waits_for_history_write(receipt_id, &alias));
    }

    /// Dequeue is not archive settlement. Even physical return cannot release
    /// the fence until the actor observes the matching operation and occurrence.
    #[test]
    fn archive_fence_survives_dispatch_and_requires_exact_acknowledgement() {
        let mut route = RuntimeSideEffectRouter::default();
        let conversation = "archive-fence";
        let operation = crate::runtime::SessionArchiveOperation::Restore;
        let store = crate::storage::transcript::AgentTranscriptStore::new(std::env::temp_dir());
        route.push_persistence(RuntimeSideEffect::PersistSessionArchive {
            store: store.clone(),
            conversation_id: conversation.into(),
            operation,
        });
        route.push_persistence(RuntimeSideEffect::Persist {
            target: crate::runtime::PersistenceTarget::AuditLog,
            path: std::env::temp_dir().join("unexecuted-after-archive"),
            bytes: Vec::new(),
            mode: crate::runtime::PersistenceWriteMode::Append,
        });
        assert!(route.drain_persistence(2).is_empty());
        assert!(route.drain_compat(2).is_empty());
        let mut offered = route.drain_persistence_attempts(8, None, true);
        assert_eq!(offered.len(), 1, "archive mutation must run alone");
        let (_, attempt) = offered.pop().unwrap();
        // A later first append must still initialize its durable generation.
        assert_eq!(route.next_transcript_claim_id(), 0);
        // Put a ready append at the actual frontier. An audit at the head
        // alone would make the lateral drain return None even without a fence.
        let row = TranscriptEntry {
            conversation_id: "unrelated-archive-follower".into(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".into(),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: "generated append".into(),
        };
        let audit = route.remove_queued_persistence(0).unwrap();
        let path = store.transcript_path(&row.conversation_id).unwrap();
        let batch =
            crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row]).unwrap();
        route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
            store,
            path: path.clone(),
            batch: batch.clone(),
        });
        let append_id = route.next_transcript_claim_id();
        assert!(route.finish_transcript_receipt(append_id, true));
        route.push_persistence(audit.effect);
        let TranscriptWriteAttempt {
            claim_id,
            occurrence,
            physical,
            ..
        } = attempt.unwrap();
        assert_eq!(route.transcript_fences.get(conversation), Some(&1));
        assert!(route.has_live_transcript_write());
        assert!(!route.settle_archive_attempt(claim_id, &occurrence, conversation, operation));
        assert!(route.drain_parallel_append().is_none());
        assert!(route.drain_persistence_attempts(8, None, true).is_empty());
        drop(physical);
        assert!(!route.has_live_transcript_write());
        assert!(route.drain_parallel_append().is_none());
        assert!(route.drain_persistence_attempts(8, None, true).is_empty());
        assert_eq!(route.recover_claimed_transcripts(), 0);
        assert!(!route.settle_archive_attempt(claim_id, &Arc::new(()), conversation, operation));
        assert!(route.drain_parallel_append().is_none());
        assert!(route.drain_persistence_attempts(8, None, true).is_empty());
        assert!(route.final_writer_drain_ready().is_err());
        assert_eq!(route.transcript_fences.get(conversation), Some(&1));
        assert!(route.settle_archive_attempt(claim_id, &occurrence, conversation, operation));
        assert!(!route.settle_archive_attempt(claim_id, &occurrence, conversation, operation));
        assert!(!route.transcript_fences.contains_key(conversation));
        let (_, attempt) = route.drain_parallel_append().unwrap();
        let TranscriptWriteAttempt {
            claim_id,
            occurrence,
            physical,
            ..
        } = attempt.unwrap();
        assert_eq!(claim_id, append_id);
        drop(physical);
        assert!(route.observe_transcript_attempt(append_id, Some(&occurrence)));
        assert!(route.settle_claimed_transcript_id(append_id, &batch, &path));
        assert!(matches!(
            route.drain_persistence_attempts(8, None, true).as_slice(),
            [(RuntimeSideEffect::Persist { .. }, None)]
        ));
    }

    /// Two equal appends must receive independent enqueue-time identities, and
    /// replay must retain those identities instead of minting fresh claims.
    #[test]
    fn identical_transcript_claims_keep_distinct_ids_through_recovery() {
        let root = std::env::temp_dir().join(format!(
            "mez-route-claim-ids-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        let row = TranscriptEntry {
            conversation_id: "route-claim-ids".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted".to_string(),
        };
        let effect = RuntimeSideEffect::PersistTranscriptEntries {
            path: store.transcript_path(&row.conversation_id).unwrap(),
            store,
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                .unwrap(),
        };
        let mut route = RuntimeSideEffectRouter::default();
        route.push_persistence(effect.clone());
        route.push_persistence(effect);
        assert_eq!(route.transcript_fences.get("route-claim-ids"), Some(&2));
        let ids = route
            .persistence
            .iter()
            .map(|queued| queued.claim_id)
            .collect::<Vec<_>>();
        assert!(ids[0].is_some() && ids[0] != ids[1]);
        for id in ids.iter().flatten() {
            assert!(route.finish_transcript_receipt(*id, true));
        }
        let first_dispatch = route.drain_persistence_claims(2);
        assert_eq!(first_dispatch.len(), 2);
        assert_eq!(
            first_dispatch.iter().map(|(_, id)| *id).collect::<Vec<_>>(),
            ids
        );
        assert_eq!(route.recover_claimed_transcripts(), 2);
        assert_eq!(route.transcript_fences.get("route-claim-ids"), Some(&2));
        assert_eq!(
            route
                .persistence
                .iter()
                .map(|queued| queued.recovered_claim)
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(route.recover_claimed_transcripts(), 0);
        let replacement_dispatch = route.drain_persistence_claims(2);
        assert_eq!(
            replacement_dispatch
                .iter()
                .map(|(_, id)| *id)
                .collect::<Vec<_>>(),
            ids
        );
        let failed_id = ids[1].unwrap();
        route.retry_claimed_transcript_id(failed_id);
        route.retry_claimed_transcript_id(failed_id);
        let retry = route.drain_persistence_claims(2);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].1, Some(failed_id));
        // The other claim is still owned, but only a replacement writer
        // recovering both claims may receive it again.
        assert!(route.drain_persistence_claims(2).is_empty());
        assert_eq!(route.recover_claimed_transcripts(), 2);
        assert_eq!(route.drain_persistence_claims(2).len(), 2);
        for id in ids.iter().flatten() {
            route.retry_claimed_transcript_id(*id);
        }
        assert_eq!(
            route
                .drain_persistence_claims(2)
                .iter()
                .map(|(_, id)| *id)
                .collect::<Vec<_>>(),
            ids
        );
        let RuntimeSideEffect::PersistTranscriptEntries { batch, path, .. } = &first_dispatch[0].0
        else {
            unreachable!();
        };
        assert!(route.settle_claimed_transcript_id(ids[0].unwrap(), batch, path));
        assert_eq!(route.transcript_fences.get("route-claim-ids"), Some(&1));
        route.block_claimed_transcript_id(ids[1].unwrap(), batch, path);
        assert!(!route.settle_claimed_transcript_id(ids[1].unwrap(), batch, path));
        assert_eq!(route.transcript_fences.get("route-claim-ids"), Some(&1));
        let _ = std::fs::remove_dir_all(root);
    }

    /// Holding a receipt prevents the append and later persistence from
    /// draining until the exact claim is released or rejected.
    #[test]
    fn held_transcript_receipt_fences_ordered_drain() {
        let root = std::env::temp_dir().join(format!(
            "mez-route-held-receipt-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        let row = TranscriptEntry {
            conversation_id: "held-receipt".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted".to_string(),
        };
        let mut route = RuntimeSideEffectRouter::default();
        route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
            path: store.transcript_path(&row.conversation_id).unwrap(),
            store,
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                .unwrap(),
        });
        let id = route.persistence[0].claim_id.unwrap();
        assert!(route.hold_transcript_receipt(id));
        route.push_persistence(RuntimeSideEffect::Persist {
            target: crate::runtime::PersistenceTarget::AuditLog,
            path: root.join("later"),
            bytes: vec![1],
            mode: crate::runtime::PersistenceWriteMode::Append,
        });
        let matches = |row: &TranscriptEntry| row.turn_id == "turn-1";
        assert!(!route.has_ready_transcript_append_for_tests(2, &matches));
        assert!(route.drain_persistence_claims(2).is_empty());
        assert!(route.finish_transcript_receipt(id, true));
        assert!(!route.has_ready_transcript_append_for_tests(0, &matches));
        assert!(route.has_ready_transcript_append_for_tests(2, &matches));
        assert_eq!(route.drain_persistence_claims(2).len(), 2);
        assert!(!route.has_ready_transcript_append_for_tests(2, &matches));
        route.push_persistence(RuntimeSideEffect::PersistTranscriptEntries {
            path: root.join("retry"),
            store: crate::storage::transcript::AgentTranscriptStore::new(root.clone()),
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                TranscriptEntry {
                    conversation_id: "held-receipt".to_string(),
                    sequence: 2,
                    created_at_unix_seconds: 2,
                    role: TranscriptRole::Assistant,
                    turn_id: "turn-2".to_string(),
                    agent_id: "agent-%1".to_string(),
                    pane_id: "%1".to_string(),
                    content: "later".to_string(),
                },
            ])
            .unwrap(),
        });
        let rejected_id = route.persistence[0].claim_id.unwrap();
        assert!(route.hold_transcript_receipt(rejected_id));
        let first_dispatch = Arc::new(());
        assert_eq!(
            route.dispatch_transcript_receipts_after(0, &first_dispatch)[0].0,
            rejected_id
        );
        assert_eq!(
            route.finish_dispatched_transcript_receipt(
                rejected_id,
                Some(&first_dispatch),
                false,
                None,
                false
            ),
            Some(true)
        );
        assert_eq!(
            route.finish_dispatched_transcript_receipt(
                rejected_id,
                Some(&first_dispatch),
                true,
                None,
                false
            ),
            None
        );
        assert!(route.drain_persistence_claims(1).is_empty());
        assert_eq!(route.retry_failed_transcript_receipts(), 1);
        let retry_dispatch = Arc::new(());
        assert_eq!(
            route.dispatch_transcript_receipts_after(0, &retry_dispatch)[0].0,
            rejected_id
        );
        assert_eq!(
            route.finish_dispatched_transcript_receipt(rejected_id, None, true, None, false),
            None
        );
        assert_eq!(
            route.finish_dispatched_transcript_receipt(
                rejected_id,
                Some(&first_dispatch),
                true,
                None,
                false
            ),
            None
        );
        assert!(route.drain_persistence_claims(1).is_empty());
        assert_eq!(
            route.finish_dispatched_transcript_receipt(
                rejected_id,
                Some(&retry_dispatch),
                true,
                None,
                false
            ),
            Some(false)
        );
        assert_eq!(route.drain_persistence_claims(1).len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A replacement actor must not reuse an old claim's receipt generation
    /// for an identical append after process or worker restart.
    #[test]
    fn transcript_claim_ids_do_not_restart_at_one() {
        let root = std::env::temp_dir().join(format!(
            "mez-route-restart-ids-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        let row = TranscriptEntry {
            conversation_id: "route-restart-ids".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted".to_string(),
        };
        let effect = RuntimeSideEffect::PersistTranscriptEntries {
            path: store.transcript_path(&row.conversation_id).unwrap(),
            store,
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                .unwrap(),
        };
        let mut first = RuntimeSideEffectRouter::default();
        let mut replacement = RuntimeSideEffectRouter::default();
        first.push_persistence(effect.clone());
        replacement.push_persistence(effect);
        assert_ne!(
            first.persistence[0].claim_id,
            replacement.persistence[0].claim_id
        );
        let _ = std::fs::remove_dir_all(root);
    }
    /// Whole initial claims retain metadata through receipt holds and worker
    /// recovery. Wrong generations, paths or epoch bytes cannot retire even an
    /// empty owner; an actual admitted and settled batch retires exactly once.
    #[test]
    fn initial_transcript_claims_fence_complete_metadata_only_owner() {
        let root = std::env::temp_dir().join(format!(
            "mez-initial-claim-{}",
            crate::storage::token_usage::new_token_usage_event_id()
        ));
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        let epoch = crate::storage::transcript::AgentCompactionEpoch {
            summary_records: None,
            version: 1,
            conversation_id: "initial-child".into(),
            through_sequence: 0,
            summary: "EXACT_INITIAL".into(),
            ranges: vec![],
        };
        let batch = crate::storage::transcript::TranscriptAppendBatch::initial_projection(
            epoch.clone(),
            vec![],
        )
        .unwrap();
        let path = store.transcript_path(batch.conversation_id()).unwrap();
        let mut route = RuntimeSideEffectRouter::default();
        route.push_persistence(RuntimeSideEffect::PersistInitialTranscript {
            store: store.clone(),
            path: path.clone(),
            batch: batch.clone(),
        });
        assert!(route.drain_persistence_claims(1).is_empty());
        let held = route.hold_transcript_receipts_after(0);
        assert_eq!(held.len(), 1);
        let id = held[0].0;
        store.accept_transcript_append_receipt(&batch, id).unwrap();
        assert!(route.finish_transcript_receipt(id, true));
        assert_eq!(route.drain_persistence_claims(1).len(), 1);
        assert_eq!(
            route.transcript_fences.get(batch.conversation_id()),
            Some(&1)
        );
        assert!(route.owns_claimed_initial_transcript(id, &batch, &path));
        assert!(!route.owns_claimed_initial_transcript(id + 1, &batch, &path));
        assert!(!route.owns_claimed_initial_transcript(id, &batch, &path.with_extension("other")));
        let mut different = epoch;
        different.summary = "DIFFERENT_INITIAL".into();
        let different = crate::storage::transcript::TranscriptAppendBatch::initial_projection(
            different,
            vec![],
        )
        .unwrap();
        assert!(!route.settle_claimed_initial_transcript(id, &different, &path));
        assert!(!route.owns_claimed_transcript_id(id, &batch, &path));
        assert_eq!(route.recover_claimed_transcripts(), 1);
        let recovered = route.drain_persistence_claims(1);
        assert!(
            matches!(&recovered[..],[(RuntimeSideEffect::PersistInitialTranscript {batch: actual,..},Some(actual_id))] if actual == &batch && *actual_id == id)
        );
        store.settle_transcript_append_receipt(&batch, id).unwrap();
        assert!(route.settle_claimed_initial_transcript(id, &batch, &path));
        assert!(!route.settle_claimed_initial_transcript(id, &batch, &path));
        assert!(
            !route
                .transcript_fences
                .contains_key(batch.conversation_id())
        );
        assert_eq!(route.recover_claimed_transcripts(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }
}
