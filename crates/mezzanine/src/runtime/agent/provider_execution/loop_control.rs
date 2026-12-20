//! Loop settlement policy after terminal provider execution.

use super::super::{
    AgentTurnExecution, AgentTurnRecord, AgentTurnState, DeferredLoopRestore, MezError, Result,
    RuntimeAgentLoopContinuation, RuntimeAgentLoopSettlement, RuntimeAgentLoopState,
    RuntimeAgentLoopTurn, RuntimeAgentLoopTurnKind, RuntimeSessionService,
};
use crate::runtime::agent_state::RuntimeAgentLoopMode;
use mez_agent::ActionStatus;
use mez_agent::outcome::{
    runtime_error_code_is_non_correctable, runtime_execution_has_apply_patch_action,
};

/// A fresh iteration is not a way around an explicit action boundary or an
/// unresolved effect. These are runtime-owned outcomes, not response text.
fn loop_failure_inhibits_new_work(execution: &AgentTurnExecution) -> bool {
    execution.action_results.iter().any(|result| {
        matches!(
            result.status,
            ActionStatus::Denied
                | ActionStatus::Blocked
                | ActionStatus::Running
                | ActionStatus::Interrupted
        ) || result
            .error
            .as_ref()
            .is_some_and(|error| runtime_error_code_is_non_correctable(&error.code))
    })
}

/// Returns whether the model's final response declared the configured loop
/// goal satisfied using the controller-owned completion marker.
fn runtime_agent_loop_goal_met(execution: &AgentTurnExecution) -> bool {
    execution.response.action_batch.as_ref().and_then(|batch| {
        batch.actions.iter().rev().find_map(|action| {
            let mez_agent::AgentActionPayload::Say {
                status: mez_agent::SayStatus::Final,
                text,
                ..
            } = &action.payload
            else {
                return None;
            };
            text.lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .map(str::trim)
        })
    }) == Some("[loop goal: met]")
}

impl RuntimeSessionService {
    /// Records that a loop-owned turn emitted an `apply_patch` action.
    ///
    /// Provider continuations replace the active response batch after actions settle, so
    /// loop accounting must retain this fact independently of the terminal batch.
    pub(crate) fn record_agent_loop_apply_patch_for_turn(&mut self, turn_id: &str) {
        let Some(loop_id) = self
            .agent
            .agent_loop_turns
            .get(turn_id)
            .map(|loop_turn| loop_turn.loop_id.clone())
        else {
            return;
        };
        if let Some(state) = self.agent.agent_loops_by_id.get_mut(&loop_id) {
            state.emitted_apply_patch = true;
        }
    }

    /// Consumes one terminal loop-owned turn and either continues or terminates its logical loop.
    pub(crate) fn settle_agent_loop_after_terminal_execution(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        inhibits_new_work: bool,
    ) -> Result<RuntimeAgentLoopSettlement> {
        let Some(loop_turn) = self.agent_loop_turn(&turn.turn_id).cloned() else {
            return Ok(RuntimeAgentLoopSettlement::NotOwned);
        };
        let failed = execution.terminal_state == AgentTurnState::Failed;
        // Safety stops and retained provider refusals have their own terminal
        // contracts. A fresh iteration must not reoffer the stopped work.
        if !(execution.terminal_state == AgentTurnState::Completed
            || (failed
                && !inhibits_new_work
                && execution.request.messages.provider_safety_stop().is_none()
                && !execution
                    .request
                    .messages
                    .provider_failure_inhibits_new_work()
                && !loop_failure_inhibits_new_work(execution)
                && !self.provider_refusal_is_armed(&turn.turn_id)))
        {
            let Some(state) = self.agent_loop_state_by_id(&loop_turn.loop_id).cloned() else {
                return Ok(RuntimeAgentLoopSettlement::Terminal { completion: None });
            };
            return self.end_agent_loop_after_execution(turn, loop_turn, state, None);
        }
        match loop_turn.kind {
            RuntimeAgentLoopTurnKind::Work => {
                let Some(state) = self.agent_loop_state_by_id(&loop_turn.loop_id).cloned() else {
                    return Ok(RuntimeAgentLoopSettlement::Terminal { completion: None });
                };
                let emitted_apply_patch = state.emitted_apply_patch
                    || runtime_execution_has_apply_patch_action(execution);
                let goal_met = state.goal.is_some() && runtime_agent_loop_goal_met(execution);
                let iteration_requires_continuation = failed
                    || if state.goal.is_some() {
                        !goal_met
                    } else {
                        emitted_apply_patch
                    };
                if !iteration_requires_continuation {
                    let completion_reason = if state.goal.is_some() {
                        "goal met"
                    } else {
                        "patch-free"
                    };
                    let status = format!(
                        "loop: completed after {completion_reason} iteration {}/{}",
                        loop_turn.iteration, state.max_iterations
                    );
                    return self.end_agent_loop_after_execution(
                        turn,
                        loop_turn,
                        state,
                        Some(status),
                    );
                }
                if state.iteration >= state.max_iterations {
                    let status = format!(
                        "loop: reached iteration limit {}/{} after {}",
                        state.iteration,
                        state.max_iterations,
                        if failed {
                            "a failed iteration"
                        } else if state.goal.is_some() {
                            "goal remained unmet"
                        } else {
                            "apply_patch work"
                        }
                    );
                    return self.end_agent_loop_after_execution(
                        turn,
                        loop_turn,
                        state,
                        Some(status),
                    );
                }
                if failed {
                    let status = self.append_agent_status_text_to_terminal_buffer(
                        &state.invoking_pane_id,
                        &format!(
                            "loop: iteration {}/{} failed",
                            state.iteration, state.max_iterations
                        ),
                    );
                    self.note_completion_optional_error(&turn.turn_id, status);
                }
                let mut next_state = state;
                next_state.iteration = next_state.iteration.saturating_add(1);
                next_state.emitted_apply_patch = false;
                *self
                    .agent_loop_state_mut_by_id(&loop_turn.loop_id)
                    .expect("logical loop state was read immediately before update") =
                    next_state.clone();
                // Fork and new iterations bind a fresh ephemeral conversation,
                // which the pane shell refuses while this settled turn still
                // owns its running-turn slot. Record the pending iteration and
                // let authoritative completion start it.
                self.defer_agent_loop_continuation(
                    &turn.turn_id,
                    RuntimeAgentLoopContinuation {
                        loop_id: loop_turn.loop_id.clone(),
                        pane_id: next_state.execution_pane_id.clone(),
                        iteration: next_state.iteration,
                    },
                );
                Ok(RuntimeAgentLoopSettlement::Continued)
            }
        }
    }

    /// Restores immediately when no ordinary same-pane slot blocks the bind.
    /// Otherwise terminal cleanup restores after releasing that exact slot;
    /// the refusal path has its own sealed restoration before slot release.
    fn end_agent_loop_after_execution(
        &mut self,
        turn: &AgentTurnRecord,
        work: RuntimeAgentLoopTurn,
        state: RuntimeAgentLoopState,
        status: Option<String>,
    ) -> Result<RuntimeAgentLoopSettlement> {
        let objective = self.preflight_agent_loop_parent_objective(&state)?;
        if state.routed_parent_turn_id.is_none()
            && state.mode != RuntimeAgentLoopMode::ReuseCurrentConversation
            && state.invoking_pane_id == turn.pane_id
            && !self.provider_refusal_is_armed(&turn.turn_id)
            && self
                .agent_shell_store()
                .get(&turn.pane_id)
                .is_some_and(|shell| {
                    shell.session_id == turn.conversation_id
                        && shell.running_turn_id.as_deref() == Some(turn.turn_id.as_str())
                })
        {
            self.agent.agent_loop_restores.insert(
                turn.turn_id.clone(),
                DeferredLoopRestore {
                    work,
                    objective,
                    status,
                },
            );
        } else {
            self.finish_agent_loop_restore(turn, &state, objective.as_deref(), status.as_deref())?;
        }
        Ok(RuntimeAgentLoopSettlement::Terminal {
            completion: state.completion,
        })
    }

    /// Completes an ordinary exit only for the still-installed work binding,
    /// before pane retirement or any ready work may reuse the released slot.
    pub(in crate::runtime::agent) fn finish_deferred_agent_loop_restore(
        &mut self,
        turn: &AgentTurnRecord,
    ) -> Result<()> {
        let Some(pending) = self.agent.agent_loop_restores.remove(&turn.turn_id) else {
            return Ok(());
        };
        let Some(state) = self.agent_loop_state(&turn.pane_id).cloned() else {
            return Ok(());
        };
        if self.agent_loop_turn(&turn.turn_id) != Some(&pending.work)
            || pending.work.loop_id != state.loop_id
            || pending.work.iteration != state.iteration
            || state.work_conversation_id.as_deref() != Some(turn.conversation_id.as_str())
            || self
                .agent_shell_store()
                .get(&turn.pane_id)
                .is_none_or(|shell| {
                    shell.session_id != turn.conversation_id || shell.running_turn_id.is_some()
                })
        {
            return Err(MezError::invalid_state(
                "deferred loop restore lost its work binding",
            ));
        }
        self.finish_agent_loop_restore(
            turn,
            &state,
            pending.objective.as_deref(),
            pending.status.as_deref(),
        )
    }

    fn finish_agent_loop_restore(
        &mut self,
        turn: &AgentTurnRecord,
        state: &RuntimeAgentLoopState,
        objective: Option<&str>,
        status: Option<&str>,
    ) -> Result<()> {
        self.restore_agent_loop_parent_conversation(&state.invoking_pane_id, state, objective)?;
        self.remove_agent_loop_state_by_id(&state.loop_id);
        if let Some(status) = status {
            let presented =
                self.append_agent_status_text_to_terminal_buffer(&state.invoking_pane_id, status);
            self.note_completion_optional_error(&turn.turn_id, presented);
        }
        Ok(())
    }

    /// Starts one deferred loop continuation after its predecessor settled.
    ///
    /// The finished turn's shell session releases the pane's running-turn slot
    /// before this runs, so a fork/new iteration can bind its next ephemeral
    /// conversation. A duplicate terminal result finds no pending record and is
    /// inert instead of starting a second iteration.
    pub(crate) fn start_deferred_agent_loop_continuation(
        &mut self,
        settled_turn_id: &str,
    ) -> Result<()> {
        let Some(mut pending) = self.take_agent_loop_continuation(settled_turn_id) else {
            return Ok(());
        };
        // A retained wait may observe a replacement controller or work turn.
        // Drop only that stale wait, never recover against the replacement.
        if let Some(source) = &pending.source
            && !self.loop_continuation_source_is_current(source)
        {
            return Ok(());
        }
        let continuation = &pending.continuation;
        let Some(state) = self.agent_loop_state_by_id(&continuation.loop_id).cloned() else {
            return Ok(());
        };
        let started = if state.mode
            == crate::runtime::agent_state::RuntimeAgentLoopMode::ReuseCurrentConversation
            && self.agent_source_preparation_uses_adapter()
        {
            match self.begin_loop_continuation_source(
                continuation,
                settled_turn_id,
                pending.source.take(),
            ) {
                Ok(Some(source)) => {
                    pending.source = Some(source);
                    self.agent
                        .agent_loop_continuations
                        .insert(settled_turn_id.into(), pending);
                    return Ok(());
                }
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            }
        } else {
            self.start_agent_loop_work_turn(&continuation.pane_id)
                .map(Some)
        };
        match started {
            Ok(None) => Ok(()),
            Ok(Some(_)) => {
                self.append_agent_status_text_to_terminal_buffer(
                    &state.invoking_pane_id,
                    &format!(
                        "loop: continuing fresh iteration {}/{}",
                        continuation.iteration, state.max_iterations
                    ),
                )?;
                Ok(())
            }
            Err(error) => self.recover_failed_agent_loop_continuation(
                &continuation.loop_id,
                settled_turn_id,
                error,
            ),
        }
    }

    /// Reconcile only retained history waits, not shell slots still completing.
    /// Called from the existing history settlement drain; no timer, source read,
    /// action replay or speculative turn is needed while the fence is pending.
    pub(crate) fn resume_waiting_agent_loop_continuations(&mut self) -> Result<()> {
        if matches!(
            self.lifecycle_state(),
            crate::runtime::RuntimeLifecycleState::Stopping
                | crate::runtime::RuntimeLifecycleState::Killed
                | crate::runtime::RuntimeLifecycleState::Failed
        ) || self.message_restore_pending()
        {
            return Ok(());
        }
        let predecessors = self
            .agent
            .agent_loop_continuations
            .iter()
            .filter(|(_, pending)| pending.source.is_some())
            .map(|(turn, _)| turn.clone())
            .collect::<Vec<_>>();
        for predecessor in predecessors {
            self.start_deferred_agent_loop_continuation(&predecessor)?;
        }
        Ok(())
    }

    /// Terminates one loop whose next iteration could not start after
    /// settlement.
    ///
    /// The settled turn keeps its own completed execution and effects; only the
    /// pending iteration is abandoned. Routed controllers resume the blocked
    /// parent through the existing bounded explanation path, while an ordinary
    /// controller reports the failure on its invoking pane because the turn it
    /// belonged to has already settled.
    pub(in crate::runtime) fn recover_failed_agent_loop_continuation(
        &mut self,
        loop_id: &str,
        settled_turn_id: &str,
        error: MezError,
    ) -> Result<()> {
        let Some(state) = self.agent_loop_state_by_id(loop_id).cloned() else {
            return Err(error);
        };
        let completed_iteration = self
            .agent_loop_turn(settled_turn_id)
            .filter(|turn| turn.loop_id == loop_id)
            .map_or(state.iteration.saturating_sub(1), |turn| turn.iteration);
        let objective = self.preflight_agent_loop_parent_objective(&state)?;
        self.restore_agent_loop_parent_conversation(
            &state.invoking_pane_id,
            &state,
            objective.as_deref(),
        )?;
        self.remove_agent_loop_state_by_id(loop_id);
        if let Some(parent_turn_id) = state.routed_parent_turn_id.clone() {
            self.fail_routed_loop_continuation(
                parent_turn_id.as_str(),
                settled_turn_id,
                error.message(),
            )?;
            if let Some(completion) = state.completion.clone() {
                self.retain_routed_loop_completion(parent_turn_id.as_str(), completion)?;
            }
            return Ok(());
        }
        self.append_agent_trace_turn_event(
            &state.execution_pane_id,
            settled_turn_id,
            &format!("loop continuation failed reason={}", error.message()),
        )?;
        self.append_agent_status_text_to_terminal_buffer(
            &state.invoking_pane_id,
            &format!(
                "loop: stopped after iteration {} because the next iteration could not start: {}",
                completed_iteration,
                error.message()
            ),
        )?;
        Ok(())
    }
}
