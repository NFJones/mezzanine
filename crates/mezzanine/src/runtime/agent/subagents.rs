//! Runtime agent subagent orchestration helpers.
//!
//! This module owns MAAP subagent spawning, joined-child dependencies, MMP task
//! status/result delivery, and terminal subagent cleanup. It keeps parent-child
//! lifecycle coordination out of the main runtime agent facade.

use mez_agent::{
    MacroRunPhase, MacroStepTaskResult, SchedulerErrorKind,
    outcome::{RuntimeSpawnAgentDenialReason, runtime_spawn_agent_denial_reason},
};

use super::{
    ActionResult, ActionStatus, AgentAction, AgentActionPayload, AgentTurnExecution,
    AgentTurnRecord, AgentTurnState, AuditActor, AuditRecord, Envelope, EventKind,
    JoinedSubagentDependency, MezError, PaneId, Recipient, Result, RuntimeAgentLoopCompletion,
    RuntimeAgentLoopSettlement, RuntimeSessionService, SubagentSpawnRequest, SubagentWaitPolicy,
    TaskResultPayload, TaskState, TaskStatusPayload, TerminalResultDisposition,
    current_unix_seconds, json_escape, runtime_agent_terminal_preview,
    runtime_agent_turn_state_from_action_results, runtime_agent_turn_state_name,
    runtime_cooperation_mode, runtime_cooperation_mode_name,
    runtime_execution_ready_for_provider_continuation, runtime_mezzanine_error_code,
    runtime_pane_by_id, runtime_spawn_json_agent_and_turn, runtime_subagent_display_label,
    runtime_subagent_placement_mode, runtime_subagent_result_status_label,
    runtime_subagent_spawn_request, runtime_task_state_suffix, subagent_task_output_for_execution,
};
use crate::runtime::PaneCloseLifecycleOrigin;
use crate::runtime::control::runtime_bridge_extension_fields;
use crate::runtime::control::{RuntimeOrderedForkWork, RuntimeSubagentSpawnProgress};

type OrderedSpawnRoute<'a> = (
    &'a crate::runtime::agent_state::RuntimeProviderPersistenceIssuance,
    Option<mez_transcript_store::SubagentForkTargetLease>,
);

/// The terminal identity and observer policy of this synchronous result publication.
#[derive(Clone, Copy)]
struct TaskResultPublication {
    state: Option<AgentTurnState>,
    origin: PaneCloseLifecycleOrigin,
}

impl TaskResultPublication {
    fn ordinary(state: Option<AgentTurnState>) -> Self {
        Self {
            state,
            origin: PaneCloseLifecycleOrigin::Ordinary,
        }
    }
}

/// Maximum routed result idempotency keys retained by the runtime actor.
const SETTLED_ROUTED_PARENT_RESULT_LIMIT: usize = 4096;
/// Maximum terminal subagent result idempotency keys retained by the runtime actor.
const SETTLED_SUBAGENT_RESULT_LIMIT: usize = 4096;
/// Maximum execution-aware terminal settlement claims retained by the runtime actor.
const TERMINAL_RESULT_DISPOSITION_LIMIT: usize = 4096;

/// Child identity captured from a spawn response after the child was allocated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpawnedSubagentChild {
    /// Runtime agent id of the created child.
    child_agent_id: String,
    /// Child turn id, when the spawn created an initial turn.
    child_turn_id: Option<String>,
}

/// Whether one `spawn_agent` action had already allocated its child on failure.
///
/// The MAAP action wrapper needs this fact because a failure after allocation
/// must never report the contradicting `child_created: false` evidence.
#[derive(Debug)]
pub(crate) enum SpawnActionAllocation {
    /// No child pane, declaration, turn, or lineage entry existed yet.
    None,
    /// The child already existed; the identity is retained when the spawn
    /// response could be decoded.
    Allocated(Option<SpawnedSubagentChild>),
}

/// Error raised while executing one MAAP `spawn_agent` action.
///
/// Carrying the allocation state lets the action wrapper emit accurate
/// `child_created` evidence instead of always claiming no child exists.
#[derive(Debug)]
pub(crate) struct SpawnActionExecutionError {
    error: Box<MezError>,
    allocation: SpawnActionAllocation,
}

impl SpawnActionExecutionError {
    /// Records a failure raised before any child state existed.
    fn before_allocation(error: MezError) -> Self {
        Self {
            error: Box::new(error),
            allocation: SpawnActionAllocation::None,
        }
    }

    /// Records a failure raised after the child already existed.
    fn after_allocation(error: MezError, child: Option<SpawnedSubagentChild>) -> Self {
        Self {
            error: Box::new(error),
            allocation: SpawnActionAllocation::Allocated(child),
        }
    }

    fn kind(&self) -> crate::error::MezErrorKind {
        self.error.kind()
    }

    fn message(&self) -> &str {
        self.error.message()
    }

    fn allocation(&self) -> &SpawnActionAllocation {
        &self.allocation
    }
}

impl From<MezError> for SpawnActionExecutionError {
    fn from(error: MezError) -> Self {
        Self::before_allocation(error)
    }
}

/// Decodes the allocated child identity from a successful spawn response.
fn runtime_spawn_action_child_snapshot(spawn_json: &str) -> Option<SpawnedSubagentChild> {
    let value = serde_json::from_str::<serde_json::Value>(spawn_json).ok()?;
    let agent = value.get("agent")?;
    let child_agent_id = agent.get("id")?.as_str()?.to_string();
    let child_turn_id = value
        .get("turn")
        .filter(|turn| !turn.is_null())
        .and_then(|turn| turn.get("id"))
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned);
    Some(SpawnedSubagentChild {
        child_agent_id,
        child_turn_id,
    })
}

/// Formats `child_created` evidence for one failed spawn action result.
///
/// A failure before allocation reports no child. A failure after allocation
/// names the existing child and asks the parent to reconcile to it rather than
/// spawning a duplicate.
fn runtime_spawn_action_child_evidence(allocation: &SpawnActionAllocation) -> String {
    match allocation {
        SpawnActionAllocation::None => {
            r#""child_created":false,"child_agent_id":null,"reconcile":null"#.to_string()
        }
        SpawnActionAllocation::Allocated(Some(child)) => format!(
            r#""child_created":true,"child_agent_id":"{}","child_turn_id":{},"reconcile":"existing_child""#,
            json_escape(&child.child_agent_id),
            child
                .child_turn_id
                .as_deref()
                .map(|turn_id| format!(r#""{}""#, json_escape(turn_id)))
                .unwrap_or_else(|| "null".to_string())
        ),
        SpawnActionAllocation::Allocated(None) => {
            r#""child_created":true,"child_agent_id":null,"child_turn_id":null,"reconcile":"existing_child""#.to_string()
        }
    }
}

/// Converts controller-owned loop completion metadata into the ordinary join shape.
fn joined_dependency_from_loop_completion(
    completion: RuntimeAgentLoopCompletion,
) -> JoinedSubagentDependency {
    JoinedSubagentDependency {
        parent_turn_id: completion.parent_turn_id,
        parent_action_id: completion.parent_action_id,
        child_turn_id: completion.child_turn_id,
        child_agent_id: completion.child_agent_id,
        child_display_name: completion.child_display_name,
        budget_root: completion.budget_root,
    }
}

impl RuntimeSessionService {
    /// Records which subsystem owns one terminal result before generic cleanup runs.
    fn record_terminal_result_disposition(
        &mut self,
        turn_id: &str,
        disposition: TerminalResultDisposition,
    ) {
        self.agent
            .terminal_result_dispositions
            .insert(turn_id.to_string(), disposition);
        while self.agent.terminal_result_dispositions.len() > TERMINAL_RESULT_DISPOSITION_LIMIT {
            self.agent.terminal_result_dispositions.pop_first();
        }
    }

    /// Reports whether execution-aware settlement already claimed this terminal turn.
    pub(crate) fn terminal_result_claimed_by_execution(&self, turn_id: &str) -> bool {
        self.agent
            .terminal_result_dispositions
            .contains_key(turn_id)
    }

    /// Returns the execution-aware settlement already recorded for one turn.
    ///
    /// A duplicate terminal delivery reports the disposition it already
    /// produced instead of advancing a loop controller, replacing a pending
    /// continuation, or re-emitting a retained result.
    pub(crate) fn terminal_result_disposition(
        &self,
        turn_id: &str,
    ) -> Option<TerminalResultDisposition> {
        self.agent
            .terminal_result_dispositions
            .get(turn_id)
            .copied()
    }

    /// Records a routed parent result idempotency key within a bounded set.
    fn record_settled_routed_parent_result(&mut self, turn_id: &str) {
        self.agent
            .settled_routed_parent_result_turns
            .insert(turn_id.to_string());
        while self.agent.settled_routed_parent_result_turns.len()
            > SETTLED_ROUTED_PARENT_RESULT_LIMIT
        {
            self.agent.settled_routed_parent_result_turns.pop_first();
        }
    }

    /// Records a terminal subagent result after its parent handoff commits.
    fn record_settled_subagent_result(&mut self, turn_id: &str) {
        self.agent
            .settled_subagent_result_turns
            .insert(turn_id.to_string());
        while self.agent.settled_subagent_result_turns.len() > SETTLED_SUBAGENT_RESULT_LIMIT {
            self.agent.settled_subagent_result_turns.pop_first();
        }
    }

    /// Clears joined-subagent dependencies owned by or waiting on a turn.
    pub(crate) fn clear_joined_subagent_dependencies_for_turn(&mut self, turn_id: &str) {
        let active_loop_agent = self
            .agent
            .agent_loop_turns
            .get(turn_id)
            .map(|loop_turn| format!("agent-{}", loop_turn.pane_id));
        self.agent
            .joined_subagent_dependencies
            .retain(|child_turn_id, dependency| {
                active_loop_agent.as_ref().is_some_and(|agent_id| {
                    dependency.child_turn_id == turn_id
                        && dependency.child_agent_id == *agent_id
                        && self
                            .agent
                            .agent_loop_by_pane
                            .contains_key(agent_id.strip_prefix("agent-").unwrap_or_default())
                }) || (child_turn_id != turn_id
                    && dependency.parent_turn_id != turn_id
                    && dependency.child_turn_id != turn_id)
            });
        self.prune_joined_parent_execution_custody();
    }

    /// Projects only positively owned joined results, including live transfers.
    /// This does not account for the parent's archive or the child's native
    /// cleanup. Absence of a live result owner is not proof of settlement.
    pub(in crate::runtime::agent) fn pending_budget_joined_result_roots(
        &self,
    ) -> impl Iterator<Item = &super::token_budget::activity::RootKey> {
        let state = &self.agent;
        state
            .joined_subagent_dependencies
            .values()
            .chain(
                state
                    .pending_interrupted_subagent_redirections
                    .values()
                    .filter_map(|redirection| redirection.joined_dependency.as_ref()),
            )
            .filter_map(|dependency| dependency.budget_root.as_ref())
            .chain(
                state
                    .agent_loops_by_id
                    .values()
                    .filter_map(|agent_loop| agent_loop.completion.as_ref())
                    .chain(state.routed_loop_completions_by_parent_turn.values())
                    .filter_map(|completion| completion.budget_root.as_ref()),
            )
    }

    #[cfg(test)]
    pub(crate) fn budget_joined_result_pending_for_tests(&self, root: &(String, String)) -> bool {
        self.pending_budget_joined_result_roots()
            .any(|owner| owner == root)
    }

    /// Reports whether one joined dependency still has correlated child work.
    ///
    /// Ordinary delegation is live only while its exact spawned turn is live.
    /// Logical loops may replace that first turn with later iterations, so a
    /// continuation counts only when the loop completion still identifies the
    /// same parent action and a live loop-owned turn exists for that controller.
    pub(crate) fn joined_subagent_dependency_has_live_child(
        &self,
        dependency: &JoinedSubagentDependency,
    ) -> bool {
        let exact_turn_is_live = self.agent_turn_ledger().turns().iter().any(|turn| {
            turn.turn_id == dependency.child_turn_id
                && turn.agent_id == dependency.child_agent_id
                && matches!(
                    turn.state,
                    AgentTurnState::Queued | AgentTurnState::Running | AgentTurnState::Blocked
                )
        });
        if exact_turn_is_live {
            return true;
        }
        if self
            .agent
            .pending_interrupted_subagent_redirections
            .values()
            .any(|redirection| {
                redirection
                    .joined_dependency
                    .as_ref()
                    .is_some_and(|pending| pending == dependency)
            })
        {
            return true;
        }
        self.agent.agent_loops_by_id.values().any(|state| {
            state.completion.as_ref().is_some_and(|completion| {
                completion.parent_turn_id == dependency.parent_turn_id
                    && completion.parent_action_id == dependency.parent_action_id
                    && completion.child_turn_id == dependency.child_turn_id
                    && completion.child_agent_id == dependency.child_agent_id
                    && self.loop_has_live_joined_work(&state.loop_id, completion)
            })
        })
    }

    fn loop_has_live_joined_work(
        &self,
        loop_id: &str,
        completion: &RuntimeAgentLoopCompletion,
    ) -> bool {
        self.agent.agent_loop_turns.iter().any(|(turn_id, work)| {
            work.loop_id == loop_id
                && self.agent_turn_ledger().turn(turn_id).is_some_and(|turn| {
                    turn.agent_id == completion.child_agent_id
                        && matches!(
                            turn.state,
                            AgentTurnState::Queued
                                | AgentTurnState::Running
                                | AgentTurnState::Blocked
                        )
                })
        })
    }

    /// Reports whether the parent still owns a scheduler dependency wait.
    fn joined_subagent_parent_is_waiting(&self, parent_turn_id: &str) -> bool {
        self.agent_turn_ledger()
            .turns()
            .iter()
            .any(|turn| turn.turn_id == parent_turn_id && turn.state == AgentTurnState::Blocked)
            && self
                .agent
                .agent_scheduler
                .waiting_turns()
                .any(|work| work.turn_id == parent_turn_id)
    }

    /// Rebuilds joined dependencies from waiting parents persisted spawn results.
    ///
    /// The parent execution is the durable correlation record: every running
    /// joined spawn result contains the exact parent action, child turn, and
    /// child agent identities. The child-keyed map is only a runtime index and
    /// may be cleared when a terminal child pane disappears before handoff.
    fn persisted_waiting_parent_joined_dependencies(&self) -> Vec<JoinedSubagentDependency> {
        let mut dependencies = std::collections::BTreeMap::new();
        for dependency in self.agent.joined_subagent_dependencies.values() {
            if !self.joined_subagent_parent_is_waiting(&dependency.parent_turn_id) {
                continue;
            }
            let action_is_running = self
                .joined_execution_sources_for_parent(&dependency.parent_turn_id)
                .into_iter()
                .any(|execution| {
                    execution.action_results.iter().any(|result| {
                        result.action_id.as_str() == dependency.parent_action_id.as_str()
                            && result.status == ActionStatus::Running
                    })
                });
            if action_is_running {
                dependencies.insert(
                    (
                        dependency.parent_turn_id.clone(),
                        dependency.parent_action_id.clone(),
                    ),
                    dependency.clone(),
                );
            }
        }
        for parent in self.agent_turn_ledger().turns().iter().filter(|turn| {
            turn.state == AgentTurnState::Blocked
                && self
                    .agent
                    .agent_scheduler
                    .waiting_turns()
                    .any(|work| work.turn_id == turn.turn_id)
        }) {
            for result in self
                .joined_execution_sources_for_parent(&parent.turn_id)
                .into_iter()
                .flat_map(|execution| execution.action_results.iter())
                .filter(|result| {
                    result.action_type == "spawn_agent" && result.status == ActionStatus::Running
                })
            {
                let Some(structured) = result.structured_content_json.as_deref() else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<serde_json::Value>(structured) else {
                    continue;
                };
                if value.get("join_policy").and_then(serde_json::Value::as_str) != Some("join") {
                    continue;
                }
                let Some(child_turn_id) = value
                    .get("child_turn_id")
                    .and_then(serde_json::Value::as_str)
                else {
                    continue;
                };
                let Some(child_agent_id) = value
                    .get("child_agent_id")
                    .and_then(serde_json::Value::as_str)
                else {
                    continue;
                };
                let mut dependency = JoinedSubagentDependency {
                    parent_turn_id: parent.turn_id.clone(),
                    parent_action_id: result.action_id.clone(),
                    child_turn_id: child_turn_id.to_string(),
                    child_agent_id: child_agent_id.to_string(),
                    child_display_name: value
                        .get("child_display_name")
                        .and_then(serde_json::Value::as_str)
                        .map(ToString::to_string),
                    budget_root: None,
                };
                let key = (parent.turn_id.clone(), result.action_id.clone());
                // Canonical source still repairs a stale volatile index. Only
                // custody transferred by validated native child redirection
                // may supersede the source's original accepted child attempt.
                if !dependencies
                    .get(&key)
                    .is_some_and(|current| self.joined_dependency_has_redirected_custody(current))
                {
                    if let Some(current) = dependencies.get(&key).filter(|current| {
                        current.child_turn_id == dependency.child_turn_id
                            && current.child_agent_id == dependency.child_agent_id
                    }) {
                        dependency.budget_root = current.budget_root.clone();
                    }
                    dependencies.insert(key, dependency);
                }
            }
        }
        dependencies.into_values().collect()
    }

    /// Returns the terminal child result correlated with a waiting join.
    ///
    /// Ordinary delegation settles only from the exact spawned turn. A logical
    /// loop is the sole exception: when that exact turn was explicitly retained
    /// by the loop controller, recovery may use the latest terminal turn from
    /// the same child agent after all correlated loop work has stopped.
    fn terminal_joined_subagent_child(
        &self,
        dependency: &JoinedSubagentDependency,
    ) -> Option<AgentTurnRecord> {
        if !self.joined_subagent_parent_is_waiting(&dependency.parent_turn_id)
            || self.joined_subagent_dependency_has_live_child(dependency)
        {
            return None;
        }
        let exact = self.agent_turn_ledger().turns().iter().find(|turn| {
            turn.turn_id == dependency.child_turn_id
                && turn.agent_id == dependency.child_agent_id
                && matches!(
                    turn.state,
                    AgentTurnState::Completed
                        | AgentTurnState::Failed
                        | AgentTurnState::Interrupted
                )
        });
        if !self
            .agent
            .terminal_result_dispositions
            .get(&dependency.child_turn_id)
            .is_some_and(|disposition| *disposition == TerminalResultDisposition::RetainedByLoop)
        {
            return exact.cloned();
        }
        self.agent_turn_ledger()
            .turns()
            .iter()
            .rev()
            .find(|turn| {
                turn.agent_id == dependency.child_agent_id
                    && matches!(
                        turn.state,
                        AgentTurnState::Completed
                            | AgentTurnState::Failed
                            | AgentTurnState::Interrupted
                    )
            })
            .cloned()
            .or_else(|| exact.cloned())
    }

    /// Reports whether a terminal child result needs joined-parent recovery.
    pub(crate) fn terminal_joined_subagent_result_recovery_needed(&self) -> bool {
        self.persisted_waiting_parent_joined_dependencies()
            .iter()
            .any(|dependency| !self.joined_subagent_dependency_has_live_child(dependency))
    }

    /// Reconciles terminal child settlement when its parent handoff was missed.
    ///
    /// Recovery derives correlation from the waiting parent's persisted action
    /// result, restores a missing child index, then directly reuses ordinary
    /// joined settlement. It intentionally does not use the generic state-only
    /// emitter: an earlier loop iteration may have claimed terminal lifecycle
    /// ownership while the logical child's final parent handoff is still due.
    pub(crate) fn recover_terminal_joined_subagent_results(&mut self) -> Result<usize> {
        let candidates = self
            .persisted_waiting_parent_joined_dependencies()
            .into_iter()
            .filter(|dependency| !self.joined_subagent_dependency_has_live_child(dependency))
            .map(|dependency| {
                let child = self.terminal_joined_subagent_child(&dependency);
                (dependency, child)
            })
            .collect::<Vec<_>>();
        let mut recovered = 0usize;
        for (dependency, child) in candidates {
            self.agent
                .joined_subagent_dependencies
                .retain(|_, existing| {
                    existing.parent_turn_id != dependency.parent_turn_id
                        || existing.parent_action_id != dependency.parent_action_id
                });
            self.agent
                .joined_subagent_dependencies
                .insert(dependency.child_turn_id.clone(), dependency.clone());
            self.prune_joined_parent_execution_custody();
            if let Some(child) = child {
                let success = child.state == AgentTurnState::Completed;
                let summary = if success {
                    "subagent task completed"
                } else if child.state == AgentTurnState::Interrupted {
                    "subagent task interrupted"
                } else {
                    "subagent task failed"
                };
                let output = self
                    .agent_turn_executions()
                    .get(&child.turn_id)
                    .map(subagent_task_output_for_execution)
                    .unwrap_or_else(|| format!("{summary} before joined-result handoff"));
                self.emit_subagent_task_result_with_dependency(
                    &child,
                    Some(dependency.clone()),
                    success,
                    summary,
                    &output,
                    TaskResultPublication::ordinary(None),
                )?;
                if !self
                    .agent
                    .joined_subagent_dependencies
                    .contains_key(&dependency.child_turn_id)
                {
                    self.close_terminal_subagent_pane_if_pending(&child)?;
                    recovered = recovered.saturating_add(1);
                }
                continue;
            }

            if let Err(error) = self.resolve_joined_subagent_dependency_record(
                &dependency,
                false,
                "subagent task state was lost",
                "the child has no live work or retained terminal result",
                PaneCloseLifecycleOrigin::Ordinary,
            ) {
                let fallback_pane_id = self
                    .agent_turn_ledger()
                    .turns()
                    .iter()
                    .find(|turn| turn.turn_id == dependency.parent_turn_id)
                    .map(|turn| turn.pane_id.clone())
                    .unwrap_or_default();
                self.fail_joined_parent_settlement(
                    &fallback_pane_id,
                    &dependency,
                    &error,
                    PaneCloseLifecycleOrigin::Ordinary,
                )?;
            }
            if !self
                .agent
                .joined_subagent_dependencies
                .contains_key(&dependency.child_turn_id)
            {
                recovered = recovered.saturating_add(1);
            }
        }
        Ok(recovered)
    }

    /// Reports whether a running parent execution is waiting on a live joined
    /// subagent dependency.
    ///
    /// A running `spawn_agent` action only represents progress when it still
    /// maps to the child turn that was created for that specific parent action.
    /// Stale action results without a live dependency must not mask a stranded
    /// parent turn.
    pub(crate) fn execution_waiting_for_live_joined_subagents(
        &self,
        parent_turn_id: &str,
        execution: &AgentTurnExecution,
    ) -> bool {
        execution.terminal_state == AgentTurnState::Running
            && execution.action_results.iter().any(|result| {
                result.action_type == "spawn_agent"
                    && self.action_result_has_live_join(parent_turn_id, result)
            })
    }

    /// The exact child dependency or macro loop controller protects only its
    /// own issued result slot, never an unissued sibling.
    pub(super) fn action_result_has_live_join(
        &self,
        parent_turn_id: &str,
        result: &ActionResult,
    ) -> bool {
        result.turn_id == parent_turn_id
            && matches!(result.action_type, "spawn_agent" | "send_message")
            && result.status == ActionStatus::Running
            && (self
                .agent
                .joined_subagent_dependencies
                .values()
                .any(|dependency| {
                    dependency.parent_turn_id == parent_turn_id
                        && dependency.parent_action_id == result.action_id
                        && self.joined_subagent_dependency_has_live_child(dependency)
                })
                || (result.action_type == "send_message"
                    && self.agent.agent_loops_by_id.values().any(|state| {
                        state.completion.as_ref().is_some_and(|completion| {
                            completion.parent_turn_id == parent_turn_id
                                && completion.parent_action_id == result.action_id
                                && self.loop_has_live_joined_work(&state.loop_id, completion)
                        })
                    })))
    }

    /// Reconstructs a missing joined-child record from the persisted parent result.
    ///
    /// The running spawn result is durable execution evidence tying one parent
    /// action to one child identity. Rebuilding the controller index from that
    /// evidence lets terminal delivery repair an interrupted or lost in-memory
    /// dependency without guessing from lineage alone.
    fn reconstruct_joined_dependency_for_child(
        &mut self,
        child_turn: &AgentTurnRecord,
    ) -> Result<Option<JoinedSubagentDependency>> {
        let Some(parent_agent_id) = self.subagent_task_result_parent_agent_id(child_turn) else {
            return Ok(None);
        };
        let parent_turns = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| {
                turn.agent_id == parent_agent_id
                    && matches!(
                        turn.state,
                        AgentTurnState::Running | AgentTurnState::Blocked
                    )
            })
            .cloned()
            .collect::<Vec<_>>();
        let mut candidates = Vec::new();
        for parent_turn in parent_turns {
            for result in self
                .joined_execution_sources_for_parent(&parent_turn.turn_id)
                .into_iter()
                .flat_map(|execution| execution.action_results.iter())
                .filter(|result| {
                    result.action_type == "spawn_agent" && result.status == ActionStatus::Running
                })
            {
                let Some(structured) = result.structured_content_json.as_deref() else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<serde_json::Value>(structured) else {
                    continue;
                };
                if value.get("join_policy").and_then(serde_json::Value::as_str) != Some("join") {
                    continue;
                }
                let persisted_child_turn = value
                    .get("child_turn_id")
                    .and_then(serde_json::Value::as_str);
                let persisted_child_agent = value
                    .get("child_agent_id")
                    .and_then(serde_json::Value::as_str);
                if persisted_child_turn.is_none() && persisted_child_agent.is_none() {
                    continue;
                }
                if persisted_child_turn
                    .is_some_and(|turn_id| turn_id != child_turn.turn_id.as_str())
                    || persisted_child_agent
                        .is_some_and(|agent_id| agent_id != child_turn.agent_id.as_str())
                {
                    continue;
                }
                let child_display_name = value
                    .get("child_display_name")
                    .and_then(serde_json::Value::as_str)
                    .map(ToString::to_string)
                    .or_else(|| {
                        self.subagent_lineage(&child_turn.agent_id)
                            .map(|lineage| lineage.display_name.clone())
                    });
                candidates.push((
                    parent_turn.turn_id.clone(),
                    parent_turn.pane_id.clone(),
                    result.action_id.clone(),
                    child_display_name,
                ));
            }
        }
        if candidates.len() > 1 {
            return Err(MezError::invalid_state(format!(
                "terminal subagent `{}` matches multiple joined parent actions",
                child_turn.turn_id
            )));
        }
        let Some((parent_turn_id, parent_pane_id, parent_action_id, child_display_name)) =
            candidates.pop()
        else {
            return Ok(None);
        };
        let dependency = JoinedSubagentDependency {
            parent_turn_id: parent_turn_id.clone(),
            parent_action_id,
            child_turn_id: child_turn.turn_id.clone(),
            child_agent_id: child_turn.agent_id.clone(),
            child_display_name,
            budget_root: None,
        };
        self.agent
            .joined_subagent_dependencies
            .insert(child_turn.turn_id.clone(), dependency.clone());
        self.append_agent_trace_turn_event(
            &parent_pane_id,
            &parent_turn_id,
            &format!(
                "joined_subagent_dependency reconstructed child_turn={} child_agent={}",
                child_turn.turn_id, child_turn.agent_id
            ),
        )?;
        Ok(Some(dependency))
    }

    /// Requeues a dependency-waiting parent once its stored execution is ready.
    ///
    /// The scheduler wait and blocked ledger state are independent durable
    /// records. This idempotent operation moves only a matching dependency wait
    /// through normal scheduler reacquisition, which resumes the ledger and
    /// queues provider continuation when capacity becomes available.
    pub(crate) fn resume_dependency_wait_if_ready(
        &mut self,
        parent_turn_id: &str,
        reason: &str,
    ) -> Result<bool> {
        self.ensure_completion_required_gates_ready(parent_turn_id)?;
        // A failed optional display handoff retains its original response. The
        // existing ready-dependency recovery retries reacquisition after paint
        // custody drains, without replaying child results or required gates.
        if self
            .presentation
            .agent_provider_log_handoffs
            .keys()
            .any(|key| key.1 == parent_turn_id)
        {
            return Ok(false);
        }
        if !self.completion_dependency_reacquisition_ready(parent_turn_id) {
            return Ok(false);
        }
        let Some(parent_turn) = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == parent_turn_id)
            .cloned()
        else {
            return Ok(false);
        };
        if parent_turn.state != AgentTurnState::Blocked
            || !self
                .agent
                .agent_scheduler
                .waiting_turns()
                .any(|work| work.turn_id == parent_turn_id)
        {
            return Ok(false);
        }
        if !self.prepare_completion_dependency_reacquisition(parent_turn_id)? {
            return Ok(false);
        }
        match self.agent.agent_scheduler.requeue_waiting(parent_turn_id) {
            Ok(_) => {}
            Err(error) if error.kind() == SchedulerErrorKind::QueueFull => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        let trace = self.append_agent_trace_turn_event(
            &parent_turn.pane_id,
            parent_turn_id,
            &format!("scheduler waiting -> queued reason={reason} capacity=reacquire"),
        );
        self.note_completion_optional_error(parent_turn_id, trace);
        let status = self.append_agent_status_text_to_terminal_buffer(
            &parent_turn.pane_id,
            "agent: dependency results received; continuing",
        );
        self.note_completion_optional_error(parent_turn_id, status);
        self.start_ready_agent_turns()?;
        Ok(true)
    }

    /// Executes any provider-produced MAAP `spawn_agent` actions in a running
    /// turn and rewrites their planned running results to terminal action
    /// results. Successful spawns create the child pane, child turn, MMP task
    /// status, and audit record through the shared runtime spawn helper;
    /// failures are returned as action-level errors so the parent turn can be
    /// transcripted normally.
    #[cfg(test)]
    pub(crate) fn execute_running_spawn_actions_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        self.execute_running_spawn_actions_for_turn_with_fork(turn, execution, None)
    }

    /// Settles fork actions from a checked worker result in action order.
    pub(crate) fn execute_running_spawn_actions_for_turn_with_fork(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
        prepared_fork: Option<(
            &crate::runtime::control::RuntimeSubagentForkReadWork,
            &Result<crate::runtime::control::RuntimeSubagentForkSnapshot>,
        )>,
    ) -> Result<usize> {
        if execution.terminal_state != AgentTurnState::Running {
            return Ok(0);
        }
        let Some(batch) = execution.response.action_batch.clone() else {
            return Ok(0);
        };
        let mut executed = 0usize;
        for index in 0..execution.action_results.len() {
            if execution.action_results[index].status != ActionStatus::Running
                || execution.action_results[index].action_type != "spawn_agent"
            {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == execution.action_results[index].action_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("running spawn result does not match an action")
                })?;
            self.execute_spawn_action_step(
                turn,
                execution,
                index,
                &action,
                false,
                prepared_fork,
                None,
            )?;
            executed = executed.saturating_add(1);
        }
        self.finish_spawn_action_family(turn, execution)?;
        Ok(executed)
    }

    /// Executes one original result slot, preserving any actual allocation
    /// evidence even if header publication fails after result assignment.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_spawn_action_step(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
        index: usize,
        action: &AgentAction,
        budget_claimed: bool,
        prepared_fork: Option<(
            &crate::runtime::control::RuntimeSubagentForkReadWork,
            &Result<crate::runtime::control::RuntimeSubagentForkSnapshot>,
        )>,
        route: Option<OrderedSpawnRoute<'_>>,
    ) -> Result<Option<Box<RuntimeOrderedForkWork>>> {
        if !self.queue_ordered_provider_header(&turn.pane_id, execution, action)? {
            self.append_agent_status_text_to_terminal_buffer(&turn.pane_id, "agent: spawn agent")?;
        }
        let prepared = match (&action.payload, prepared_fork) {
            (
                AgentActionPayload::SpawnAgent {
                    session_mode: Some(mez_agent::SubagentSessionMode::Fork),
                    ..
                },
                Some((work, snapshot)),
            ) => Some(snapshot.as_ref().map(|snapshot| (work, snapshot.clone()))),
            _ => None,
        };
        let outcome = match prepared {
            _ if route.as_ref().is_some_and(|(issuance, lease)| {
                !budget_claimed
                    || issuance
                        .fork_spawn_route()
                        .is_none_or(|route| route.action_id != action.id)
                    || lease.is_none()
                    || !matches!(prepared, Some(Ok(_)))
            }) =>
            {
                Err(SpawnActionExecutionError::before_allocation(
                    MezError::conflict("fork action no longer matches its ordered storage scope"),
                ))
            }
            Some(Ok(snapshot)) => self.prepare_spawn_action_for_turn(
                turn,
                action,
                Some(snapshot),
                budget_claimed,
                route.and_then(|(issuance, lease)| lease.map(|lease| (issuance, lease))),
            ),
            Some(Err(error)) => Err(SpawnActionExecutionError::before_allocation(
                MezError::invalid_state(format!(
                    "fork history preparation failed: {}",
                    error.message()
                )),
            )),
            None => self.prepare_spawn_action_for_turn(turn, action, None, budget_claimed, None),
        };
        let outcome = match outcome {
            Ok(RuntimeSubagentSpawnProgress::Publish(work)) => return Ok(Some(work)),
            Ok(RuntimeSubagentSpawnProgress::Complete(json)) => {
                self.finish_spawn_action_for_turn(turn, action, json)
            }
            Err(error) => Err(error),
        };
        self.publish_spawn_action_result(turn, execution, index, action, outcome)?;
        Ok(None)
    }

    /// Records the original spawn occurrence after allocation or refusal.
    pub(super) fn publish_spawn_action_result(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
        index: usize,
        action: &AgentAction,
        outcome: std::result::Result<ActionResult, SpawnActionExecutionError>,
    ) -> Result<()> {
        execution.action_results[index] = match outcome {
            Ok(result) => result,
            Err(spawn_error) => {
                let status = if spawn_error.kind() == crate::error::MezErrorKind::Forbidden {
                    ActionStatus::Denied
                } else {
                    ActionStatus::Failed
                };
                let error_code = runtime_mezzanine_error_code(spawn_error.kind());
                let diagnostic = spawn_error.message().to_string();
                let evidence = runtime_spawn_action_child_evidence(spawn_error.allocation());
                let mut result =
                    ActionResult::failed(turn, action, status, error_code, diagnostic.clone())?;
                if runtime_spawn_agent_denial_reason(&diagnostic)
                    == Some(RuntimeSpawnAgentDenialReason::Depth)
                {
                    let guidance = "no child was created; maximum delegation depth reached; do not retry spawn_agent or bypass or increase the limit; complete the remaining work directly with non-delegating actions; report a concrete blocker only if direct execution is unavailable.";
                    result
                        .content
                        .push(mez_agent::ActionContentBlock::text(guidance));
                    result.structured_content_json = Some(format!(
                        r#"{{"spawn":null,"delivery_status":"failed",{},"reason":"{}","guidance":"{}","error":{{"code":"{}","message":"{}"}}}}"#,
                        evidence,
                        json_escape(&diagnostic),
                        json_escape(guidance),
                        error_code,
                        json_escape(&diagnostic)
                    ));
                } else {
                    result.structured_content_json = Some(format!(
                        r#"{{"spawn":null,"delivery_status":"failed",{},"error":{{"code":"{}","message":"{}"}}}}"#,
                        evidence,
                        error_code,
                        json_escape(&diagnostic)
                    ));
                }
                result
            }
        };
        #[cfg(test)]
        self.take_config_phase_fault_for_tests(&turn.turn_id, "spawn_publication")?;
        self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
        Ok(())
    }

    /// Runs once after the ordered spawn pass, never as part of one sibling's
    /// allocation. A joined child may still own a Running action result.
    pub(super) fn finish_spawn_action_family(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<()> {
        if execution.action_results.iter().any(|result| {
            result.action_type == "spawn_agent" && result.status == ActionStatus::Running
        }) {
            execution.final_turn = false;
        }
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        if execution.terminal_state == AgentTurnState::Running
            && runtime_execution_ready_for_provider_continuation(execution)
        {
            for result in execution
                .action_results
                .iter()
                .filter(|result| result.action_type == "spawn_agent")
            {
                self.append_action_result_context_if_absent(&turn.turn_id, result)?;
            }
            if self.completion_owns_transcript_policy(&turn.turn_id) {
                self.agent_turn_executions_mut()
                    .insert(turn.turn_id.clone(), execution.clone());
            }
            self.admit_completion_provider_continuation(&turn.turn_id)?;
        }
        Ok(())
    }

    /// Executes pending `close_agent` actions for caller-owned persistent children.
    pub(crate) fn execute_running_close_agent_actions_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        if execution.terminal_state != AgentTurnState::Running
            && !self.search_local_suffix_owns_capacity(turn, execution)
        {
            return Ok(0);
        }
        let Some(batch) = execution.response.action_batch.clone() else {
            return Ok(0);
        };
        let mut executed = 0usize;
        for index in 0..execution.action_results.len() {
            if execution.action_results[index].status != ActionStatus::Running
                || execution.action_results[index].action_type != "close_agent"
            {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == execution.action_results[index].action_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("running close result does not match an action")
                })?;
            execution.action_results[index] =
                self.execute_close_agent_action_for_turn(turn, &action, false)?;
            executed = executed.saturating_add(1);
        }
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        Ok(executed)
    }

    /// Closes only an exact live owned child, never a pane selected by stale
    /// persistent metadata. Existing cleanup capabilities qualify native and
    /// sealed owned-loop continuity; saved lineage or matching IDs cannot.
    /// Rejections precede all signal, task, layout, scope and identity effects.
    pub(super) fn execute_close_agent_action_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        budget_claimed: bool,
    ) -> Result<ActionResult> {
        let AgentActionPayload::CloseAgent { agent_id } = &action.payload else {
            return Err(MezError::invalid_args(
                "subagent close execution requires a close_agent action",
            ));
        };
        let unavailable = || {
            ActionResult::failed(
                turn,
                action,
                ActionStatus::Rejected,
                "unavailable",
                "persistent child is unavailable; refresh list_agents with agent_type=subagent or all; verify a persistent child owned by the current parent conversation and retry once with a verified target; otherwise abandon the close and continue useful work or report a concrete cleanup limitation. Do not repeat an unchanged unavailable close, guess identifiers, widen scope, bypass ownership, or claim closure. Discovery is not authority; execution revalidates live ownership.",
            )
        };
        if runtime_agent_pane_id(&turn.agent_id).is_none_or(|pane| pane.as_str() != turn.pane_id)
            || self.find_pane_descriptor(&turn.pane_id).is_none()
            || self
                .agent_shell_store()
                .get(&turn.pane_id)
                .is_none_or(|shell| shell.session_id != turn.conversation_id)
        {
            return Ok(unavailable()?);
        }
        let Some(persistent) = self.persistent_subagent(agent_id).cloned() else {
            let already_closed =
                self.retired_persistent_subagent(agent_id)
                    .is_some_and(|retired| {
                        !retired.close_authority_revoked
                            && retired.parent_agent_id == turn.agent_id
                            && retired.parent_conversation_id == turn.conversation_id
                            && self.persistent_close_target_is_absent(agent_id)
                    });
            if already_closed {
                return Ok(ActionResult::succeeded(
                    turn,
                    action,
                    vec!["persistent child was already closed".to_string()],
                    Some(serde_json::json!({"closed": false, "agent_id": agent_id}).to_string()),
                ));
            }
            return Ok(unavailable()?);
        };
        if persistent.close_authority_revoked
            || persistent.parent_agent_id != turn.agent_id
            || persistent.parent_conversation_id != turn.conversation_id
        {
            return Ok(unavailable()?);
        }
        let Some(pane_id) = runtime_agent_pane_id(agent_id) else {
            return Ok(unavailable()?);
        };
        if self.find_pane_descriptor(pane_id.as_str()).is_none() {
            if !self.persistent_close_target_is_absent(agent_id) {
                return Ok(unavailable()?);
            }
            self.remove_subagent_task_routes_for_parent(agent_id);
            self.remove_joined_subagent_dependencies_for_agent(agent_id);
            self.integration
                .model_profile_overrides_mut()
                .agent_profiles
                .remove(agent_id);
            self.integration
                .model_profile_overrides_mut()
                .subagent_profiles
                .remove(agent_id);
            self.remove_subagent_authority_state(agent_id);
            self.deregister_macro_managed_subagent(agent_id);
            if let Some(identity) = mez_core::ids::AgentId::opaque(agent_id.to_string()) {
                self.retire_runtime_message_identity_after_native_commits(&identity)?;
            }
            self.remember_retired_persistent_subagent(agent_id, persistent);
            return Ok(ActionResult::succeeded(
                turn,
                action,
                vec!["persistent child was already closed".to_string()],
                Some(serde_json::json!({"closed": false, "agent_id": agent_id}).to_string()),
            ));
        }
        let Some(primary) = self.session.layout_owner_client_id().cloned() else {
            return Ok(unavailable()?);
        };
        // Final actor-owned check immediately before the destructive primitive.
        // A parent returning independently to its old CID cannot unfence an old
        // child. An exact child-owned loop may retain the existing sealed edge.
        if self.subagent_descendant_is_fenced(agent_id)
            || !self.subagent_cleanup_child_is_owned_by_turn(agent_id, turn)
        {
            return Ok(unavailable()?);
        }
        let params = format!(
            r#"{{"pane_id":"{}","force":true}}"#,
            json_escape(pane_id.as_str())
        );
        if budget_claimed {
            self.dispatch_runtime_pane_close_for_budget_action(&primary, &params)?;
        } else {
            self.dispatch_runtime_pane_close(&primary, &params)?;
        }
        Ok(ActionResult::succeeded(
            turn,
            action,
            vec!["persistent child closed".to_string()],
            Some(serde_json::json!({"closed": true, "agent_id": agent_id}).to_string()),
        ))
    }

    /// Requires absence of every current binding, not merely missing layout.
    /// A partially installed/replaced occupant must never be retired by an old
    /// active record or a completed-close no-op. No state changes occur here.
    fn persistent_close_target_is_absent(&self, agent_id: &str) -> bool {
        runtime_agent_pane_id(agent_id).is_some_and(|pane| {
            self.find_pane_descriptor(pane.as_str()).is_none()
                && self.agent_shell_store().get(pane.as_str()).is_none()
                && self.manager_owned_pane_process_pid(pane.as_str()).is_none()
                && self
                    .adapter_owned_pane_process_instance(pane.as_str())
                    .is_none()
        })
    }

    /// Executes one MAAP `spawn_agent` action through the runtime subagent
    /// creation path.
    ///
    /// The action's simple MAAP placement string is parsed through the same
    /// control schema helper used by `agent/spawn`. Unsupported placements,
    /// invalid cooperation modes, scope inheritance errors, or audit failures are
    /// returned to the caller before child state can leak.
    #[cfg(test)]
    pub(crate) fn execute_spawn_action_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
    ) -> std::result::Result<ActionResult, SpawnActionExecutionError> {
        self.execute_spawn_action_for_turn_with_fork(turn, action, None, false, None)
    }

    /// Applies a previously checked fork prefix without reading its archive on the actor.
    #[cfg(test)]
    pub(in crate::runtime) fn execute_spawn_action_for_turn_with_fork(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        prepared_fork: Option<(
            &crate::runtime::control::RuntimeSubagentForkReadWork,
            crate::runtime::control::RuntimeSubagentForkSnapshot,
        )>,
        budget_claimed: bool,
        route: Option<OrderedSpawnRoute<'_>>,
    ) -> std::result::Result<ActionResult, SpawnActionExecutionError> {
        debug_assert!(route.is_none(), "ordered work uses the metadata pass");
        match self.prepare_spawn_action_for_turn(
            turn,
            action,
            prepared_fork,
            budget_claimed,
            None,
        )? {
            RuntimeSubagentSpawnProgress::Complete(json) => {
                self.finish_spawn_action_for_turn(turn, action, json)
            }
            RuntimeSubagentSpawnProgress::Publish(_) => {
                Err(MezError::invalid_state("unexpected ordered fork").into())
            }
        }
    }

    /// Prepares a spawn without activating it when the writer owns the destination.
    fn prepare_spawn_action_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        prepared_fork: Option<(
            &crate::runtime::control::RuntimeSubagentForkReadWork,
            crate::runtime::control::RuntimeSubagentForkSnapshot,
        )>,
        budget_claimed: bool,
        route: Option<(
            &crate::runtime::agent_state::RuntimeProviderPersistenceIssuance,
            mez_transcript_store::SubagentForkTargetLease,
        )>,
    ) -> std::result::Result<RuntimeSubagentSpawnProgress, SpawnActionExecutionError> {
        if prepared_fork.is_some()
            && (!self
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .is_some_and(|current| {
                    current.agent_id == turn.agent_id
                        && current.pane_id == turn.pane_id
                        && current.conversation_id == turn.conversation_id
                        && matches!(
                            current.state,
                            AgentTurnState::Queued | AgentTurnState::Running
                        )
                })
                || self
                    .agent_shell_store()
                    .get(&turn.pane_id)
                    .is_none_or(|session| session.session_id != turn.conversation_id))
        {
            return Err(MezError::invalid_state(
                "prepared fork parent turn no longer owns its conversation",
            )
            .into());
        }
        if self.subagent_descendant_is_fenced(&turn.agent_id) {
            return Err(MezError::forbidden(
                "fenced subagent descendant cannot execute actions after parent conversation replacement",
            )
            .into());
        }
        let AgentActionPayload::SpawnAgent {
            role,
            placement,
            cooperation_mode,
            read_scopes,
            write_scopes,
            session_mode,
            size,
            reasoning_effort,
            lifetime,
            objective,
            task_prompt,
        } = &action.payload
        else {
            return Err(
                MezError::invalid_args("subagent execution requires a spawn_agent action").into(),
            );
        };
        let normalized_cooperation_mode = runtime_cooperation_mode(cooperation_mode)?;
        let normalized_cooperation_mode_name =
            runtime_cooperation_mode_name(normalized_cooperation_mode);
        let effective_session_mode = session_mode.map_or("new", |mode| mode.as_str());
        let mut params = serde_json::Map::from_iter([
            (
                "parent_agent".to_string(),
                serde_json::json!({ "agent_id": turn.agent_id }),
            ),
            ("placement".to_string(), serde_json::json!(placement)),
            ("role".to_string(), serde_json::json!(role)),
            (
                "cooperation_mode".to_string(),
                serde_json::json!(normalized_cooperation_mode_name),
            ),
            (
                "session".to_string(),
                serde_json::json!(effective_session_mode),
            ),
            ("prompt".to_string(), serde_json::json!(task_prompt)),
        ]);
        if *lifetime == mez_agent::SubagentLifetime::Persistent && task_prompt.trim().is_empty() {
            params.insert("skip_initial_turn".to_string(), serde_json::json!(true));
        }
        if let Some(read_scopes) = read_scopes {
            params.insert("read_scopes".to_string(), serde_json::json!(read_scopes));
        }
        if let Some(write_scopes) = write_scopes {
            params.insert("write_scopes".to_string(), serde_json::json!(write_scopes));
        }
        if let Some(size) = size {
            params.insert("size".to_string(), serde_json::json!(size));
        }
        if let Some(reasoning_effort) = reasoning_effort {
            params.insert(
                "reasoning_effort".to_string(),
                serde_json::json!(reasoning_effort),
            );
        }
        let params = serde_json::Value::Object(params).to_string();
        let spawn = runtime_subagent_spawn_request(
            &params,
            mez_agent::SubagentApprovalProvenance::Requested,
        )?;
        let placement_mode = runtime_subagent_placement_mode(&params)?;
        if let Some((read, snapshot)) = prepared_fork {
            let persistent = if *lifetime == mez_agent::SubagentLifetime::Persistent {
                Some((
                    turn.conversation_id.clone(),
                    mez_agent::messaging::normalize_objective(objective.as_deref().ok_or_else(
                        || {
                            SpawnActionExecutionError::before_allocation(MezError::invalid_args(
                                "persistent subagent spawn requires an objective",
                            ))
                        },
                    )?)
                    .map_err(MezError::from)?,
                ))
            } else {
                None
            };
            self.spawn_runtime_subagent_session_owned_with_fork_snapshot(
                spawn,
                placement_mode,
                read,
                snapshot,
                persistent,
                budget_claimed,
                route.map(|(issuance, lease)| (turn.turn_id.as_str(), issuance, lease)),
            )
        } else if *lifetime == mez_agent::SubagentLifetime::Persistent {
            self.spawn_runtime_persistent_subagent_session_owned_with_claim(
                spawn,
                placement_mode,
                &turn.conversation_id,
                objective.as_deref().ok_or_else(|| {
                    SpawnActionExecutionError::before_allocation(MezError::invalid_args(
                        "persistent subagent spawn requires an objective",
                    ))
                })?,
                budget_claimed,
            )
            .map(RuntimeSubagentSpawnProgress::Complete)
        } else {
            self.spawn_runtime_subagent_session_owned_with_claim(
                spawn,
                placement_mode,
                budget_claimed,
            )
            .map(RuntimeSubagentSpawnProgress::Complete)
        }
        .map_err(SpawnActionExecutionError::before_allocation)
    }

    /// Derives delivery/join evidence only after live child activation succeeds.
    pub(super) fn finish_spawn_action_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        spawn_json: String,
    ) -> std::result::Result<ActionResult, SpawnActionExecutionError> {
        let AgentActionPayload::SpawnAgent {
            lifetime,
            placement,
            session_mode,
            objective,
            task_prompt,
            ..
        } = &action.payload
        else {
            return Err(MezError::invalid_args("spawn result must match a spawn action").into());
        };
        let effective_session_mode = session_mode.map_or("new", |mode| mode.as_str());
        // The child pane, scope declaration, and conversation exist from this
        // point, so a later failure must report the allocated child instead of
        // the contradicting no-child-created evidence.
        let allocated_child = runtime_spawn_action_child_snapshot(&spawn_json);
        #[cfg(test)]
        if std::mem::take(&mut self.agent.fail_subagent_spawn_after_allocation) {
            return Err(SpawnActionExecutionError::after_allocation(
                MezError::invalid_state("injected subagent post-allocation failure"),
                allocated_child,
            ));
        }
        if *lifetime == mez_agent::SubagentLifetime::Task
            && self.agent.subagent_wait_policy == SubagentWaitPolicy::Join
        {
            let (child_agent_id, child_display_name, child_turn_id) =
                runtime_spawn_json_agent_and_turn(&spawn_json).map_err(|error| {
                    SpawnActionExecutionError::after_allocation(error, allocated_child.clone())
                })?;
            let child_turn_id = child_turn_id
                .ok_or_else(|| MezError::invalid_state("subagent spawn response missing turn id"))
                .map_err(|error| {
                    SpawnActionExecutionError::after_allocation(error, allocated_child.clone())
                })?;
            self.agent.joined_subagent_dependencies.insert(
                child_turn_id.clone(),
                JoinedSubagentDependency {
                    parent_turn_id: turn.turn_id.clone(),
                    parent_action_id: action.id.clone(),
                    child_turn_id: child_turn_id.clone(),
                    child_agent_id: child_agent_id.clone(),
                    child_display_name: child_display_name.clone(),
                    budget_root: self.capture_ready_budget_root(turn),
                },
            );
            let child_label =
                runtime_subagent_display_label(&child_agent_id, child_display_name.as_deref());
            let task_summary = runtime_agent_terminal_preview(task_prompt);
            return Ok(ActionResult::running(
                turn,
                action,
                vec![format!(
                    "subagent {child_label} spawn accepted for {placement} placement; waiting for task result: {task_summary}"
                )],
                Some(format!(
                    r#"{{"spawn":{},"placement":"{}","session":"{}","delivery_status":"accepted","join_policy":"join","join_state":"waiting","child_agent_id":"{}","child_display_name":{},"child_turn_id":"{}","error":null}}"#,
                    spawn_json,
                    json_escape(placement),
                    json_escape(effective_session_mode),
                    json_escape(&child_agent_id),
                    child_display_name
                        .as_deref()
                        .map(|name| format!(r#""{}""#, json_escape(name)))
                        .unwrap_or_else(|| "null".to_string()),
                    json_escape(&child_turn_id)
                )),
            ));
        }
        Ok(ActionResult::succeeded(
            turn,
            action,
            vec![format!(
                "subagent spawn accepted for {} placement: {}",
                placement,
                runtime_agent_terminal_preview(task_prompt)
            )],
            Some(format!(
                r#"{{"spawn":{},"placement":"{}","session":"{}","lifetime":"{}","objective":{},"delivery_status":"accepted","join_policy":"{}","error":null}}"#,
                spawn_json,
                json_escape(placement),
                json_escape(effective_session_mode),
                lifetime.as_str(),
                objective
                    .as_deref()
                    .map(|value| format!(r#""{}""#, json_escape(value)))
                    .unwrap_or_else(|| "null".to_string()),
                if *lifetime == mez_agent::SubagentLifetime::Persistent {
                    "persistent"
                } else {
                    "detach"
                }
            )),
        ))
    }

    /// Runs the append subagent spawn audit operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn append_subagent_spawn_audit(
        &mut self,
        spawn: &SubagentSpawnRequest,
        child_agent_id: &str,
        pane_id: &str,
        child_allowed_actions: &mez_agent::AllowedActionSet,
    ) -> Result<()> {
        let Some(audit_log) = self.persistence.audit_log_mut() else {
            return Ok(());
        };
        let record = AuditRecord::subagent_spawn(
            self.session.id.to_string(),
            AuditActor {
                kind: "agent".to_string(),
                id: spawn.parent_agent_id.clone(),
            },
            spawn.parent_agent_id.clone(),
            child_agent_id.to_string(),
            spawn.requested_role.clone(),
            runtime_cooperation_mode_name(spawn.cooperation_mode),
            "accepted",
        )
        .with_pane_id(pane_id.to_string())
        .with_metadata(
            "allowed_actions",
            child_allowed_actions.action_type_names().join(","),
        )
        .with_metadata(
            "action_schema_digest",
            mez_agent::provider_neutral_schema_digest(child_allowed_actions),
        );
        let _ = audit_log.append(record)?;
        Ok(())
    }

    /// Runs the emit subagent task result for execution operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn emit_subagent_task_result_for_execution(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) -> Result<TerminalResultDisposition> {
        self.emit_subagent_task_result_for_execution_with_origin(
            turn,
            execution,
            PaneCloseLifecycleOrigin::Ordinary,
            false,
        )
    }

    /// Carries runtime-owned failure dispositions that may not admit fresh work.
    pub(super) fn emit_subagent_task_result_for_failure(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        inhibits_new_work: bool,
    ) -> Result<TerminalResultDisposition> {
        self.emit_subagent_task_result_for_execution_with_origin(
            turn,
            execution,
            PaneCloseLifecycleOrigin::Ordinary,
            inhibits_new_work,
        )
    }

    fn emit_subagent_task_result_for_execution_with_origin(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        origin: PaneCloseLifecycleOrigin,
        inhibits_new_work: bool,
    ) -> Result<TerminalResultDisposition> {
        if self
            .agent
            .settled_subagent_result_turns
            .contains(&turn.turn_id)
        {
            return Ok(TerminalResultDisposition::Delivered);
        }
        if self
            .agent
            .settled_routed_parent_result_turns
            .contains(&turn.turn_id)
        {
            return Ok(TerminalResultDisposition::PresentationDelivered);
        }
        // Execution-aware settlement is exactly-once per turn. A duplicate
        // delivery for an already settled turn must not advance the loop
        // controller, replace its pending continuation, or re-emit a result
        // the owning workflow already retained.
        if let Some(disposition) = self.terminal_result_disposition(&turn.turn_id) {
            return Ok(disposition);
        }
        let retained_request_output = self.retain_request_execution_terminal(turn, execution);
        let routed_parent_turn_id = self.routed_parent_turn_id_for_child(&turn.turn_id);
        let loop_settlement =
            self.settle_agent_loop_after_terminal_execution(turn, execution, inhibits_new_work)?;
        if loop_settlement == RuntimeAgentLoopSettlement::Continued {
            self.agent.subagent_task_routes.remove(&turn.turn_id);
            let disposition = TerminalResultDisposition::RetainedByLoop;
            self.record_terminal_result_disposition(&turn.turn_id, disposition);
            let _ = self.recover_request_waits();
            return Ok(disposition);
        }
        if let (
            Some(parent_turn_id),
            RuntimeAgentLoopSettlement::Terminal {
                completion: Some(completion),
            },
        ) = (routed_parent_turn_id.as_deref(), &loop_settlement)
        {
            self.retain_routed_loop_completion(parent_turn_id, completion.clone())?;
        }
        if self.handle_routed_child_execution_result(turn, execution)? {
            let disposition = TerminalResultDisposition::RetainedByRoutedWorkflow;
            self.record_terminal_result_disposition(&turn.turn_id, disposition);
            let _ = self.recover_request_waits();
            return Ok(disposition);
        }
        if self.routed_presentation_turn(&turn.turn_id) {
            self.emit_terminal_routed_parent_result(turn, execution, origin)?;
            let disposition = TerminalResultDisposition::PresentationDelivered;
            self.record_terminal_result_disposition(&turn.turn_id, disposition);
            let _ = self.recover_request_waits();
            return Ok(disposition);
        }
        let success = execution.terminal_state == AgentTurnState::Completed;
        let summary = if success {
            "subagent task completed"
        } else {
            "subagent task failed"
        };
        let output = retained_request_output
            .unwrap_or_else(|| subagent_task_output_for_execution(execution));
        let loop_dependency = match loop_settlement {
            RuntimeAgentLoopSettlement::Terminal { completion } => {
                completion.map(joined_dependency_from_loop_completion)
            }
            RuntimeAgentLoopSettlement::NotOwned | RuntimeAgentLoopSettlement::Continued => None,
        };
        self.emit_subagent_task_result_with_dependency(
            turn,
            loop_dependency,
            success,
            summary,
            &output,
            TaskResultPublication {
                state: Some(execution.terminal_state),
                origin,
            },
        )?;
        let disposition = TerminalResultDisposition::Delivered;
        self.record_terminal_result_disposition(&turn.turn_id, disposition);
        Ok(disposition)
    }

    /// Runs the emit cancelled subagent task result operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn emit_cancelled_subagent_task_result(
        &mut self,
        turn: &AgentTurnRecord,
    ) -> Result<()> {
        if self
            .agent
            .settled_routed_parent_result_turns
            .contains(&turn.turn_id)
        {
            return Ok(());
        }
        let routed_parent_turn_id = self
            .agent
            .routed_workflow_by_child_turn
            .get(&turn.turn_id)
            .cloned();
        let loop_dependency = self.take_agent_loop_dependency_for_turn(&turn.turn_id);
        if let (Some(parent_turn_id), Some(dependency)) =
            (routed_parent_turn_id.as_deref(), loop_dependency.as_ref())
        {
            self.retain_routed_loop_completion(
                parent_turn_id,
                RuntimeAgentLoopCompletion {
                    parent_turn_id: dependency.parent_turn_id.clone(),
                    parent_action_id: dependency.parent_action_id.clone(),
                    child_turn_id: dependency.child_turn_id.clone(),
                    child_agent_id: dependency.child_agent_id.clone(),
                    child_display_name: dependency.child_display_name.clone(),
                    budget_root: dependency.budget_root.clone(),
                },
            )?;
        }
        if self.handle_routed_child_cancellation(turn)? {
            return Ok(());
        }
        let routed_loop_dependency = self
            .agent
            .routed_loop_completions_by_parent_turn
            .get(&turn.turn_id)
            .cloned()
            .map(joined_dependency_from_loop_completion);
        let settles_routed_parent = routed_loop_dependency.is_some();
        self.emit_subagent_task_result_with_dependency(
            turn,
            routed_loop_dependency.or(loop_dependency),
            false,
            "subagent task cancelled",
            "cancelled by runtime request",
            TaskResultPublication::ordinary(None),
        )?;
        self.agent
            .routed_loop_completions_by_parent_turn
            .remove(&turn.turn_id);
        if settles_routed_parent {
            self.record_settled_routed_parent_result(&turn.turn_id);
        }
        Ok(())
    }

    /// Emits one routed parent result only after its presentation lifecycle settles.
    fn emit_terminal_routed_parent_result(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<()> {
        let Some(workflow) = self
            .agent
            .routed_workflows_by_parent_turn
            .get(&turn.turn_id)
        else {
            return Ok(());
        };
        let explaining_failure = matches!(
            workflow.phase,
            mez_agent::routed_workflow::RoutedWorkflowPhase::ReadyForErrorExplanation
                | mez_agent::routed_workflow::RoutedWorkflowPhase::ExplainingError
        );
        if !explaining_failure && execution.terminal_state != AgentTurnState::Completed {
            return Ok(());
        }
        let success = !explaining_failure && execution.terminal_state == AgentTurnState::Completed;
        let summary = if success {
            "routed subagent task completed after parent presentation"
        } else {
            "routed subagent task failed after parent explanation"
        };
        let output = subagent_task_output_for_execution(execution);
        let dependency = self
            .agent
            .routed_loop_completions_by_parent_turn
            .get(&turn.turn_id)
            .cloned()
            .map(joined_dependency_from_loop_completion);
        self.emit_subagent_task_result_with_dependency(
            turn,
            dependency,
            success,
            summary,
            &output,
            TaskResultPublication {
                state: None,
                origin,
            },
        )?;
        self.agent
            .routed_loop_completions_by_parent_turn
            .remove(&turn.turn_id);
        self.record_settled_routed_parent_result(&turn.turn_id);
        Ok(())
    }

    /// Runs the emit subagent task result for state operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn emit_subagent_task_result_for_state(
        &mut self,
        turn: &AgentTurnRecord,
        state: AgentTurnState,
    ) -> Result<()> {
        self.emit_subagent_task_result_for_state_with_origin(
            turn,
            state,
            PaneCloseLifecycleOrigin::Ordinary,
        )
    }

    pub(super) fn emit_subagent_task_result_for_state_with_origin(
        &mut self,
        turn: &AgentTurnRecord,
        state: AgentTurnState,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<()> {
        if self.terminal_result_claimed_by_execution(&turn.turn_id) {
            return Ok(());
        }
        if self
            .agent
            .settled_subagent_result_turns
            .contains(&turn.turn_id)
        {
            return Ok(());
        }
        let (success, summary, output) = match state {
            AgentTurnState::Completed => (
                true,
                "subagent task completed",
                "completed without provider output",
            ),
            AgentTurnState::Failed => (
                false,
                "subagent task failed",
                "failed without provider output",
            ),
            AgentTurnState::Interrupted => (
                false,
                "subagent task interrupted",
                "interrupted by snapshot resume",
            ),
            _ => return Ok(()),
        };
        self.retain_request_task_terminal(turn, state, summary, output);
        if self.handle_routed_child_missing_execution(turn, state)? {
            let _ = self.recover_request_waits();
            return Ok(());
        }
        if turn.cooperation_mode.as_deref() == Some("routed-worker") {
            let _ = self.recover_request_waits();
            return Ok(());
        }
        let loop_dependency = self.take_agent_loop_dependency_for_turn(&turn.turn_id);
        self.emit_subagent_task_result_with_dependency(
            turn,
            loop_dependency,
            success,
            summary,
            output,
            TaskResultPublication {
                state: Some(state),
                origin,
            },
        )
    }

    /// Takes the controller-owned macro join for one terminal loop work turn.
    ///
    /// Taking the record before parent delivery gives cancellation, failure,
    /// and normal completion paths the same exactly-once behavior even when a
    /// later lifecycle helper observes the same terminal turn again.
    fn take_agent_loop_dependency_for_turn(
        &mut self,
        turn_id: &str,
    ) -> Option<JoinedSubagentDependency> {
        let loop_id = self.agent.agent_loop_turns.get(turn_id)?.loop_id.clone();
        let completion = self
            .agent
            .agent_loops_by_id
            .get_mut(&loop_id)?
            .completion
            .take()?;
        Some(joined_dependency_from_loop_completion(completion))
    }

    /// Emits an intermediate MMP task-status update for a spawned subagent
    /// without closing its task route or releasing its active scope.
    ///
    /// Status delivery is best-effort after spawn setup: an offline parent is
    /// recorded as an undelivered runtime event, but the child turn keeps its
    /// normal lifecycle so approval or provider work can continue.
    pub(crate) fn emit_subagent_task_status(
        &mut self,
        turn: &AgentTurnRecord,
        state: TaskState,
        progress_percent: Option<u8>,
        summary: &str,
    ) -> Result<()> {
        if self.subagent_descendant_is_fenced(&turn.agent_id) {
            return Ok(());
        }
        let Some(parent_agent_id) = self.subagent_task_parent(&turn.turn_id) else {
            return Ok(());
        };
        let now_ms = current_unix_seconds().saturating_mul(1000);
        let parent_identity =
            self.ensure_runtime_message_identity(&parent_agent_id, None, "agent", &[], now_ms)?;
        if self
            .control
            .message_service()
            .subscription(&parent_identity.agent_id)
            .is_none()
        {
            self.control
                .message_service_mut()
                .subscribe(&parent_identity.agent_id)?;
        }
        let child_identity = self.runtime_message_sender_identity(turn)?;
        let payload = TaskStatusPayload {
            task_id: turn.turn_id.clone(),
            state,
            progress_percent,
            summary: summary.to_string(),
        };
        let child_display_name = self
            .subagent_lineage(&turn.agent_id)
            .map(|lineage| lineage.display_name.clone());
        // Bridge provenance travels on the envelope so runtime consumers can
        // distinguish this lifecycle notification from model-authored peer mail.
        let mut extension_fields = runtime_bridge_extension_fields();
        if let Some(name) = child_display_name.as_deref() {
            extension_fields.push((
                "subagent_display_name".to_string(),
                format!(r#""{}""#, json_escape(name)),
            ));
        }
        let message_sequence = self.control.message_service().next_message_sequence();
        let envelope = Envelope {
            protocol: "mmp/1",
            id: format!(
                "{}:task_status:{}:{}",
                turn.turn_id,
                runtime_task_state_suffix(state),
                message_sequence,
            ),
            message_type: "task_status".to_string(),
            time: format!("runtime:{now_ms}"),
            sender: child_identity.clone(),
            recipient: Recipient::Agent(parent_identity.agent_id),
            correlation_id: Some(turn.turn_id.clone()),
            ttl_ms: None,
            content_type: "application/json".to_string(),
            payload: payload.to_json(),
            extension_fields,
        };
        let delivery = self.accept_runtime_bridge_message(turn, envelope, now_ms);
        if matches!(delivery, Ok(true)) {
            self.deliver_pending_runtime_agent_messages(now_ms)?;
        }
        let child_label =
            runtime_subagent_display_label(&turn.agent_id, child_display_name.as_deref());
        self.append_subagent_parent_status_line(
            &parent_agent_id,
            &format!(
                "subagent {} {}: {}",
                child_label,
                runtime_task_state_suffix(state),
                summary
            ),
        )?;
        if let Err(error) = delivery {
            self.append_lifecycle_event(
                EventKind::AgentStatus,
                format!(
                    r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"{}","subagent_task_status":"undelivered","error_code":"{}","error":"{}"}}"#,
                    json_escape(&turn.pane_id),
                    json_escape(&turn.turn_id),
                    runtime_agent_turn_state_name(turn.state),
                    runtime_mezzanine_error_code(error.kind()),
                    json_escape(error.message())
                ),
            )?;
        }
        Ok(())
    }

    /// Emits a terminal task result with an optional controller-owned join.
    fn emit_subagent_task_result_with_dependency(
        &mut self,
        turn: &AgentTurnRecord,
        dependency: Option<JoinedSubagentDependency>,
        success: bool,
        summary: &str,
        output: &str,
        publication: TaskResultPublication,
    ) -> Result<()> {
        let TaskResultPublication {
            state: terminal_outcome,
            origin,
        } = publication;
        if let Some(state) = terminal_outcome {
            self.retain_request_task_terminal(turn, state, summary, output);
        } else {
            self.retain_request_task_retired(turn);
        }
        let dependency = dependency.or_else(|| {
            self.agent
                .joined_subagent_dependencies
                .get(&turn.turn_id)
                .cloned()
                .or_else(|| {
                    self.agent
                        .joined_subagent_dependencies
                        .values()
                        .find(|dependency| dependency.child_agent_id == turn.agent_id)
                        .cloned()
                })
        });
        let dependency = match dependency {
            Some(dependency) => Some(dependency),
            None => self.reconstruct_joined_dependency_for_child(turn)?,
        };
        let parent_agent_id = dependency
            .as_ref()
            .and_then(|dependency| {
                self.agent_turn_ledger()
                    .turns()
                    .iter()
                    .find(|turn| turn.turn_id == dependency.parent_turn_id)
                    .map(|turn| turn.agent_id.clone())
            })
            .or_else(|| self.subagent_task_result_parent_agent_id(turn));
        let has_subagent_runtime_state =
            parent_agent_id.is_some() || self.has_subagent_authority_state(&turn.agent_id);
        if !has_subagent_runtime_state {
            let _ = self.recover_request_waits();
            return Ok(());
        }

        // Only execution/state lifecycle owners supply a genuine terminal
        // outcome; envelopes never create local terminal authority.
        let mut native_output_label = None;
        if dependency.is_none()
            && let Some(outcome) = terminal_outcome
        {
            if outcome == AgentTurnState::Completed {
                native_output_label = self.retain_owned_child_completion(turn, output);
            } else {
                self.retain_owned_child_failure(turn, outcome, summary, output);
            }
        }

        // Bind any still-uncommitted early failure reference to its existing
        // diagnostic owner before context recovery. Committed sources stay fixed.
        if let Some(state) = terminal_outcome {
            self.retain_request_task_terminal(turn, state, summary, output);
        }
        let now_ms = current_unix_seconds().saturating_mul(1000);
        // The actor commits local evidence before touching the best-effort
        // bridge. An older in-flight parent request is therefore fenced even
        // if bridge acceptance fails or its route is retired below. A genuine
        // context/admission fault keeps the local receipt for delivery recovery.
        let _ = self.recover_owned_child_failures(now_ms);
        let _ = self.recover_owned_child_completions();
        let _ = self.recover_request_waits();
        let child_display_name = self
            .subagent_lineage(&turn.agent_id)
            .map(|lineage| lineage.display_name.clone());
        let child_label =
            runtime_subagent_display_label(&turn.agent_id, child_display_name.as_deref());
        let bridge_output = native_output_label
            .map(|label| format!("Output is retained by the owning turn as {label}."))
            .or_else(|| {
                dependency.as_ref().map(|dependency| {
                    format!(
                        "Output belongs to the original spawn result {}.",
                        dependency.parent_action_id
                    )
                })
            });
        let delivery = match parent_agent_id.clone() {
            Some(parent_agent_id) => self.deliver_subagent_task_result_message(
                turn,
                &parent_agent_id,
                success,
                summary,
                bridge_output.as_deref().unwrap_or(output),
                now_ms,
            ),
            None => {
                self.append_close_lifecycle_event(
                    EventKind::AgentStatus,
                    format!(
                        r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"{}","subagent_task_result":"undelivered","error_code":"not_found","error":"subagent parent route not found"}}"#,
                        json_escape(&turn.pane_id),
                        json_escape(&turn.turn_id),
                        runtime_agent_turn_state_name(turn.state),
                    ),
                    origin,
                )?;
                Ok(false)
            }
        };
        let is_persistent_agent = self.persistent_subagent(&turn.agent_id).is_some();
        let is_persistent_macro_step = turn.cooperation_mode.as_deref() == Some("macro-step")
            || self
                .agent
                .macro_managed_subagent_agents
                .contains_key(&turn.agent_id);
        if success && !is_persistent_macro_step && !is_persistent_agent {
            self.retain_budget_terminal_child_cleanup(turn);
        }
        let parent_result_attached = dependency.is_some();
        let settlement_error = if let Some(dependency) = dependency.as_ref() {
            self.resolve_joined_subagent_dependency_record(
                dependency, success, summary, output, origin,
            )
            .err()
        } else {
            None
        };
        if let Some(error) = settlement_error {
            if let Some(dependency) = dependency.as_ref() {
                self.fail_joined_parent_settlement(&turn.pane_id, dependency, &error, origin)?;
            } else {
                return Err(error);
            }
            self.agent.subagent_task_routes.remove(&turn.turn_id);
            self.retire_subagent_execution_authority(&turn.agent_id);
            if is_persistent_macro_step {
                self.agent.macro_run_by_child_turn.remove(&turn.turn_id);
                if let Some(dependency) = dependency.as_ref() {
                    self.agent
                        .macro_runs_by_parent_turn
                        .remove(&dependency.parent_turn_id);
                }
                self.deregister_macro_managed_subagent(&turn.agent_id);
            }
            self.record_settled_subagent_result(&turn.turn_id);
            return Ok(());
        }
        if let Some(parent_agent_id) = parent_agent_id.as_deref() {
            let handoff = if parent_result_attached {
                "result committed"
            } else {
                match &delivery {
                    Ok(true) => "result delivered",
                    Ok(false) => "result queued (not accepted)",
                    Err(_) => "result undelivered",
                }
            };
            self.append_subagent_parent_status_line(
                parent_agent_id,
                &format!(
                    "subagent {} {}; {}: {}",
                    child_label,
                    runtime_subagent_result_status_label(success, summary),
                    handoff,
                    summary
                ),
            )?;
        }
        self.agent.subagent_task_routes.remove(&turn.turn_id);
        if !is_persistent_macro_step && !is_persistent_agent {
            self.retire_subagent_execution_authority(&turn.agent_id);
        }
        if success && !is_persistent_macro_step && !is_persistent_agent {
            self.agent
                .pending_terminal_subagent_pane_closes
                .insert(turn.pane_id.clone());
        }
        if let Err(error) = delivery {
            self.append_close_lifecycle_event(
                EventKind::AgentStatus,
                format!(
                    r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"{}","subagent_task_result":"undelivered","error_code":"{}","error":"{}"}}"#,
                    json_escape(&turn.pane_id),
                    json_escape(&turn.turn_id),
                    runtime_agent_turn_state_name(turn.state),
                    runtime_mezzanine_error_code(error.kind()),
                    json_escape(error.message())
                ),
                origin,
            )?;
        }
        self.record_settled_subagent_result(&turn.turn_id);
        Ok(())
    }

    /// Fails a blocked parent when a joined child result cannot be committed.
    ///
    /// Join corruption must terminate visibly instead of discarding the only
    /// dependency capable of waking the parent. The dependency is retained
    /// until the scheduler and ledger both record the failed parent outcome.
    fn fail_joined_parent_settlement(
        &mut self,
        fallback_pane_id: &str,
        dependency: &JoinedSubagentDependency,
        error: &MezError,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<()> {
        let parent_turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == dependency.parent_turn_id)
            .cloned();
        self.append_close_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","agent_prompt_turn":"{}","child_turn":"{}","parent_action":"{}","state":"failed","subagent_task_result":"settlement_failed","error_code":"{}","error":"{}"}}"#,
                json_escape(parent_turn.as_ref().map_or(fallback_pane_id, |turn| &turn.pane_id)),
                json_escape(&dependency.parent_turn_id),
                json_escape(&dependency.child_turn_id),
                json_escape(&dependency.parent_action_id),
                runtime_mezzanine_error_code(error.kind()),
                json_escape(error.message())
            ),
            origin,
        )?;
        if let Some(parent_turn) = parent_turn {
            let _ = self.agent.agent_scheduler.cancel(&parent_turn.turn_id);
            let previous_state = parent_turn.state;
            self.agent_turn_ledger_mut()
                .finish_turn(&parent_turn.turn_id, AgentTurnState::Failed)?;
            self.agent
                .agent_turn_chatgpt_routing_states
                .remove(&parent_turn.turn_id);
            self.reconcile_active_turn_sleep_inhibition();
            self.append_agent_trace_turn_transition(
                &parent_turn,
                previous_state,
                AgentTurnState::Failed,
                "joined_subagent_settlement_failed",
            )?;
            self.append_agent_status_text_to_terminal_buffer(
                &parent_turn.pane_id,
                "agent: subagent result could not be attached; parent turn failed",
            )?;
        }
        self.agent
            .joined_subagent_dependencies
            .remove(&dependency.child_turn_id);
        self.prune_joined_parent_execution_custody();
        self.start_ready_agent_turns()?;
        Ok(())
    }

    /// Returns the parent agent that should receive a terminal child task result.
    ///
    /// Normal subagent delivery uses `subagent_task_routes`, but joined parent
    /// continuations must still be resolved if that route was already cleaned up.
    /// In that case the parent turn recorded in the join dependency is the
    /// fallback source of truth.
    fn subagent_task_result_parent_agent_id(&self, turn: &AgentTurnRecord) -> Option<String> {
        if self.subagent_descendant_is_fenced(&turn.agent_id) {
            return None;
        }
        self.subagent_task_parent(&turn.turn_id)
            .or_else(|| {
                let dependency = self.agent.joined_subagent_dependencies.get(&turn.turn_id)?;
                self.agent_turn_ledger()
                    .turns()
                    .iter()
                    .find(|turn| turn.turn_id == dependency.parent_turn_id)
                    .map(|turn| turn.agent_id.clone())
            })
            .or_else(|| {
                self.subagent_lineage(&turn.agent_id)
                    .map(|lineage| lineage.parent_agent_id.clone())
                    .filter(|parent_agent_id| !parent_agent_id.is_empty())
            })
    }

    /// Delivers the terminal `task_result` envelope for a spawned subagent.
    ///
    /// Delivery is best-effort from the caller's perspective: the caller records
    /// and resolves terminal child state even when this function returns an MMP
    /// identity, subscription, or accept error.
    fn deliver_subagent_task_result_message(
        &mut self,
        turn: &AgentTurnRecord,
        parent_agent_id: &str,
        success: bool,
        summary: &str,
        output: &str,
        now_ms: u64,
    ) -> Result<bool> {
        let parent_identity =
            self.ensure_runtime_message_identity(parent_agent_id, None, "agent", &[], now_ms)?;
        if self
            .control
            .message_service()
            .subscription(&parent_identity.agent_id)
            .is_none()
        {
            self.control
                .message_service_mut()
                .subscribe(&parent_identity.agent_id)?;
        }
        let child_identity = self.runtime_message_sender_identity(turn)?;
        let child_display_name = self
            .subagent_lineage(&turn.agent_id)
            .map(|lineage| lineage.display_name.clone());
        let payload = TaskResultPayload {
            task_id: turn.turn_id.clone(),
            success,
            summary: summary.to_string(),
            output: output.to_string(),
        };
        // Bridge provenance travels on the envelope so runtime consumers can
        // distinguish this lifecycle notification from model-authored peer mail.
        let mut extension_fields = runtime_bridge_extension_fields();
        if let Some(name) = child_display_name.as_deref() {
            extension_fields.push((
                "subagent_display_name".to_string(),
                format!(r#""{}""#, json_escape(name)),
            ));
        }
        let message_sequence = self.control.message_service().next_message_sequence();
        let envelope = Envelope {
            protocol: "mmp/1",
            id: format!("{}:task_result:final:{message_sequence}", turn.turn_id),
            message_type: "task_result".to_string(),
            time: format!("runtime:{now_ms}"),
            sender: child_identity.clone(),
            recipient: Recipient::Agent(parent_identity.agent_id),
            correlation_id: Some(turn.turn_id.clone()),
            ttl_ms: None,
            content_type: "application/json".to_string(),
            payload: payload.to_json(),
            extension_fields,
        };
        #[cfg(test)]
        if std::mem::take(&mut self.agent.fail_next_subagent_result_accept) {
            return Err(MezError::invalid_state(
                "injected terminal bridge acceptance failure",
            ));
        }
        let accepted = self.accept_runtime_bridge_message(turn, envelope, now_ms)?;
        if accepted {
            self.deliver_pending_runtime_agent_messages(now_ms)?;
        }
        Ok(accepted)
    }

    /// Injects one offline bridge-accept failure after local receipt retention.
    #[cfg(test)]
    pub(crate) fn fail_next_subagent_result_accept_for_tests(&mut self) {
        self.agent.fail_next_subagent_result_accept = true;
    }

    /// Resolves one explicit joined dependency against a terminal child turn.
    fn resolve_joined_subagent_dependency_record(
        &mut self,
        dependency: &JoinedSubagentDependency,
        success: bool,
        summary: &str,
        output: &str,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<()> {
        let Some(parent_turn) = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|candidate| candidate.turn_id == dependency.parent_turn_id)
            .cloned()
        else {
            return Err(MezError::invalid_state(format!(
                "joined subagent parent turn `{}` is missing",
                dependency.parent_turn_id
            )));
        };
        if !self
            .agent_turn_contexts()
            .contains_key(&dependency.parent_turn_id)
        {
            return Err(MezError::invalid_state(format!(
                "joined subagent parent context `{}` is missing",
                dependency.parent_turn_id
            )));
        }
        let coordination_offered = self
            .agent
            .joined_coordination
            .contains_key(&dependency.parent_turn_id);
        let prepared = self.prepare_joined_task_result(dependency, success, summary, output)?;
        let observed_result = prepared.result().clone();
        let retained_execution = self.apply_retained_joined_result(dependency, &prepared)?;
        let (ready_for_continuation, terminal_state) = if retained_execution.is_some() {
            (
                self.agent_turn_executions()
                    .get(&dependency.parent_turn_id)
                    .is_some_and(runtime_execution_ready_for_provider_continuation),
                AgentTurnState::Running,
            )
        } else {
            let Some(execution) = self.agent_turn_executions().get(&dependency.parent_turn_id)
            else {
                return Err(MezError::invalid_state(
                    "joined subagent parent execution is missing",
                ));
            };
            // Ordinary joins retain their exact current source. Interleaved
            // responses settle through the separate retained original above.
            let result_index = prepared.matching_result_slot(execution)?;
            self.observe_join_in_response_phase(
                &parent_turn.turn_id,
                result_index,
                &observed_result,
            );
            let execution = self
                .agent_turn_executions_mut()
                .get_mut(&parent_turn.turn_id)
                .ok_or_else(|| MezError::invalid_state("joined canonical execution disappeared"))?;
            execution.action_results[result_index] = observed_result.clone();
            execution.final_turn = false;
            execution.terminal_state = runtime_agent_turn_state_from_action_results(
                &execution.action_results,
                execution.final_turn,
            );
            let ready_for_continuation =
                runtime_execution_ready_for_provider_continuation(execution);
            (ready_for_continuation, execution.terminal_state)
        };
        self.append_action_result_context_if_absent(&dependency.parent_turn_id, &observed_result)?;
        if success {
            self.bind_request_terminal_output_reference(
                &parent_turn,
                &dependency.child_turn_id,
                &format!(
                    "Exact captured child task {} completed. See original spawn action result {}.",
                    dependency.child_turn_id, dependency.parent_action_id,
                ),
                None,
            );
        }
        let retained_publication = retained_execution.is_some();
        if let Some(execution) = retained_execution.or_else(|| {
            self.agent_turn_executions()
                .get(&parent_turn.turn_id)
                .cloned()
        }) {
            let publication = self.release_provider_log_execution(&parent_turn.pane_id, &execution);
            if retained_publication {
                self.note_retained_joined_publication(
                    &parent_turn.turn_id,
                    &execution,
                    publication,
                );
            } else {
                self.note_completion_optional_error(&parent_turn.turn_id, publication);
            }
        }
        let mut macro_result_status = None;
        if let Some(parent_run_id) = self
            .agent
            .macro_run_by_child_turn
            .remove(&dependency.child_turn_id)
            && parent_run_id == dependency.parent_turn_id
            && let Some(run) = self
                .agent
                .macro_runs_by_parent_turn
                .get_mut(parent_run_id.as_str())
            && let Some(step) = run.steps.iter_mut().find(|step| {
                step.child_turn_id.as_deref() == Some(dependency.child_turn_id.as_str())
            })
        {
            step.task_result = Some(MacroStepTaskResult {
                success,
                summary: summary.to_string(),
                output: output.to_string(),
            });
            run.current_step = step.index;
            run.phase = MacroRunPhase::WaitingForJudge {
                step_index: step.index,
            };
            macro_result_status = Some((run.macro_name.clone(), step.index, run.steps.len()));
        }
        if let Some((macro_name, step_index, total_steps)) = macro_result_status.as_ref() {
            self.append_agent_macro_status_to_terminal_buffer(
                &parent_turn.pane_id,
                macro_name,
                Some(*step_index),
                *total_steps,
                "result received; evaluating",
            )?;
        }
        self.append_agent_trace_turn_event(
            &parent_turn.pane_id,
            &parent_turn.turn_id,
            &format!(
                "joined_subagent_result child_turn={} child_agent={} success={}",
                dependency.child_turn_id, dependency.child_agent_id, success
            ),
        )?;
        self.agent
            .joined_subagent_dependencies
            .remove(&dependency.child_turn_id);
        self.retire_settled_joined_sources(&parent_turn.turn_id)?;
        self.prune_joined_parent_execution_custody();
        if success
            && parent_turn.state == AgentTurnState::Blocked
            && self.has_running_plain_peer_wait(&parent_turn.turn_id)
        {
            self.agent
                .joined_peer_wait_completions
                .insert(parent_turn.turn_id.clone());
        }
        // An intermediate aggregate may already be Failed while the original
        // response still owns unissued siblings. Settle the child now, but
        // leave terminalization and provider admission to that response.
        if self
            .agent
            .pending_agent_provider_persistence
            .contains(&parent_turn.turn_id)
            || self
                .agent
                .retained_config_continuations
                .contains_key(&parent_turn.turn_id)
        {
            self.start_ready_agent_turns()?;
            return Ok(());
        }
        // A retained spawn and the current wait can belong to different
        // responses. The aggregate state above describes the spawn handoff,
        // not whether the current response still needs its wait settled.
        if parent_turn.state == AgentTurnState::Blocked
            && !self.parent_has_pending_joined_tasks(&parent_turn.turn_id)
        {
            let wake = self.resume_parked_peer_wait(&parent_turn);
            if matches!(wake, Ok(true)) {
                return Ok(());
            }
            self.note_completion_optional_error(&parent_turn.turn_id, wake.map(|_| ()));
        }
        // A child result does not decide a sibling approval. Keep the
        // parent's blocked scheduler and ledger ownership intact.
        if terminal_state == AgentTurnState::Blocked {
            self.start_ready_agent_turns()?;
            return Ok(());
        }
        if terminal_state != AgentTurnState::Running {
            let execution = self
                .agent_turn_executions()
                .get(&parent_turn.turn_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("terminal joined-subagent parent execution is missing")
                })?;
            self.persist_runtime_agent_turn_execution_transcript(&parent_turn, &execution)?;
            // Synchronous handoff is still part of the original teardown. A
            // successful attachment does not grant observers on the next join.
            self.emit_subagent_task_result_for_execution_with_origin(
                &parent_turn,
                &execution,
                origin,
                false,
            )?;
            let _ = self.agent.agent_scheduler.cancel(&parent_turn.turn_id);
            self.append_agent_trace_turn_event(
                &parent_turn.pane_id,
                &parent_turn.turn_id,
                &format!(
                    "scheduler waiting -> {} reason=joined_subagent_result_settled",
                    runtime_agent_turn_state_name(terminal_state)
                ),
            )?;
            if self
                .agent_shell_store()
                .get(&parent_turn.pane_id)
                .and_then(|session| session.running_turn_id.as_deref())
                == Some(parent_turn.turn_id.as_str())
            {
                self.finish_agent_turn(&parent_turn.pane_id, &parent_turn.turn_id, terminal_state)?;
            } else {
                self.finish_agent_turn_without_shell_session(&parent_turn, terminal_state)?;
            }
            return Ok(());
        }
        if coordination_offered
            && ready_for_continuation
            && parent_turn.state == AgentTurnState::Running
            && !self.parent_has_pending_joined_tasks(&parent_turn.turn_id)
            && !self.agent_provider_task_is_claimed(&parent_turn.turn_id)
        {
            // An unclaimed coordination offer is now ordinary result work.
            // Remove that old queue purpose before the normal checked archive
            // and continuation owner accepts its replacement intent.
            self.agent
                .pending_agent_provider_tasks
                .remove(&parent_turn.turn_id);
            self.admit_completion_provider_continuation(&parent_turn.turn_id)?;
        }
        if ready_for_continuation {
            let _ = self.resume_dependency_wait_if_ready(
                &parent_turn.turn_id,
                "joined_subagent_result_ready",
            )?;
        }
        self.start_ready_agent_turns()?;
        Ok(())
    }

    /// Appends a subagent status update into the controlling pane buffer.
    ///
    /// MMP remains the structured delivery mechanism; this visible line gives
    /// the user a copyable, in-context event stream in the parent window.
    pub(crate) fn append_subagent_parent_status_line(
        &mut self,
        parent_agent_id: &str,
        text: &str,
    ) -> Result<()> {
        let Some(parent_pane_id) = runtime_agent_pane_id(parent_agent_id) else {
            return Ok(());
        };
        if runtime_pane_by_id(&self.session, parent_pane_id.as_str()).is_err() {
            return Ok(());
        }
        self.append_agent_status_text_to_terminal_buffer(parent_pane_id.as_str(), text)
    }

    /// Closes a terminal subagent pane after final turn cleanup has run.
    pub(crate) fn close_terminal_subagent_pane_if_pending(
        &mut self,
        turn: &AgentTurnRecord,
    ) -> Result<()> {
        if !self
            .agent
            .pending_terminal_subagent_pane_closes
            .remove(&turn.pane_id)
        {
            return Ok(());
        }
        if self.pane_is_closing(&turn.pane_id) {
            return Ok(());
        }
        if self.find_pane_descriptor(&turn.pane_id).is_none() {
            return Ok(());
        }
        let Some(primary) = self.session.layout_owner_client_id().cloned() else {
            // No attached layout owner can authorize this close. Retain the
            // pending obligation rather than consuming it without a close.
            self.agent
                .pending_terminal_subagent_pane_closes
                .insert(turn.pane_id.clone());
            return Ok(());
        };
        let params = format!(
            r#"{{"pane_id":"{}","force":true}}"#,
            json_escape(&turn.pane_id)
        );
        // The pending close is mandatory settlement, not a new action claim.
        // Its lifecycle records do not authorize executable observers.
        let origin = if self.runtime_budget_assembly_enabled() {
            PaneCloseLifecycleOrigin::StagedTerminalSettlement
        } else {
            PaneCloseLifecycleOrigin::Ordinary
        };
        let original_instance = self.adapter_owned_pane_process_instance(&turn.pane_id);
        if let Err(error) =
            self.dispatch_runtime_pane_close_for_settlement_with_origin(&primary, &params, origin)
        {
            // A refused or failed close must not consume the pending obligation:
            // keep the marker so the exact pane close can be retried.
            self.agent
                .pending_terminal_subagent_pane_closes
                .insert(turn.pane_id.clone());
            return Err(error);
        }
        if self.find_pane_descriptor(&turn.pane_id).is_none() {
            self.record_budget_terminal_child_close(turn, original_instance.as_ref());
        }
        let live_windows = self
            .session
            .windows()
            .iter()
            .map(|window| window.id.to_string())
            .collect::<std::collections::BTreeSet<_>>();
        self.agent
            .subagent_window_ids
            .retain(|window_id| live_windows.contains(window_id));
        self.refresh_subagent_window_names(&primary)?;
        Ok(())
    }
}

/// Derives the pane identity encoded by runtime-created agent ids.
pub(crate) fn runtime_agent_pane_id(agent_id: &str) -> Option<PaneId> {
    agent_id
        .strip_prefix("agent-")
        .and_then(|pane_id| PaneId::parse('%', pane_id.to_string()))
}
