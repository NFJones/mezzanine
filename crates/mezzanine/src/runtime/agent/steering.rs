//! Actor-owned ordinary-turn steering receipt identities and local admission.
//!
//! Canonical chronology remains the execution source; this ledger only records
//! presentation delivery evidence. Equal submissions have distinct identities.
//! Admission uses exact prepared user-event sequences, never text or high-water
//! guesses. Auxiliary requests cannot acknowledge receipts. Terminal cleanup
//! settles unconsumed receipts without replaying input or effects. This initial
//! owner carries manual-compaction occurrences through history claims, but does
//! not implement log promotion. Bounded checkpoint recovery retains display-only
//! evidence and converts abandoned pending ownership to admission uncertainty.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::{AgentTurnRecord, RuntimeAgentProviderDispatch, RuntimeSessionService};
use crate::error::{MezError, Result};
use crate::security::audit::{AuditAppendReceipt, AuditAppendStatus};
use crate::security::project::{ProjectTrustRecord, ProjectTrustRevision};

/// Finite receipt/source retention for one active ordinary turn.
const CAPACITY: usize = 128;
/// Finite owner retention, including settled evidence awaiting presentation.
const OWNER_CAPACITY: usize = 256;
/// Exact accepted source bytes retained per owner, separate from entry count.
const SOURCE_CAPACITY: usize = 1024 * 1024;

/// Evidence of local task dispatch, not remote delivery or model cognition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Status {
    /// Canonically accepted but not included in an admitted task request.
    Pending,
    /// First admitted ordinary request generation containing this exact event.
    Admitted(u64),
    /// Turn ownership ended before an ordinary request consumed this event.
    NotSent,
}

/// Immutable accepted occurrence, with separately mutable delivery evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Receipt {
    /// Stable identity independent of content, timestamps and request retries.
    pub(crate) id: String,
    /// Actor-assigned acceptance order, preserved through every ownership transfer.
    pub(crate) acceptance_order: u64,
    /// Immutable local acceptance clock, independent of mutable admission evidence.
    pub(crate) occurrence: mez_core::presentation::PresentationOccurrence,
    /// Canonical user event bound at acceptance, never reconstructed from text.
    pub(crate) sequence: u64,
    /// Exact model input, without presentation labels.
    pub(crate) input: String,
    /// Exact independently supplied user-facing source.
    pub(crate) display: String,
    /// Local admission or terminal-unconsumed evidence.
    pub(crate) status: Status,
    /// Original root identity, retained unchanged through deferred history work.
    process: Option<crate::runtime::processes::RuntimePaneProcessIdentity>,
}

/// Accepted manual-compaction occurrence and its immutable pre-turn owner.
#[derive(Debug, Clone)]
pub(crate) struct Deferred {
    pub(crate) client: mez_core::ids::ClientId,
    pub(crate) conversation: String,
    pub(crate) epoch: u64,
    pub(crate) receipt: Receipt,
}

/// Non-executable wake evidence for a pre-hook batch; source stays in steering custody.
#[derive(Debug)]
pub(super) struct TrustHold {
    client: mez_core::ids::ClientId,
    conversation: String,
    epoch: u64,
    cwd: Option<PathBuf>,
    occurrences: Vec<u64>,
    publication: TrustPublication,
}

/// A decision may change live policy before its audit can be admitted.
#[derive(Debug)]
enum TrustPublication {
    WaitingForDecision,
    Publishing,
    /// This decision cannot authorize admission. Only a fresh publication
    /// may release the fence; the old receipt is no longer a wake source.
    Fenced,
    AwaitingAudit {
        decision: Box<PublishedTrustDecision>,
        receipt: AuditAppendReceipt,
        observing: bool,
    },
}

/// Exact trust evidence, independent of unrelated session configuration edits.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PublishedTrustDecision {
    record: ProjectTrustRecord,
    revision: Option<ProjectTrustRevision>,
}

impl Receipt {
    /// Captures a distinct occurrence before canonical binding (sequence zero).
    pub(super) fn deferred(
        input: String,
        display: String,
        process: Option<crate::runtime::processes::RuntimePaneProcessIdentity>,
        acceptance_order: u64,
        occurrence: mez_core::presentation::PresentationOccurrence,
    ) -> Self {
        Self {
            id: crate::storage::token_usage::new_token_usage_event_id(),
            acceptance_order,
            occurrence,
            sequence: 0,
            input,
            display,
            status: Status::Pending,
            process,
        }
    }
}

/// One immutable turn/conversation/pane owner and its acceptance-ordered receipts.
#[derive(Debug)]
pub(crate) struct Receipts {
    turn: AgentTurnRecord,
    /// Exact process at acceptance; absent only when no live root has started.
    process: Option<crate::runtime::processes::RuntimePaneProcessIdentity>,
    entries: Vec<Receipt>,
    /// Terminal ownership, not merely absence of pending entries, permits eviction.
    terminal: bool,
}

impl Receipts {
    /// Captures one actor-owned turn; no filesystem, clocks or model work occurs.
    fn new(
        turn: &AgentTurnRecord,
        process: Option<crate::runtime::processes::RuntimePaneProcessIdentity>,
    ) -> Self {
        Self {
            turn: turn.clone(),
            process,
            entries: Vec::new(),
            terminal: false,
        }
    }

    /// Checks exact immutable identity without requiring unchanged ledger status.
    fn belongs_to(&self, turn: &AgentTurnRecord) -> bool {
        self.turn.turn_id == turn.turn_id
            && self.turn.conversation_id == turn.conversation_id
            && self.turn.pane_id == turn.pane_id
            && self.turn.agent_id == turn.agent_id
    }

    /// Acknowledges only pending exact occurrences, once, at a nonzero generation.
    fn admit(&mut self, generation: u64, sequences: &BTreeSet<u64>) {
        if generation == 0 {
            return;
        }
        for receipt in &mut self.entries {
            if receipt.status == Status::Pending && sequences.contains(&receipt.sequence) {
                receipt.status = Status::Admitted(generation);
            }
        }
    }

    /// Settles only unconsumed occurrences; admitted evidence is immutable.
    fn settle(&mut self) {
        self.terminal = true;
        for receipt in &mut self.entries {
            if receipt.status == Status::Pending {
                receipt.status = Status::NotSent;
            }
        }
    }
}

impl RuntimeSessionService {
    /// Allocates a monotonic occurrence order; exhaustion rejects acceptance.
    pub(in crate::runtime) fn next_steering_acceptance_order(&mut self) -> Result<u64> {
        let order = self
            .agent
            .next_steering_acceptance_order
            .checked_add(1)
            .ok_or_else(|| MezError::invalid_state("steering acceptance order exhausted"))?;
        self.agent.next_steering_acceptance_order = order;
        Ok(order)
    }

    /// Captures an existing root, never treating its unreadable identity as absent.
    pub(in crate::runtime) fn steering_process_binding(
        &self,
        pane: &str,
    ) -> Result<Option<crate::runtime::processes::RuntimePaneProcessIdentity>> {
        let (_, descriptor) = super::runtime_pane_by_id(&self.session, pane)?;
        if descriptor.live && self.primary_pid_for_live_pane_process(pane).is_some() {
            let identity = self
                .pane_process_identity(pane)
                .map_err(|_| MezError::conflict("steering pane incarnation unavailable"))?;
            if identity.role != crate::runtime::processes::RuntimePaneProcessRole::AdapterOwnedRoot
            {
                return Err(MezError::conflict(
                    "steering pane root incarnation unavailable",
                ));
            }
            Ok(Some(identity))
        } else {
            Ok(None)
        }
    }

    /// Requires equal kernel process incarnation, ignoring an in-place exec.
    fn steering_process_matches(
        original: Option<&crate::runtime::processes::RuntimePaneProcessIdentity>,
        current: Option<&crate::runtime::processes::RuntimePaneProcessIdentity>,
    ) -> bool {
        match (original, current) {
            (Some(original), Some(current)) => original.same_incarnation(current),
            (None, None) => true,
            _ => false,
        }
    }

    /// Consumes pre-history occurrences without replaying accepted guidance.
    pub(crate) fn discard_agent_compaction_steering(&mut self, pane: &str) -> bool {
        let entries = self.take_agent_compaction_steering(pane);
        let discarded = !entries.is_empty();
        self.agent.settle_compaction_steering_entries(pane, entries);
        discarded
    }

    /// Registers only a batch that stopped before any submit hook entered.
    pub(in crate::runtime) fn remember_retained_steering_trust_hold(
        &mut self,
        pane: &str,
        root: PathBuf,
        entries: &[Deferred],
    ) {
        let Some(first) = entries.first() else { return };
        let hold = TrustHold {
            client: first.client.clone(),
            conversation: first.conversation.clone(),
            epoch: first.epoch,
            cwd: self.agent_effective_working_directory(pane),
            occurrences: entries
                .iter()
                .map(|entry| entry.receipt.acceptance_order)
                .collect(),
            publication: TrustPublication::WaitingForDecision,
        };
        self.agent
            .retained_steering_trust_holds
            .entry(root)
            .or_default()
            .insert(pane.into(), hold);
    }

    /// Fence existing holds before a decision can change the live trust store.
    pub(in crate::runtime) fn begin_retained_steering_trust_publication(&mut self, root: &Path) {
        if let Some(holds) = self.agent.retained_steering_trust_holds.get_mut(root) {
            for hold in holds.values_mut() {
                hold.publication = TrustPublication::Publishing;
            }
        }
    }

    /// Settle only holds that did not receive a publication receipt. Never
    /// release them based on an error from a possibly entered publication.
    pub(in crate::runtime) fn fence_failed_retained_trust_publication(
        &mut self,
        root: &Path,
        error: &MezError,
    ) {
        let panes: Vec<_> = self
            .agent
            .retained_steering_trust_holds
            .get_mut(root)
            .into_iter()
            .flat_map(|holds| holds.iter_mut())
            .filter_map(|(pane, hold)| {
                if !matches!(hold.publication, TrustPublication::Publishing) {
                    return None;
                }
                hold.publication = TrustPublication::Fenced;
                Some((pane.clone(), hold.conversation.clone()))
            })
            .collect();
        for (pane, conversation) in panes {
            if self
                .agent_shell_store()
                .get(&pane)
                .is_some_and(|session| session.session_id == conversation)
            {
                self.report_retained_steering_refusal(&pane, error);
            }
        }
    }

    /// Resume may not bypass the original trust decision, its publication, or its audit.
    pub(in crate::runtime) fn retained_steering_trust_audit_pending(&self, pane: &str) -> bool {
        self.agent
            .retained_steering_trust_holds
            .values()
            .any(|holds| holds.contains_key(pane))
    }

    /// Called after authorized config publication and successful audit admission.
    pub(in crate::runtime) fn publish_retained_steering_trust_wake(
        &mut self,
        root: &Path,
        receipt: Option<AuditAppendReceipt>,
    ) -> Result<()> {
        if let Some(receipt) = receipt {
            if !self.agent.retained_steering_trust_holds.contains_key(root) {
                return Ok(());
            }
            let decision = self
                .published_retained_trust_decision(root)
                .ok_or_else(|| {
                    MezError::invalid_state("retained steering trust publication has no decision")
                })?;
            if let Some(holds) = self.agent.retained_steering_trust_holds.get_mut(root) {
                for hold in holds.values_mut() {
                    hold.publication = TrustPublication::AwaitingAudit {
                        decision: decision.clone(),
                        receipt: receipt.clone(),
                        observing: false,
                    };
                }
            }
            // Even a publication already joined at admission must not perform
            // a synchronous trust read on the actor. Failures still settle here.
            if self.agent_source_preparation_uses_adapter()
                && matches!(receipt.status(), AuditAppendStatus::Accepted)
            {
                return Ok(());
            }
            return self.observe_retained_steering_trust_audit(&receipt);
        }
        self.wake_retained_steering_for_trust(root, None, None)
            .map(|_| ())
    }

    fn published_retained_trust_decision(
        &self,
        root: &Path,
    ) -> Option<Box<PublishedTrustDecision>> {
        Some(Box::new(PublishedTrustDecision {
            record: self
                .integration
                .project_trust_store()?
                .records()
                .find(|record| record.project_root == root)?
                .clone(),
            revision: self.integration.project_trust_revision().cloned(),
        }))
    }

    /// The existing hold is the waiting owner; saturation does not consume it.
    pub(crate) fn next_retained_trust_observation(&self) -> Option<(String, AuditAppendReceipt)> {
        self.agent
            .retained_steering_trust_holds
            .values()
            .find_map(|holds| {
                holds
                    .iter()
                    .find_map(|(pane, hold)| match &hold.publication {
                        TrustPublication::AwaitingAudit {
                            receipt,
                            observing: false,
                            ..
                        } if receipt.worker_joined()
                            && matches!(receipt.status(), AuditAppendStatus::Accepted) =>
                        {
                            Some((pane.clone(), receipt.clone()))
                        }
                        _ => None,
                    })
            })
    }

    /// Claim one pane of the exact joined publication after reserving capacity.
    pub(crate) fn begin_retained_trust_observation(
        &mut self,
        pane: &str,
        receipt: &AuditAppendReceipt,
    ) -> Option<super::super::RuntimePromptHistoryPolicyWork> {
        if !receipt.worker_joined() || !matches!(receipt.status(), AuditAppendStatus::Accepted) {
            return None;
        }
        for holds in self.agent.retained_steering_trust_holds.values_mut() {
            if let Some(hold) = holds.get_mut(pane)
                && let TrustPublication::AwaitingAudit {
                    receipt: original,
                    observing,
                    ..
                } = &mut hold.publication
                && original == receipt
                && !*observing
            {
                *observing = true;
                return Some(self.capture_retained_trust_policy_work(pane));
            }
        }
        None
    }

    /// An old observation cannot release a later publication or a replaced hold.
    pub(crate) fn complete_retained_trust_observation(
        &mut self,
        pane: &str,
        receipt: &AuditAppendReceipt,
        observation: Result<super::super::RuntimePromptHistoryPolicyObservation>,
        permit: std::sync::Arc<tokio::sync::OwnedSemaphorePermit>,
    ) -> Result<Option<Vec<super::super::RuntimeAgentHistoryPreparationDispatch>>> {
        let Some(root) =
            self.agent
                .retained_steering_trust_holds
                .iter()
                .find_map(|(root, holds)| {
                    holds
                        .get(pane)
                        .is_some_and(|hold| {
                            matches!(&hold.publication,
                TrustPublication::AwaitingAudit { receipt: original, observing: true, .. }
                if original == receipt)
                        })
                        .then(|| root.clone())
                })
        else {
            return Ok(None);
        };
        let generation = self.session.config_generation;
        // A reload invalidates this read, not the already joined publication.
        // Only re-arm for an actual generation change with the exact same
        // authorized decision. The next read must reserve capacity anew.
        if observation
            .as_ref()
            .is_ok_and(|read| read.captured_generation() != generation)
            && let Some(current) = self.published_retained_trust_decision(&root)
            && let Some(hold) = self
                .agent
                .retained_steering_trust_holds
                .get_mut(&root)
                .and_then(|holds| holds.get_mut(pane))
            && let TrustPublication::AwaitingAudit {
                decision,
                observing,
                ..
            } = &mut hold.publication
            && *decision == current
        {
            *observing = false;
            return Ok(None);
        }
        let result = observation.and_then(|observation| {
            self.apply_prompt_history_policy_observation(observation, generation)
        });
        if let Err(error) = result {
            if let Some(hold) = self
                .agent
                .retained_steering_trust_holds
                .get_mut(&root)
                .and_then(|holds| holds.get_mut(pane))
            {
                hold.publication = TrustPublication::Fenced;
            }
            return Err(error);
        }
        let owners =
            self.wake_retained_steering_for_trust(&root, Some(receipt), Some((pane, permit)))?;
        Ok(Some(self.take_retained_trust_overlay_preparations(&owners)))
    }

    /// A joined receipt is evidence for its original decision only. Do not
    /// retry the audit or resume from a failed or superseded publication.
    pub(in crate::runtime) fn observe_retained_steering_trust_audit(
        &mut self,
        receipt: &AuditAppendReceipt,
    ) -> Result<()> {
        if !receipt.worker_joined() {
            return Ok(());
        }
        let root = self.agent.retained_steering_trust_holds.iter().find_map(|(root, holds)| {
            holds.values().any(|hold| matches!(&hold.publication, TrustPublication::AwaitingAudit { receipt: original, .. } if original == receipt)).then(|| root.clone())
        });
        let Some(root) = root else { return Ok(()) };
        match receipt.status() {
            AuditAppendStatus::Accepted => {
                self.refresh_project_trust_store_from_disk_if_changed()?;
                self.wake_retained_steering_for_trust(&root, Some(receipt), None)?;
            }
            AuditAppendStatus::ReturnedFailure(error) | AuditAppendStatus::Failed(error) => {
                // Mark the exact observation once. A fresh authorized decision
                // can publish a new record; this failed append is never retried.
                let panes = self.agent.retained_steering_trust_holds.get_mut(&root)
                    .into_iter().flat_map(|holds| holds.iter_mut())
                    .filter_map(|(pane, hold)| {
                        if matches!(&hold.publication, TrustPublication::AwaitingAudit { receipt: original, .. } if original == receipt) {
                            hold.publication = TrustPublication::Fenced;
                            Some((pane.clone(), hold.conversation.clone()))
                        } else {
                            None
                        }
                    }).collect::<Vec<_>>();
                for (pane, conversation) in panes {
                    if self
                        .agent_shell_store()
                        .get(&pane)
                        .is_some_and(|session| session.session_id == conversation)
                    {
                        self.report_retained_steering_refusal(&pane, &error);
                    }
                }
            }
            AuditAppendStatus::Queued | AuditAppendStatus::InFlight => {}
        }
        Ok(())
    }

    fn wake_retained_steering_for_trust(
        &mut self,
        root: &Path,
        receipt: Option<&AuditAppendReceipt>,
        reserved: Option<(&str, std::sync::Arc<tokio::sync::OwnedSemaphorePermit>)>,
    ) -> Result<Vec<(String, String, u64)>> {
        let decision = receipt.and_then(|_| self.published_retained_trust_decision(root));
        let Some(holds) = self.agent.retained_steering_trust_holds.remove(root) else {
            return Ok(Vec::new());
        };
        let mut first_error = Ok(());
        let mut resumed = Vec::new();
        for (pane, mut hold) in holds {
            if reserved.as_ref().is_some_and(|(target, _)| *target != pane) {
                self.agent
                    .retained_steering_trust_holds
                    .entry(root.into())
                    .or_default()
                    .insert(pane, hold);
                continue;
            }
            let superseded = if let Some(receipt) = receipt {
                match &hold.publication {
                    TrustPublication::AwaitingAudit {
                        decision: published,
                        receipt: original,
                        ..
                    } if original == receipt => decision.as_ref() != Some(published),
                    _ => {
                        self.agent
                            .retained_steering_trust_holds
                            .entry(root.into())
                            .or_default()
                            .insert(pane, hold);
                        continue;
                    }
                }
            } else {
                false
            };
            let matches = self
                .agent
                .agent_compaction_steering
                .get(&pane)
                .is_some_and(|entries| {
                    entries.len() == hold.occurrences.len()
                        && entries.iter().zip(&hold.occurrences).all(|(entry, order)| {
                            entry.client == hold.client
                                && entry.conversation == hold.conversation
                                && entry.epoch == hold.epoch
                                && entry.receipt.acceptance_order == *order
                        })
                });
            if !matches {
                continue;
            }
            if self.agent_effective_working_directory(&pane) != hold.cwd {
                let entries = self.take_agent_compaction_steering(&pane);
                self.agent
                    .settle_compaction_steering_entries(&pane, entries);
                continue;
            }
            if superseded {
                if self
                    .agent_shell_store()
                    .get(&pane)
                    .is_some_and(|session| session.session_id == hold.conversation)
                {
                    self.report_retained_steering_refusal(
                        &pane,
                        &MezError::conflict(
                            "project trust changed before the retained prompt's audit settled",
                        ),
                    );
                }
                hold.publication = TrustPublication::Fenced;
                self.agent
                    .retained_steering_trust_holds
                    .entry(root.into())
                    .or_default()
                    .insert(pane, hold);
                continue;
            }
            if self.agent_is_human_paused(&pane) || self.agent_is_compacting(&pane) {
                continue;
            }
            let result = self.resume_agent_compaction_steering_with_permit(
                &pane,
                reserved.as_ref().map(|(_, permit)| permit.clone()),
            );
            if matches!(result, Ok(true)) {
                let generation = self.agent.agent_command_claim_generation(&pane);
                resumed.push((pane, hold.conversation, generation));
            }
            first_error = first_error.and(result.map(|_| ()));
        }
        first_error.map(|()| resumed)
    }

    /// Revalidates original receipt roots without granting fresh binding.
    pub(crate) fn deferred_steering_roots_are_current(
        &self,
        pane: &str,
        entries: &[Receipt],
    ) -> bool {
        if entries.is_empty() {
            return true;
        }
        let Ok(current) = self.steering_process_binding(pane) else {
            return false;
        };
        entries
            .iter()
            .all(|entry| Self::steering_process_matches(entry.process.as_ref(), current.as_ref()))
    }

    /// Rejects excess history receipt ownership before creating a command.
    pub(crate) fn check_deferred_history_owner_capacity(&self, entries: &[Receipt]) -> Result<()> {
        if !entries.is_empty() && self.agent.pending_deferred_steering.len() >= OWNER_CAPACITY {
            return Err(MezError::invalid_state(
                "deferred steering owners exhausted",
            ));
        }
        Ok(())
    }

    /// Retains the actor's exact accepted copy before dispatch leaves the actor.
    pub(crate) fn retain_deferred_history_receipts(
        &mut self,
        pane: &str,
        conversation: &str,
        command: u64,
        entries: &[Receipt],
    ) {
        if !entries.is_empty() {
            self.agent.pending_deferred_steering.insert(
                (pane.into(), conversation.into(), command),
                entries.to_vec(),
            );
            self.agent.steering_recovery_dirty = true;
        }
    }

    pub(in crate::runtime) fn deferred_prompt_receipts(
        &self,
        pane: &str,
        conversation: &str,
        command: u64,
    ) -> &[Receipt] {
        self.agent
            .pending_deferred_steering
            .get(&(pane.into(), conversation.into(), command))
            .map_or(&[], Vec::as_slice)
    }

    /// Revokes the live retained prompt command, without touching the pre-hook
    /// compaction queue or a different command on this pane.
    pub(in crate::runtime) fn cancel_retained_prompt_command(&mut self, pane: &str) -> bool {
        let Some((_, conversation, generation)) = self
            .agent
            .pending_deferred_steering
            .keys()
            .find(|(owner, _, _)| owner == pane)
            .cloned()
        else {
            return false;
        };
        self.agent
            .cancel_matching_agent_command(pane, &conversation, generation)
    }

    /// Settles exact pre-turn occurrences once without changing transferred IDs.
    /// Bounded terminal evidence is not a queue and cannot redispatch input.
    pub(crate) fn settle_deferred_history_receipts(
        &mut self,
        dispatch: &crate::runtime::RuntimeAgentPromptHistoryDispatch,
    ) {
        self.agent.finish_deferred_steering_command(
            &dispatch.pane_id,
            &dispatch.conversation_id,
            dispatch.claim_generation,
            crate::runtime::RuntimeAgentCommandLifecyclePhase::Failed,
        );
    }

    /// Exposes exact terminal pre-turn evidence for regression fixtures.
    #[cfg(test)]
    pub(crate) fn settled_deferred_receipts_for_tests(
        &self,
        dispatch: &crate::runtime::RuntimeAgentPromptHistoryDispatch,
    ) -> &[Receipt] {
        self.agent
            .settled_deferred_steering
            .get(&(
                dispatch.pane_id.clone(),
                dispatch.conversation_id.clone(),
                dispatch.claim_generation,
            ))
            .map_or(&[], Vec::as_slice)
    }

    /// Validates the aggregate receipt budget before committing a new turn.
    pub(crate) fn check_deferred_steering_receipts(
        &mut self,
        turn: &AgentTurnRecord,
        sequence: u64,
        entries: &[Receipt],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        if !self.deferred_steering_roots_are_current(&turn.pane_id, entries) {
            return Err(MezError::conflict(
                "deferred steering pane incarnation changed",
            ));
        }
        let bytes = entries.iter().fold(0usize, |bytes, entry| {
            bytes
                .saturating_add(entry.input.len())
                .saturating_add(entry.display.len())
        });
        if entries.len() > CAPACITY
            || bytes > SOURCE_CAPACITY
            || sequence == 0
            || self.agent.steering_receipts.contains_key(&turn.turn_id)
        {
            return Err(MezError::invalid_state(
                "deferred steering receipt budget or owner unavailable",
            ));
        }
        self.check_steering_receipt_capacity(turn, "", "")?;
        // Capacity reservation observes the kernel again. Actor serialization
        // cannot prevent replacement between those observations; never adopt
        // that replacement as the originating receipt's owner.
        let original = entries[0].process.as_ref();
        let matches = self
            .agent
            .steering_receipts
            .get(&turn.turn_id)
            .is_some_and(|owner| Self::steering_process_matches(original, owner.process.as_ref()));
        if !matches {
            self.agent.steering_receipts.remove(&turn.turn_id);
            return Err(MezError::conflict(
                "deferred steering pane incarnation changed",
            ));
        }
        Ok(())
    }

    /// Transfers prevalidated occurrence identities to the aggregate event.
    /// The actor calls this immediately after turn commit, without interleaving.
    pub(crate) fn bind_deferred_steering_receipts(
        &mut self,
        turn: &AgentTurnRecord,
        sequence: u64,
        mut entries: Vec<Receipt>,
    ) {
        if entries.is_empty() {
            return;
        }
        for entry in &mut entries {
            entry.sequence = sequence;
        }
        // Capacity validation installed the exact empty owner before turn commit.
        if let Some(owner) = self.agent.steering_receipts.get_mut(&turn.turn_id) {
            owner.entries = entries;
            self.agent.steering_recovery_dirty = true;
        }
    }

    /// Rejects new occurrences after order exhaustion; transfers allocate nothing.
    pub(in crate::runtime) fn check_new_steering_order(&self) -> Result<()> {
        if self.agent.next_steering_acceptance_order == u64::MAX {
            return Err(MezError::invalid_state(
                "steering acceptance order exhausted",
            ));
        }
        Ok(())
    }

    /// Checks finite receipt capacity before canonical input is committed.
    pub(crate) fn check_steering_receipt_capacity(
        &mut self,
        turn: &AgentTurnRecord,
        input: &str,
        display: &str,
    ) -> Result<()> {
        let process = self.steering_process_binding(&turn.pane_id)?;
        if self
            .agent
            .steering_receipts
            .get(&turn.turn_id)
            .is_some_and(|owner| {
                !Self::steering_process_matches(owner.process.as_ref(), process.as_ref())
            })
        {
            return Err(MezError::conflict("steering pane incarnation changed"));
        }
        if !self.agent.steering_receipts.contains_key(&turn.turn_id)
            && self.agent.steering_receipts.len() >= OWNER_CAPACITY
        {
            let settled = self
                .agent
                .steering_receipts
                .iter()
                .find_map(|(id, owner)| owner.terminal.then(|| id.clone()));
            if let Some(id) = settled {
                self.agent.steering_receipts.remove(&id);
            } else {
                return Err(MezError::invalid_state("steering receipt owners exhausted"));
            }
        }
        let retained = self
            .agent
            .steering_receipts
            .get(&turn.turn_id)
            .map_or(0, |owner| {
                owner
                    .entries
                    .iter()
                    .map(|entry| entry.input.len() + entry.display.len())
                    .sum::<usize>()
            });
        if retained
            .saturating_add(input.len())
            .saturating_add(display.len())
            > SOURCE_CAPACITY
        {
            return Err(MezError::invalid_state(
                "steering receipt source budget exhausted",
            ));
        }
        if self
            .agent
            .steering_receipts
            .get(&turn.turn_id)
            .is_some_and(|owner| !owner.belongs_to(turn) || owner.entries.len() >= CAPACITY)
        {
            return Err(MezError::invalid_state(
                "steering receipt capacity or owner unavailable",
            ));
        }
        self.agent
            .steering_receipts
            .entry(turn.turn_id.clone())
            .or_insert_with(|| Receipts::new(turn, process));
        Ok(())
    }

    /// Releases only an empty exact-owner reservation after failed insertion.
    /// Accepted occurrences must never be removed by this cleanup path.
    pub(crate) fn release_empty_steering_reservation(&mut self, turn: &AgentTurnRecord) {
        if self
            .agent
            .steering_receipts
            .get(&turn.turn_id)
            .is_some_and(|owner| owner.belongs_to(turn) && owner.entries.is_empty())
        {
            self.agent.steering_receipts.remove(&turn.turn_id);
        }
    }

    /// Records accepted canonical identity before fallible trace/presentation work.
    pub(crate) fn retain_steering_receipt(
        &mut self,
        turn: &AgentTurnRecord,
        sequence: u64,
        input: &str,
        display: &str,
    ) {
        let occurrence = self.capture_presentation_occurrence(
            mez_core::presentation::PresentationOccurrenceBasis::LocalAcceptance,
        );
        if let Some(owner) = self.agent.steering_receipts.get_mut(&turn.turn_id) {
            // Capacity validation rejects exhaustion immediately before atomic
            // insertion; actor ownership prevents another allocation here.
            self.agent.next_steering_acceptance_order += 1;
            owner.entries.push(Receipt {
                id: crate::storage::token_usage::new_token_usage_event_id(),
                acceptance_order: self.agent.next_steering_acceptance_order,
                occurrence,
                sequence,
                input: input.into(),
                display: display.into(),
                status: Status::Pending,
                process: owner.process.clone(),
            });
            self.publish_steering_recovery_checkpoint();
            self.request_steering_presentation(&turn.pane_id);
        }
    }

    /// Records local ordinary dispatch admission after the actor lease succeeds.
    /// Exact prepared user-event identity, not snapshot high-water, is evidence.
    pub(crate) fn acknowledge_admitted_steering(
        &mut self,
        dispatch: &RuntimeAgentProviderDispatch,
    ) {
        if dispatch.auto_sizing.is_some()
            || dispatch.macro_judge_request.is_some()
            || dispatch.sandbox_failure_assessment_request.is_some()
            || dispatch.claim_generation == 0
            || !self
                .agent_shell_store()
                .get(&dispatch.turn.pane_id)
                .is_some_and(|session| {
                    session.session_id == dispatch.turn.conversation_id
                        && session.running_turn_id.as_deref()
                            == Some(dispatch.turn.turn_id.as_str())
                })
            || !self
                .agent
                .claimed_agent_provider_tasks
                .get(&dispatch.turn.turn_id)
                .is_some_and(|claim| {
                    claim.generation == dispatch.claim_generation
                        && claim.conversation_id == dispatch.turn.conversation_id
                        && claim.agent_id == dispatch.turn.agent_id
                })
        {
            return;
        }
        let Ok(process) = self.steering_process_binding(&dispatch.turn.pane_id) else {
            return;
        };
        let context = dispatch.context.durable();
        let sequences = (0..context.blocks().len())
            .filter_map(|index| {
                let metadata = context.metadata_for_block(index)?;
                (metadata.semantic_kind() == mez_agent::ContextSemanticKind::UserEvent
                    && metadata.provider_owner().is_none())
                .then(|| metadata.event_sequence().map(|sequence| sequence.get()))
                .flatten()
            })
            .collect();
        if let Some(owner) = self.agent.steering_receipts.get_mut(&dispatch.turn.turn_id)
            && owner.belongs_to(&dispatch.turn)
            && Self::steering_process_matches(owner.process.as_ref(), process.as_ref())
        {
            owner.admit(dispatch.claim_generation, &sequences);
            self.publish_steering_recovery_checkpoint();
            self.request_steering_presentation(&dispatch.turn.pane_id);
        }
    }

    /// Settles only exact transferred occurrences on a non-runnable partial turn.
    /// Scheduled or issued work keeps its existing owner and is never replayed.
    pub(crate) fn settle_failed_deferred_steering_transfer(
        &mut self,
        dispatch: &crate::runtime::RuntimeAgentPromptHistoryDispatch,
    ) -> Result<()> {
        let ids: BTreeSet<_> = dispatch
            .steering_receipts
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let turns = self
            .agent
            .steering_receipts
            .values()
            .filter(|owner| {
                owner.turn.pane_id == dispatch.pane_id
                    && owner.turn.conversation_id == dispatch.conversation_id
                    && owner
                        .entries
                        .iter()
                        .any(|entry| ids.contains(entry.id.as_str()))
            })
            .map(|owner| owner.turn.clone())
            .collect::<Vec<_>>();
        for turn in turns {
            if self
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .is_some_and(|current| current.state == super::AgentTurnState::Queued)
                && !self.agent_work_is_scheduled(&turn.turn_id)
                && !self.agent_provider_task_is_owned(&turn.turn_id)
            {
                self.agent_turn_ledger_mut()
                    .finish_turn(&turn.turn_id, super::AgentTurnState::Failed)?;
                self.clear_terminal_agent_turn_runtime_state(&turn.turn_id)?;
            }
        }
        Ok(())
    }

    /// Retains truthful unconsumed evidence when terminal cleanup releases a turn.
    pub(crate) fn settle_steering_receipts(&mut self, turn_id: &str) {
        if let Some(owner) = self.agent.steering_receipts.get_mut(turn_id) {
            owner.settle();
            let pane = owner.turn.pane_id.clone();
            self.publish_steering_recovery_checkpoint();
            self.request_steering_presentation(&pane);
        }
    }

    /// Exposes acceptance-ordered evidence without a second input queue.
    #[cfg(test)]
    pub(crate) fn steering_receipts_for_tests(&self, turn_id: &str) -> &[Receipt] {
        self.agent
            .steering_receipts
            .get(turn_id)
            .map_or(&[], |owner| owner.entries.as_slice())
    }
}

#[cfg(test)]
mod tests;

/// Checkpoint projection and restart reconciliation never grant execution ownership.
mod recovery;

impl super::RuntimeAgentComponent {
    /// Retains bounded terminal evidence for consumed pre-history queue owners.
    /// Taking the queue is the ownership fence; this operation cannot replay it.
    pub(crate) fn settle_compaction_steering_entries(
        &mut self,
        pane: &str,
        entries: Vec<Deferred>,
    ) {
        self.steering_recovery_dirty |= !entries.is_empty();
        for mut entry in entries {
            let key = (pane.to_string(), entry.conversation, entry.epoch);
            if !self.settled_compaction_steering.contains_key(&key)
                && self.settled_compaction_steering.len() >= OWNER_CAPACITY
            {
                self.settled_compaction_steering.pop_first();
            }
            entry.receipt.status = Status::NotSent;
            let retained = self.settled_compaction_steering.entry(key).or_default();
            if retained.len() < CAPACITY {
                retained.push(entry.receipt);
            }
        }
    }

    /// Records the grant on the command that must revoke it at settlement.
    pub(in crate::runtime) fn bind_retained_hook_launch_permit(
        &mut self,
        pane: &str,
        conversation: &str,
        command: u64,
        permit: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        if let Some(previous) = self
            .retained_hook_launch_permits
            .insert((pane.into(), conversation.into(), command), permit)
        {
            previous.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Releases only an actor-retained command copy. Late callbacks cannot
    /// recreate evidence after transfer, settlement or bounded eviction.
    pub(super) fn finish_deferred_steering_command(
        &mut self,
        pane: &str,
        conversation: &str,
        command: u64,
        phase: crate::runtime::RuntimeAgentCommandLifecyclePhase,
    ) {
        let key = (pane.into(), conversation.into(), command);
        if let Some(permit) = self.retained_hook_launch_permits.remove(&key) {
            permit.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        let Some(mut entries) = self.pending_deferred_steering.remove(&key) else {
            return;
        };
        self.steering_recovery_dirty = true;
        if phase == crate::runtime::RuntimeAgentCommandLifecyclePhase::Completed {
            return;
        }
        let transferred: BTreeSet<_> = self
            .steering_receipts
            .values()
            .flat_map(|owner| owner.entries.iter().map(|entry| entry.id.as_str()))
            .collect();
        entries.retain(|entry| !transferred.contains(entry.id.as_str()));
        if entries.is_empty() {
            return;
        }
        for entry in &mut entries {
            entry.status = Status::NotSent;
        }
        if self.settled_deferred_steering.len() >= OWNER_CAPACITY {
            self.settled_deferred_steering.pop_first();
        }
        self.settled_deferred_steering.insert(key, entries);
    }
}
