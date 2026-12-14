//! Typed ownership for runtime side-effect delivery.

use crate::host::async_runtime::VecDeque;
use crate::runtime::{
    AsyncHookEvent, HookCompletionReceipt, PaneProcessInstance, RenderInvalidationReason,
    RuntimeSideEffect, TranscriptWriteFailureEvidence,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Bounds selection checks, not just the number of work items returned.
const BOOKKEEPING_SCAN_LIMIT: usize = 64;

/// One unstarted worker offer. Dropping it before `begin` proves no child
/// was issued. Retained prompts extend that proof through authorization.
#[derive(Debug)]
pub(in crate::host::async_runtime) struct ProgramHookOffer {
    work: Option<(HookCompletionReceipt, RuntimeSideEffect)>,
    unstarted_drop: Arc<AtomicBool>,
    launch_authority: Arc<AtomicBool>,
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
    unstarted_drop: Arc<AtomicBool>,
    launch_authority: Arc<AtomicBool>,
    prompt_launch: Option<Arc<AtomicBool>>,
}

/// One ordered persistence effect; recovered claims keep their original owner.
#[derive(Debug)]
struct QueuedPersistence {
    effect: RuntimeSideEffect,
    retained_audit_restore: bool,
    recovered_claim: Option<u64>,
    claim_id: Option<u64>,
    receipt_held: bool,
    receipt_failed: bool,
    direct_submission: bool,
    /// Sticky across explicit failed-receipt recovery, even before redispatch.
    receipt_recovery_requested: bool,
}

/// One worker-owned transcript claim and its permanent-failure fence.
#[derive(Debug)]
struct ClaimedTranscript {
    id: u64,
    effect: RuntimeSideEffect,
    blocked: bool,
    attempt: Option<TranscriptWriteAttemptState>,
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
}

#[derive(Debug)]
struct ClaimedArchive {
    conversation: String,
    operation: crate::runtime::SessionArchiveOperation,
    occurrence: Arc<()>,
    physical: std::sync::Weak<()>,
}

/// An in-memory witness for one physical dispatch, not a receipt generation.
#[derive(Debug)]
pub(in crate::host::async_runtime) struct TranscriptWriteAttempt {
    pub(in crate::host::async_runtime) claim_id: u64,
    pub(in crate::host::async_runtime) occurrence: std::sync::Arc<()>,
    /// Transferred into the blocking closure; the actor has only a weak handle.
    pub(in crate::host::async_runtime) physical: std::sync::Arc<()>,
}

/// One ordered persistence effect and its optional transcript claim identity.
#[cfg(test)]
pub(in crate::host::async_runtime) type PersistenceClaim = (RuntimeSideEffect, Option<u64>);

/// One production writer effect and its optional transcript dispatch witness.
pub(in crate::host::async_runtime) type PersistenceAttempt =
    (RuntimeSideEffect, Option<TranscriptWriteAttempt>);

/// Dedicated worker-owned work that can be drained without inspecting the
/// compatibility queue used by unrelated runtime services.
#[derive(Debug, Default)]
pub(crate) struct RuntimeSideEffectRouter {
    clipboard: VecDeque<RuntimeSideEffect>,
    hooks: VecDeque<RuntimeSideEffect>,
    claimed_hook: Option<ClaimedProgramHook>,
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
    /// Ordered transcript effects claimed by a worker but not yet acknowledged.
    claimed_transcripts: VecDeque<ClaimedTranscript>,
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
    /// Dispatched archive operations retain their fence but are never replayed.
    claimed_archives: HashMap<u64, ClaimedArchive>,
    /// Process-local archive occurrences never allocate durable receipt IDs.
    next_archive_claim_id: u64,
    /// Fresh or explicitly retried receipts awaiting off-actor enrollment.
    /// The queued descriptor remains held until the exact receipt settles.
    unscheduled_transcript_receipts: BTreeMap<u64, RuntimeSideEffect>,
    /// The current in-process admission dispatch for each issued receipt claim.
    transcript_receipt_dispatches: BTreeMap<u64, Arc<()>>,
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
    pub(super) fn push_persistence(&mut self, effect: RuntimeSideEffect) {
        debug_assert!(matches!(
            effect,
            RuntimeSideEffect::Persist { .. }
                | RuntimeSideEffect::PersistConfig { .. }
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
                return;
            }
            self.remove_queued_persistence(position);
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
        self.persistence.push_back(QueuedPersistence {
            effect,
            retained_audit_restore: false,
            recovered_claim: None,
            claim_id,
            receipt_held: claim_id.is_some(),
            receipt_failed: false,
            direct_submission: false,
            receipt_recovery_requested: false,
        });
    }

    /// Mark the last admission before yielding. The exact descriptor remains
    /// at this position until joined, even if a drained batch is dropped.
    pub(super) fn retain_audit_restore(
        &mut self,
        receipt: &crate::security::audit::AuditAppendReceipt,
    ) {
        let queued = self
            .persistence
            .back_mut()
            .expect("restoration was just queued");
        assert!(
            matches!(&queued.effect, RuntimeSideEffect::PersistTrackedAuditLog { work }
            if work.receipt().as_ref().is_ok_and(|original| original == receipt))
        );
        queued.retained_audit_restore = true;
    }

    pub(super) fn remove_audit_restore(&mut self) {
        if let Some(index) = self
            .persistence
            .iter()
            .position(|queued| queued.retained_audit_restore)
        {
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
        self.finish_transcript_receipt(id, accepted)
            .then_some(first_service_admission)
    }

    /// Releases an exact fsynced receipt; a failed service append stays held
    /// with its sequence owner until explicit worker-recovery admission.
    pub(super) fn finish_transcript_receipt(&mut self, id: u64, accepted: bool) -> bool {
        let Some(position) = self
            .persistence
            .iter()
            .position(|queued| queued.claim_id == Some(id) && queued.receipt_held)
        else {
            return false;
        };
        self.unscheduled_transcript_receipts.remove(&id);
        if accepted {
            self.persistence[position].receipt_held = false;
        } else if self.persistence[position].direct_submission {
            let queued = self
                .remove_queued_persistence(position)
                .expect("located receipt owner");
            self.release_transcript_fence(&queued.effect);
        } else {
            self.persistence[position].receipt_failed = true;
        }
        true
    }

    /// Makes failed service-owned receipts eligible for one explicit recovery attempt.
    /// Never releases them to the persistence worker without a successful sync.
    pub(super) fn retry_failed_transcript_receipts(&mut self) -> usize {
        let mut count = 0;
        for queued in &mut self.persistence {
            if queued.receipt_failed
                && let Some(id) = queued.claim_id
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

    /// Freezes the current submission against every exact claim it carries.
    pub(super) fn dispatch_transcript_receipts_after(
        &mut self,
        previous_id: u64,
        dispatch: &Arc<()>,
    ) -> Vec<(u64, RuntimeSideEffect)> {
        let receipts = self.hold_transcript_receipts_after(previous_id);
        for (id, _) in &receipts {
            self.transcript_receipt_dispatches
                .insert(*id, dispatch.clone());
        }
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
        let offer = ProgramHookOffer {
            work: Some((receipt.clone(), effect.clone())),
            unstarted_drop: Arc::clone(&unstarted_drop),
            launch_authority: Arc::clone(&launch_authority),
        };
        self.claimed_hook = Some(ClaimedProgramHook {
            receipt,
            effect,
            unstarted_drop,
            launch_authority,
            prompt_launch: None,
        });
        (Some(offer), newly_drained)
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

    /// Issue a single grant for this claim. Consuming the grant immediately
    /// before spawn competes with actor-side revocation of the same permit.
    pub(super) fn grant_retained_hook_launch(
        &mut self,
        receipt: &HookCompletionReceipt,
    ) -> Option<Arc<AtomicBool>> {
        let claim = self.claimed_hook.as_mut()?;
        if claim.receipt != *receipt || claim.prompt_launch.is_some() {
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
        let effects = self.drain_persistence_claims_inner(limit, false, None);
        self.audit_predecessor_unproven |= effects
            .iter()
            .any(|(effect, _)| Self::is_audit_write(effect));
        effects
    }

    fn drain_persistence_claims_inner(
        &mut self,
        limit: usize,
        witnessed: bool,
        reader: Option<&crate::runtime::RuntimeSessionService>,
    ) -> Vec<(RuntimeSideEffect, Option<u64>)> {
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
                    !matches!(
                        queued.effect,
                        RuntimeSideEffect::PersistSessionArchive { .. }
                    ) && !queued.retained_audit_restore
                        && !queued.recovered_claim.is_some_and(|id| {
                            self.claimed_transcripts
                                .iter()
                                .any(|claim| claim.id == id && claim.attempt.is_some())
                        })
                })
                .count();
        }
        let mut restoration = None;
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
            for (offset, queued) in self.persistence.range(start..end).enumerate() {
                if queued.receipt_held {
                    reached_end = false;
                    break;
                }
                if queued.retained_audit_restore {
                    if self.audit_predecessor_finished()
                        && !indices
                            .iter()
                            .any(|index| Self::is_audit_write(&self.persistence[*index].effect))
                    {
                        restoration = Some(queued.effect.clone());
                    }
                    reached_end = false;
                    break;
                }
                if !self.independent_bookkeeping(&queued.effect, service) {
                    indices.push(start + offset);
                    if indices.len() == limit {
                        break;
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
            if witnessed
                && let Some(index) = self
                    .persistence
                    .iter()
                    .take(ready)
                    .position(|queued| queued.retained_audit_restore)
            {
                if self.audit_predecessor_finished()
                    && !self
                        .persistence
                        .iter()
                        .take(index)
                        .any(|queued| Self::is_audit_write(&queued.effect))
                {
                    restoration = Some(self.persistence[index].effect.clone());
                }
                ready = index;
            }
            self.bookkeeping_writer_cursor = 0;
            self.bookkeeping_reader_cursor = self.bookkeeping_reader_cursor.saturating_sub(ready);
            self.persistence.drain(..ready).collect::<Vec<_>>()
        };
        for queued in &effects {
            if let Some(id) = queued.claim_id
                && queued.recovered_claim.is_none()
            {
                self.claimed_transcripts.push_back(ClaimedTranscript {
                    id,
                    effect: queued.effect.clone(),
                    blocked: false,
                    attempt: None,
                    prior_raw_possible: false,
                    first_write_failure: None,
                    completion_archive_write_failures: 0,
                });
            }
        }
        effects
            .into_iter()
            .map(|queued| (queued.effect, queued.claim_id))
            .chain(restoration.map(|effect| (effect, None)))
            .collect()
    }

    /// Drains ordered persistence work with a fresh in-memory writer witness.
    pub(super) fn drain_persistence_attempts(
        &mut self,
        limit: usize,
        reader: Option<&crate::runtime::RuntimeSessionService>,
        audit_batch_finished: Arc<AtomicBool>,
    ) -> Vec<PersistenceAttempt> {
        let effects = self.drain_persistence_claims_inner(limit, true, reader);
        // The retained restoration has its own join witness. Register only
        // descriptors that actually left the queue as predecessor work.
        if effects
            .iter()
            .any(|(effect, _)| Self::is_audit_write(effect))
            && !effects.last().is_some_and(|(effect, _)| {
                self.persistence
                    .iter()
                    .any(|queued| queued.retained_audit_restore && &queued.effect == effect)
            })
        {
            self.audit_predecessor_unproven |= !self.audit_predecessor_finished();
            self.audit_batch_finished = Some(audit_batch_finished);
        }
        effects
            .into_iter()
            .map(|(effect, id)| {
                let attempt = if let RuntimeSideEffect::PersistSessionArchive {
                    conversation_id,
                    operation,
                    ..
                } = &effect
                {
                    self.next_archive_claim_id = self
                        .next_archive_claim_id
                        .checked_add(1)
                        .expect("archive claim id exhausted");
                    let claim_id = self.next_archive_claim_id;
                    let token = TranscriptWriteAttempt {
                        claim_id,
                        occurrence: Arc::new(()),
                        physical: Arc::new(()),
                    };
                    self.claimed_archives.insert(
                        claim_id,
                        ClaimedArchive {
                            conversation: conversation_id.clone(),
                            operation: *operation,
                            occurrence: token.occurrence.clone(),
                            physical: Arc::downgrade(&token.physical),
                        },
                    );
                    Some(token)
                } else {
                    id.map(|claim_id| {
                        let token = TranscriptWriteAttempt {
                            claim_id,
                            occurrence: std::sync::Arc::new(()),
                            physical: std::sync::Arc::new(()),
                        };
                        self.claimed_transcripts
                            .iter_mut()
                            .find(|claim| claim.id == claim_id)
                            .expect("drained transcript claim has an original owner")
                            .attempt = Some(TranscriptWriteAttemptState {
                            occurrence: token.occurrence.clone(),
                            physical: std::sync::Arc::downgrade(&token.physical),
                            observed: false,
                        });
                        token
                    })
                };
                (effect, attempt)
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
        if !self.claimed_archives.get(&id).is_some_and(|claim| {
            claim.conversation == conversation
                && claim.operation == operation
                && Arc::ptr_eq(&claim.occurrence, occurrence)
                && claim.physical.strong_count() == 0
        }) {
            return false;
        }
        self.claimed_archives.remove(&id);
        self.release_conversation_fence(conversation);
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
        self.claimed_transcripts.iter().any(|claim| {
            claim
                .attempt
                .as_ref()
                .is_some_and(|attempt| attempt.physical.strong_count() != 0)
        })
    }

    /// Restores claimed transcript writes ahead of later queued work after a
    /// persistence worker is known to have stopped. The store checks any
    /// committed prefix under its conversation lock before writing again.
    pub(super) fn recover_claimed_transcripts(&mut self) -> usize {
        self.requeue_claimed_transcripts(None)
    }

    /// Retries one completed attempt without disturbing other physical workers.
    pub(super) fn retry_claimed_transcript_id(&mut self, id: u64) {
        self.requeue_claimed_transcripts(Some(id));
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
            if claim.blocked || only_id.is_some_and(|id| claim.id != id) {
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
                        recovered_claim: Some(claim.id),
                        claim_id: Some(claim.id),
                        receipt_held: false,
                        receipt_failed: false,
                        direct_submission: false,
                        receipt_recovery_requested: true,
                    },
                );
                self.bookkeeping_writer_cursor = 0;
                self.bookkeeping_reader_cursor = 0;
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
    ) -> Option<crate::storage::transcript::AgentTranscriptStore> {
        let claim = self
            .claimed_transcripts
            .iter()
            .find(|claim| claim.id == id && !claim.blocked && claim.attempt.is_some())?;
        match &claim.effect {
            RuntimeSideEffect::PersistTranscriptEntries {
                store,
                path: owned_path,
                batch: owned,
            } if owned_path == path && owned.shares_ordinary_proposal(batch) => Some(store.clone()),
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
        if let Some(claim) = self
            .claimed_transcripts
            .iter_mut()
            .find(|claim| claim.id == id)
        {
            claim.blocked = true;
        }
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

    /// Observes retention of an exact append, including blocked claims.
    #[cfg(test)]
    pub(super) fn retains_transcript_claim_for_tests(
        &self,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
        path: &std::path::Path,
    ) -> bool {
        self.claimed_transcripts.iter().any(|claim| {
            matches!(&claim.effect, RuntimeSideEffect::PersistTranscriptEntries { batch: claimed, path: claimed_path, .. } if claimed == entries && claimed_path == path)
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
            if self.persistence.front().is_some_and(|queued| {
                matches!(
                    queued.effect,
                    RuntimeSideEffect::PersistSessionArchive { .. }
                )
            }) {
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

    /// Dequeue is not archive settlement. Even physical return cannot release
    /// the fence until the actor observes the matching operation and occurrence.
    #[test]
    fn archive_fence_survives_dispatch_and_requires_exact_acknowledgement() {
        let mut route = RuntimeSideEffectRouter::default();
        let conversation = "archive-fence";
        let operation = crate::runtime::SessionArchiveOperation::Restore;
        route.push_persistence(RuntimeSideEffect::PersistSessionArchive {
            store: crate::storage::transcript::AgentTranscriptStore::new(std::env::temp_dir()),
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
        let (_, attempt) = route
            .drain_persistence_attempts(1, None, Default::default())
            .pop()
            .unwrap();
        // A later first append must still initialize its durable generation.
        assert_eq!(route.next_transcript_claim_id(), 0);
        assert!(matches!(
            route.drain_persistence(1).as_slice(),
            [RuntimeSideEffect::Persist { .. }]
        ));
        let TranscriptWriteAttempt {
            claim_id,
            occurrence,
            physical,
        } = attempt.unwrap();
        assert_eq!(route.transcript_fences.get(conversation), Some(&1));
        assert!(!route.settle_archive_attempt(claim_id, &occurrence, conversation, operation));
        drop(physical);
        assert_eq!(route.recover_claimed_transcripts(), 0);
        assert!(!route.settle_archive_attempt(claim_id, &Arc::new(()), conversation, operation));
        assert_eq!(route.transcript_fences.get(conversation), Some(&1));
        assert!(route.settle_archive_attempt(claim_id, &occurrence, conversation, operation));
        assert!(!route.settle_archive_attempt(claim_id, &occurrence, conversation, operation));
        assert!(!route.transcript_fences.contains_key(conversation));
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
            route.finish_dispatched_transcript_receipt(rejected_id, Some(&first_dispatch), false),
            Some(true)
        );
        assert_eq!(
            route.finish_dispatched_transcript_receipt(rejected_id, Some(&first_dispatch), true),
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
            route.finish_dispatched_transcript_receipt(rejected_id, None, true),
            None
        );
        assert_eq!(
            route.finish_dispatched_transcript_receipt(rejected_id, Some(&first_dispatch), true),
            None
        );
        assert!(route.drain_persistence_claims(1).is_empty());
        assert_eq!(
            route.finish_dispatched_transcript_receipt(rejected_id, Some(&retry_dispatch), true),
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
