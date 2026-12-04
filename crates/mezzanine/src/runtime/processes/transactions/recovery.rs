//! Recovery and reachability checks for stranded agent turns.

use super::{
    AgentTurnRecord, AgentTurnState, BTreeSet, MezError, PaneReadinessState, Result,
    RuntimeSessionService, runtime_execution_ready_for_provider_continuation,
    runtime_pane_readiness_state_name,
};

impl RuntimeSessionService {
    /// Terminalizes every live agent turn whose layout pane no longer exists.
    ///
    /// Pane ownership is checked before provider, scheduler, shell, approval,
    /// or actor progress because those asynchronous ownership bits can outlive
    /// the pane they were created for. Cleanup is pane-scoped so every queued,
    /// running, and blocked sibling is settled through the same removal
    /// boundary.
    pub(crate) fn fail_agent_turns_for_missing_panes(&mut self) -> Result<usize> {
        let missing_pane_ids = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| {
                matches!(
                    turn.state,
                    AgentTurnState::Queued | AgentTurnState::Running | AgentTurnState::Blocked
                ) && self.find_pane_descriptor(&turn.pane_id).is_none()
            })
            .map(|turn| turn.pane_id.clone())
            .collect::<BTreeSet<_>>();
        let mut failed = 0usize;
        for pane_id in missing_pane_ids {
            let live_turns = self
                .agent_turn_ledger()
                .turns()
                .iter()
                .filter(|turn| {
                    turn.pane_id == pane_id
                        && matches!(
                            turn.state,
                            AgentTurnState::Queued
                                | AgentTurnState::Running
                                | AgentTurnState::Blocked
                        )
                })
                .count();
            self.cleanup_removed_pane_runtime_state(&pane_id)?;
            failed = failed.saturating_add(live_turns);
        }
        Ok(failed)
    }

    /// Reports whether live agent work has lost its layout-pane owner.
    pub(crate) fn missing_pane_agent_turn_cleanup_needed(&self) -> bool {
        self.agent_turn_ledger().turns().iter().any(|turn| {
            matches!(
                turn.state,
                AgentTurnState::Queued | AgentTurnState::Running | AgentTurnState::Blocked
            ) && self.find_pane_descriptor(&turn.pane_id).is_none()
        })
    }

    /// Requeues dependency-waiting parents whose stored results are complete.
    ///
    /// Direct settlement paths normally perform this transition immediately.
    /// Reconciliation repeats the invariant so an interrupted callback cannot
    /// leave a ready parent split between scheduler `Waiting` and ledger
    /// `Blocked` state indefinitely.
    pub(crate) fn recover_ready_dependency_waits(&mut self) -> Result<usize> {
        let candidates = self
            .agent_scheduler()
            .waiting_turns()
            .map(|work| work.turn_id.clone())
            .collect::<Vec<_>>();
        let mut recovered = 0usize;
        for turn_id in candidates {
            if self.resume_dependency_wait_if_ready(&turn_id, "dependency_wait_reconciliation")? {
                recovered = recovered.saturating_add(1);
            }
        }
        Ok(recovered)
    }

    /// Reports whether a ready dependency wait needs reconciliation.
    pub(crate) fn ready_dependency_wait_recovery_needed(&self) -> bool {
        self.agent_scheduler().waiting_turns().any(|work| {
            self.completion_dependency_reacquisition_ready(&work.turn_id)
                && self.agent_turn_ledger().turns().iter().any(|turn| {
                    turn.turn_id == work.turn_id && turn.state == AgentTurnState::Blocked
                })
        })
    }

    /// Requeues pending shell dispatches that have no live transaction and are
    /// waiting behind readiness state that can be safely retried.
    pub(crate) fn recover_stranded_agent_shell_dispatches(&mut self) -> Result<usize> {
        self.recover_stranded_agent_shell_dispatches_with_actor_progress(&BTreeSet::new())
    }

    /// Requeues stranded shell dispatches except turns that are waiting on
    /// actor-owned progress such as a delayed provider retry timer.
    pub(crate) fn recover_stranded_agent_shell_dispatches_with_actor_progress(
        &mut self,
        actor_progress_turn_ids: &BTreeSet<String>,
    ) -> Result<usize> {
        let candidates = self
            .stranded_agent_shell_dispatch_recovery_candidates()
            .into_iter()
            .filter(|turn_id| {
                !actor_progress_turn_ids.contains(turn_id)
                    && !self.agent_turn_is_human_paused(turn_id)
            })
            .collect::<Vec<_>>();
        let mut recovered = 0usize;
        for turn_id in candidates {
            let Some(turn) = self
                .agent_turn_ledger()
                .turns()
                .iter()
                .find(|turn| turn.turn_id == turn_id && turn.state == AgentTurnState::Running)
                .cloned()
            else {
                continue;
            };
            if self
                .agent_turn_executions()
                .get(&turn_id)
                .is_some_and(runtime_execution_ready_for_provider_continuation)
            {
                if self.queue_agent_provider_task(turn.turn_id.clone()) {
                    recovered = recovered.saturating_add(1);
                    self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        "provider_task queued reason=ready_provider_continuation_recovery",
                    )?;
                }
                continue;
            }
            let readiness = self.pane_readiness_state(&turn.pane_id);
            match readiness {
                PaneReadinessState::Ready
                | PaneReadinessState::Unknown
                | PaneReadinessState::PromptCandidate
                | PaneReadinessState::Degraded => {
                    if self.queue_agent_provider_task(turn.turn_id.clone()) {
                        recovered = recovered.saturating_add(1);
                        self.append_agent_trace_turn_event(
                            &turn.pane_id,
                            &turn.turn_id,
                            &format!(
                                "provider_task queued reason=pending_shell_dispatch_recovery readiness={}",
                                runtime_pane_readiness_state_name(readiness)
                            ),
                        )?;
                    }
                }
                PaneReadinessState::Probing => {
                    if !self.turn_has_running_readiness_probe(&turn.turn_id) {
                        self.process
                            .pane_readiness_overrides
                            .clear_pending_probe(&turn.pane_id);
                        self.set_pane_readiness(&turn.pane_id, PaneReadinessState::Degraded);
                        if self.queue_agent_provider_task(turn.turn_id.clone()) {
                            recovered = recovered.saturating_add(1);
                            self.append_agent_status_text_to_terminal_buffer(
                                &turn.pane_id,
                                "agent: shell readiness probe was lost; retrying pending shell command",
                            )?;
                            self.append_agent_trace_turn_event(
                                &turn.pane_id,
                                &turn.turn_id,
                                "provider_task queued reason=lost_readiness_probe_recovery",
                            )?;
                        }
                    }
                }
                PaneReadinessState::Busy => {
                    let foreground_primary_shell =
                        self.pane_foreground_certified_shell_state(&turn.pane_id);
                    if foreground_primary_shell != Some(false)
                        && let Some(action_id) =
                            self.pending_shell_action_id_for_turn(&turn.turn_id)
                    {
                        self.clear_pending_shell_dispatch_blocked_recovery_attempt(
                            &turn.turn_id,
                            &action_id,
                        );
                    }
                    let recovery = match foreground_primary_shell {
                        Some(true) => Some((
                            PaneReadinessState::PromptCandidate,
                            "agent: shell readiness looked stale; retrying pending shell command",
                            "provider_task queued reason=stale_busy_recovery",
                        )),
                        Some(false) => {
                            let Some(action_id) =
                                self.pending_shell_action_id_for_turn(&turn.turn_id)
                            else {
                                continue;
                            };
                            if self.pane_bootstrap_has_bounded_progress_owner(&turn.pane_id) {
                                self.clear_pending_shell_dispatch_blocked_recovery_attempt(
                                    &turn.turn_id,
                                    &action_id,
                                );
                                continue;
                            }
                            if self.request_shell_dispatch_recovery_observation(
                                &turn.pane_id,
                                &turn.turn_id,
                                &action_id,
                            ) {
                                self.append_agent_trace_turn_event(
                                    &turn.pane_id,
                                    &turn.turn_id,
                                    &format!(
                                        "action {} waiting reason=fresh_foreground_process_observation_requested",
                                        action_id
                                    ),
                                )?;
                            }
                            None
                        }
                        None => Some((
                            PaneReadinessState::Degraded,
                            "agent: shell readiness metadata was unavailable; retrying pending shell command",
                            "provider_task queued reason=unknown_busy_recovery",
                        )),
                    };
                    if let Some((next_readiness, status, trace)) = recovery {
                        self.set_pane_readiness(&turn.pane_id, next_readiness);
                        if self.queue_agent_provider_task(turn.turn_id.clone()) {
                            recovered = recovered.saturating_add(1);
                            self.append_agent_status_text_to_terminal_buffer(
                                &turn.pane_id,
                                status,
                            )?;
                            self.append_agent_trace_turn_event(
                                &turn.pane_id,
                                &turn.turn_id,
                                trace,
                            )?;
                        }
                    }
                }
                PaneReadinessState::FullScreen
                | PaneReadinessState::PasswordPrompt
                | PaneReadinessState::InteractiveBlocked => {
                    if self.pane_foreground_certified_shell_state(&turn.pane_id) != Some(true) {
                        continue;
                    }
                    self.set_pane_readiness(&turn.pane_id, PaneReadinessState::PromptCandidate);
                    if self.queue_agent_provider_task(turn.turn_id.clone()) {
                        recovered = recovered.saturating_add(1);
                        self.append_agent_status_text_to_terminal_buffer(
                            &turn.pane_id,
                            "agent: shell interactivity block looked stale; retrying pending shell command",
                        )?;
                        self.append_agent_trace_turn_event(
                            &turn.pane_id,
                            &turn.turn_id,
                            &format!(
                                "provider_task queued reason=stale_interactive_blocked_recovery readiness={}",
                                runtime_pane_readiness_state_name(readiness)
                            ),
                        )?;
                    }
                }
            }
        }
        Ok(recovered)
    }

    /// Runs the stranded agent shell dispatch recovery candidates operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn stranded_agent_shell_dispatch_recovery_candidates(&self) -> Vec<String> {
        self.agent_turn_executions()
            .iter()
            .filter(|(turn_id, execution)| {
                (self.execution_has_retryable_shell_dispatch(turn_id, execution)
                    || runtime_execution_ready_for_provider_continuation(execution))
                    && !self.agent_provider_task_is_owned(turn_id)
                    && !self
                        .process
                        .running_shell_transactions
                        .values()
                        .any(|transaction| transaction.turn_id == turn_id.as_str())
            })
            .map(|(turn_id, _)| turn_id.clone())
            .collect()
    }

    /// Fails running turns that have no service-owned or actor-owned progress.
    ///
    /// # Parameters
    /// - `actor_progress_turn_ids`: Running turns with progress represented by
    ///   actor-owned scheduler state.
    pub(crate) fn fail_unreachable_running_agent_turns_with_actor_progress(
        &mut self,
        actor_progress_turn_ids: &BTreeSet<String>,
    ) -> Result<usize> {
        let candidates = self.unreachable_running_agent_turn_candidates(actor_progress_turn_ids);
        let mut failed = 0usize;
        for turn_id in candidates {
            let Some(turn) = self
                .agent_turn_ledger()
                .turns()
                .iter()
                .find(|turn| turn.turn_id == turn_id && turn.state == AgentTurnState::Running)
                .cloned()
            else {
                continue;
            };
            if self.find_pane_descriptor(&turn.pane_id).is_none() {
                let removed_pane_turns = self
                    .agent_turn_ledger()
                    .turns()
                    .iter()
                    .filter(|candidate| {
                        candidate.pane_id == turn.pane_id
                            && matches!(
                                candidate.state,
                                AgentTurnState::Queued
                                    | AgentTurnState::Running
                                    | AgentTurnState::Blocked
                            )
                    })
                    .count();
                self.cleanup_removed_pane_runtime_state(&turn.pane_id)?;
                failed = failed.saturating_add(removed_pane_turns);
                continue;
            }
            self.append_agent_status_text_to_terminal_buffer(
                &turn.pane_id,
                "agent: runtime found no remaining progress path; failing turn",
            )?;
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                &turn.turn_id,
                "provider_task failed reason=no_runtime_progress_path",
            )?;
            let error = MezError::invalid_state(
                "running agent turn has no pending provider, claimed provider, shell, hook, approval, subagent, or continuation work",
            );
            self.fail_configured_agent_provider_task(&turn.turn_id, &error)?;
            failed = failed.saturating_add(1);
        }
        Ok(failed)
    }

    /// Returns running turns that cannot make forward progress without runtime
    /// intervention.
    pub(crate) fn unreachable_running_agent_turn_candidates(
        &self,
        actor_progress_turn_ids: &BTreeSet<String>,
    ) -> Vec<String> {
        self.agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| turn.state == AgentTurnState::Running)
            .filter(|turn| !self.turn_has_runtime_progress_path(turn, actor_progress_turn_ids))
            .map(|turn| turn.turn_id.clone())
            .collect()
    }

    /// Reports whether a running turn still has a known path to progress.
    pub(super) fn turn_has_runtime_progress_path(
        &self,
        turn: &AgentTurnRecord,
        actor_progress_turn_ids: &BTreeSet<String>,
    ) -> bool {
        let turn_id = turn.turn_id.as_str();
        self.agent_turn_is_human_paused(turn_id)
            || self.retained_config_continuation_owns_turn(turn_id)
            || self.native_filesystem_turn_has_owner(turn_id)
            || self.stored_message_action_can_progress(turn_id)
            || self.completion_publication_retry_needed_for_turn(turn_id)
            || self.agent_provider_task_is_owned(turn_id)
            || actor_progress_turn_ids.contains(turn_id)
            || self
                .process
                .running_shell_transactions
                .values()
                .any(|transaction| transaction.turn_id == turn_id)
            || self.turn_has_pending_focused_shell_hook_continuation(turn_id)
            || self
                .joined_subagent_dependency(turn_id)
                .is_some_and(|dependency| {
                    self.joined_subagent_dependency_has_live_child(dependency)
                })
            || self.agent_turn_has_blocked_approval(turn_id)
            || self
                .agent_turn_executions()
                .get(turn_id)
                .is_some_and(|execution| {
                    runtime_execution_ready_for_provider_continuation(execution)
                        || self.execution_has_pending_shell_dispatch(turn_id, execution)
                        || self.execution_waiting_for_live_joined_subagents(turn_id, execution)
                        || execution.action_results.iter().any(|result| {
                            result.action_type == "wait"
                                && result.status == mez_agent::ActionStatus::Running
                        })
                })
    }

    /// Reports whether a focused-shell or program hook can still resume one of
    /// this turn's shell actions.
    pub(super) fn turn_has_pending_focused_shell_hook_continuation(&self, turn_id: &str) -> bool {
        self.integration
            .focused_shell_hook_transactions()
            .values()
            .filter_map(|pending| pending.continuation.as_ref())
            .any(|continuation| continuation.turn_id == turn_id)
            || self
                .integration
                .pending_program_hook_continuations()
                .iter()
                .any(|continuation| continuation.turn_id == turn_id)
    }
}
