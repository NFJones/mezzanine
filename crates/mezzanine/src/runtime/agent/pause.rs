//! Actor-owned human dispatch inhibition, distinct from interruption and waits.
//!
//! Issued work remains owned until settlement. Only explicit attached-primary
//! resume removes this gate; mail and approval/dependency changes cannot do so.
//! Runtime-only state is not a promise of durable process suspension.

use super::{
    ActionResult, ActionStatus, AgentTurnExecution, AgentTurnRecord, AgentTurnState, MezError,
    Result, RuntimeSessionService,
};
use crate::runtime::control::agent_lifecycle::RuntimeAgentLifecycleTarget;
use mez_core::ids::ClientId;

/// Exact pause owner and independently fenced user operation generation.
#[derive(Debug, Clone)]
pub(super) struct HumanPause {
    target: RuntimeAgentLifecycleTarget,
    generation: u64,
}

impl HumanPause {
    /// Returns the exact retained task owner for terminal cleanup.
    pub(super) fn turn_id(&self) -> Option<&str> {
        self.target.turn_id.as_deref()
    }
}

impl RuntimeSessionService {
    /// Matches only the already-retained original pause owner; callers still
    /// perform attached-primary lifecycle validation before accepting guidance.
    pub(in crate::runtime::agent) fn human_pause_matches_completion_resume(
        &self,
        turn: &AgentTurnRecord,
        generation: u64,
    ) -> bool {
        self.agent
            .human_pauses
            .get(&turn.pane_id)
            .is_some_and(|pause| {
                pause.generation == generation
                    && pause.target.turn_id.as_deref() == Some(turn.turn_id.as_str())
                    && pause.target.conversation_id == turn.conversation_id
                    && pause.target.agent_id == turn.agent_id
            })
    }

    /// Adopts a subsequently queued task under an already paused idle conversation.
    pub(crate) fn adopt_human_paused_work(&mut self, work: &super::ScheduledWork) {
        let Some(pane) = work.pane_id.as_deref() else {
            return;
        };
        if let Some(pause) = self.agent.human_pauses.get_mut(pane)
            && pause.target.conversation_id == work.conversation_id
        {
            if pause.target.turn_id.is_none() {
                pause.target.turn_id = Some(work.turn_id.clone());
            }
            self.agent
                .agent_scheduler
                .set_human_paused(&work.turn_id, true);
        }
    }

    /// Preserves accepted response/results without dispatching another action family.
    pub(crate) fn retain_human_paused_execution(
        &mut self,
        turn: &AgentTurnRecord,
        execution: AgentTurnExecution,
        results: &[ActionResult],
    ) -> Result<AgentTurnExecution> {
        self.commit_settled_action_results_context(&turn.turn_id, results)?;
        self.agent_turn_executions_mut()
            .insert(turn.turn_id.clone(), execution.clone());
        self.reconcile_human_pauses()?;
        Ok(execution)
    }

    /// Explicitly removes one human gate after current authority and quiescence
    /// checks. Resume supplies one trusted continuation, never redispatches a
    /// completed action or treats peer text as user authority. An exact positive
    /// nonwriting budget hold instead retains its already-frozen original
    /// request: Resume clears only the human reason, not its budget gate.
    #[allow(dead_code)] // Administrative browser consumes this operation.
    pub(crate) fn resume_agent_lifecycle_target(
        &mut self,
        client: &ClientId,
        target: &RuntimeAgentLifecycleTarget,
        generation: u64,
    ) -> Result<bool> {
        let Some(pause) = self.agent.human_pauses.get(&target.pane_id).cloned() else {
            return Ok(false);
        };
        if pause.generation != generation {
            return Err(MezError::conflict("human pause generation changed"));
        }
        self.validate_agent_lifecycle_target(client, target)?;
        if target.conversation_id != pause.target.conversation_id
            || target.turn_id != pause.target.turn_id
            || target
                .process
                .as_ref()
                .zip(pause.target.process.as_ref())
                .is_some_and(|(current, original)| !current.same_incarnation(original))
        {
            return Err(MezError::conflict("paused owner changed; refresh target"));
        }
        if self.human_pause_has_issued_work(&target.pane_id, target.turn_id.as_deref()) {
            return Err(MezError::conflict(
                "agent is still pausing; issued work has not settled",
            ));
        }
        self.refresh_project_trust_store_from_disk_if_changed()?;
        let mut resumed_provider = None;
        if let Some(turn_id) = target.turn_id.as_deref() {
            let turn = self
                .agent_turn_ledger()
                .turn(turn_id)
                .cloned()
                .ok_or_else(|| MezError::conflict("retained pause task unavailable"))?;
            self.ensure_completion_required_gates_ready(turn_id)?;
            if self.search_pane_denial_pending(turn_id) {
                // Release only the human gate. The accepted denial still owns
                // the canonical execution and needs no provider capacity.
                self.agent.agent_scheduler.set_human_paused(turn_id, false);
                self.agent.human_pauses.remove(&target.pane_id);
                self.note_request_stall_settlement();
                self.recover_retained_completion_settlement(turn_id)?;
                return Ok(true);
            }
            let persistence_capacity_wait = self
                .agent
                .agent_provider_persistence_generations
                .get(turn_id)
                .is_some_and(|owner| owner.budget_capacity_parked && owner.matches_turn(&turn));
            if self.budget_provider_claim_is_quiescent(turn_id) {
                // No request has been issued from this positive hold. Resume
                // removes only the human reason; the original worker still
                // owns budget waiting, fair selection and fresh authorization.
                // Do not append new model guidance or offer a replacement turn
                // over its already-frozen request/context.
                self.agent.agent_scheduler.set_human_paused(turn_id, false);
                self.agent.human_pauses.remove(&target.pane_id);
                self.note_request_stall_settlement();
                return Ok(true);
            }
            // Stage fallible fair admission while human inhibition is still
            // intact. Queue-full must not append guidance or consume approvals.
            let admitted_peer_wait = self
                .agent
                .agent_scheduler
                .waiting_turns()
                .any(|work| work.turn_id == turn_id);
            // The latest coordination response may contain no spawn at all;
            // its original awaited tasks still own this dependency wait.
            let resumed_joined_coordination =
                self.joined_coordination_resume_needs_provider(turn_id);
            let pending_dependencies = (!resumed_joined_coordination
                && self.parent_has_pending_joined_tasks(turn_id))
                || self
                    .agent_turn_executions()
                    .get(turn_id)
                    .is_some_and(|execution| {
                        (admitted_peer_wait
                            && execution.action_results.iter().any(|result| {
                                result.action_type == "wait"
                                    && result.status == ActionStatus::Running
                            }))
                            || execution
                                .action_results
                                .iter()
                                .any(|result| self.action_result_has_live_join(turn_id, result))
                    });
            let mut resumed_scheduler = self.agent.agent_scheduler.clone();
            resumed_scheduler.set_human_paused(turn_id, false);
            if pending_dependencies {
                if resumed_scheduler
                    .blocked_turns()
                    .any(|work| work.turn_id == turn_id)
                {
                    // Pause can block the parent before the response reaches
                    // its ordinary dependency wait. Keep the same scheduler
                    // claim so the child's result can wake it fairly.
                    resumed_scheduler.wait_blocked(turn_id)?;
                }
            } else {
                if resumed_scheduler
                    .blocked_turns()
                    .any(|work| work.turn_id == turn_id)
                {
                    resumed_scheduler.requeue_blocked(turn_id)?;
                } else if resumed_scheduler
                    .waiting_turns()
                    .any(|work| work.turn_id == turn_id)
                {
                    resumed_scheduler.requeue_waiting(turn_id)?;
                }
            }
            // Issued effects are settled above. New user guidance supersedes
            // unissued candidates; their old approvals must not authorize new work.
            let retained_source = self
                .budget_persistence_quiescent_source(turn_id)?
                .or_else(|| self.retained_config_continuation_source(turn_id));
            if let Some((_, observations)) = &retained_source {
                // A between-action hold may precede ordinary finalization's
                // context publication. Preserve its real prefix first, in the
                // original observation order. Either fallible commit below
                // leaves the paused Work/issuance intact; retries deduplicate.
                self.commit_settled_action_results_context(turn_id, observations)?;
            }
            let retained_execution = retained_source
                .map(|(execution, _)| execution)
                .or_else(|| self.agent_turn_executions().get(turn_id).cloned());
            if let Some(mut execution) = retained_execution {
                let mut superseded = Vec::new();
                for result in &mut execution.action_results {
                    if matches!(result.status, ActionStatus::Running | ActionStatus::Blocked)
                        && !(result.action_type == "wait" && admitted_peer_wait)
                        && !self.action_result_has_live_join(turn_id, result)
                    {
                        result.status = ActionStatus::Cancelled;
                        result.is_error = false;
                        result.error = None;
                        result.permission_evaluation = None;
                        result.content = vec![mez_agent::ActionContentBlock::text(
                            "Unissued candidate superseded by explicit user resume; no effect was dispatched and no approval carries forward.",
                        )];
                        superseded.push(result.clone());
                    }
                }
                self.commit_settled_action_results_context(turn_id, &superseded)?;
                execution.final_turn = false;
                execution.terminal_state = AgentTurnState::Running;
                self.agent_turn_executions_mut()
                    .insert(turn_id.to_string(), execution);
                // Only positive nonwriting custody can be superseded here.
                // Preserve the exact generation until canonical cancellation
                // succeeded; live writer/result/executor owners stay fenced.
                if self.budget_persistence_claim_is_quiescent(turn_id) {
                    self.clear_agent_provider_persistence_pending(turn_id);
                }
                self.agent.retained_config_continuations.remove(turn_id);
                self.agent.retained_metadata_continuations.remove(turn_id);
                self.agent.retained_search_suffixes.remove(turn_id);
            }
            let pending = self
                .agent
                .pending_native_shell_dispatches
                .iter()
                .filter(|((owner, _), _)| owner == turn_id)
                .map(|(identity, dispatch)| (identity.clone(), dispatch.marker.clone()))
                .collect::<Vec<_>>();
            for (identity, marker) in pending {
                self.remove_running_shell_transaction(&marker);
                self.clear_shell_transaction_protocol_state(&marker);
                self.agent.pending_native_shell_dispatches.remove(&identity);
            }
            self.agent
                .pending_approved_external_actions
                .retain(|(owner, _), _| owner != turn_id);
            self.agent
                .pending_apply_patch_phases
                .retain(|key, _| !key.starts_with(&format!("{turn_id}/")));
            for (id, _) in self
                .agent
                .blocked_agent_approval_refs
                .iter()
                .filter(|(_, approval)| approval.turn_id == turn_id)
            {
                self.integration.blocked_approvals_mut().cancel_pending(id);
            }
            self.clear_blocked_agent_approvals_for_turn(turn_id);
            self.agent_turn_contexts_mut().get_mut(turn_id)
                .ok_or_else(|| MezError::invalid_state("retained task context unavailable"))?
                .append_user_event(format!("human resume {generation}"), "Continue your retained task from its current state. Do not repeat completed actions or automatically retry uncertain effects. Reevaluate unissued work under current policy; already-running children may continue.")
                .map_err(|error| MezError::invalid_state(error.to_string()))?;
            // Keep inhibition until the post-mutation canonical cancellation
            // and resume evidence have an original-target owner. A required
            // handoff failure stays typed/fenced; retry cannot replay guidance.
            if resumed_joined_coordination {
                self.record_joined_coordination_human_resume(turn_id, generation)?;
            }
            self.record_completion_human_resume(turn_id, generation)?;
            self.prepare_completion_continuation_handoff(turn_id)?;
            // The withdrawn writer no longer owns the Running ledger entry.
            // Ordinary startup must resume it only when the scheduler selects it.
            if persistence_capacity_wait && turn.state == AgentTurnState::Running {
                self.agent_turn_ledger_mut()
                    .finish_turn(turn_id, AgentTurnState::Blocked)?;
            }
            self.agent.agent_scheduler = resumed_scheduler;
            if !persistence_capacity_wait
                && !pending_dependencies
                && turn.state == AgentTurnState::Running
            {
                resumed_provider = Some(turn_id.to_string());
            }
        }
        self.agent.human_pauses.remove(&target.pane_id);
        self.note_request_stall_settlement();
        if let Some(turn_id) = resumed_provider {
            self.resume_agent_turn_deadline(&turn_id, super::current_unix_millis())?;
            self.admit_completion_provider_continuation(&turn_id)?;
        }
        // Only the original submitting client can release this idle batch
        // into prompt admission. Resume never adopts another client's input.
        let steering = if target.turn_id.is_none()
            && self
                .agent
                .agent_compaction_steering
                .get(&target.pane_id)
                .is_some_and(|entries| {
                    !entries.is_empty()
                        && entries.iter().all(|entry| {
                            entry.client == *client
                                && entry.conversation == target.conversation_id
                                && entry.epoch == self.agent_compaction_epoch(&target.pane_id)
                        })
                }) {
            self.resume_agent_compaction_steering(&target.pane_id)
                .map(|_| ())
        } else {
            Ok(())
        };
        // Resume already removed the pause; attempt both handoffs even when
        // retained steering fails. Report the scheduler's error if it fails.
        self.start_ready_agent_turns().and(steering)?;
        Ok(true)
    }

    /// Reports dispatch inhibition for the current conversation of a pane.
    pub(crate) fn agent_is_human_paused(&self, pane: &str) -> bool {
        self.agent.human_pauses.get(pane).is_some_and(|pause| {
            self.agent_shell_store()
                .get(pane)
                .is_some_and(|session| session.session_id == pause.target.conversation_id)
        })
    }

    /// Reports inhibition by immutable turn identity, not another pane's focus.
    pub(crate) fn agent_turn_is_human_paused(&self, turn: &str) -> bool {
        self.agent
            .human_pauses
            .values()
            .any(|pause| pause.target.turn_id.as_deref() == Some(turn))
    }

    /// Checks exact issued turn owners; pending dispatch markers are not effects.
    pub(super) fn agent_turn_has_issued_work(&self, turn: &str) -> bool {
        (self.agent.claimed_agent_provider_tasks.contains_key(turn)
            && !self.budget_provider_claim_is_quiescent(turn))
            || (self.agent.pending_agent_provider_persistence.contains(turn)
                && !self.budget_persistence_claim_is_quiescent(turn))
            || !self.agent_worker_attempts_for_turn(turn).is_empty()
            || self
                .running_shell_transaction_targets_for_turn(turn)
                .iter()
                .any(|(marker, _)| !self.native_shell_marker_has_worker_owner(marker))
            || self
                .integration
                .pending_program_hook_continuations()
                .iter()
                .any(|work| work.turn_id == turn)
    }

    /// Checks issued work on the paused turn or its pane.
    fn human_pause_has_issued_work(&self, pane: &str, turn: Option<&str>) -> bool {
        turn.is_some_and(|turn| self.agent_turn_has_issued_work(turn))
            || self
                .agent
                .claimed_agent_compaction_tasks
                .keys()
                .any(|(owner, generation)| {
                    owner == pane && !self.budget_compaction_claim_is_quiescent(owner, *generation)
                })
            || (self.agent.claimed_agent_remember_tasks.contains_key(pane)
                && !self.budget_remember_claim_is_quiescent(pane))
            || self
                .agent
                .claimed_agent_session_title_tasks
                .values()
                .any(|claim| {
                    claim.task.pane_id == pane
                        && !self.budget_title_claim_is_quiescent(&claim.task.conversation_id)
                })
    }

    /// Returns the exact resume fence owned by the retained human pause.
    pub(crate) fn agent_human_pause_generation(&self, pane: &str) -> Option<u64> {
        self.agent
            .human_pauses
            .get(pane)
            .map(|pause| pause.generation)
    }

    /// Returns truthful Pausing/Paused presentation without implying cancellation.
    #[allow(dead_code)] // Administrative browser consumes this typed status.
    pub(crate) fn agent_human_pause_status(&self, pane: &str) -> Option<&'static str> {
        let pause = self.agent.human_pauses.get(pane)?;
        if !self.agent_is_human_paused(pane) {
            return None;
        }
        Some(
            if self.human_pause_has_issued_work(pane, pause.target.turn_id.as_deref()) {
                "pausing"
            } else {
                "paused"
            },
        )
    }

    /// Admits an exact primary-owned pause; returns its resume fence.
    #[allow(dead_code)] // Used by administrative browser and deterministic tests.
    pub(crate) fn pause_agent_lifecycle_target(
        &mut self,
        client: &ClientId,
        target: &RuntimeAgentLifecycleTarget,
    ) -> Result<u64> {
        self.validate_agent_lifecycle_target(client, target)?;
        if let Some(pause) = self.agent.human_pauses.get(&target.pane_id) {
            return Ok(pause.generation);
        }
        let generation = self
            .agent
            .next_human_pause_generation
            .checked_add(1)
            .ok_or_else(|| MezError::invalid_state("human pause generation exhausted"))?;
        self.agent.next_human_pause_generation = generation;
        self.revoke_budget_provider_readiness_claim(&target.pane_id);
        self.agent.human_pauses.insert(
            target.pane_id.clone(),
            HumanPause {
                target: target.clone(),
                generation,
            },
        );
        self.cancel_retained_prompt_for_pause(&target.pane_id);
        if let Some(turn) = &target.turn_id {
            self.agent.agent_scheduler.set_human_paused(turn, true);
            self.note_request_cycle_turn_change(turn);
        }
        self.reconcile_human_pauses()?;
        Ok(generation)
    }

    /// Releases capacity only after issued work settles, retaining exclusive claims.
    pub(crate) fn reconcile_human_pauses(&mut self) -> Result<()> {
        let owners = self
            .agent
            .human_pauses
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for pause in owners {
            let pane = &pause.target.pane_id;
            if self
                .agent_shell_store()
                .get(pane)
                .is_none_or(|session| session.session_id != pause.target.conversation_id)
                || pause
                    .target
                    .process
                    .as_ref()
                    .is_some_and(|process| !self.pane_process_identity_is_current(pane, process))
            {
                self.agent.human_pauses.remove(pane);
                if let Some(turn) = pause.target.turn_id.as_deref() {
                    self.agent.agent_scheduler.set_human_paused(turn, false);
                    self.note_request_cycle_turn_change(turn);
                }
                continue;
            }
            let Some(turn_id) = pause.target.turn_id.as_deref() else {
                continue;
            };
            if self.human_pause_has_issued_work(&pause.target.pane_id, Some(turn_id)) {
                continue;
            }
            if self.budget_provider_claim_is_quiescent(turn_id) {
                self.pause_quiescent_budget_provider_claim(turn_id)?;
                continue;
            }
            if self
                .agent
                .agent_scheduler
                .running_turns()
                .any(|work| work.turn_id == turn_id)
            {
                self.agent.agent_scheduler.block_running(turn_id)?;
                self.agent_turn_ledger_mut()
                    .finish_turn(turn_id, AgentTurnState::Blocked)?;
            }
            self.park_agent_turn_deadline(turn_id, super::current_unix_millis());
        }
        Ok(())
    }
}
