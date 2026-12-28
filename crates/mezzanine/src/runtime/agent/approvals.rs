//! Runtime agent approval and permission-resume helpers.
//!
//! This module owns blocked-action approval queueing, permission-change
//! reconciliation, pre-approval hooks, and approved/denied action resumption.
//! Keeping these policy transitions together makes the runtime agent facade
//! less coupled to approval-store internals. Once a message attempt has an
//! authoritative result, required presentation errors cannot discard it or
//! leave its already used approval available for another send.

use super::{
    ActionResult, ActionStatus, AgentActionPayload, AgentTurnExecution, AgentTurnRecord,
    AgentTurnState, BlockedAgentApprovalRef, BlockedApprovalRequest, EventKind, MezError,
    PermissionPolicy, Result, RuleDecision, RuntimeSessionService, current_unix_seconds,
    json_escape, local_action_plan, network_action_plan, runtime_agent_action_summary,
    runtime_agent_context_command, runtime_agent_pending_approval_log_line,
    runtime_agent_terminal_preview, runtime_agent_turn_state_from_action_results,
    runtime_agent_turn_state_name, runtime_blocked_approval_request,
    runtime_execution_ready_for_provider_continuation, runtime_permission_request_hook_payload,
};
use crate::runtime::RuntimeSandboxFallbackAudit;
use crate::runtime::service_state::DeferredApprovalPolicy;
use mez_agent::permissions::ApprovalDecision;

/// Exact human decision and its observed pane context. This is permission
/// evidence only; it does not confer an effect claim or survive turn retirement.
#[derive(Debug)]
pub(super) struct BudgetPaneApproval {
    pub(super) turn_id: String,
    context: Box<crate::runtime::service_state::RuntimeBudgetPaneApprovalContext>,
    request: BlockedApprovalRequest,
    controller: mez_core::ids::ClientId,
    occurrence: BudgetPaneApprovalOccurrence,
    resumed_slot: Option<Box<ActionResult>>,
    issued: bool,
}

/// Allocation identity survives removal of the pending-approval projection.
#[derive(Clone)]
pub(super) struct BudgetPaneApprovalOccurrence {
    id: String,
    allocation: std::sync::Arc<()>,
}

impl PartialEq for BudgetPaneApprovalOccurrence {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && std::sync::Arc::ptr_eq(&self.allocation, &other.allocation)
    }
}

impl Eq for BudgetPaneApprovalOccurrence {}

impl std::fmt::Debug for BudgetPaneApprovalOccurrence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BudgetPaneApprovalOccurrence")
            .finish_non_exhaustive()
    }
}

impl RuntimeSessionService {
    /// Called only at successful human decision ingress, never on policy
    /// resolution, reacquisition or receipt replay. Cold or delegated panes
    /// remain outside this final-workload lane.
    pub(crate) fn capture_budget_pane_approval(
        &mut self,
        request: &BlockedApprovalRequest,
        controller: &mez_core::ids::ClientId,
    ) {
        use mez_agent::permissions::{ApprovalDecision, BlockedApprovalState};
        if !self.runtime_budget_assembly_enabled()
            || !self.session.is_attached_primary(controller)
            || request.decided_by_client_id.as_deref() != Some(controller.as_str())
            || request.state != BlockedApprovalState::Approved
            || request.decision != Some(ApprovalDecision::Approve)
            || request.action_kind != "shell_command"
        {
            return;
        }
        let Some(reference) = self.agent.blocked_agent_approval_refs.get(&request.id) else {
            return;
        };
        let Some(context) = reference.budget_pane_context.clone() else {
            return;
        };
        if self
            .check_budget_pane_approval_context(&request.id)
            .is_err()
        {
            return;
        }
        self.agent
            .budget_pane_approvals
            .entry(request.id.clone())
            .or_insert(BudgetPaneApproval {
                turn_id: reference.turn_id.clone(),
                context,
                request: request.clone(),
                controller: controller.clone(),
                occurrence: BudgetPaneApprovalOccurrence {
                    id: request.id.clone(),
                    allocation: reference.occurrence.clone(),
                },
                resumed_slot: None,
                issued: false,
            });
    }

    /// A pane-origin patch has no staged approval-bound read/write claim path.
    /// Its recorded proposal domain stays authoritative across mode changes.
    pub(crate) fn check_budget_pane_patch_approval(&self, approval_id: &str) -> Result<()> {
        if self.runtime_budget_assembly_enabled()
            && self
                .blocked_approvals()
                .get(approval_id)
                .is_some_and(|request| request.action_kind == "apply_patch")
            && self
                .agent
                .blocked_agent_approval_refs
                .get(approval_id)
                .is_none_or(|reference| !reference.native_filesystem_domain)
        {
            return Err(MezError::conflict(
                "pane patch approval is unavailable with staged token budgets",
            ));
        }
        Ok(())
    }

    /// A blocked search batch has one scheduler reacquisition owner. Leave a
    /// second prompt pending until the earlier accepted decision is applied.
    pub(crate) fn check_search_batch_decision_reacquisition(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<()> {
        let Some(reference) = self.agent.blocked_agent_approval_refs.get(approval_id) else {
            return Ok(());
        };
        if reference.budget_pane_context.is_some()
            && let Some(execution) = self.agent_turn_executions().get(&reference.turn_id)
            && self.retained_search_suffix_matches(execution)?
        {
            return Err(MezError::conflict(
                "a prerequisite in this search batch is still in flight or waiting for turn capacity; retry this pane decision after it settles",
            ));
        }
        // A dependent pane decision must not move the turn while any network
        // prerequisite is still running, including between serialized claims.
        if reference.budget_pane_context.is_some()
            && self
                .agent_turn_executions()
                .get(&reference.turn_id)
                .is_some_and(|execution| {
                    Self::network_batch_has_search(execution)
                        && execution.action_results.iter().any(|slot| {
                            (slot.status == ActionStatus::Running
                                && (matches!(
                                    slot.action_type,
                                    "web_search"
                                        | "fetch_url"
                                        | "close_agent"
                                        | "memory_search"
                                        | "memory_store"
                                        | "issue_add"
                                        | "issue_update"
                                        | "issue_query"
                                        | "issue_delete"
                                ) || self
                                    .agent
                                    .pending_approved_external_actions
                                    .get(&(reference.turn_id.clone(), slot.action_id.clone()))
                                    .is_some_and(|offer| {
                                        offer.original_search_mcp_sibling
                                            && offer.schema_generation.is_some()
                                    })))
                                || self.search_prerequisite_receipt_pending(
                                    &reference.turn_id,
                                    &slot.action_id,
                                )
                        })
                })
        {
            return Err(MezError::conflict(
                "a prerequisite in this search batch is still in flight, queued, or awaiting publication; retry this pane decision after it settles",
            ));
        }
        if !matches!(
            decision,
            ApprovalDecision::Approve | ApprovalDecision::Redirect
        ) {
            if reference.budget_pane_context.is_some()
                && let Some(execution) = self.agent_turn_executions().get(&reference.turn_id)
                && Self::network_batch_has_search(execution)
                && self.completion_group_requires_terminal_finalize(&reference.turn_id)
                && (execution.action_results.iter().any(|slot| {
                    slot.status == ActionStatus::Running
                        || (slot.status == ActionStatus::Blocked
                            && slot.action_id != reference.action_id
                            && !self.agent.blocked_agent_approval_refs.iter().any(|(id, sibling)| {
                                sibling.turn_id == reference.turn_id
                                    && sibling.action_id == slot.action_id
                                    && self.blocked_approvals().get(id).is_some_and(|request| {
                                        request.state == mez_agent::permissions::BlockedApprovalState::Pending
                                    })
                            }))
                }) || self.message_completion_pending(&reference.turn_id))
            {
                return Err(MezError::conflict(
                    "a sibling in this search batch still owns unfinished work; retry this pane decision after it settles",
                ));
            }
            return Ok(());
        }
        let Some(execution) = self.agent_turn_executions().get(&reference.turn_id) else {
            return Ok(());
        };
        if !Self::network_batch_has_search(execution) {
            return Ok(());
        }
        if self
            .agent
            .agent_scheduler
            .blocked_turns()
            .any(|work| work.turn_id == reference.turn_id)
            && execution.action_results.iter().any(|slot| {
                slot.action_id == reference.action_id && slot.status == ActionStatus::Blocked
            })
            && let Some(action) = execution.response.action_batch.as_ref().and_then(|batch| {
                batch
                    .actions
                    .iter()
                    .find(|action| action.id == reference.action_id)
            })
            && (decision == ApprovalDecision::Redirect
                || !self.approval_uses_stored_message_route(action))
        {
            self.agent
                .agent_scheduler
                .check_requeue_blocked(&reference.turn_id)?;
        }
        if !self
            .agent
            .agent_scheduler
            .reacquiring_turns()
            .any(|work| work.turn_id == reference.turn_id)
        {
            return Ok(());
        }
        let earlier_decision = self
            .agent
            .blocked_agent_approval_refs
            .iter()
            .any(|(id, other)| {
                id != approval_id
                    && other.turn_id == reference.turn_id
                    && self.blocked_approvals().get(id).is_some_and(|approval| {
                        matches!(
                            approval.decision,
                            Some(
                                mez_agent::permissions::ApprovalDecision::Approve
                                    | mez_agent::permissions::ApprovalDecision::Redirect
                            )
                        )
                    })
            });
        if earlier_decision {
            return Err(MezError::conflict(
                "another decision in this search batch is waiting for turn capacity; retry this pending approval after it resumes",
            ));
        }
        Ok(())
    }

    /// Refuse a stale once-only proposal before consuming the human decision.
    pub(crate) fn check_budget_pane_approval_context(&self, approval_id: &str) -> Result<()> {
        let Some(reference) = self.agent.blocked_agent_approval_refs.get(approval_id) else {
            return Ok(());
        };
        let Some(context) = reference.budget_pane_context.as_deref() else {
            return Ok(());
        };
        // The staged writer requires the first nonterminal slot of a Running
        // execution. A blocked sibling prevents that state after resumption.
        if self
            .agent_turn_executions()
            .get(&reference.turn_id)
            .is_some_and(|execution| {
                execution
                    .action_results
                    .iter()
                    .any(|slot| slot.action_id != reference.action_id && !slot.is_terminal())
            })
        {
            return Err(MezError::conflict(
                "once approval for a ready budgeted pane command requires no unfinished sibling actions",
            ));
        }
        if self.budget_pane_proposal_is_current(&reference.turn_id, context) {
            return Ok(());
        }
        Err(MezError::conflict(
            "approved pane command differs from its original proposal or mode",
        ))
    }

    fn budget_pane_proposal_is_current(
        &self,
        turn_id: &str,
        context: &crate::runtime::service_state::RuntimeBudgetPaneApprovalContext,
    ) -> bool {
        let owner = &context.origin.owner;
        let Some(turn) = self.agent_turn_ledger().turn(turn_id) else {
            return false;
        };
        let Some(execution) = self.agent_turn_executions().get(turn_id) else {
            return false;
        };
        let Some(current) = self.budget_pane_proposal_context(turn, execution, &owner.slot) else {
            return false;
        };
        current.origin == context.origin
            && current.working_directory == context.working_directory
            && Self::same_budget_pane_approval_policy(&current.policy, &context.policy)
    }

    fn same_budget_pane_approval_policy(
        current: &PermissionPolicy,
        original: &PermissionPolicy,
    ) -> bool {
        current.preset == original.preset
            && current.approval_policy == original.approval_policy
            && current.approval_bypass() == original.approval_bypass()
            && current.rules() == original.rules()
            && current.trusted_directories == original.trusted_directories
    }

    /// Snapshot only already-qualified pane contexts; no probe or refresh here.
    fn budget_pane_proposal_context(
        &self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        slot: &ActionResult,
    ) -> Option<crate::runtime::service_state::RuntimeBudgetPaneApprovalContext> {
        use crate::runtime::service_state::{
            BudgetCapabilityProbeOwner, RuntimeBudgetPaneApprovalContext,
            RuntimeBudgetPanePatchOrigin,
        };
        let pane = &turn.pane_id;
        if !self.runtime_budget_assembly_enabled()
            || slot.status != ActionStatus::Blocked
            || slot.permission_evaluation.as_deref()?.decision != RuleDecision::Prompt
            || !execution
                .action_results
                .iter()
                .filter(|result| result.action_id == slot.action_id)
                .eq([slot])
            || self.effective_agent_shell_mode_for_pane(pane)
                != crate::runtime::config::ShellMode::Pane
            || self.pane_readiness_state(pane) != mez_agent::PaneReadinessState::Ready
            || !matches!(
                self.sandbox_config_for_pane(pane),
                crate::runtime::SandboxConfig::PolicyOnly
            )
            || !self.pane_has_sandbox_override(pane)
            || self.subagent_scope_declaration_for_turn(turn).is_some()
            || self.subagent_lineage(&turn.agent_id).is_some()
        {
            return None;
        }
        let mut actions = execution
            .response
            .action_batch
            .as_ref()?
            .actions
            .iter()
            .filter(|action| action.id == slot.action_id);
        let action = actions.next()?;
        let AgentActionPayload::ShellCommand { command, .. } = &action.payload else {
            return None;
        };
        if actions.next().is_some()
            || self.has_unqualified_pre_shell_hooks(&super::runtime_pre_shell_hook_payload(
                turn, action, command,
            ))
        {
            return None;
        }
        let endpoint = self.adapter_owned_pane_process_instance(pane)?;
        if !self.pane_process_instance_is_current(&endpoint) {
            return None;
        }
        let scopes = self.budget_policy_only_cwd_evidence(pane)?;
        if self.pane_current_working_directory(pane)?.as_path()
            != std::path::Path::new(&scopes.current_directory)
        {
            return None;
        }
        Some(RuntimeBudgetPaneApprovalContext {
            origin: RuntimeBudgetPanePatchOrigin {
                owner: BudgetCapabilityProbeOwner {
                    agent_id: turn.agent_id.clone(),
                    conversation_id: turn.conversation_id.clone(),
                    group: super::provider_execution::provider_log_execution_group_id(execution)
                        .ok()?,
                    action: action.clone(),
                    slot: slot.clone(),
                },
                endpoint,
                shell: self.shell_execution_identity_for_pane(pane).ok()?,
                environment_hash: self.pane_environment_signature(pane)?.stable_hash(),
                config_generation: self.session.config_generation,
            },
            policy: self.permission_policy_for_turn(turn),
            working_directory: scopes.current_directory,
        })
    }

    /// Recheck the original decision and authority before rendering and again
    /// when the writer grant is consumed. Live policy still has a denial veto.
    pub(super) fn current_budget_pane_approval(
        &self,
        turn: &AgentTurnRecord,
        action: &mez_agent::AgentAction,
        slot: &ActionResult,
        scopes: &mez_agent::permissions::PathScopes,
    ) -> Option<&BudgetPaneApprovalOccurrence> {
        let approval = self.agent.budget_pane_approvals.values().find(|approval| {
            approval.turn_id == turn.turn_id
                && approval.resumed_slot.as_deref() == Some(slot)
                && &approval.context.origin.owner.action == action
        })?;
        let origin = &approval.context.origin;
        let policy = self.permission_policy_for_turn(turn);
        let execution = self.agent_turn_executions().get(&turn.turn_id)?;
        (approval.turn_id == turn.turn_id
            && origin.owner.agent_id == turn.agent_id
            && origin.owner.conversation_id == turn.conversation_id
            && origin.owner.group
                == super::provider_execution::provider_log_execution_group_id(execution).ok()?
            && &origin.owner.action == action
            && self.blocked_approvals().get(&approval.request.id) == Some(&approval.request)
            && self.session.is_attached_primary(&approval.controller)
            && self
                .adapter_owned_pane_process_instance(&turn.pane_id)
                .as_ref()
                == Some(&origin.endpoint)
            && self.pane_process_instance_is_current(&origin.endpoint)
            && self.shell_execution_identity_for_pane(&turn.pane_id).ok()? == origin.shell
            && self
                .pane_environment_signature(&turn.pane_id)?
                .stable_hash()
                == origin.environment_hash
            && self.session.config_generation == origin.config_generation
            && self.pane_has_sandbox_override(&turn.pane_id)
            && matches!(
                self.sandbox_config_for_pane(&turn.pane_id),
                crate::runtime::SandboxConfig::PolicyOnly
            )
            && self
                .pane_current_working_directory(&turn.pane_id)?
                .as_path()
                == std::path::Path::new(&scopes.current_directory)
            && scopes.current_directory == approval.context.working_directory
            && Self::same_budget_pane_approval_policy(&policy, &approval.context.policy))
        .then_some(&approval.occurrence)
    }

    /// A negative transport fence, not an approval lookup. It stays in force
    /// even if the original command, endpoint, or decider no longer qualifies.
    pub(super) fn budget_pane_approval_pins_transport(
        &self,
        turn_id: &str,
        action_id: &str,
    ) -> bool {
        self.agent.budget_pane_approvals.values().any(|approval| {
            approval.turn_id == turn_id && approval.context.origin.owner.action.id == action_id
        })
    }

    /// Spend the exact approval at enqueue, leaving only its transport fence
    /// effective until turn retirement.
    pub(super) fn retire_issued_budget_pane_approval(
        &mut self,
        turn_id: &str,
        occurrence: &BudgetPaneApprovalOccurrence,
    ) {
        if let Some(approval) = self
            .agent
            .budget_pane_approvals
            .get_mut(&occurrence.id)
            .filter(|approval| approval.turn_id == turn_id && &approval.occurrence == occurrence)
        {
            approval.issued = true;
            approval.resumed_slot = None;
        }
    }

    /// Rejects one late approved-send publication without inventing an effect,
    /// approval, scheduler claim or result. The real send must run first.
    #[cfg(test)]
    pub(crate) fn fail_next_approved_message_late_publication_for_tests(&mut self) {
        self.agent.fail_next_approved_message_late_publication = true;
    }

    /// Checks whether this blocked slot already has its exact pending pane
    /// approval. This preserves custody, not authority to issue the command.
    pub(super) fn has_original_pending_search_pane_prompt(
        &self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        slot: &ActionResult,
    ) -> bool {
        if !Self::network_batch_has_search(execution) {
            return false;
        }
        let Ok(group) = super::provider_execution::provider_log_execution_group_id(execution)
        else {
            return false;
        };
        self.agent
            .blocked_agent_approval_refs
            .iter()
            .any(|(id, reference)| {
                reference.turn_id == turn.turn_id
                    && reference.action_id == slot.action_id
                    && reference
                        .budget_pane_context
                        .as_ref()
                        .is_some_and(|context| {
                            let owner = &context.origin.owner;
                            owner.group == group
                                && owner.slot == *slot
                                && owner.agent_id == turn.agent_id
                                && owner.conversation_id == turn.conversation_id
                        })
                    && self.blocked_approvals().get(id).is_some_and(|approval| {
                        approval.decision.is_none()
                            && approval.pane_id == turn.pane_id
                            && approval.requesting_agent_id == turn.agent_id
                    })
            })
    }

    /// Runs the apply permission request hooks for execution operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn apply_permission_request_hooks_for_execution(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        let Some(batch) = execution.response.action_batch.clone() else {
            return Ok(0);
        };
        let mut blocked_by_hooks = 0usize;
        for index in 0..execution.action_results.len() {
            if execution.action_results[index].status != ActionStatus::Blocked
                || self.has_original_pending_search_pane_prompt(
                    turn,
                    execution,
                    &execution.action_results[index],
                )
            {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == execution.action_results[index].action_id)
                .ok_or_else(|| {
                    MezError::invalid_state("blocked result does not match an action")
                })?;
            if let Some(block) = self.admit_agent_permission_request_hooks(
                &runtime_permission_request_hook_payload(
                    turn,
                    action,
                    &execution.action_results[index],
                ),
            )? {
                let mut result = ActionResult::failed(
                    turn,
                    action,
                    ActionStatus::Denied,
                    "hook_blocked",
                    block.message.clone(),
                )?;
                result.structured_content_json = Some(block.structured_json());
                execution.action_results[index] = result;
                blocked_by_hooks = blocked_by_hooks.saturating_add(1);
            }
        }
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        Ok(blocked_by_hooks)
    }

    /// Runs the queue blocked approvals for execution operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn queue_blocked_approvals_for_execution(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) -> Result<Vec<String>> {
        self.queue_blocked_approvals_for_execution_with_sandbox_bypass(turn, execution, None)
    }

    /// Queues blocked approvals while optionally granting one exact action an
    /// unsandboxed retry after the approval is accepted.
    fn queue_blocked_approvals_for_execution_with_sandbox_bypass(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        sandbox_bypass_action_id: Option<&str>,
    ) -> Result<Vec<String>> {
        let mut approval_ids = Vec::new();
        let subagent_scope = self.subagent_scope_declaration_for_turn(turn);
        for result in execution
            .action_results
            .iter()
            .filter(|result| result.status == ActionStatus::Blocked)
        {
            if self.has_original_pending_search_pane_prompt(turn, execution, result) {
                continue;
            }
            let message_action = if self.runtime_budget_assembly_enabled()
                && result.action_type == "send_message"
            {
                execution.response.action_batch.as_ref().and_then(|batch| {
                    batch
                        .actions
                        .iter()
                        .find(|action| {
                            action.id == result.action_id
                                && matches!(action.payload, AgentActionPayload::SendMessage { .. })
                        })
                        .cloned()
                })
            } else {
                None
            };
            let message_macro_target = message_action
                .as_ref()
                .and_then(|action| self.approved_message_macro_target(action));
            let message_uses_stored_route = message_action.is_some()
                && message_macro_target.is_none()
                && self.stored_message_actions_enabled();
            let native_filesystem_domain = result.action_type == "apply_patch"
                && self.effective_agent_shell_mode_for_pane(&turn.pane_id)
                    == crate::runtime::config::ShellMode::Native;
            let sandbox_bypass_after_approval = sandbox_bypass_action_id
                == Some(result.action_id.as_str())
                || self
                    .agent
                    .sandbox_fallback_audits
                    .contains_key(&(turn.turn_id.clone(), result.action_id.clone()));
            let budget_pane_context = (!sandbox_bypass_after_approval)
                .then(|| self.budget_pane_proposal_context(turn, execution, result))
                .flatten()
                .map(Box::new);
            let approval_id = self.queue_blocked_approval(runtime_blocked_approval_request(
                turn,
                result,
                subagent_scope.as_ref(),
            ))?;
            self.agent.blocked_agent_approval_refs.insert(
                approval_id.clone(),
                BlockedAgentApprovalRef {
                    turn_id: turn.turn_id.clone(),
                    action_id: result.action_id.clone(),
                    occurrence: std::sync::Arc::new(()),
                    search_plan: result
                        .permission_evaluation
                        .as_deref()
                        .and_then(|evaluation| evaluation.search_plan.clone()),
                    manual_network_approval: false,
                    manual_mcp_approval: false,
                    deferred_policy_reconciliation: None,
                    budget_pane_shell_action: if self.runtime_budget_assembly_enabled()
                        && self.effective_agent_shell_mode_for_pane(&turn.pane_id)
                            == crate::runtime::config::ShellMode::Pane
                        && result.action_type == "shell_command"
                    {
                        execution.response.action_batch.as_ref().and_then(|batch| {
                            batch
                                .actions
                                .iter()
                                .find(|action| {
                                    action.id == result.action_id
                                        && matches!(
                                            action.payload,
                                            AgentActionPayload::ShellCommand { .. }
                                        )
                                })
                                .cloned()
                        })
                    } else {
                        None
                    },
                    budget_pane_context,
                    message_action,
                    message_macro_target,
                    message_uses_stored_route,
                    config_decision_policy: None,
                    config_target: if self.runtime_budget_assembly_enabled()
                        && result.action_type == "config_change"
                    {
                        self.agent_config_change_target().ok().flatten()
                    } else {
                        None
                    },
                    config_action: execution.response.action_batch.as_ref().and_then(|batch| {
                        batch
                            .actions
                            .iter()
                            .find(|action| {
                                action.id == result.action_id
                                    && matches!(
                                        action.payload,
                                        AgentActionPayload::ConfigChange { .. }
                                    )
                            })
                            .cloned()
                    }),
                    native_filesystem_domain,
                    sandbox_bypass_after_approval,
                },
            );
            if let Some(approval) = self.blocked_approvals().get(&approval_id).cloned() {
                let log_line = runtime_agent_pending_approval_log_line(&approval);
                self.append_agent_status_text_to_terminal_buffer(&turn.pane_id, &log_line)?;
            }
            if native_filesystem_domain
                && let Some(action) = execution.response.action_batch.as_ref().and_then(|batch| {
                    batch
                        .actions
                        .iter()
                        .find(|action| action.id == result.action_id)
                })
                && matches!(action.payload, AgentActionPayload::ApplyPatch { .. })
            {
                self.reserve_native_filesystem_approval(turn, action, execution, &approval_id)?;
            }
            approval_ids.push(approval_id);
        }
        if approval_ids.is_empty() {
            return Err(MezError::invalid_state(
                "blocked agent turn did not include blocked action results",
            ));
        }
        Ok(approval_ids)
    }

    /// Converts a trusted pre-payload sandbox failure into one ordinary
    /// approval for an exact, one-shot unsandboxed retry.
    pub(crate) fn offer_sandbox_pre_payload_fallback_approval(
        &mut self,
        backend: crate::runtime::SandboxBackend,
        marker: &str,
        turn_id: &str,
        action_id: &str,
        proof: &str,
    ) -> Result<bool> {
        self.offer_sandbox_fallback_approval(
            marker,
            turn_id,
            action_id,
            RuntimeSandboxFallbackAudit {
                backend,
                reason: "pre_payload_failure".to_string(),
                proof: proof.to_string(),
                partial_effect_warning: false,
                approving_client_id: None,
            },
        )
    }

    /// Converts one trusted or model-assessed sandbox failure into an
    /// approval for an exact, one-shot unsandboxed retry.
    pub(crate) fn offer_sandbox_fallback_approval(
        &mut self,
        marker: &str,
        turn_id: &str,
        action_id: &str,
        fallback: RuntimeSandboxFallbackAudit,
    ) -> Result<bool> {
        let Some(turn) = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .cloned()
        else {
            return Ok(false);
        };
        let Some(mut execution) = self.agent_turn_executions().get(turn_id).cloned() else {
            return Ok(false);
        };
        let batch = execution.response.action_batch.as_ref().ok_or_else(|| {
            MezError::invalid_state("sandbox fallback execution has no action batch")
        })?;
        let action = batch
            .actions
            .iter()
            .find(|action| action.id == action_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("sandbox fallback action is unavailable"))?;
        let result_index = execution
            .action_results
            .iter()
            .position(|result| result.action_id == action_id)
            .ok_or_else(|| MezError::invalid_state("sandbox fallback result is unavailable"))?;
        if execution.action_results[result_index].status != ActionStatus::Running {
            return Ok(false);
        }
        let Some(evaluation) = execution.action_results[result_index]
            .permission_evaluation
            .clone()
        else {
            return Ok(false);
        };
        if evaluation.decision != RuleDecision::Allow {
            return Ok(false);
        }
        let plan = local_action_plan(&action)?.ok_or_else(|| {
            MezError::invalid_state("sandbox fallback action is not shell-backed")
        })?;
        let backend_name = fallback.backend.as_str();
        let configured_intent = self.sandbox_config_for_pane(&turn.pane_id);
        let configured_intent = configured_intent.as_str();
        let mut blocked = ActionResult::blocked(
            &turn,
            &action,
            vec![
                if fallback.partial_effect_warning {
                    format!(
                        "{backend_name} may have caused the command failure after payload execution; partial effects may already exist"
                    )
                } else {
                    format!("{backend_name} failed before payload execution was proven")
                },
                "approval is required for one exact unsandboxed retry".to_string(),
                format!(
                    "the configured {configured_intent} intent remains selected, but this approved retry runs unenforced and can reach host networking"
                ),
            ],
            mez_agent::shell_action_structured_content_json(
                &action,
                &plan,
                Some("pane_shell"),
                true,
                serde_json::json!({
                    "state": "pending",
                    "kind": action.action_type(),
                    "action_id": action.id.as_str(),
                    "command": plan.policy_command,
                    "sandbox_fallback": {
                        "backend": backend_name,
                        "reason": fallback.reason.as_str(),
                        "proof": fallback.proof.as_str(),
                        "payload_exec_proven": fallback.partial_effect_warning,
                        "partial_effect_warning": fallback.partial_effect_warning
                    }
                }),
                &evaluation.matched_rule_ids,
                serde_json::json!({
                    "source": "runtime",
                    "marker": marker,
                    "boundary_state": fallback.reason.as_str(),
                    "payload_exec_proven": fallback.partial_effect_warning,
                    "partial_effect_warning": fallback.partial_effect_warning
                }),
            ),
        );
        blocked.permission_evaluation = Some(evaluation);
        execution.action_results[result_index] = blocked;
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        if execution.terminal_state != AgentTurnState::Blocked {
            return Err(MezError::invalid_state(
                "sandbox fallback approval did not block the agent turn",
            ));
        }

        let fallback_reason = fallback.reason.clone();
        let partial_effect_warning = fallback.partial_effect_warning;

        self.agent
            .sandbox_fallback_audits
            .insert((turn_id.to_string(), action_id.to_string()), fallback);

        self.present_agent_action_outcomes_to_terminal_buffer(&turn.pane_id, &execution)?;
        let transcript_entries =
            self.persist_runtime_agent_turn_execution_transcript(&turn, &execution)?;
        self.queue_blocked_approvals_for_execution_with_sandbox_bypass(
            &turn,
            &execution,
            Some(action_id),
        )?;
        self.agent_turn_executions_mut()
            .insert(turn_id.to_string(), execution.clone());
        let _ = self.agent.agent_scheduler.block_running(turn_id);
        self.agent.pending_agent_provider_tasks.remove(turn_id);
        if self
            .agent_turn_ledger()
            .turn(turn_id)
            .is_some_and(|current| current.state == AgentTurnState::Running)
        {
            self.agent_turn_ledger_mut()
                .finish_turn(turn_id, AgentTurnState::Blocked)?;
        }
        self.reconcile_active_turn_sleep_inhibition();
        self.append_agent_trace_turn_transition(
            &turn,
            turn.state,
            AgentTurnState::Blocked,
            &format!("{backend_name}_pre_payload_fallback_approval"),
        )?;
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"blocked","sandbox_backend":"{}","sandbox_fallback":"{}","marker":"{}","partial_effect_warning":{},"transcript_entries":{}}}"#,
                json_escape(&turn.pane_id),
                json_escape(turn_id),
                json_escape(backend_name),
                json_escape(&fallback_reason),
                json_escape(marker),
                partial_effect_warning,
                transcript_entries
            ),
        )?;
        self.start_ready_agent_turns()?;
        Ok(true)
    }

    /// Reconciles pending blocked agent approvals after permission policy changes.
    ///
    /// # Parameters
    /// - `caller_client_id`: Client that caused the policy update, when known.
    /// - `previous`: Permission policy before the update.
    /// - `source`: Human-readable source of the policy update for lifecycle events.
    pub(crate) fn reconcile_pending_agent_approvals_after_permission_change(
        &mut self,
        caller_client_id: Option<&mez_core::ids::ClientId>,
        previous: &PermissionPolicy,
        source: &str,
    ) -> Result<usize> {
        if previous.preset == self.permission_policy().preset
            && previous.approval_policy == self.permission_policy().approval_policy
            && previous.approval_bypass() == self.permission_policy().approval_bypass()
            && previous.rules() == self.permission_policy().rules()
        {
            return Ok(0);
        }
        let pending_ids = self
            .blocked_approvals()
            .pending()
            .into_iter()
            .map(|approval| approval.id.clone())
            .collect::<Vec<_>>();
        let mut resumed = 0usize;
        for approval_id in pending_ids {
            let Some(approval) = self.blocked_approvals().get(&approval_id).cloned() else {
                continue;
            };
            if !self
                .pending_agent_approval_is_satisfied_by_current_policy(&approval_id, &approval)?
            {
                continue;
            }
            let controller = caller_client_id
                .cloned()
                .or_else(|| self.session.layout_owner_client_id().cloned())
                .ok_or_else(|| {
                    MezError::invalid_state(
                        "policy-resolved blocked approval requires an attached primary client",
                    )
                })?;
            if self
                .check_budget_config_approval_decision(&approval_id)
                .is_err()
            {
                continue;
            }
            resumed = resumed.saturating_add(self.apply_policy_resolved_approval(
                &approval_id,
                DeferredApprovalPolicy {
                    controller,
                    source: source.into(),
                    pane_root: None,
                },
            )?);
        }
        Ok(resumed)
    }

    /// Reconciles pending approvals owned by one pane delegation subtree.
    pub(crate) fn reconcile_pending_agent_approvals_after_pane_permission_change(
        &mut self,
        pane_id: &str,
        source: &str,
    ) -> Result<usize> {
        let root_agent_id = format!("agent-{pane_id}");
        let pending_ids = self
            .blocked_approvals()
            .pending()
            .into_iter()
            .filter_map(|approval| {
                let approval_ref = self.agent.blocked_agent_approval_refs.get(&approval.id)?;
                let turn = self
                    .agent_turn_ledger()
                    .turns()
                    .iter()
                    .find(|turn| turn.turn_id == approval_ref.turn_id)?;
                self.agent_is_in_permission_subtree(&turn.agent_id, &root_agent_id)
                    .then(|| approval.id.clone())
            })
            .collect::<Vec<_>>();
        let mut resumed = 0usize;
        for approval_id in pending_ids {
            let Some(approval) = self.blocked_approvals().get(&approval_id).cloned() else {
                continue;
            };
            if !self
                .pending_agent_approval_is_satisfied_by_current_policy(&approval_id, &approval)?
            {
                continue;
            }
            let controller = self
                .session
                .layout_owner_client_id()
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state(
                        "policy-resolved blocked approval requires an attached primary client",
                    )
                })?;
            if self
                .check_budget_config_approval_decision(&approval_id)
                .is_err()
            {
                continue;
            }
            resumed = resumed.saturating_add(self.apply_policy_resolved_approval(
                &approval_id,
                DeferredApprovalPolicy {
                    controller,
                    source: source.into(),
                    pane_root: Some(pane_id.into()),
                },
            )?);
        }
        Ok(resumed)
    }

    /// Commits an automatic decision, or leaves its exact occurrence pending
    /// while another decision owns reacquisition. This never marks a manual grant.
    fn apply_policy_resolved_approval(
        &mut self,
        approval_id: &str,
        policy: DeferredApprovalPolicy,
    ) -> Result<usize> {
        if self
            .check_search_batch_decision_reacquisition(approval_id, ApprovalDecision::Approve)
            .is_err()
        {
            if let Some(reference) = self.agent.blocked_agent_approval_refs.get_mut(approval_id) {
                reference.deferred_policy_reconciliation = Some(Box::new(policy));
            }
            return Ok(0);
        }
        let decided = self
            .integration
            .blocked_approvals_mut()
            .decide_with_client_at(
                approval_id,
                mez_agent::permissions::ApprovalDecision::Approve,
                None,
                Some(policy.controller.to_string()),
                current_unix_seconds(),
            )?
            .clone();
        self.capture_config_decision_policy(approval_id);
        let count = self
            .resume_approved_blocked_agent_action(approval_id, &decided, &policy.controller)?
            .unwrap_or(0);
        let mut event = serde_json::json!({
            "approval_id": approval_id, "decision":"approve", "state":"decided",
            "source": policy.source, "agent_actions_resumed": count,
        });
        if let Some(pane) = policy.pane_root {
            event["scope"] = "pane-subtree".into();
            event["pane_id"] = pane.into();
        }
        self.append_primary_lifecycle_event(EventKind::ApprovalChanged, event.to_string())?;
        Ok(count)
    }

    /// Rechecks only original pending occurrences whose policy reconciliation
    /// was delayed. An obsolete controller, scope, plan or policy grants nothing.
    pub(super) fn retry_deferred_approval_policy(&mut self, turn_id: &str) -> Result<()> {
        let ids = self
            .blocked_agent_approval_ids_by_turn()
            .remove(turn_id)
            .unwrap_or_default();
        for id in ids {
            if self.agent_turn_is_human_paused(turn_id) {
                break;
            }
            let Some(policy) = self
                .agent
                .blocked_agent_approval_refs
                .get_mut(&id)
                .and_then(|entry| entry.deferred_policy_reconciliation.take())
            else {
                continue;
            };
            let Some(approval) = self.blocked_approvals().get(&id).cloned() else {
                continue;
            };
            if !self.session.is_attached_primary(&policy.controller)
                || policy.pane_root.as_ref().is_some_and(|pane| {
                    !self.agent_turn_ledger().turn(turn_id).is_some_and(|turn| {
                        self.agent_is_in_permission_subtree(
                            &turn.agent_id,
                            &format!("agent-{pane}"),
                        )
                    })
                })
                || self.check_budget_config_approval_decision(&id).is_err()
                || !self.pending_agent_approval_is_satisfied_by_current_policy(&id, &approval)?
            {
                continue;
            }
            self.apply_policy_resolved_approval(&id, *policy)?;
        }
        Ok(())
    }

    /// Reports whether an agent belongs to one active delegation subtree.
    fn agent_is_in_permission_subtree(&self, agent_id: &str, root_agent_id: &str) -> bool {
        let mut current = agent_id;
        let mut visited = std::collections::BTreeSet::new();
        loop {
            if current == root_agent_id {
                return true;
            }
            if !visited.insert(current.to_string()) {
                return false;
            }
            if !self.subagent_lineage_has_live_parent_authority(current) {
                return false;
            }
            let Some(lineage) = self.subagent_lineage(current) else {
                return false;
            };
            current = &lineage.parent_agent_id;
        }
    }

    /// Reports whether a pending blocked approval is now satisfied by policy.
    ///
    /// # Parameters
    /// - `approval_id`: Identifier of the pending blocked approval.
    /// - `approval`: Pending blocked approval metadata.
    fn pending_agent_approval_is_satisfied_by_current_policy(
        &self,
        approval_id: &str,
        approval: &BlockedApprovalRequest,
    ) -> Result<bool> {
        if approval.state != mez_agent::permissions::BlockedApprovalState::Pending
            || self.check_budget_pane_patch_approval(approval_id).is_err()
        {
            return Ok(false);
        }
        let Some(approval_ref) = self.agent.blocked_agent_approval_refs.get(approval_id) else {
            return Ok(false);
        };
        // A frozen pane proposal needs its original context validated at an
        // authenticated once-decision. Policy changes do not supply that decision.
        if self.runtime_budget_assembly_enabled() && approval_ref.budget_pane_context.is_some() {
            return Ok(false);
        }
        let execution = self
            .agent_turn_executions()
            .get(&approval_ref.turn_id)
            .ok_or_else(|| MezError::invalid_state("blocked agent execution is unavailable"))?;
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == approval_ref.turn_id)
            .ok_or_else(|| MezError::new(crate::error::MezErrorKind::NotFound, "turn not found"))?;
        let batch = execution
            .response
            .action_batch
            .as_ref()
            .ok_or_else(|| MezError::invalid_state("blocked execution has no action batch"))?;
        let action = batch
            .actions
            .iter()
            .find(|action| action.id == approval_ref.action_id)
            .ok_or_else(|| {
                MezError::invalid_state("blocked approval does not match an agent action")
            })?;
        if approval.action_kind == "web_search" || action.action_type() == "web_search" {
            if approval.action_kind != action.action_type()
                || self.check_search_approval_context(approval_id).is_err()
            {
                return Ok(false);
            }
            return Ok(self
                .search_dispatch_refusal(turn, action, approval_ref.search_plan.as_deref(), false)?
                .is_none());
        }
        if Self::network_batch_has_search(execution) && action.action_type() == "fetch_url" {
            return Ok(approval.action_kind == "fetch_url"
                && self
                    .fetch_claim_policy_refusal(turn, action, false)?
                    .is_none());
        }
        let permission_policy = self.permission_policy_for_turn(turn);
        if permission_policy.approval_bypass()
            || permission_policy.approval_policy.bypasses_prompts()
        {
            return Ok(true);
        }
        match &action.payload {
            _ if mez_agent::local_action_policy(action)?.is_some() => {
                let Some(plan) = mez_agent::local_action_policy(action)? else {
                    return Ok(false);
                };
                let subagent_scope = self.subagent_scope_declaration_for_turn(turn);
                let shell_classification = self.shell_classification_for_pane(&turn.pane_id);
                let filter_paths = crate::runtime::config::sandbox_applies_to_policy(
                    &self.sandbox_config_for_pane(&turn.pane_id),
                    &permission_policy,
                ) && !self
                    .sandbox_bypass_active_for_action(&turn.turn_id, &action.id);
                if let Some(scope) = subagent_scope.as_ref()
                    && let Some(_message) = mez_agent::subagent_action_scope_violation(
                        mez_agent::subagent_scope_enforcement(filter_paths),
                        scope,
                        action,
                        &plan.policy_command,
                        shell_classification.as_str(),
                    )
                    .map_err(MezError::invalid_args)?
                {
                    return Ok(false);
                }
                let path_scopes = if !filter_paths || subagent_scope.is_some() {
                    None
                } else {
                    self.path_scopes_for_pane(&turn.pane_id)
                };
                Ok(matches!(
                    permission_policy.evaluate_shell_command_structured_with_approvals_scoped_for_shell_classification(
                        &plan.policy_command,
                        self.session_approvals(),
                        path_scopes.as_ref(),
                        shell_classification.as_str(),
                    ).decision,
                    RuleDecision::Allow
                ) || (permission_policy.approval_policy == mez_agent::ApprovalPolicy::AutoAllow
                    && !plan.summary.trim().is_empty()))
            }
            _ if network_action_plan(action).is_some() => {
                let Some(plan) = network_action_plan(action) else {
                    return Ok(false);
                };
                Ok(matches!(
                    permission_policy.evaluate_shell_command_with_approvals_scoped(
                        &plan.policy_command,
                        self.session_approvals(),
                        None,
                    ),
                    RuleDecision::Allow
                ) || (permission_policy.approval_policy == mez_agent::ApprovalPolicy::AutoAllow
                    && mez_agent::action_supports_auto_allow(
                        action,
                        mez_agent::ActionPlanningInput {
                            network_plan: Some(&plan),
                            ..mez_agent::ActionPlanningInput::default()
                        },
                    )))
            }
            AgentActionPayload::McpCall { .. } => Ok(permission_policy.approval_policy
                == mez_agent::ApprovalPolicy::AutoAllow
                && mez_agent::action_supports_auto_allow(
                    action,
                    mez_agent::ActionPlanningInput::default(),
                )),
            AgentActionPayload::ConfigChange { .. } => Ok(permission_policy.approval_policy
                == mez_agent::ApprovalPolicy::AutoAllow
                && mez_agent::action_supports_auto_allow(
                    action,
                    mez_agent::ActionPlanningInput::default(),
                )),
            AgentActionPayload::SendMessage {
                recipient, scope, ..
            } => Ok(matches!(
                crate::runtime::runtime_message_recipient_decision(
                    &permission_policy,
                    recipient,
                    scope.as_deref(),
                ),
                RuleDecision::Allow
            ) || (permission_policy.approval_policy
                == mez_agent::ApprovalPolicy::AutoAllow
                && mez_agent::action_supports_auto_allow(
                    action,
                    mez_agent::ActionPlanningInput::default(),
                ))),
            _ => Ok(false),
        }
    }

    /// Do not consume an irreversible decision while an earlier gated approval owns
    /// this turn. The pending request can still be decided after settlement.
    pub(crate) fn check_budget_config_approval_decision(&self, approval_id: &str) -> Result<()> {
        if !self.runtime_budget_assembly_enabled() {
            return Ok(());
        }
        let Some(reference) = self.agent.blocked_agent_approval_refs.get(approval_id) else {
            return Ok(());
        };
        let turn_id = &reference.turn_id;
        if self
            .agent
            .retained_config_continuations
            .contains_key(turn_id)
            || self
                .agent
                .retained_metadata_continuations
                .get(turn_id)
                .is_some_and(|source| source.metadata.approved_message.is_some())
            || self
                .agent
                .blocked_agent_approval_refs
                .iter()
                .any(|(id, other)| {
                    id != approval_id
                        && other.turn_id == *turn_id
                        && other.config_decision_policy.is_some()
                })
            || ((reference.config_action.is_some()
                || (reference.message_action.is_some() && !reference.message_uses_stored_route))
                && self
                    .agent_turn_ledger()
                    .turn(turn_id)
                    .is_none_or(|turn| turn.state != AgentTurnState::Blocked))
        {
            return Err(MezError::conflict(
                "approval is waiting for the current action to settle",
            ));
        }
        Ok(())
    }

    /// Snapshot the policy at successful decision ingress, before scheduling
    /// can yield. Do not refresh it on reacquisition or on a duplicate reply.
    pub(crate) fn capture_config_decision_policy(&mut self, approval_id: &str) {
        if !self.runtime_budget_assembly_enabled() {
            return;
        }
        let Some(reference) = self.agent.blocked_agent_approval_refs.get(approval_id) else {
            return;
        };
        if (reference.config_action.is_none()
            && (reference.message_action.is_none() || reference.message_uses_stored_route))
            || reference.config_decision_policy.is_some()
        {
            return;
        }
        let Some(turn) = self.agent_turn_ledger().turn(&reference.turn_id) else {
            return;
        };
        let policy = self.permission_policy_for_turn(turn);
        if let Some(reference) = self.agent.blocked_agent_approval_refs.get_mut(approval_id) {
            reference.config_decision_policy = Some(policy);
        }
    }

    /// Resumes one decided action after its turn fairly reacquires capacity.
    ///
    /// Returns `true` when a retained approved or redirected action was
    /// executed. Dependency-waiting turns have no decided approval and continue
    /// through the ordinary provider-resumption path.
    pub(crate) fn resume_decided_agent_action_after_reacquisition(
        &mut self,
        turn_id: &str,
    ) -> Result<bool> {
        if self.agent_turn_is_human_paused(turn_id) {
            return Ok(false);
        }
        let budgeted = self.runtime_budget_assembly_enabled();
        // This is a fresh projection of live references, not an ownership
        // table. Taking its list must never consume the original approval.
        let approval_ids = self
            .blocked_agent_approval_ids_by_turn()
            .remove(turn_id)
            .unwrap_or_default();
        let decided = approval_ids.into_iter().find_map(|approval_id| {
            let approval = self.blocked_approvals().get(&approval_id)?.clone();
            matches!(
                approval.decision,
                Some(
                    mez_agent::permissions::ApprovalDecision::Approve
                        | mez_agent::permissions::ApprovalDecision::Redirect
                )
            )
            .then_some((approval_id, approval))
        });
        let Some((approval_id, approval)) = decided else {
            return Ok(false);
        };
        let staged_approval = budgeted
            && (approval.action_kind == "config_change"
                || self
                    .agent
                    .blocked_agent_approval_refs
                    .get(&approval_id)
                    .is_some_and(|reference| {
                        reference.message_action.is_some() && !reference.message_uses_stored_route
                    }));
        match approval.decision {
            Some(mez_agent::permissions::ApprovalDecision::Approve) => {
                let controller = approval
                    .decided_by_client_id
                    .as_deref()
                    .and_then(mez_core::ids::ClientId::opaque)
                    .or_else(|| {
                        (!staged_approval)
                            .then(|| self.session.layout_owner_client_id().cloned())
                            .flatten()
                    })
                    .ok_or_else(|| {
                        MezError::invalid_state(
                            "approved action resumption requires an attached client identity",
                        )
                    })?;
                Ok(self
                    .resume_approved_blocked_agent_action(&approval_id, &approval, &controller)?
                    .is_some())
            }
            Some(mez_agent::permissions::ApprovalDecision::Redirect) => Ok(self
                .settle_decided_blocked_agent_action(&approval_id, &approval)?
                .is_some()),
            _ => Ok(false),
        }
    }

    /// Runs the resume approved blocked agent action operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn resume_approved_blocked_agent_action(
        &mut self,
        approval_id: &str,
        approval: &BlockedApprovalRequest,
        caller_client_id: &mez_core::ids::ClientId,
    ) -> Result<Option<usize>> {
        if !matches!(
            approval.action_kind.as_str(),
            "shell_command"
                | "apply_patch"
                | "mcp_call"
                | "config_change"
                | "web_search"
                | "fetch_url"
                | "send_message"
        ) {
            return Ok(None);
        }
        let Some(approval_ref) = self
            .agent
            .blocked_agent_approval_refs
            .get(approval_id)
            .cloned()
        else {
            return Ok(None);
        };
        if self.agent_turn_is_human_paused(&approval_ref.turn_id) {
            return Ok(None);
        }
        self.check_budget_pane_patch_approval(approval_id)?;
        let mut execution = self
            .agent_turn_executions()
            .get(&approval_ref.turn_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("blocked agent execution is unavailable"))?;
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == approval_ref.turn_id)
            .cloned()
            .ok_or_else(|| MezError::new(crate::error::MezErrorKind::NotFound, "turn not found"))?;
        let batch = execution
            .response
            .action_batch
            .as_ref()
            .ok_or_else(|| MezError::invalid_state("blocked execution has no action batch"))?;
        let action = batch
            .actions
            .iter()
            .find(|action| action.id == approval_ref.action_id)
            .cloned()
            .ok_or_else(|| {
                MezError::invalid_state("blocked approval does not match an agent action")
            })?;
        let result_index = execution
            .action_results
            .iter()
            .position(|result| result.action_id == approval_ref.action_id)
            .ok_or_else(|| {
                MezError::invalid_state("blocked approval does not match an action result")
            })?;
        if self.runtime_budget_assembly_enabled()
            && (approval_ref.budget_pane_shell_action.is_some()
                || (self.effective_agent_shell_mode_for_pane(&turn.pane_id)
                    == crate::runtime::config::ShellMode::Pane
                    && (approval.action_kind == "shell_command"
                        || action.action_type() == "shell_command")))
            && (approval_ref.budget_pane_shell_action.as_ref() != Some(&action)
                || approval.action_kind != "shell_command"
                || self.effective_agent_shell_mode_for_pane(&turn.pane_id)
                    != crate::runtime::config::ShellMode::Pane)
        {
            return Err(MezError::conflict(
                "approved pane shell action differs from its original proposal or mode",
            ));
        }
        if self.runtime_budget_assembly_enabled()
            && (approval.action_kind == "config_change"
                || approval_ref.config_action.is_some()
                || action.action_type() == "config_change")
        {
            let result = &execution.action_results[result_index];
            if approval.action_kind != "config_change"
                || approval_ref.config_action.as_ref() != Some(&action)
                || action.action_type() != "config_change"
                || result.action_type != "config_change"
                || result.turn_id != turn.turn_id
                || result.agent_id != turn.agent_id
                || batch.actions.iter().filter(|a| a.id == action.id).count() != 1
                || execution
                    .action_results
                    .iter()
                    .filter(|r| r.action_id == action.id)
                    .count()
                    != 1
            {
                return Err(MezError::conflict(
                    "approved config does not match its original action and result",
                ));
            }
        }
        let macro_target = self.approved_message_macro_target(&action);
        let stored_message_approval = self.approval_uses_stored_message_route(&action);
        if self.runtime_budget_assembly_enabled()
            && (approval.action_kind == "send_message"
                || approval_ref.message_action.is_some()
                || action.action_type() == "send_message")
        {
            let result = &execution.action_results[result_index];
            if approval.action_kind != "send_message"
                || approval_ref.message_action.as_ref() != Some(&action)
                || result.action_type != "send_message"
                || result.turn_id != turn.turn_id
                || result.agent_id != turn.agent_id
                || batch.actions.iter().filter(|a| a.id == action.id).count() != 1
                || execution
                    .action_results
                    .iter()
                    .filter(|r| r.action_id == action.id)
                    .count()
                    != 1
                || macro_target != approval_ref.message_macro_target
                || stored_message_approval != approval_ref.message_uses_stored_route
            {
                return Err(MezError::conflict(
                    "approved send differs from its original proposal or route",
                ));
            }
        }
        if execution.action_results[result_index].status != ActionStatus::Blocked {
            return Ok(None);
        }
        let native_patch_approval = self
            .native_filesystem_action_requires_adapter(&turn.turn_id, &action.id)
            || (matches!(action.payload, AgentActionPayload::ApplyPatch { .. })
                && self.effective_agent_shell_mode_for_pane(&turn.pane_id)
                    == crate::runtime::config::ShellMode::Native);
        if native_patch_approval {
            // Validate the original admission domain before reacquiring scheduler
            // capacity or granting a bypass. Current Pane mode cannot reinterpret
            // the frozen native request as approval for executable shell work.
            self.retain_native_filesystem_approval(&turn, &action, &execution, approval_id)?;
        }
        if turn.state == AgentTurnState::Blocked && !stored_message_approval {
            self.agent.agent_scheduler.requeue_blocked(&turn.turn_id)?;
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                &turn.turn_id,
                "scheduler blocked -> queued reason=approval_approved capacity=reacquire",
            )?;
            self.start_ready_agent_turns()?;
            return Ok(Some(1));
        }
        if self.runtime_budget_assembly_enabled()
            && matches!(action.payload, AgentActionPayload::ConfigChange { .. })
        {
            return self.stage_approved_budget_config(
                turn,
                execution,
                approval,
                approval_ref,
                caller_client_id,
                result_index,
            );
        }
        let retained_permission_evaluation = execution.action_results[result_index]
            .permission_evaluation
            .clone();
        if approval_ref.sandbox_bypass_after_approval {
            if let Some(audit) = self
                .agent
                .sandbox_fallback_audits
                .get_mut(&(turn.turn_id.clone(), action.id.clone()))
            {
                audit.approving_client_id = Some(caller_client_id.to_string());
            }
            self.grant_sandbox_bypass_after_approval(&turn.turn_id, &action.id);
        }
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "approval {} decision=approved action={} kind={}",
                approval_id, action.id, approval.action_kind
            ),
        )?;
        match &action.payload {
            AgentActionPayload::ApplyPatch { .. } if native_patch_approval => {
                let mut resumed = ActionResult::running(
                    &turn,
                    &action,
                    vec!["approved native patch accepted for filesystem dispatch".into()],
                    Some(
                        serde_json::json!({"kind":"apply_patch", "policy_descriptor":"apply_patch",
                        "execution_target":"native_runtime", "sent_to_pane":false,
                        "dispatch_state":"pending", "approval_id":approval_id})
                        .to_string(),
                    ),
                );
                resumed.permission_evaluation = retained_permission_evaluation.clone();
                execution.action_results[result_index] = resumed;
                execution.terminal_state = AgentTurnState::Running;
                self.dispatch_running_shell_actions_to_panes(&turn, &mut execution)?;
            }
            _ if local_action_plan(&action)?.is_some() => {
                let Some(plan) = local_action_plan(&action)? else {
                    return Err(MezError::invalid_state(
                        "approved shell-backed action has no local action plan",
                    ));
                };
                let command = plan.command.as_str();
                let subagent_scope = self.subagent_scope_declaration_for_turn(&turn);
                let permission_policy = self.permission_policy_for_turn(&turn);
                let shell_classification = self.shell_classification_for_pane(&turn.pane_id);
                let filter_paths = crate::runtime::config::sandbox_applies_to_policy(
                    &self.sandbox_config_for_pane(&turn.pane_id),
                    &permission_policy,
                ) && !approval_ref.sandbox_bypass_after_approval;
                let path_scopes = if !filter_paths || subagent_scope.is_some() {
                    None
                } else {
                    self.path_scopes_for_pane(&turn.pane_id)
                };
                match permission_policy
                    .evaluate_shell_command_structured_with_approvals_scoped_for_shell_classification(
                        &plan.policy_command,
                        self.session_approvals(),
                        path_scopes.as_ref(),
                        shell_classification.as_str(),
                    )
                    .decision
                {
                    RuleDecision::Allow => {}
                    RuleDecision::Prompt
                        if approval.state
                            == mez_agent::permissions::BlockedApprovalState::Approved
                            && approval.decision
                                == Some(mez_agent::permissions::ApprovalDecision::Approve) => {}
                    RuleDecision::Prompt => {
                        return Err(MezError::conflict(
                            "approved shell action still requires approval",
                        ));
                    }
                    RuleDecision::Forbid => {
                        return Err(MezError::forbidden(
                            "approved shell action is forbidden by current permission policy",
                        ));
                    }
                }
                let matched_rule_ids = retained_permission_evaluation
                    .as_ref()
                    .map(|evaluation| evaluation.matched_rule_ids.as_slice())
                    .unwrap_or_default();
                let mut resumed_result = ActionResult::running(
                    &turn,
                    &action,
                    vec!["approved local action accepted for local dispatch".to_string()],
                    Some(mez_agent::shell_action_structured_content_json(
                        &action,
                        &plan,
                        Some("pending_local_dispatch"),
                        false,
                        serde_json::json!({
                            "state": "approved",
                            "kind": action.action_type(),
                            "action_id": action.id.as_str(),
                            "approval_id": approval_id,
                            "command": runtime_agent_context_command(&action, command)
                        }),
                        matched_rule_ids,
                        serde_json::json!({"state":"pending_dispatch"}),
                    )),
                );
                resumed_result.permission_evaluation = retained_permission_evaluation.clone();
                if let Some(retained) = self.agent.budget_pane_approvals.get(approval_id) {
                    let matches_occurrence = !retained.issued
                        && std::sync::Arc::ptr_eq(
                            &retained.occurrence.allocation,
                            &approval_ref.occurrence,
                        )
                        && &retained.request == approval
                        && retained.context.origin.owner.action == action
                        && retained.context.origin.owner.slot
                            == execution.action_results[result_index]
                        && self.budget_pane_proposal_is_current(&turn.turn_id, &retained.context);
                    if !matches_occurrence {
                        return Err(MezError::conflict(
                            "approved pane command differs from its original proposal or mode",
                        ));
                    }
                    if let Some(retained) = self.agent.budget_pane_approvals.get_mut(approval_id) {
                        retained.resumed_slot = Some(Box::new(resumed_result.clone()));
                    }
                }
                execution.action_results[result_index] = resumed_result;
                execution.terminal_state = AgentTurnState::Running;
                self.append_agent_trace_turn_event(
                    &turn.pane_id,
                    &turn.turn_id,
                    &format!(
                        "action {} blocked -> running reason=approval_approved",
                        action.id
                    ),
                )?;
                self.dispatch_running_shell_actions_to_panes(&turn, &mut execution)?;
            }
            AgentActionPayload::WebSearch { .. } => {
                if approval.action_kind != "web_search" {
                    return Err(MezError::conflict(
                        "search approval differs from its original action",
                    ));
                }
                // Offer the retained action, not a new permission decision.
                // Claim-time revalidation settles a stale plan or explicit
                // denial on the ordinary external completion path.
                let structured = approval_ref
                    .search_plan
                    .as_deref()
                    .map(mez_agent::search::SearchExecutionPlan::public_evidence)
                    .transpose()
                    .map_err(|error| MezError::invalid_state(error.to_string()))?;
                let mut result = ActionResult::running(
                    &turn,
                    &action,
                    vec!["approved search queued for external dispatch".to_string()],
                    Some(
                        serde_json::json!({
                            "kind": "web_search",
                            "search_plan": structured,
                            "response": {"state": "pending_runtime_network"},
                        })
                        .to_string(),
                    ),
                );
                result.permission_evaluation = retained_permission_evaluation.clone();
                execution.action_results[result_index] = result;
                let mut offer =
                    crate::runtime::agent_state::RuntimeApprovedExternalOffer::new(None);
                offer.search_authorization = approval_ref
                    .search_plan
                    .clone()
                    .map(|plan| (plan, approval_ref.manual_network_approval));
                self.agent
                    .pending_approved_external_actions
                    .insert((turn.turn_id.clone(), action.id.clone()), offer);
            }
            _ if network_action_plan(&action).is_some() => {
                let Some(plan) = network_action_plan(&action) else {
                    return Err(MezError::invalid_state(
                        "approved network action has no network action plan",
                    ));
                };
                // Mixed batches settle a fresh fetch refusal through the exact
                // external claim owner, preserving its siblings and correction.
                // Do not let the legacy unscoped check fail scheduler startup.
                if !Self::network_batch_has_search(&execution) {
                    let permission_policy = self.permission_policy_for_turn(&turn);
                    match permission_policy.evaluate_shell_command_with_approvals_scoped(
                        &plan.policy_command,
                        self.session_approvals(),
                        None,
                    ) {
                        RuleDecision::Allow => {}
                        RuleDecision::Prompt
                            if approval.state
                                == mez_agent::permissions::BlockedApprovalState::Approved
                                && approval.decision
                                    == Some(mez_agent::permissions::ApprovalDecision::Approve) => {}
                        RuleDecision::Prompt => {
                            return Err(MezError::conflict(
                                "approved network action still requires approval",
                            ));
                        }
                        RuleDecision::Forbid => {
                            return Err(MezError::forbidden(
                                "approved network action is forbidden by current permission policy",
                            ));
                        }
                    }
                }
                let mut resumed_result = ActionResult::running(
                    &turn,
                    &action,
                    vec!["approved network action queued for external dispatch".to_string()],
                    Some(
                        serde_json::json!({
                            "state": "approved",
                            "kind": action.action_type(),
                            "action_id": action.id.as_str(),
                            "dispatch": "external_worker"
                        })
                        .to_string(),
                    ),
                );
                resumed_result.permission_evaluation = retained_permission_evaluation.clone();
                execution.action_results[result_index] = resumed_result;
                execution.terminal_state = AgentTurnState::Running;
                self.append_agent_trace_turn_event(
                    &turn.pane_id,
                    &turn.turn_id,
                    &format!(
                        "action {} blocked -> running reason=approval_approved_network_queued",
                        action.id
                    ),
                )?;
                let mut offer =
                    crate::runtime::agent_state::RuntimeApprovedExternalOffer::new(None);
                offer.manual_fetch_approval = approval_ref.manual_network_approval;
                self.agent
                    .pending_approved_external_actions
                    .insert((turn.turn_id.clone(), action.id.clone()), offer);
            }
            AgentActionPayload::McpCall {
                server,
                tool,
                arguments_json,
            } => {
                let (server_id, tool_name, tool_arguments) =
                    (server.clone(), tool.clone(), arguments_json.clone());
                let approved_schema_generation =
                    self.approved_mcp_schema_generation(&server_id, &tool_name, &tool_arguments);
                let mut resumed_result = ActionResult::running(
                    &turn,
                    &action,
                    vec!["approved MCP action queued for external dispatch".to_string()],
                    Some(
                        serde_json::json!({
                            "state": "approved",
                            "kind": action.action_type(),
                            "action_id": action.id.as_str(),
                            "dispatch": "external_worker"
                        })
                        .to_string(),
                    ),
                );
                resumed_result.permission_evaluation = retained_permission_evaluation.clone();
                execution.action_results[result_index] = resumed_result;
                execution.terminal_state = AgentTurnState::Running;
                self.append_agent_trace_turn_event(
                    &turn.pane_id,
                    &turn.turn_id,
                    &format!(
                        "action {} blocked -> running reason=approval_approved_mcp_queued",
                        action.id
                    ),
                )?;
                let mut offer = crate::runtime::agent_state::RuntimeApprovedExternalOffer::new(
                    approved_schema_generation,
                );
                offer.manual_mcp_approval = approval_ref.manual_mcp_approval;
                self.agent
                    .pending_approved_external_actions
                    .insert((turn.turn_id.clone(), action.id.clone()), offer);
            }
            AgentActionPayload::ConfigChange { .. } => {
                if !self.queue_ordered_provider_header(&turn.pane_id, &execution, &action)? {
                    self.append_agent_status_text_to_terminal_buffer(
                        &turn.pane_id,
                        &format!(
                            "agent: {}",
                            runtime_agent_action_summary(&action)
                                .unwrap_or_else(|| "config change".to_string())
                        ),
                    )?;
                }
                let result = self.execute_config_change_action_for_turn(
                    &turn,
                    &action,
                    caller_client_id,
                    "approved",
                )?;
                if result.is_error {
                    self.append_agent_error_text_to_terminal_buffer(
                        &turn.pane_id,
                        &format!(
                            "agent: configuration change failed: {}",
                            result.content_text()
                        ),
                    )?;
                }
                execution.action_results[result_index] = result;
                self.flush_ordered_provider_headers(&turn.pane_id, &execution)?;
            }
            AgentActionPayload::SendMessage { .. } => {
                let AgentActionPayload::SendMessage {
                    recipient,
                    scope,
                    content_type,
                    payload,
                    ..
                } = &action.payload
                else {
                    return Err(MezError::invalid_state(
                        "approved send_message action payload changed",
                    ));
                };
                let approved = execution.action_results[result_index]
                    .structured_content_json
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                    .and_then(|value| value.get("approval").cloned())
                    .ok_or_else(|| {
                        MezError::invalid_state(
                            "approved send_message result has no approval payload",
                        )
                    })?;
                let approved_digest = mez_agent::message_payload_digest(content_type, payload);
                let matches_approved_identity = approved
                    .get("recipient")
                    .and_then(serde_json::Value::as_str)
                    == Some(recipient.as_str())
                    && approved.get("scope").and_then(serde_json::Value::as_str)
                        == Some(scope.as_deref().unwrap_or("project"))
                    && approved
                        .get("content_type")
                        .and_then(serde_json::Value::as_str)
                        == Some(content_type.as_str())
                    && approved
                        .get("payload_sha256")
                        .and_then(serde_json::Value::as_str)
                        == Some(approved_digest.as_str());
                if !matches_approved_identity {
                    return Err(MezError::conflict(
                        "approved send_message no longer matches the approved recipient or payload",
                    ));
                }
                if self.runtime_budget_assembly_enabled() && !stored_message_approval {
                    return self.stage_approved_inline_message(
                        turn,
                        execution,
                        approval,
                        approval_ref,
                        caller_client_id,
                        result_index,
                    );
                }
                // An inline approved send may have no outstanding worker
                // receipt. Reserve its existing completion owner before the
                // effect so startup-error cleanup can transfer original-target
                // evidence instead of deleting the last accepted result.
                let group = super::provider_execution::provider_log_execution_group_id(&execution)?;
                self.reserve_completion_group(&turn.turn_id, &group)?;
                if stored_message_approval {
                    // Original decision/body/group are retained before either
                    // storage or provider capacity can defer this operation.
                    let expected = execution.clone();
                    let outcome = self.execute_approved_message_action_for_turn(
                        &turn,
                        result_index,
                        &action,
                        approval_id,
                    )?;
                    execution.action_results[result_index] = outcome.result;
                    execution.terminal_state = runtime_agent_turn_state_from_action_results(
                        &execution.action_results,
                        execution.final_turn,
                    );
                    self.adopt_completion_canonical_transition(&turn, &expected, &execution)?;
                    self.retire_stall_approval_hold(approval_id);
                    if execution.action_results[result_index].is_terminal() {
                        self.append_action_result_context_if_absent(
                            &turn.turn_id,
                            &execution.action_results[result_index],
                        )?;
                    }
                    if !self.message_completion_pending(&turn.turn_id) {
                        self.retain_completion_settlement_intent(
                            &turn.turn_id,
                            if execution.terminal_state == AgentTurnState::Failed {
                                super::completion::CompletionSettlementIntent::Failure
                            } else {
                                super::completion::CompletionSettlementIntent::Ordinary
                            },
                        );
                        self.retain_stored_message_continuation(&turn.turn_id)?;
                    }
                    self.queue_ordered_provider_header(&turn.pane_id, &execution, &action)?;
                    self.flush_ordered_provider_headers(&turn.pane_id, &execution)?;
                    return Ok(Some(1));
                }
                if !self.queue_ordered_provider_header(&turn.pane_id, &execution, &action)? {
                    self.append_agent_status_text_to_terminal_buffer(
                        &turn.pane_id,
                        &format!(
                            "agent: {}",
                            runtime_agent_action_summary(&action)
                                .unwrap_or_else(|| "message".to_string())
                        ),
                    )?;
                }
                let outcome = self.execute_approved_message_action_for_turn(
                    &turn,
                    result_index,
                    &action,
                    approval_id,
                )?;
                execution.action_results[result_index] = outcome.result;
                // Own the authoritative result before any subsequent fallible
                // publication or continuation. Cleanup must never recover the
                // old Blocked slot after an irreversible native acceptance.
                self.retire_stall_approval_hold(approval_id);
                execution.terminal_state = runtime_agent_turn_state_from_action_results(
                    &execution.action_results,
                    execution.final_turn,
                );
                self.agent_turn_executions_mut()
                    .insert(turn.turn_id.clone(), execution.clone());
                if let Some(error) = outcome.post_accept_error {
                    let observed = execution.action_results[result_index].clone();
                    return Err(self.retain_settled_results_after_application_error(
                        &turn.turn_id,
                        &execution,
                        std::slice::from_ref(&observed),
                        error,
                    ));
                }
                if execution.action_results[result_index].is_terminal() {
                    self.append_action_result_context_if_absent(
                        &turn.turn_id,
                        &execution.action_results[result_index],
                    )?;
                }
                let publication = (|| {
                    self.flush_ordered_provider_headers(&turn.pane_id, &execution)?;
                    self.finalize_settled_outbound_message_previews(
                        &turn.pane_id,
                        &turn.turn_id,
                        &execution,
                    )
                })();
                if let Err(error) = publication {
                    let observed = execution.action_results[result_index].clone();
                    return Err(self.retain_settled_results_after_application_error(
                        &turn.turn_id,
                        &execution,
                        std::slice::from_ref(&observed),
                        error,
                    ));
                }
            }
            _ => return Ok(None),
        }
        self.finish_approved_action_execution(&turn, execution, approval_id, result_index)
    }

    /// Retires one exact approval owner. A repeated decision or an absent
    /// reference does not reopen deferred peer-wait checks.
    fn retire_stall_approval_hold(&mut self, approval_id: &str) {
        if self
            .agent
            .blocked_agent_approval_refs
            .remove(approval_id)
            .is_some()
        {
            self.note_request_stall_settlement();
        }
    }

    /// Common approval settlement, after the original effect has been issued.
    pub(super) fn finish_approved_action_execution(
        &mut self,
        turn: &AgentTurnRecord,
        mut execution: AgentTurnExecution,
        approval_id: &str,
        result_index: usize,
    ) -> Result<Option<usize>> {
        self.retire_stall_approval_hold(approval_id);
        if self.agent_provider_failure_is_refused(&turn.turn_id) {
            return Ok(Some(1));
        }
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        self.offer_unissued_network_siblings(turn, &execution);
        if execution.terminal_state == AgentTurnState::Failed
            && Self::network_batch_has_search(&execution)
        {
            self.settle_failed_search_skipped_slots(turn, &mut execution)?;
            if self.execution_has_running_external_sibling(&turn.turn_id, &execution) {
                execution.terminal_state = AgentTurnState::Running;
            }
        }
        // A settled search failure must not retire an approved pane writer
        // before it can claim its original slot. Its eventual result will
        // recompute the aggregate and handle the retained search failure.
        if execution.terminal_state == AgentTurnState::Failed
            && Self::network_batch_has_search(&execution)
            && self
                .agent
                .budget_pane_approvals
                .get(approval_id)
                .is_some_and(|owner| {
                    owner.turn_id == turn.turn_id
                        && !owner.issued
                        && owner.resumed_slot.as_deref()
                            == Some(&execution.action_results[result_index])
                        && execution.action_results[result_index].status == ActionStatus::Running
                        && execution
                            .action_results
                            .iter()
                            .enumerate()
                            .all(|(index, result)| index == result_index || result.is_terminal())
                })
        {
            execution.terminal_state = AgentTurnState::Running;
        }
        self.flush_ordered_provider_headers(&turn.pane_id, &execution)?;
        #[cfg(test)]
        if execution.action_results[result_index].action_type == "send_message"
            && std::mem::take(&mut self.agent.fail_next_approved_message_late_publication)
        {
            return Err(MezError::invalid_state(
                "injected approved message late publication failure",
            ));
        }
        self.present_deferred_agent_say_actions_to_terminal_buffer(&turn.pane_id, &execution)?;
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "approval_resume recalculated terminal_state={}",
                runtime_agent_turn_state_name(execution.terminal_state)
            ),
        )?;
        if execution.terminal_state == AgentTurnState::Running
            && execution.action_results[result_index].action_type == "send_message"
            && self.message_completion_pending(&turn.turn_id)
        {
            // Both direct and writer-ordered approvals arrive here after the
            // original grant was consumed. Never keep a provider slot for mail.
            self.agent_turn_executions_mut()
                .insert(turn.turn_id.clone(), execution);
            self.agent.agent_scheduler.wait_running(&turn.turn_id)?;
            self.agent
                .pending_agent_provider_tasks
                .remove(&turn.turn_id);
            self.agent_turn_ledger_mut()
                .finish_turn(&turn.turn_id, AgentTurnState::Blocked)?;
            self.reconcile_active_turn_sleep_inhibition();
            self.start_ready_agent_turns()?;
            return Ok(Some(1));
        }
        if self.runtime_budget_assembly_enabled()
            && execution.terminal_state == AgentTurnState::Blocked
            && (execution.action_results[result_index].action_type == "config_change"
                || execution.action_results.iter().any(|result| {
                    result.status == ActionStatus::Blocked
                        && (result.action_type == "config_change"
                            || self
                                .agent
                                .blocked_agent_approval_refs
                                .values()
                                .any(|reference| {
                                    reference.turn_id == turn.turn_id
                                        && reference.action_id == result.action_id
                                        && reference.message_action.is_some()
                                        && !reference.message_uses_stored_route
                                }))
                }))
        {
            // Keep the other approval occurrences pending. Publish this
            // result now if terminal; live macro work owns its later result.
            let result = &execution.action_results[result_index];
            if result.is_terminal() {
                self.append_action_result_context_if_absent(&turn.turn_id, result)?;
            }
            self.agent_turn_executions_mut()
                .insert(turn.turn_id.clone(), execution);
            self.agent.agent_scheduler.block_running(&turn.turn_id)?;
            self.agent_turn_ledger_mut()
                .finish_turn(&turn.turn_id, AgentTurnState::Blocked)?;
            self.reconcile_active_turn_sleep_inhibition();
            self.start_ready_agent_turns()?;
            return Ok(Some(1));
        }
        if execution.terminal_state == AgentTurnState::Running
            && runtime_execution_ready_for_provider_continuation(&execution)
        {
            let observed_result = execution.action_results[result_index].clone();
            self.append_action_result_context_if_absent(&turn.turn_id, &observed_result)?;
            self.agent_turn_executions_mut()
                .insert(turn.turn_id.clone(), execution.clone());
            self.admit_completion_provider_continuation(&turn.turn_id)?;
            let trace = self.append_agent_trace_turn_event(
                &turn.pane_id,
                &turn.turn_id,
                "provider_task queued reason=approval_resume_ready_for_provider_continuation",
            );
            self.note_completion_optional_error(&turn.turn_id, trace);
        }
        if matches!(
            execution.terminal_state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) {
            let transcript_execution = execution.clone();
            let _ =
                self.persist_runtime_agent_turn_execution_transcript(turn, &transcript_execution)?;
            self.emit_subagent_task_result_for_execution(turn, &execution)?;
            self.complete_running_agent_turn_and_start_ready(
                turn,
                execution.terminal_state,
                "approval_resume_settled",
            )?;
            return Ok(Some(1));
        }
        self.agent_turn_executions_mut()
            .insert(turn.turn_id.clone(), execution);
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            "execution stored reason=approval_resume",
        )?;
        Ok(Some(1))
    }

    /// Runs the settle decided blocked agent action operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn is_group_owned_search_pane_denial(&self, approval_id: &str) -> bool {
        self.agent
            .blocked_agent_approval_refs
            .get(approval_id)
            .is_some_and(|reference| {
                reference.budget_pane_context.is_some()
                    && self.completion_group_requires_terminal_finalize(&reference.turn_id)
                    && self
                        .agent_turn_executions()
                        .get(&reference.turn_id)
                        .is_some_and(Self::network_batch_has_search)
            })
    }

    pub(crate) fn settle_decided_blocked_agent_action(
        &mut self,
        approval_id: &str,
        approval: &BlockedApprovalRequest,
    ) -> Result<Option<usize>> {
        self.settle_decided_blocked_agent_action_with_audit(approval_id, approval, Ok(None), None)
    }

    /// The queue has committed an exact denial. Keep a required audit failure
    /// on that same terminal owner; do not replay the audit or run correction.
    pub(in crate::runtime) fn settle_decided_blocked_agent_action_with_audit(
        &mut self,
        approval_id: &str,
        approval: &BlockedApprovalRequest,
        audit: Result<Option<crate::security::audit::AuditAppendReceipt>>,
        deferred_rule: Option<crate::runtime::control::DeferredSearchDenialRule>,
    ) -> Result<Option<usize>> {
        let Some(decision) = approval.decision else {
            return Ok(None);
        };
        if !matches!(
            decision,
            mez_agent::permissions::ApprovalDecision::Disapprove
                | mez_agent::permissions::ApprovalDecision::Redirect
        ) {
            return Ok(None);
        }
        let Some(approval_ref) = self
            .agent
            .blocked_agent_approval_refs
            .get(approval_id)
            .cloned()
        else {
            return Ok(None);
        };
        let mut execution = self
            .agent_turn_executions()
            .get(&approval_ref.turn_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("blocked agent execution is unavailable"))?;
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == approval_ref.turn_id)
            .cloned()
            .ok_or_else(|| MezError::new(crate::error::MezErrorKind::NotFound, "turn not found"))?;
        let batch = execution
            .response
            .action_batch
            .as_ref()
            .ok_or_else(|| MezError::invalid_state("blocked execution has no action batch"))?;
        let action = batch
            .actions
            .iter()
            .find(|action| action.id == approval_ref.action_id)
            .cloned()
            .ok_or_else(|| {
                MezError::invalid_state("blocked approval does not match an agent action")
            })?;
        let result_index = execution
            .action_results
            .iter()
            .position(|result| result.action_id == approval_ref.action_id)
            .ok_or_else(|| {
                MezError::invalid_state("blocked approval does not match an action result")
            })?;
        if execution.action_results[result_index].status != ActionStatus::Blocked {
            return Ok(None);
        }

        if decision == mez_agent::permissions::ApprovalDecision::Redirect
            && turn.state == AgentTurnState::Blocked
        {
            self.agent.agent_scheduler.requeue_blocked(&turn.turn_id)?;
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                &turn.turn_id,
                "scheduler blocked -> queued reason=approval_redirected capacity=reacquire",
            )?;
            self.start_ready_agent_turns()?;
            return Ok(Some(1));
        }

        match decision {
            mez_agent::permissions::ApprovalDecision::Disapprove => {
                let group_owned_search_denial = self.is_group_owned_search_pane_denial(approval_id);
                let trace = self.append_agent_trace_turn_event(
                    &turn.pane_id,
                    &turn.turn_id,
                    &format!(
                        "approval {} decision=disapprove action={} kind={}",
                        approval_id, action.id, approval.action_kind
                    ),
                );
                if group_owned_search_denial {
                    self.note_completion_optional_error(&turn.turn_id, trace);
                } else {
                    trace?;
                }
                let mut result = ActionResult::failed(
                    &turn,
                    &action,
                    ActionStatus::Denied,
                    "approval_disapproved",
                    format!(
                        "user denied {} {}",
                        approval.action_kind,
                        runtime_agent_terminal_preview(&approval.action_summary)
                    ),
                )?;
                result.structured_content_json = Some(format!(
                    r#"{{"approval":{{"state":"disapproved","kind":"{}","approval_id":"{}","action_id":"{}"}}}}"#,
                    json_escape(&approval.action_kind),
                    json_escape(approval_id),
                    json_escape(&action.id)
                ));
                let before = group_owned_search_denial.then(|| execution.clone());
                execution.action_results[result_index] = result;
                let mut cancelled_prompts = Vec::new();
                let mut observed = vec![execution.action_results[result_index].clone()];
                if before.is_some() {
                    for slot in execution
                        .action_results
                        .iter_mut()
                        .filter(|slot| !slot.is_terminal())
                    {
                        let (id, _) = self.agent.blocked_agent_approval_refs.iter().find(|(id, sibling)| {
                            slot.status == ActionStatus::Blocked
                                && sibling.turn_id == turn.turn_id
                                && sibling.action_id == slot.action_id
                                && self.blocked_approvals().get(id).is_some_and(|request| {
                                    request.state == mez_agent::permissions::BlockedApprovalState::Pending
                                })
                        }).ok_or_else(|| MezError::conflict("search pane denial cannot retire a live sibling"))?;
                        cancelled_prompts.push(id.clone());
                        *slot = Self::unstarted_sibling_result(slot);
                        observed.push(slot.clone());
                    }
                }
                execution.terminal_state = runtime_agent_turn_state_from_action_results(
                    &execution.action_results,
                    execution.final_turn,
                );
                if let Some(before) = before {
                    self.retain_completion_canonical_transition(
                        &turn,
                        &before,
                        &execution,
                        super::completion::CompletionSettlementIntent::SearchPaneDenial,
                    )?;
                    for id in cancelled_prompts {
                        self.integration.blocked_approvals_mut().cancel_pending(&id);
                    }
                    self.retire_stall_approval_hold(approval_id);
                    let mut deferred_rule = deferred_rule;
                    match audit {
                        Err(error) => {
                            return Err(self.retain_completion_settlement_error(
                                &turn.turn_id,
                                "search_pane_denial_approval_audit",
                                error,
                            ));
                        }
                        Ok(Some(receipt)) if !receipt.worker_joined() => {
                            self.retain_search_pane_denial_audit(
                                &turn.turn_id,
                                receipt,
                                deferred_rule.take(),
                            );
                        }
                        Ok(_) => {}
                    }
                    self.commit_settled_action_results_context(&turn.turn_id, &observed)
                        .map_err(|error| {
                            self.retain_completion_settlement_error(
                                &turn.turn_id,
                                "search_pane_denial_context",
                                error,
                            )
                        })?;
                    if let Some(rule) = deferred_rule {
                        self.start_search_pane_denial_rule(&turn.turn_id, rule)?;
                    }
                    // This may release an external result held behind the pane
                    // slot. The original publication pump still owns that receipt.
                    let publication = self.publish_accepted_search_pane_denial(&turn, &execution);
                    if let Err(error) = publication {
                        self.hold_completion_settlement_publication(&turn.turn_id, error);
                    } else {
                        self.recover_retained_completion_settlement(&turn.turn_id)?;
                    }
                    return Ok(Some(1));
                }
                let transcript_entries =
                    self.persist_runtime_agent_turn_execution_transcript(&turn, &execution)?;
                self.emit_subagent_task_result_for_execution(&turn, &execution)?;
                let _ = self.agent.agent_scheduler.cancel(&turn.turn_id);
                self.retire_stall_approval_hold(approval_id);
                self.append_agent_error_text_to_terminal_buffer(
                    &turn.pane_id,
                    &format!(
                        "agent: approval {} denied: {} {}",
                        approval_id,
                        approval.action_kind,
                        runtime_agent_terminal_preview(&approval.action_summary)
                    ),
                )?;
                if self
                    .agent_shell_store()
                    .get(&turn.pane_id)
                    .and_then(|session| session.running_turn_id.as_deref())
                    == Some(turn.turn_id.as_str())
                {
                    self.finish_agent_turn(&turn.pane_id, &turn.turn_id, AgentTurnState::Failed)?;
                } else {
                    self.finish_agent_turn_without_shell_session(&turn, AgentTurnState::Failed)?;
                }
                self.append_lifecycle_event(
                    EventKind::AgentStatus,
                    format!(
                        r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"failed","approval_id":"{}","decision":"disapprove","transcript_entries":{}}}"#,
                        json_escape(&turn.pane_id),
                        json_escape(&turn.turn_id),
                        json_escape(approval_id),
                        transcript_entries
                    ),
                )?;
                Ok(Some(1))
            }
            mez_agent::permissions::ApprovalDecision::Redirect => {
                let instruction = approval.redirect_instruction.as_deref().ok_or_else(|| {
                    MezError::invalid_state("redirect approval has no instruction")
                })?;
                self.append_agent_trace_turn_event(
                    &turn.pane_id,
                    &turn.turn_id,
                    &format!(
                        "approval {} decision=redirect action={} kind={}",
                        approval_id, action.id, approval.action_kind
                    ),
                )?;
                execution.action_results[result_index] = ActionResult::succeeded(
                    &turn,
                    &action,
                    vec![format!("user redirected action: {instruction}")],
                    Some(format!(
                        r#"{{"approval":{{"state":"redirected","kind":"{}","approval_id":"{}","action_id":"{}"}},"redirect_instruction":"{}"}}"#,
                        json_escape(&approval.action_kind),
                        json_escape(approval_id),
                        json_escape(&action.id),
                        json_escape(instruction)
                    )),
                );
                execution.terminal_state = runtime_agent_turn_state_from_action_results(
                    &execution.action_results,
                    execution.final_turn,
                );
                self.retire_stall_approval_hold(approval_id);
                self.append_agent_status_text_to_terminal_buffer(
                    &turn.pane_id,
                    &format!(
                        "agent: approval {} redirected: {}",
                        approval_id,
                        runtime_agent_terminal_preview(instruction)
                    ),
                )?;
                self.offer_unissued_network_siblings(&turn, &execution);
                if execution.terminal_state == AgentTurnState::Failed
                    && Self::network_batch_has_search(&execution)
                {
                    self.settle_failed_search_skipped_slots(&turn, &mut execution)?;
                    if self.execution_has_running_external_sibling(&turn.turn_id, &execution) {
                        execution.terminal_state = AgentTurnState::Running;
                    }
                }
                let ready_for_provider = execution.terminal_state == AgentTurnState::Running
                    && runtime_execution_ready_for_provider_continuation(&execution);
                if ready_for_provider || Self::network_batch_has_search(&execution) {
                    let observed_result = execution.action_results[result_index].clone();
                    self.append_action_result_context_if_absent(&turn.turn_id, &observed_result)?;
                }
                if ready_for_provider {
                    self.agent_turn_executions_mut()
                        .insert(turn.turn_id.clone(), execution.clone());
                    self.admit_completion_provider_continuation(&turn.turn_id)?;
                    let trace = self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        "provider_task queued reason=approval_redirect_ready_for_provider_continuation",
                    );
                    self.note_completion_optional_error(&turn.turn_id, trace);
                }
                // A search may already have settled while its dependent pane
                // prompt was outstanding. The final redirect must not discard
                // the same canonical failure that ordinary external settlement
                // would use for correction.
                if Self::network_batch_has_search(&execution)
                    && execution.terminal_state == AgentTurnState::Failed
                    && execution
                        .action_results
                        .iter()
                        .all(ActionResult::is_terminal)
                    && execution
                        .action_results
                        .iter()
                        .any(mez_agent::outcome::runtime_action_result_is_feedback_candidate)
                {
                    self.agent_turn_executions_mut()
                        .insert(turn.turn_id.clone(), execution.clone());
                    match self.settle_agent_failure_feedback_for_correction(
                        &turn,
                        &mut execution,
                        "approval_redirect_settled_search_batch",
                    )? {
                        super::CompletionSettlementDisposition::Queued => {
                            self.agent_turn_executions_mut().remove(&turn.turn_id);
                            return Ok(Some(1));
                        }
                        super::CompletionSettlementDisposition::Retained => return Ok(Some(1)),
                        super::CompletionSettlementDisposition::Declined => {}
                    }
                }
                if matches!(
                    execution.terminal_state,
                    AgentTurnState::Completed
                        | AgentTurnState::Failed
                        | AgentTurnState::Interrupted
                ) {
                    let transcript_execution = execution.clone();
                    let _ = self.persist_runtime_agent_turn_execution_transcript(
                        &turn,
                        &transcript_execution,
                    )?;
                    self.emit_subagent_task_result_for_execution(&turn, &execution)?;
                    self.complete_running_agent_turn_and_start_ready(
                        &turn,
                        execution.terminal_state,
                        "approval_redirect_settled",
                    )?;
                    return Ok(Some(1));
                }
                self.agent_turn_executions_mut()
                    .insert(turn.turn_id.clone(), execution);
                Ok(Some(1))
            }
            mez_agent::permissions::ApprovalDecision::Approve => Ok(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn fail_next_search_pane_denial_publication_for_tests(&mut self) {
        self.agent.fail_next_search_pane_denial_publication = true;
    }

    fn publish_accepted_search_pane_denial(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) -> Result<()> {
        #[cfg(test)]
        if std::mem::take(&mut self.agent.fail_next_search_pane_denial_publication) {
            return Err(MezError::invalid_state(
                "injected pane denial publication refusal",
            ));
        }
        self.present_agent_action_outcomes_to_terminal_buffer(&turn.pane_id, execution)
    }
}
