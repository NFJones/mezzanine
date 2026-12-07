//! Exact native worker outcome ownership, including nonterminal probe/read phases.
//!
//! The actor captures command/phase identity from its dispatch, not a callback's
//! labels. Raw output is retained before pending/claimed delivery is removed.
//! Projection failures keep that raw owner; canonical/context transfer or an
//! exact existing next-phase owner may release it. Nothing here launches work,
//! retries a command/hook, or treats capability/read output as tool success.

use super::*;
use crate::runtime::agent::bookkeeping::RuntimeBookkeepingTranscriptReadWork;
use crate::runtime::agent::token_budget::activity::RootKey;
use crate::runtime::persistence::RuntimeCompletionCandidateWitness;
use crate::runtime::{
    RuntimeNativeShellDispatch, RuntimeNativeShellOutcome, RuntimeNativeWorkerRetirement,
};
use retirement::CompletionTranscriptTarget;

/// Exact actor marker generation within the original admitted group.
pub(in crate::runtime::agent) type NativeCompletionKey = ExternalCompletionKey;

/// Entered/accepted native stages, distinct from physical execution or durability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::runtime::agent) enum NativeCompletionPhase {
    Issued,
    OutcomeRetained,
    DetachedNotStarted,
    DetachedJoinedWithoutOutcome,
    Projection,
    CanonicalRetained,
    ContextCommitted,
    NextPhaseOwned,
    HooksEntered,
    HookStartPolicyRefused,
    HooksAccepted,
    PublicationHeld,
    PublicationAccepted,
}

impl NativeCompletionPhase {
    /// Fixed safe stage names for required failure provenance.
    fn stage_name(self) -> &'static str {
        match self {
            Self::Issued => "native_issued",
            Self::OutcomeRetained => "native_outcome_retained",
            Self::DetachedNotStarted => "native_detached_not_started",
            Self::DetachedJoinedWithoutOutcome => "native_detached_joined_without_outcome",
            Self::Projection => "native_projection",
            Self::CanonicalRetained => "native_canonical_retained",
            Self::ContextCommitted => "native_context_committed",
            Self::NextPhaseOwned => "native_next_phase_owned",
            Self::HooksEntered => "native_hooks_entered",
            Self::HookStartPolicyRefused => "native_hook_start_policy_refused",
            Self::HooksAccepted => "native_hooks_accepted",
            Self::PublicationHeld => "native_publication_held",
            Self::PublicationAccepted => "native_publication_accepted",
        }
    }
}

/// One actual actor-issued native phase, never an inferred completed action.
pub(super) struct NativeCompletionReceipt {
    pub(super) owner: ExternalCompletionOwner,
    /// Descriptive attribution frozen at the original writer-qualified claim.
    budget_root: Option<RootKey>,
    budget_worker_join: Option<crate::runtime::RuntimeNativeShellJoinWitness>,
    /// Original archive target, captured before the dispatch leaves the actor.
    detached_archive: Option<Box<(AgentTurnRecord, RuntimeBookkeepingTranscriptReadWork)>>,
    detached_archive_witness: Option<RuntimeCompletionCandidateWitness>,
    /// Live projection authority has been revoked, not original result custody.
    pub(super) detached_budget_shell: bool,
    /// Frozen grammar from the admitted dispatch, never live pane/callback data.
    shell_classification: mez_agent::ShellClassification,
    command_sha256: String,
    /// Original actor bytes until first delivery validation; never debugged.
    expected_command: Option<String>,
    started_at_unix_ms: u64,
    probe_only: bool,
    /// Captured from the actor-issued dispatch, not from its worker reply.
    staged_budget_claim: bool,
    pub(super) phase: NativeCompletionPhase,
    pub(super) raw: Option<Box<RuntimeNativeShellOutcome>>,
    pub(super) failure: Option<Box<MezError>>,
    /// The original unlaunched plan; this receipt grants no execution or retry.
    hook_start_refused: Option<Box<crate::runtime::HookExecutionPlan>>,
    /// Optional diagnostics/installation never become required-gate failures.
    pub(super) publication_failure: Option<Box<MezError>>,
}

impl NativeCompletionReceipt {
    /// Completed probe history and fully published receipts may remain for
    /// duplicate fencing, but no longer consume original-settlement capacity.
    fn budget_settlement_pending(&self, root: &RootKey) -> bool {
        self.budget_root.as_ref() == Some(root)
            && (self.raw.is_some()
                || self.failure.is_some()
                || !matches!(
                    self.phase,
                    NativeCompletionPhase::PublicationAccepted
                        | NativeCompletionPhase::NextPhaseOwned
                        | NativeCompletionPhase::DetachedNotStarted
                ))
    }

    /// Only an actual executor result has raw custody. A lost result leaves
    /// possible effects unresolved; a proven unstarted slot has no work to settle.
    fn accept_detached_delivery(&mut self, mut outcome: RuntimeNativeShellOutcome) {
        if self.phase != NativeCompletionPhase::Issued
            || !self.matches_issued_outcome(&outcome)
            || !self
                .budget_worker_join
                .as_ref()
                .is_some_and(|join| outcome.take_exact_budget_delivery(join))
        {
            return;
        }
        self.phase = match outcome.worker_retirement {
            RuntimeNativeWorkerRetirement::JoinedWithOutcome => {
                self.raw = Some(Box::new(outcome));
                NativeCompletionPhase::OutcomeRetained
            }
            RuntimeNativeWorkerRetirement::JoinedWithoutOutcome => {
                NativeCompletionPhase::DetachedJoinedWithoutOutcome
            }
            RuntimeNativeWorkerRetirement::NotStarted => NativeCompletionPhase::DetachedNotStarted,
            RuntimeNativeWorkerRetirement::Unobserved => return,
        };
        self.expected_command = None;
    }

    /// Compares worker labels only with immutable actor-issued phase identity.
    /// The worker supplies no trusted classification; the admitted grammar is
    /// retained even after the live pane or native context has changed.
    fn matches_issued_outcome(&self, outcome: &RuntimeNativeShellOutcome) -> bool {
        outcome.capability_probe_only == self.probe_only
            && outcome.started_at_unix_ms == self.started_at_unix_ms
            && exact_command_sha256(self.shell_classification.as_str(), &outcome.command)
                == self.command_sha256
            && self.expected_command.as_deref() == Some(outcome.command.as_str())
    }

    /// Reports the fixed identity-only equality flags for one worker outcome.
    /// Test-only and read-only: no command text, digest, timestamp or payload is
    /// exposed, and this cannot change the fail-closed comparison above.
    #[cfg(test)]
    pub(super) fn issued_outcome_identity_flags(
        &self,
        outcome: &RuntimeNativeShellOutcome,
    ) -> [(&'static str, bool); 4] {
        [
            (
                "probe_only_equal",
                outcome.capability_probe_only == self.probe_only,
            ),
            (
                "started_at_equal",
                outcome.started_at_unix_ms == self.started_at_unix_ms,
            ),
            (
                "command_sha_equal",
                exact_command_sha256(self.shell_classification.as_str(), &outcome.command)
                    == self.command_sha256,
            ),
            (
                "expected_command_equal",
                self.expected_command.as_deref() == Some(outcome.command.as_str()),
            ),
        ]
    }

    /// Reports whether the retained receipt is still in its issued phase.
    #[cfg(test)]
    pub(super) fn is_issued_phase(&self) -> bool {
        self.phase == NativeCompletionPhase::Issued
    }
}

impl fmt::Debug for NativeCompletionReceipt {
    /// Do not print command/output/private diagnostics in generic runtime debug.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeCompletionReceipt")
            .field("owner", &self.owner)
            .field("probe_only", &self.probe_only)
            .field("phase", &self.phase)
            .field("has_raw", &self.raw.is_some())
            .field(
                "failure_kind",
                &self.failure.as_ref().map(|error| error.kind()),
            )
            .finish()
    }
}

impl RuntimeSessionService {
    /// Observes exact original retained output without adopting or retrying it.
    #[cfg(test)]
    pub(crate) fn retained_native_outcome_for_tests(
        &self,
        key: &NativeCompletionKey,
    ) -> Option<&RuntimeNativeShellOutcome> {
        self.retained_native_outcome(key).ok()
    }

    /// Reports fixed identity-only facts for one retained native receipt and its
    /// worker outcome. Test-only and read-only: no command text, digest,
    /// timestamp or payload is exposed and nothing is acknowledged or cleared.
    #[cfg(test)]
    pub(crate) fn native_issued_outcome_identity_flags_for_tests(
        &self,
        key: &NativeCompletionKey,
        outcome: &RuntimeNativeShellOutcome,
    ) -> Option<[(&'static str, bool); 6]> {
        let receipt = self.agent.completion_settlements.native.get(key)?;
        let [probe_only, started_at, command_sha, expected_command] =
            receipt.issued_outcome_identity_flags(outcome);
        let identity = (key.0.clone(), key.1.clone());
        Some([
            probe_only,
            started_at,
            command_sha,
            expected_command,
            ("phase_is_issued", receipt.is_issued_phase()),
            (
                "exact_owner_present",
                self.agent
                    .pending_native_shell_dispatches
                    .get(&identity)
                    .is_some_and(|dispatch| dispatch.marker == key.2)
                    || self
                        .agent
                        .claimed_native_shell_dispatches
                        .get(&identity)
                        .is_some_and(|marker| marker == &key.2),
            ),
        ])
    }

    /// Reserves from the existing actor dispatch before its exact claim is
    /// returned. Worker command/probe labels cannot select another phase later.
    pub(in crate::runtime::agent) fn reserve_native_completion(
        &mut self,
        dispatch: &RuntimeNativeShellDispatch,
        budget_root: Option<RootKey>,
    ) -> Result<()> {
        let owner = self.external_completion_owner(
            &dispatch.turn_id,
            &dispatch.action_id,
            &dispatch.marker,
        )?;
        self.reserve_completion_group(&dispatch.turn_id, &owner.group)?;
        let key = (
            dispatch.turn_id.clone(),
            dispatch.action_id.clone(),
            dispatch.marker.clone(),
        );
        if self.agent.completion_settlements.native.contains_key(&key) {
            return Err(MezError::invalid_state(
                "native phase already has a completion reservation",
            ));
        }
        self.record_completion_issued_attempt(
            &dispatch.turn_id,
            &dispatch.action_id,
            &dispatch.marker,
        )?;
        let detached_archive = budget_root.as_ref().and_then(|_| {
            let group = self
                .agent
                .completion_settlements
                .groups
                .get(&dispatch.turn_id)?;
            match &group.transcript {
                CompletionTranscriptTarget::Original { read, .. } => {
                    Some(Box::new((group.turn.clone(), read.as_ref().clone())))
                }
                CompletionTranscriptTarget::NoPersistencePolicy(_) => None,
            }
        });
        self.agent.completion_settlements.native.insert(
            key,
            Box::new(NativeCompletionReceipt {
                owner,
                budget_root,
                budget_worker_join: dispatch.budget_worker_join.clone(),
                detached_archive,
                detached_archive_witness: None,
                detached_budget_shell: false,
                shell_classification: dispatch.context.classification(),
                command_sha256: exact_command_sha256(
                    dispatch.context.classification().as_str(),
                    &dispatch.request.transaction.command,
                ),
                expected_command: Some(dispatch.request.transaction.command.clone()),
                started_at_unix_ms: dispatch.started_at_unix_ms,
                probe_only: dispatch.capability_probe_only,
                staged_budget_claim: dispatch
                    .budget_claim
                    .as_ref()
                    .is_some_and(|claim| claim.transferred()),
                phase: NativeCompletionPhase::Issued,
                raw: None,
                failure: None,
                hook_start_refused: None,
                publication_failure: None,
            }),
        );
        Ok(())
    }

    /// Revokes live projection without discarding an issued budget receipt.
    pub(super) fn detach_issued_budget_shell_receipts(&mut self, turn_id: &str) {
        for receipt in self.agent.completion_settlements.native.values_mut() {
            if receipt.owner.turn_id == turn_id
                && receipt.budget_worker_join.is_some()
                && receipt.phase == NativeCompletionPhase::Issued
            {
                receipt.detached_budget_shell = true;
            }
        }
    }

    /// Checks for detached custody without moving the large outcome payload.
    pub(in crate::runtime::agent) fn owns_detached_budget_shell_result(
        &self,
        key: &NativeCompletionKey,
    ) -> bool {
        self.agent
            .completion_settlements
            .native
            .get(key)
            .is_some_and(|receipt| receipt.detached_budget_shell)
    }

    /// Retains only the first qualified detached delivery. No context,
    /// scheduler, hook, paint or archive authority is implied.
    pub(in crate::runtime::agent) fn retain_detached_budget_shell_result(
        &mut self,
        key: &NativeCompletionKey,
        outcome: RuntimeNativeShellOutcome,
    ) {
        let Some(receipt) = self
            .agent
            .completion_settlements
            .native
            .get_mut(key)
            .filter(|receipt| receipt.detached_budget_shell)
        else {
            return;
        };
        if receipt.budget_root.is_some() {
            let was_issued = receipt.phase == NativeCompletionPhase::Issued;
            receipt.accept_detached_delivery(outcome);
            if receipt.phase == NativeCompletionPhase::DetachedNotStarted {
                // Detachment already revoked the original claim and pending
                // dispatch. A duplicate cannot take the live path, so there
                // is no need to keep a tombstone for a phase that never ran.
                self.agent.completion_settlements.native.remove(key);
            } else if was_issued && receipt.phase == NativeCompletionPhase::OutcomeRetained {
                self.queue_detached_native_shell_archive(key);
            }
        }
    }

    /// Hands off only the late evidence, never the stopped execution or its
    /// hooks, provider state, or original interruption record.
    fn queue_detached_native_shell_archive(&mut self, key: &NativeCompletionKey) {
        let Some(receipt) = self.agent.completion_settlements.native.get_mut(key) else {
            return;
        };
        let (Some((turn, read)), Some(outcome)) =
            (receipt.detached_archive.as_deref(), receipt.raw.as_deref())
        else {
            return;
        };
        let accepted = Self::detached_native_bookkeeping_candidate(turn, read.clone(), outcome)
            .and_then(|candidate| {
                self.persistence
                    .retain_completion_bookkeeping_candidate(candidate)
            });
        let generation = match accepted {
            Ok(accepted) => {
                let witness = accepted.witness();
                receipt.detached_archive_witness = Some(witness.clone());
                receipt.detached_archive = None;
                witness.generation()
            }
            Err(error) => {
                receipt.failure = Some(Box::new(error));
                return;
            }
        };
        if !self.persistence.transcript_uses_adapter()
            && let Err(error) = self.complete_completion_candidate_inline(generation)
            && let Some(receipt) = self.agent.completion_settlements.native.get_mut(key)
        {
            receipt.failure = Some(Box::new(error));
        }
        self.retire_archived_detached_budget_shell_receipts();
    }

    /// Only the exact candidate's positive append acknowledgment can release
    /// its original raw result. Failed/ambiguous appends keep their receipt.
    pub(in crate::runtime) fn retire_archived_detached_budget_shell_receipts(&mut self) {
        self.agent
            .completion_settlements
            .native
            .retain(|_, receipt| {
                !receipt
                    .detached_archive_witness
                    .as_ref()
                    .is_some_and(|witness| witness.checked_source().append_settled())
            });
    }

    /// Includes only original shell receipts that still own settlement.
    pub(in crate::runtime::agent) fn pending_budget_shell_roots(
        &self,
    ) -> impl Iterator<Item = &RootKey> {
        self.agent
            .completion_settlements
            .native
            .values()
            .filter_map(|receipt| {
                receipt
                    .budget_root
                    .as_ref()
                    .filter(|root| receipt.budget_settlement_pending(root))
            })
    }

    /// Count issued and detached receipts together so a joined worker cannot
    /// free the capacity reserved for its still-unsettled result.
    pub(in crate::runtime::agent) fn native_budget_shell_receipt_count(
        &self,
        root: &RootKey,
    ) -> usize {
        self.agent
            .completion_settlements
            .native
            .values()
            .filter(|receipt| receipt.budget_settlement_pending(root))
            .count()
    }

    /// Positive evidence from a still-owned shell receipt. Neither absence
    /// nor publication acceptance attests physical retirement or archive ACK.
    pub(in crate::runtime::agent) fn native_budget_settlement_pending(
        &self,
        root: &RootKey,
    ) -> bool {
        self.agent
            .completion_settlements
            .native
            .values()
            .any(|receipt| receipt.budget_settlement_pending(root))
    }

    /// Checks original turn/CID/group/action/ordinal/marker ownership before
    /// accepting a new delivery; never relies on a public marker alone.
    pub(in crate::runtime::agent) fn issued_native_completion_is_current(
        &self,
        key: &NativeCompletionKey,
    ) -> bool {
        self.agent
            .completion_settlements
            .native
            .get(key)
            .is_some_and(|receipt| {
                receipt.phase == NativeCompletionPhase::Issued
                    && self
                        .external_completion_owner(&key.0, &key.1, &key.2)
                        .is_ok_and(|current| current == receipt.owner)
            })
    }

    /// Exact retained duplicates do not repeat projection, native phases or
    /// gates. An unlaunched hook's retained policy refusal stays local; other
    /// required errors still propagate from this receipt.
    pub(in crate::runtime::agent) fn native_completion_duplicate(
        &self,
        key: &NativeCompletionKey,
    ) -> Result<Option<bool>> {
        let Some(receipt) = self.agent.completion_settlements.native.get(key) else {
            return Ok(None);
        };
        if receipt.phase == NativeCompletionPhase::Issued {
            return Ok(None);
        }
        if receipt.phase == NativeCompletionPhase::HookStartPolicyRefused
            && receipt.hook_start_refused.is_some()
            && receipt.failure.is_some()
        {
            return Ok(Some(false));
        }
        if let Some(error) = &receipt.failure {
            return Err((**error).clone());
        }
        Ok(Some(false))
    }

    /// Owns actual raw payload before claim retirement. Projection identity
    /// failure retains private output here without adopting it as tool output.
    pub(in crate::runtime::agent) fn retain_native_completion(
        &mut self,
        outcome: RuntimeNativeShellOutcome,
    ) -> Result<NativeCompletionKey> {
        let key = (
            outcome.turn_id.clone(),
            outcome.action_id.clone(),
            outcome.marker.clone(),
        );
        let receipt = self
            .agent
            .completion_settlements
            .native
            .get_mut(&key)
            .ok_or_else(|| MezError::invalid_state("native outcome has no admitted receipt"))?;
        if receipt.phase != NativeCompletionPhase::Issued {
            return Err(MezError::invalid_state(
                "native outcome is already retained",
            ));
        }
        let identity_matches = receipt.matches_issued_outcome(&outcome);
        receipt.raw = Some(Box::new(outcome));
        receipt.phase = NativeCompletionPhase::OutcomeRetained;
        if identity_matches {
            receipt.expected_command = None;
        }
        if let Some(group) = self.agent.completion_settlements.groups.get_mut(&key.0) {
            group.observed.insert((key.1.clone(), key.2.clone()));
            group.source_changed();
        }
        if !identity_matches {
            let error =
                MezError::invalid_state("native outcome differs from the actor-issued phase");
            self.fail_native_completion(&key, &error);
            return Err(error);
        }
        Ok(key)
    }

    /// Borrows the retained phase, so fallible projection cannot consume it.
    pub(in crate::runtime::agent) fn retained_native_outcome(
        &self,
        key: &NativeCompletionKey,
    ) -> Result<&RuntimeNativeShellOutcome> {
        self.agent
            .completion_settlements
            .native
            .get(key)
            .and_then(|receipt| receipt.raw.as_deref())
            .ok_or_else(|| MezError::invalid_state("retained native outcome is unavailable"))
    }

    /// Reads the issuance domain even after canonical transfer drops raw output.
    pub(in crate::runtime::agent) fn native_completion_has_staged_budget_claim(
        &self,
        key: &NativeCompletionKey,
    ) -> Result<bool> {
        self.agent
            .completion_settlements
            .native
            .get(key)
            .map(|receipt| receipt.staged_budget_claim)
            .ok_or_else(|| MezError::invalid_state("native completion owner is unavailable"))
    }

    /// Records one native phase transfer. Keep raw evidence through the
    /// completed-hook decision; a refused hook cannot transfer it away.
    pub(in crate::runtime::agent) fn native_completion_phase(
        &mut self,
        key: &NativeCompletionKey,
        phase: NativeCompletionPhase,
    ) -> Result<()> {
        let receipt = self
            .agent
            .completion_settlements
            .native
            .get_mut(key)
            .ok_or_else(|| MezError::invalid_state("native completion owner is unavailable"))?;
        if let Some(error) = &receipt.failure {
            return Err((**error).clone());
        }
        receipt.phase = phase;
        if matches!(
            phase,
            NativeCompletionPhase::NextPhaseOwned
                | NativeCompletionPhase::HooksAccepted
                | NativeCompletionPhase::PublicationHeld
                | NativeCompletionPhase::PublicationAccepted
        ) {
            receipt.raw = None;
        }
        if let Some(group) = self.agent.completion_settlements.groups.get_mut(&key.0) {
            if phase == NativeCompletionPhase::ContextCommitted {
                group
                    .context_committed
                    .insert((key.1.clone(), key.2.clone()));
            }
            group.source_changed();
        }
        Ok(())
    }

    /// Checks actual immutable native RESULT acceptance or its install ack.
    pub(in crate::runtime::agent) fn native_result_publication_is_owned(
        &self,
        key: &NativeCompletionKey,
        action: &mez_agent::AgentAction,
        result: &ActionResult,
        text: &str,
        raw_diagnostic: bool,
    ) -> bool {
        let Some(receipt) = self.agent.completion_settlements.native.get(key) else {
            return false;
        };
        let owner = &receipt.owner;
        let source_key = (
            owner.pane_id.clone(),
            owner.turn_id.clone(),
            owner.conversation_id.clone(),
            owner.group.clone(),
            owner.ordinal,
        );
        self.presentation
            .agent_queued_provider_results
            .get(&source_key)
            .is_some_and(
                |(accepted_action, accepted_result, accepted_text, _, transaction, raw)| {
                    accepted_action == action
                        && accepted_result == result
                        && accepted_text == text
                        && transaction.as_deref() == Some(key.2.as_str())
                        && *raw == raw_diagnostic
                },
            )
            || self
                .presentation
                .agent_published_provider_results
                .contains(&(source_key, text.to_string()))
    }

    /// Retains optional paint diagnostics without changing next-phase authority
    /// or declaring a required completion failure.
    pub(in crate::runtime::agent) fn note_native_publication_error(
        &mut self,
        key: &NativeCompletionKey,
        result: Result<()>,
    ) {
        if let Err(error) = result
            && let Some(receipt) = self.agent.completion_settlements.native.get_mut(key)
        {
            receipt.publication_failure = Some(Box::new(error));
        }
    }

    /// Retains an exact, pre-append policy refusal without acknowledging hook
    /// execution or releasing the original native outcome.
    pub(in crate::runtime::agent) fn retain_native_hook_start_refusal(
        &mut self,
        key: &NativeCompletionKey,
        plan: crate::runtime::HookExecutionPlan,
        error: &MezError,
    ) -> Result<()> {
        let receipt = self
            .agent
            .completion_settlements
            .native
            .get_mut(key)
            .filter(|receipt| {
                receipt.phase == NativeCompletionPhase::HooksEntered
                    && receipt.raw.is_some()
                    && receipt.failure.is_none()
            })
            .ok_or_else(|| MezError::invalid_state("native hook refusal has no exact owner"))?;
        receipt.phase = NativeCompletionPhase::HookStartPolicyRefused;
        receipt.hook_start_refused = Some(Box::new(plan));
        self.fail_native_completion(key, error);
        Ok(())
    }

    /// Reads the original refused receipt without adopting or replaying it.
    #[cfg(test)]
    pub(crate) fn native_hook_start_refusal_for_tests(
        &self,
        outcome: &RuntimeNativeShellOutcome,
    ) -> Option<(
        &RuntimeNativeShellOutcome,
        &crate::runtime::HookExecutionPlan,
    )> {
        let key = (
            outcome.turn_id.clone(),
            outcome.action_id.clone(),
            outcome.marker.clone(),
        );
        let receipt = self.agent.completion_settlements.native.get(&key)?;
        if receipt.phase != NativeCompletionPhase::HookStartPolicyRefused {
            return None;
        }
        Some((
            receipt.raw.as_deref()?,
            receipt.hook_start_refused.as_deref()?,
        ))
    }

    /// Retains original typed failure and finite stage provenance without retry.
    pub(in crate::runtime::agent) fn fail_native_completion(
        &mut self,
        key: &NativeCompletionKey,
        error: &MezError,
    ) {
        let stage = if let Some(receipt) = self.agent.completion_settlements.native.get_mut(key) {
            receipt
                .failure
                .get_or_insert_with(|| Box::new(error.clone()));
            Some(receipt.phase.stage_name())
        } else {
            None
        };
        if let Some(stage) = stage {
            self.record_completion_required_failure(
                &key.0,
                stage,
                Some(&key.1),
                Some(&key.2),
                error,
            );
        }
    }

    /// Retires only an unused stale reservation, never a retained native result.
    pub(in crate::runtime::agent) fn discard_issued_native_completion(
        &mut self,
        key: &NativeCompletionKey,
    ) {
        if self
            .agent
            .completion_settlements
            .native
            .get(key)
            .is_some_and(|receipt| receipt.phase == NativeCompletionPhase::Issued)
        {
            self.agent.completion_settlements.native.remove(key);
            if let Some(group) = self.agent.completion_settlements.groups.get_mut(&key.0) {
                group.issued.remove(&(key.1.clone(), key.2.clone()));
            }
        }
    }

    /// Accepts only a concrete replacement dispatch or the existing exact
    /// human-pause/dependency barrier after a probe. A Running label alone never
    /// proves that an unowned next phase may be launched or fabricated terminal.
    pub(in crate::runtime::agent) fn accept_native_next_phase_owner(
        &mut self,
        key: &NativeCompletionKey,
    ) -> Result<()> {
        let dispatch_owned = self
            .agent
            .pending_native_shell_dispatches
            .get(&(key.0.clone(), key.1.clone()))
            .is_some_and(|dispatch| dispatch.marker != key.2);
        let paused = self.agent_turn_is_human_paused(&key.0);
        let waiting = self
            .agent_turn_ledger()
            .turn(&key.0)
            .is_some_and(|turn| turn.state == AgentTurnState::Blocked)
            && self
                .agent
                .agent_scheduler
                .waiting_turns()
                .any(|work| work.turn_id == key.0);
        if !dispatch_owned && !paused && !waiting {
            return Err(MezError::invalid_state(
                "native probe has no exact next-phase owner",
            ));
        }
        self.native_completion_phase(key, NativeCompletionPhase::NextPhaseOwned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The predecessor's append cannot settle this receipt. Only the delayed
    /// diagnostic's own checked inline append can release its original result.
    #[test]
    fn detached_shell_receipt_retires_after_delayed_inline_append() {
        use crate::storage::transcript::AgentTranscriptStore;
        use crate::test_support::runtime::RuntimeServiceFixture;

        let path = std::env::temp_dir().join(format!(
            "mez-shell-inline-{}",
            crate::storage::token_usage::new_token_usage_event_id()
        ));
        std::fs::create_dir(&path).unwrap();
        // No asynchronous producers are started by this reducer fixture.
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }
        let _cleanup = Cleanup(path.clone());
        let store = AgentTranscriptStore::new(path.join("transcripts"));
        let mut service = RuntimeServiceFixture::new().build();
        let turn = AgentTurnRecord {
            turn_id: "stopped-turn".into(),
            conversation_id: "original-conversation".into(),
            agent_id: "agent-1".into(),
            pane_id: "%9".into(),
            trigger: mez_agent::AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 1,
            deadline_at_unix_millis: 0,
            policy_profile: "default".into(),
            model_profile: "default".into(),
            parent_turn_id: None,
            state: mez_agent::AgentTurnState::Interrupted,
            cooperation_mode: None,
            initial_capability: None,
        };
        let read = service
            .capture_completion_transcript_read(store.clone(), &turn)
            .unwrap();
        let root = ("namespace".into(), "root".into());
        let key: NativeCompletionKey =
            (turn.turn_id.clone(), "action".into(), "late-attempt".into());
        let classification = mez_agent::ShellClassification::Bash;
        let command = "printf synthetic-receipt";
        let join = crate::runtime::RuntimeNativeShellJoinWitness::default();
        assert!(join.register_host());
        assert!(join.claim_handle());
        join.observe_joined(true);
        let mut outcome = RuntimeNativeShellOutcome {
            turn_id: key.0.clone(),
            action_id: key.1.clone(),
            marker: key.2.clone(),
            command: command.into(),
            started_at_unix_ms: 7,
            sandbox_capability: None,
            capability_probe_only: false,
            launch_counts: None,
            direct_workload_cleanup_verified: true,
            worker_retirement: RuntimeNativeWorkerRetirement::JoinedWithOutcome,
            budget_worker_join: None,
            result: Ok(mez_agent::ShellExecutionOutput::new(
                Some(0),
                "fixture result".into(),
                String::new(),
                false,
                false,
            )),
        };
        let mut earlier = outcome.clone();
        earlier.marker = "earlier-attempt".into();
        let prior = RuntimeSessionService::detached_native_bookkeeping_candidate(
            &turn,
            read.clone(),
            &earlier,
        )
        .unwrap();
        let prior = service
            .persistence
            .retain_completion_bookkeeping_candidate(prior)
            .unwrap();
        service.agent.completion_settlements.native.insert(
            key.clone(),
            Box::new(NativeCompletionReceipt {
                owner: ExternalCompletionOwner {
                    turn_id: key.0.clone(),
                    agent_id: turn.agent_id.clone(),
                    pane_id: turn.pane_id.clone(),
                    conversation_id: turn.conversation_id.clone(),
                    group: mez_agent::ContextExecutionGroupId::new("group").unwrap(),
                    action_id: key.1.clone(),
                    action_type: "shell_command".into(),
                    ordinal: 0,
                    attempt: key.2.clone(),
                },
                budget_root: Some(root.clone()),
                budget_worker_join: Some(join.clone()),
                detached_archive: Some(Box::new((turn.clone(), read))),
                detached_archive_witness: None,
                detached_budget_shell: true,
                shell_classification: classification,
                command_sha256: exact_command_sha256(classification.as_str(), command),
                expected_command: Some(command.into()),
                started_at_unix_ms: 7,
                probe_only: false,
                staged_budget_claim: true,
                phase: NativeCompletionPhase::Issued,
                raw: None,
                failure: None,
                hook_start_refused: None,
                publication_failure: None,
            }),
        );
        join.seal_delivery(&mut outcome);
        service.retain_detached_budget_shell_result(&key, outcome);
        let receipt = &service.agent.completion_settlements.native[&key];
        assert!(receipt.raw.is_some());
        let witness = receipt.detached_archive_witness.clone().unwrap();
        assert!(!witness.checked_source().append_settled());

        service
            .complete_completion_candidate_inline(prior.witness().generation())
            .unwrap();
        assert!(prior.witness().checked_source().append_settled());
        assert!(
            service.agent.completion_settlements.native[&key]
                .raw
                .is_some()
        );
        assert!(!witness.checked_source().append_settled());
        assert_eq!(store.inspect(&turn.conversation_id).unwrap().len(), 1);

        service
            .complete_completion_candidate_inline(witness.generation())
            .unwrap();
        assert!(witness.checked_source().append_settled());
        assert_eq!(store.inspect(&turn.conversation_id).unwrap().len(), 2);
        assert!(
            !service
                .agent
                .completion_settlements
                .native
                .contains_key(&key)
        );
        assert_eq!(service.native_budget_shell_receipt_count(&root), 0);
    }

    /// Model distinct stopped turns after live delivery has been revoked.
    /// Confirmed unstarted phases must not build an uncharged receipt history.
    #[test]
    fn detached_unstarted_native_receipts_are_reclaimed() {
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        let root = ("namespace".into(), "root".into());
        let classification = mez_agent::ShellClassification::Bash;
        let command = "printf synthetic-receipt";
        for generation in 0..65 {
            let turn_id = format!("stopped-{generation}");
            let key = (turn_id.clone(), "action".to_owned(), "marker".to_owned());
            let join = crate::runtime::RuntimeNativeShellJoinWitness::default();
            assert!(join.register_host());
            assert!(join.observe_never_started());
            service.agent.completion_settlements.native.insert(
                key.clone(),
                Box::new(NativeCompletionReceipt {
                    owner: ExternalCompletionOwner {
                        turn_id: turn_id.clone(),
                        agent_id: "agent".into(),
                        pane_id: "pane".into(),
                        conversation_id: "conversation".into(),
                        group: mez_agent::ContextExecutionGroupId::new("group").unwrap(),
                        action_id: key.1.clone(),
                        action_type: "shell_command".into(),
                        ordinal: 0,
                        attempt: key.2.clone(),
                    },
                    budget_root: Some(root.clone()),
                    budget_worker_join: Some(join.clone()),
                    detached_archive: None,
                    detached_archive_witness: None,
                    detached_budget_shell: true,
                    shell_classification: classification,
                    command_sha256: exact_command_sha256(classification.as_str(), command),
                    expected_command: Some(command.into()),
                    started_at_unix_ms: 7,
                    probe_only: false,
                    staged_budget_claim: true,
                    phase: NativeCompletionPhase::Issued,
                    raw: None,
                    failure: None,
                    hook_start_refused: None,
                    publication_failure: None,
                }),
            );
            assert_eq!(service.native_budget_shell_receipt_count(&root), 1);
            let mut outcome = RuntimeNativeShellOutcome {
                turn_id,
                action_id: key.1,
                marker: key.2,
                command: command.into(),
                started_at_unix_ms: 7,
                sandbox_capability: None,
                capability_probe_only: false,
                launch_counts: None,
                direct_workload_cleanup_verified: false,
                worker_retirement: RuntimeNativeWorkerRetirement::NotStarted,
                budget_worker_join: None,
                result: Err(crate::runtime::RuntimeNativeShellFailure {
                    kind: "invalid_state".into(),
                    message: "synthetic unstarted retirement".into(),
                    lifecycle: None,
                }),
            };
            join.seal_delivery(&mut outcome);
            assert!(
                !service
                    .complete_native_shell_action(outcome.clone())
                    .unwrap()
            );
            assert!(service.agent.completion_settlements.native.is_empty());
            assert!(!service.complete_native_shell_action(outcome).unwrap());
            assert!(service.agent.completion_settlements.native.is_empty());
        }
    }

    /// Synthetic phase identity checks must use the retained admitted grammar,
    /// not default to Bash or trust a live pane. This tests receipt comparison
    /// only: no native command, sandbox probe, provider or hook is executed.
    /// Command, exact original bytes, timestamp and probe phase remain fences.
    #[test]
    fn native_receipt_matches_only_original_classification_and_phase() {
        for classification in [
            mez_agent::ShellClassification::Bash,
            mez_agent::ShellClassification::Zsh,
            mez_agent::ShellClassification::Fish,
            mez_agent::ShellClassification::PosixSh,
        ] {
            let command = "printf synthetic-receipt";
            let mut receipt = NativeCompletionReceipt {
                owner: ExternalCompletionOwner {
                    turn_id: "turn".into(),
                    agent_id: "agent".into(),
                    pane_id: "pane".into(),
                    conversation_id: "conversation".into(),
                    group: mez_agent::ContextExecutionGroupId::new("group").unwrap(),
                    action_id: "action".into(),
                    action_type: "shell_command".into(),
                    ordinal: 0,
                    attempt: "marker".into(),
                },
                budget_root: None,
                shell_classification: classification,
                command_sha256: exact_command_sha256(classification.as_str(), command),
                expected_command: Some(command.into()),
                started_at_unix_ms: 7,
                probe_only: false,
                staged_budget_claim: false,
                budget_worker_join: None,
                detached_archive: None,
                detached_archive_witness: None,
                detached_budget_shell: false,
                phase: NativeCompletionPhase::Issued,
                raw: None,
                failure: None,
                hook_start_refused: None,
                publication_failure: None,
            };
            let mut outcome = RuntimeNativeShellOutcome {
                turn_id: "turn".into(),
                action_id: "action".into(),
                marker: "marker".into(),
                command: command.into(),
                started_at_unix_ms: 7,
                sandbox_capability: None,
                capability_probe_only: false,
                launch_counts: None,
                direct_workload_cleanup_verified: false,
                worker_retirement: crate::runtime::RuntimeNativeWorkerRetirement::Unobserved,
                budget_worker_join: None,
                result: Ok(mez_agent::ShellExecutionOutput::new(
                    Some(0),
                    String::new(),
                    String::new(),
                    false,
                    false,
                )),
            };
            assert!(receipt.matches_issued_outcome(&outcome));
            receipt.shell_classification = if classification == mez_agent::ShellClassification::Bash
            {
                mez_agent::ShellClassification::Zsh
            } else {
                mez_agent::ShellClassification::Bash
            };
            assert!(!receipt.matches_issued_outcome(&outcome));
            receipt.shell_classification = classification;
            outcome.command.push('x');
            assert!(!receipt.matches_issued_outcome(&outcome));
            outcome.command = command.into();
            outcome.started_at_unix_ms += 1;
            assert!(!receipt.matches_issued_outcome(&outcome));
            outcome.started_at_unix_ms = 7;
            outcome.capability_probe_only = true;
            assert!(!receipt.matches_issued_outcome(&outcome));
            outcome.capability_probe_only = false;
            receipt.expected_command = Some("other original bytes".into());
            assert!(!receipt.matches_issued_outcome(&outcome));

            // A completed probe remains in history for duplicate fencing; it
            // must not take a slot from its own subsequent workload phase.
            let root = ("namespace".into(), "root".into());
            receipt.budget_root = Some(root.clone());
            receipt.probe_only = true;
            assert!(receipt.budget_settlement_pending(&root));
            receipt.phase = NativeCompletionPhase::NextPhaseOwned;
            assert!(!receipt.budget_settlement_pending(&root));
            receipt.raw = Some(Box::new(outcome));
            assert!(receipt.budget_settlement_pending(&root));

            // Host-generated retirement diagnostics are not executor output.
            // Only a proven unstarted slot releases the settlement charge.
            for (retirement, phase, pending) in [
                (
                    RuntimeNativeWorkerRetirement::NotStarted,
                    NativeCompletionPhase::DetachedNotStarted,
                    false,
                ),
                (
                    RuntimeNativeWorkerRetirement::JoinedWithoutOutcome,
                    NativeCompletionPhase::DetachedJoinedWithoutOutcome,
                    true,
                ),
                (
                    RuntimeNativeWorkerRetirement::JoinedWithOutcome,
                    NativeCompletionPhase::OutcomeRetained,
                    true,
                ),
            ] {
                let join = crate::runtime::RuntimeNativeShellJoinWitness::default();
                assert!(join.register_host());
                if retirement == RuntimeNativeWorkerRetirement::NotStarted {
                    assert!(join.observe_never_started());
                } else {
                    assert!(join.claim_handle());
                    join.observe_joined(
                        retirement == RuntimeNativeWorkerRetirement::JoinedWithOutcome,
                    );
                }
                let mut delivery = (**receipt.raw.as_ref().unwrap()).clone();
                delivery.capability_probe_only = true;
                delivery.worker_retirement = retirement;
                delivery.result = Err(crate::runtime::RuntimeNativeShellFailure {
                    kind: "invalid_state".into(),
                    message: "synthetic failure".into(),
                    lifecycle: None,
                });
                join.seal_delivery(&mut delivery);
                let template = receipt.raw.take();
                receipt.budget_worker_join = Some(join);
                receipt.expected_command = Some(command.into());
                receipt.phase = NativeCompletionPhase::Issued;
                receipt.accept_detached_delivery(delivery.clone());
                receipt.accept_detached_delivery(delivery);
                assert_eq!(receipt.phase, phase);
                assert_eq!(receipt.budget_settlement_pending(&root), pending);
                assert_eq!(
                    receipt.raw.is_some(),
                    phase == NativeCompletionPhase::OutcomeRetained
                );
                receipt.raw = template;
            }
        }
    }
}
