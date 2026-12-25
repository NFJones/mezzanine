//! Actor-owned filesystem attempt admission and immutable result custody.
//!
//! Original canonical group/action ownership is captured before dispatch and
//! retained independently of later presentation. Opaque allocation-bound handles
//! claim work once; cancellation fences future work without discarding a known
//! result. Scope snapshots are deliberately not atomic commit leases. The
//! asynchronous producer, commit-lease and settlement bridge retain these owners
//! from actual native selection through the original checked storage handoff.

pub(crate) mod authority;
mod authorization;
mod progress;
mod selection;
pub(in crate::runtime::agent) use selection::Selection;
mod state;
pub(super) use state::NativeFilesystemActions;
use state::NativeFilesystemOwner;
pub(crate) use state::NativeFilesystemWork;
pub(crate) use state::{
    NativeFilesystemAttempt, NativeFilesystemRegisteredSource, RuntimeNativeFilesystemDispatch,
};

use std::sync::Arc;
use std::time::{Duration, Instant};

use mez_agent::native_action::{NativeCommitIdentity, NativePatchOperation};
use mez_agent::permissions::{PathScopes, RuleDecision};
use mez_agent::{
    AgentAction, AgentActionPayload, AgentTurnExecution, AgentTurnRecord, AgentTurnState,
};

use crate::error::{MezError, Result};
use crate::runtime::RuntimeSessionService;
use crate::runtime::processes::native_patch::worker::NativePatchWorkerOutcome;

impl RuntimeSessionService {
    /// Queues an exact canonical native patch slot without lowering shell code.
    /// This captures ownership only; claiming and current scopes are separate,
    /// and no producer or mutation is started by registering this record.
    #[cfg(test)]
    pub(crate) fn queue_native_filesystem_action(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        execution: &AgentTurnExecution,
    ) -> Result<NativeFilesystemAttempt> {
        self.queue_native_filesystem_action_with_deadline(turn, action, execution, None)
    }

    /// Admits a deferred original selection without renewing its action budget.
    fn queue_native_filesystem_action_with_deadline(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        execution: &AgentTurnExecution,
        original_deadline: Option<Instant>,
    ) -> Result<NativeFilesystemAttempt> {
        self.ensure_completion_admission_open()?;
        if self.agent_turn_is_human_paused(&turn.turn_id) || !self.native_filesystem_turn_live(turn)
        {
            return Err(MezError::conflict(
                "native filesystem turn is not claimable",
            ));
        }
        let AgentActionPayload::ApplyPatch { patch, strip } = &action.payload else {
            return Err(MezError::invalid_args(
                "native filesystem execution requires apply_patch",
            ));
        };
        let operation = NativePatchOperation::parse(patch, *strip)?;
        // The unconfined capability is cwd-local, not a sandbox write grant.
        // Check both endpoints of moves before registering any producer.
        if !crate::runtime::config::sandbox_applies_to_policy(
            &self.sandbox_config_for_pane(&turn.pane_id),
            &self.permission_policy_for_turn(turn),
        ) && operation.effects.iter().any(|effect| {
            use mez_agent::native_action::PatchEffect;
            let absolute = |path: &str| std::path::Path::new(path).is_absolute();
            match effect {
                PatchEffect::Create(path)
                | PatchEffect::Update(path)
                | PatchEffect::Delete(path) => absolute(path),
                PatchEffect::Move {
                    source,
                    destination,
                } => absolute(source) || absolute(destination),
            }
        }) {
            return Err(MezError::forbidden(
                "unconfined native patch requires cwd-relative paths",
            ));
        }
        let owner = self.native_filesystem_slot(turn, action, execution)?;
        let source = self.capture_native_filesystem_context(turn)?;
        let deadline = if turn.deadline_at_unix_millis == 0 {
            None
        } else {
            let remaining = turn
                .deadline_at_unix_millis
                .saturating_sub(crate::runtime::current_unix_millis());
            if remaining == 0 {
                return Err(MezError::conflict(
                    "native filesystem turn deadline expired",
                ));
            }
            Some(
                Instant::now()
                    .checked_add(Duration::from_millis(remaining.min(30_000)))
                    .ok_or_else(|| {
                        MezError::invalid_state("native filesystem turn deadline overflow")
                    })?,
            )
        };
        let deadline = match (deadline, original_deadline) {
            (Some(turn), Some(original)) => Some(turn.min(original)),
            (turn, original) => turn.or(original),
        };
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(MezError::conflict(
                "native filesystem original deadline expired",
            ));
        }
        self.retain_provider_presentation_order(&turn.pane_id, execution)?;
        self.reserve_completion_group(&turn.turn_id, &owner.group)?;
        let (attempt, work) = self.agent.native_filesystem_actions.queue(
            owner,
            source,
            operation,
            self.session.config_generation,
            deadline,
        )?;
        if let Err(error) = self.reserve_filesystem_completion(&attempt, work) {
            let _ = self.agent.native_filesystem_actions.take_unissued(&attempt);
            return Err(error);
        }
        Ok(attempt)
    }

    /// Freezes the original slot from the actor's canonical group map. Supplied
    /// action data must equal its unique authored occurrence and running result.
    fn native_filesystem_slot(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        execution: &AgentTurnExecution,
    ) -> Result<NativeFilesystemOwner> {
        if execution.request.turn_id != turn.turn_id || execution.request.agent_id != turn.agent_id
        {
            return Err(MezError::invalid_state(
                "native filesystem execution attribution changed",
            ));
        }
        let batch =
            execution.response.action_batch.as_ref().ok_or_else(|| {
                MezError::invalid_state("native filesystem action batch unavailable")
            })?;
        let matches = batch
            .actions
            .iter()
            .enumerate()
            .filter(|(_, candidate)| candidate.id == action.id)
            .collect::<Vec<_>>();
        let [(ordinal, original)] = matches.as_slice() else {
            return Err(MezError::invalid_state(
                "native filesystem action occurrence is not unique",
            ));
        };
        if *original != action {
            return Err(MezError::conflict(
                "native filesystem authored action changed",
            ));
        }
        let results = execution
            .action_results
            .iter()
            .filter(|result| result.action_id == action.id)
            .collect::<Vec<_>>();
        let [result] = results.as_slice() else {
            return Err(MezError::invalid_state(
                "native filesystem result slot is not unique",
            ));
        };
        if result.status != mez_agent::ActionStatus::Running
            || result.turn_id != turn.turn_id
            || result.agent_id != turn.agent_id
            || result.action_type != action.action_type()
        {
            return Err(MezError::conflict(
                "native filesystem canonical result is not pending",
            ));
        }
        let group = super::provider_execution::provider_log_execution_group_id(execution)?;
        if self
            .agent
            .agent_execution_groups_by_turn
            .get(&turn.turn_id)
            .and_then(|groups| groups.get(&action.id))
            != Some(&group)
        {
            return Err(MezError::conflict(
                "native filesystem canonical group binding changed",
            ));
        }
        Ok(NativeFilesystemOwner {
            turn: turn.clone(),
            action: action.clone(),
            group,
            ordinal: *ordinal,
            permission: result.permission_evaluation.clone(),
            sandbox_intent: self.sandbox_config_for_pane(&turn.pane_id).as_str(),
            approval: self
                .agent
                .native_filesystem_actions
                .approvals
                .get(&(turn.turn_id.clone(), action.id.clone()))
                .cloned(),
            auto_allowed: result
                .structured_content_json
                .as_deref()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                .is_some_and(|metadata| metadata["approval"]["state"] == "auto_allowed"),
        })
    }

    /// Checks original logical turn liveness without using a current pane label
    /// as authority. Joined waiting parents retain their accepted logical turn.
    fn native_filesystem_turn_live(&self, owner: &AgentTurnRecord) -> bool {
        !self.subagent_descendant_is_fenced(&owner.agent_id)
            && self.agent_turn_ledger().turns().iter().any(|turn| {
                turn.turn_id == owner.turn_id
                    && turn.agent_id == owner.agent_id
                    && turn.pane_id == owner.pane_id
                    && turn.conversation_id == owner.conversation_id
                    && (turn.state == AgentTurnState::Running
                        || (turn.state == AgentTurnState::Blocked
                            && self
                                .agent
                                .agent_scheduler
                                .waiting_turns()
                                .any(|work| work.turn_id == owner.turn_id)))
            })
    }

    /// Claims queued work exactly once after current canonical/source/policy
    /// validation. A refusal retains positive unissued ownership for settlement.
    /// No commit permission or native producer-join evidence is returned here.
    pub(crate) fn claim_native_filesystem_action(
        &mut self,
        attempt: &NativeFilesystemAttempt,
    ) -> Result<Option<RuntimeNativeFilesystemDispatch>> {
        self.claim_native_filesystem_action_inner(attempt, None)
    }

    /// Reduces only the original test attempt's registry deadline.
    #[cfg(test)]
    pub(crate) fn expire_native_filesystem_deadline_for_tests(
        &mut self,
        attempt: &NativeFilesystemAttempt,
    ) {
        self.agent
            .native_filesystem_actions
            .expire_for_tests(attempt);
    }

    /// Captures only a genuine queued source and enrolls its original producer.
    /// Numeric snapshots do not forbid a fresh writer-ordered reconsideration.
    pub(in crate::runtime::agent) fn prepare_budget_filesystem_source(
        &mut self,
        producer: &crate::runtime::native_filesystem::NativeFilesystemProducer,
    ) -> Result<Option<Arc<NativeFilesystemWork>>> {
        self.ensure_completion_admission_open()?;
        let Some(work) = self
            .agent
            .native_filesystem_actions
            .queued(producer.attempt())
        else {
            return Ok(None);
        };
        if !self.native_filesystem_turn_live(&work.owner.turn)
            || self.agent_provider_failure_is_refused(&work.owner.turn.turn_id)
            || self.agent_turn_is_human_paused(&work.owner.turn.turn_id)
            || self
                .agent
                .pending_agent_provider_persistence
                .contains(&work.owner.turn.turn_id)
        {
            return Ok(None);
        }
        self.agent
            .native_filesystem_actions
            .register_producer(producer.attempt(), producer.clone())?;
        // Budget inhibition cannot renew an expired original patch deadline or
        // turn its cancellation into an indefinitely retryable numeric hold.
        if let Err(error) = self
            .agent
            .native_filesystem_actions
            .registered_source(producer.attempt())
        {
            self.agent
                .native_filesystem_actions
                .reject_queued(producer.attempt(), error.clone());
            return Err(error);
        }
        Ok(Some(work))
    }

    pub(in crate::runtime::agent) fn claim_native_filesystem_action_with_budget(
        &mut self,
        attempt: &NativeFilesystemAttempt,
        offer: &std::sync::Weak<NativeFilesystemWork>,
        budget: &crate::runtime::RuntimeBudgetEffectClaim,
        budget_root: super::token_budget::activity::RootKey,
    ) -> Result<Option<RuntimeNativeFilesystemDispatch>> {
        let Some(work) = self.agent.native_filesystem_actions.queued(attempt) else {
            return Ok(None);
        };
        if !std::sync::Weak::ptr_eq(offer, &Arc::downgrade(&work))
            || &work.budget_claim != budget
            || !budget.transferred()
        {
            return Ok(None);
        }
        self.claim_native_filesystem_action_inner(attempt, Some(budget_root))
    }

    fn claim_native_filesystem_action_inner(
        &mut self,
        attempt: &NativeFilesystemAttempt,
        budget: Option<super::token_budget::activity::RootKey>,
    ) -> Result<Option<RuntimeNativeFilesystemDispatch>> {
        self.ensure_completion_admission_open()?;
        let Some(work) = self.agent.native_filesystem_actions.queued(attempt) else {
            return Ok(None);
        };
        if self.runtime_budget_assembly_enabled() && budget.is_none() {
            return Ok(None);
        }
        if self.agent_provider_failure_is_refused(&work.owner.turn.turn_id)
            || self.agent_turn_is_human_paused(&work.owner.turn.turn_id)
            || if budget.is_some() {
                self.budget_activity_operationally_inhibits_turn(&work.owner.turn.turn_id)
            } else {
                self.budget_activity_inhibits_turn(&work.owner.turn.turn_id)
            }
            || self
                .agent
                .pending_agent_provider_persistence
                .contains(&work.owner.turn.turn_id)
        {
            return Ok(None);
        }
        let result = (|| {
            if !self.native_filesystem_turn_live(&work.owner.turn) {
                return Err(MezError::conflict(
                    "native filesystem original turn retired before claim",
                ));
            }
            // A different current response is presentation, not a replacement
            // of this registered original slot. Validate edits to the same
            // canonical group without rebasing an older accepted group.
            if let Some(execution) = self.agent_turn_executions().get(&work.owner.turn.turn_id) {
                let current_group =
                    super::provider_execution::provider_log_execution_group_id(execution)?;
                if current_group == work.owner.group {
                    let current = self.native_filesystem_slot(
                        &work.owner.turn,
                        &work.owner.action,
                        execution,
                    )?;
                    if current.ordinal != work.owner.ordinal {
                        return Err(MezError::conflict(
                            "native filesystem original occurrence changed before claim",
                        ));
                    }
                } else if execution
                    .response
                    .action_batch
                    .as_ref()
                    .is_some_and(|batch| {
                        batch.actions.iter().any(|action| {
                            self.agent
                                .agent_execution_groups_by_turn
                                .get(&work.owner.turn.turn_id)
                                .and_then(|groups| groups.get(&action.id))
                                != Some(&current_group)
                        })
                    })
                {
                    return Err(MezError::conflict(
                        "native filesystem replacement projection is not canonically registered",
                    ));
                }
            }
            let registered = self
                .agent
                .native_filesystem_actions
                .registered_source(attempt)?;
            let scopes = self
                .native_filesystem_scopes_for_registered_owner(&registered)?
                .ok_or_else(|| {
                    MezError::forbidden("native filesystem source has no path authority")
                })?;
            self.check_native_filesystem_policy(&work, &scopes)?;
            self.validate_native_filesystem_audit_source(attempt)?;
            // Only semantic metadata is offered to configured guards. No
            // generated command, shell adapter, or process continuation exists.
            let payload = serde_json::json!({
                "turn_id": work.owner.turn.turn_id,
                "agent_id": work.owner.turn.agent_id,
                "pane_id": work.owner.turn.pane_id,
                "action_id": work.owner.action.id,
                "action_type": work.owner.action.action_type(),
                "semantic_action_type": work.owner.action.action_type(),
                "execution_target": "native_runtime",
                "policy_descriptor": work.identity.operation.policy_descriptor(),
            })
            .to_string();
            if let Some(block) = self.admit_native_filesystem_hooks(&payload)? {
                return Err(MezError::forbidden(format!(
                    "native filesystem admission blocked by hook `{}`: {}",
                    block.hook_id, block.message,
                )));
            }
            let dispatch = self
                .agent
                .native_filesystem_actions
                .claim(attempt, scopes)?;
            if let Some(dispatch) = &dispatch
                && let Err(error) =
                    self.filesystem_completion_issued(attempt, &dispatch.work, budget)
            {
                // Dispatch is still local: no producer could have started.
                // Retain that positive evidence before reporting an invariant
                // failure instead of orphaning an issued-but-undelivered slot.
                let raw = Arc::new(NativePatchWorkerOutcome {
                    result: mez_agent::native_action::NativePatchOutcome {
                        identity: dispatch.work.identity.clone(),
                        phase: mez_agent::native_action::NativePatchPhase::Settle,
                        certainty: mez_agent::native_action::NativeEffectCertainty::Unexecuted,
                        confirmed_effects: Vec::new(),
                        diagnostic: Some("Native filesystem claim could not register completion; no producer started.".into()),
                    }, receipts: Vec::new(), completed_operations: Vec::new(),
                });
                let _ = self.retain_native_filesystem_outcome(attempt, raw);
                self.fail_filesystem_completion(attempt, &error);
                self.record_completion_required_failure(
                    &dispatch.work.owner.turn.turn_id,
                    "filesystem_claim_registration",
                    None,
                    None,
                    &error,
                );
                return Err(error);
            }
            Ok(dispatch)
        })();
        if let Err(error) = &result {
            self.agent
                .native_filesystem_actions
                .reject_queued(attempt, error.clone());
        }
        result
    }

    /// Rechecks the non-executable fixed classifier and immutable approval
    /// evidence. Descriptor analysis selects no shell executable or environment;
    /// concrete path authority remains independently enforced by capabilities.
    fn check_native_filesystem_policy(
        &self,
        work: &NativeFilesystemWork,
        scopes: &PathScopes,
    ) -> Result<()> {
        let policy = self.permission_policy_for_turn(&work.owner.turn);
        let filter_paths = crate::runtime::config::sandbox_applies_to_policy(
            &self.sandbox_config_for_pane(&work.owner.turn.pane_id),
            &policy,
        );
        let current = policy.evaluate_shell_command_structured_with_approvals_scoped(
            work.identity.operation.policy_descriptor(),
            self.session_approvals(),
            filter_paths.then_some(scopes),
        );
        match current.decision {
            RuleDecision::Forbid => Err(MezError::forbidden(
                "native filesystem action forbidden by current policy",
            )),
            RuleDecision::Prompt
                if !(work
                    .owner
                    .approval
                    .as_ref()
                    .is_some_and(|approval| approval.is_current(self, work))
                    || (policy.approval_policy == mez_agent::ApprovalPolicy::AutoAllow
                        && work.owner.auto_allowed)) =>
            {
                Err(MezError::conflict(
                    "native filesystem action requires fresh exact approval",
                ))
            }
            RuleDecision::Allow | RuleDecision::Prompt => Ok(()),
        }
    }

    /// Reads current scopes for one issued attempt, clipped to its initial
    /// ceiling. Original registration survives presentation changes; this
    /// snapshot is still not an atomic actor commit lease or durability proof.
    pub(crate) fn native_filesystem_scope_snapshot(
        &mut self,
        attempt: &NativeFilesystemAttempt,
        identity: &NativeCommitIdentity,
    ) -> Result<PathScopes> {
        let result = (|| {
            let (work, ceiling) = self.agent.native_filesystem_actions.issued(attempt)?;
            if &work.identity != identity
                || !self.native_filesystem_turn_live(&work.owner.turn)
                || self.agent_turn_is_human_paused(&work.owner.turn.turn_id)
            {
                return Err(MezError::conflict("native filesystem issued owner changed"));
            }
            let registered = self
                .agent
                .native_filesystem_actions
                .registered_source(attempt)?;
            let current = self
                .native_filesystem_scopes_for_registered_owner(&registered)?
                .ok_or_else(|| {
                    MezError::forbidden("native filesystem current authority unavailable")
                })?;
            self.check_native_filesystem_policy(&work, &current)?;
            ceiling
                .intersection(&current)
                .map_err(|error| MezError::forbidden(error.message()))
        })();
        if result.is_err() {
            self.agent.native_filesystem_actions.cancel_attempt(attempt);
        }
        result
    }

    /// Reports retained original filesystem progress without claiming worker
    /// termination, source acceptance or permission to redispatch the action.
    pub(crate) fn native_filesystem_turn_has_owner(&self, turn: &str) -> bool {
        self.agent.native_filesystem_actions.owns_turn(turn)
    }

    /// Lists only original unregistered provider-lane sources, never issued work.
    pub(crate) fn pending_native_filesystem_actions(
        &self,
    ) -> Vec<crate::runtime::RuntimeNativeFilesystemOffer> {
        self.agent
            .native_filesystem_actions
            .pending()
            .into_iter()
            .map(crate::runtime::RuntimeNativeFilesystemOffer::new)
            .collect()
    }

    /// Supplies original registry custody to the sole replacement provider driver.
    /// Registered producers retain actual handles; unregistered tokens remain
    /// metadata only and still require fresh ordinary actor claim admission.
    pub(crate) fn recoverable_native_filesystem_actions(
        &self,
    ) -> Vec<(
        crate::runtime::RuntimeNativeFilesystemOffer,
        Option<crate::runtime::native_filesystem::NativeFilesystemProducer>,
    )> {
        self.agent
            .native_filesystem_actions
            .recoverable()
            .into_iter()
            .map(|(attempt, producer)| {
                (
                    crate::runtime::RuntimeNativeFilesystemOffer::new(attempt),
                    producer,
                )
            })
            .collect()
    }

    /// Registers shared producer custody before issuance and installs dispatch
    /// there synchronously. A lost reply cannot lose the actual claimed work.
    pub(crate) fn claim_native_filesystem_producer(
        &mut self,
        producer: &crate::runtime::processes::native_filesystem_producer::NativeFilesystemProducer,
    ) -> Result<bool> {
        producer.claim_with(|attempt| {
            self.agent
                .native_filesystem_actions
                .register_producer(attempt, producer.clone())?;
            self.claim_native_filesystem_action(attempt)
        })
    }

    /// Recovers the actual retained producer allocation after a delivery failure.
    pub(crate) fn retained_native_filesystem_producer(
        &self,
        attempt: &NativeFilesystemAttempt,
    ) -> Option<crate::runtime::processes::native_filesystem_producer::NativeFilesystemProducer>
    {
        self.agent.native_filesystem_actions.producer(attempt)
    }

    /// Authorizes a typed preparation boundary only for authored touched paths.
    /// Scopes remain preparation authority; publication needs an exact lease.
    pub(crate) fn native_filesystem_preparation_scopes(
        &mut self,
        attempt: &NativeFilesystemAttempt,
        identity: &NativeCommitIdentity,
        phase: mez_agent::native_action::NativePatchPhase,
        path: &str,
    ) -> Result<PathScopes> {
        if path.len() > 4096
            || !matches!(
                phase,
                mez_agent::native_action::NativePatchPhase::Snapshot
                    | mez_agent::native_action::NativePatchPhase::Stage
                    | mez_agent::native_action::NativePatchPhase::Commit
            )
            || !identity.operation.patch.touched_paths().contains(path)
        {
            return Err(MezError::forbidden(
                "native filesystem preparation exceeds accepted patch paths",
            ));
        }
        self.native_filesystem_scope_snapshot(attempt, identity)
    }

    /// Atomically admits one endpoint in the serialized actor after fresh
    /// permission/source validation. Issuance already owns the in-flight writer
    /// guard; cancellation must retain its actual completion rather than claim
    /// stopped effects. This does not certify publication or worker join.
    pub(crate) fn authorize_native_filesystem_commit(
        &mut self,
        attempt: &NativeFilesystemAttempt,
        identity: &NativeCommitIdentity,
        proposal: &crate::runtime::processes::native_patch::lease::NativePatchCommitProposal,
    ) -> Result<crate::runtime::processes::native_patch::lease::NativePatchCommitLease> {
        self.ensure_completion_admission_open()?;
        let scopes = self.native_filesystem_scope_snapshot(attempt, identity)?;
        self.validate_native_filesystem_audit_source(attempt)?;
        self.agent
            .native_filesystem_actions
            .issue_commit(attempt, proposal, scopes)
    }

    /// Validates genuine retained registration without using a presentation CID
    /// as authority. Scope helpers cannot construct or refresh this evidence.
    pub(crate) fn native_filesystem_registered_source_is_current(
        &self,
        source: &NativeFilesystemRegisteredSource,
    ) -> bool {
        self.agent
            .native_filesystem_actions
            .registered_source_current(source)
            && self.native_filesystem_turn_live(source.turn())
            && !self.agent_turn_is_human_paused(&source.turn().turn_id)
    }

    /// Retains actual immutable worker evidence under its original actor owner.
    /// Late known effects survive cancellation and current presentation changes;
    /// this receipt still requires canonical/durable settlement and actual join.
    pub(crate) fn retain_native_filesystem_outcome(
        &mut self,
        attempt: &NativeFilesystemAttempt,
        outcome: Arc<NativePatchWorkerOutcome>,
    ) -> Result<bool> {
        let result = self
            .agent
            .native_filesystem_actions
            .retain(attempt, Arc::clone(&outcome));
        if self
            .agent
            .native_filesystem_actions
            .retained(attempt)
            .is_some()
        {
            let observed = self.filesystem_completion_retained(attempt, outcome);
            if let Err(error) = &result {
                self.fail_filesystem_completion(attempt, error);
            } else if let Err(error) = observed {
                self.fail_filesystem_completion(attempt, &error);
                return Err(error);
            }
        }
        result
    }

    /// Reads original retained evidence without replay or mutable access.
    pub(crate) fn retained_native_filesystem_outcome(
        &self,
        attempt: &NativeFilesystemAttempt,
    ) -> Option<Arc<NativePatchWorkerOutcome>> {
        self.agent.native_filesystem_actions.retained(attempt)
    }

    /// Reports an exact preparation/validation failure without consuming effects.
    pub(crate) fn native_filesystem_attempt_failure(
        &self,
        attempt: &NativeFilesystemAttempt,
    ) -> Option<&MezError> {
        self.agent.native_filesystem_actions.failure(attempt)
    }

    /// Transfers only an unissued original owner for canonical refusal handling.
    /// An issued worker can never be retired from cancellation flags alone.
    pub(crate) fn take_unissued_native_filesystem_owner(
        &mut self,
        attempt: &NativeFilesystemAttempt,
    ) -> Result<Arc<NativeFilesystemWork>> {
        let reservation = self.prepare_unissued_filesystem_completion(attempt)?;
        let work = self
            .agent
            .native_filesystem_actions
            .take_unissued(attempt)?;
        self.discard_prepared_filesystem_completion(reservation);
        Ok(work)
    }
}
