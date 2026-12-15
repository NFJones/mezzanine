//! Runtime hook admission, execution and failure projection.
//!
//! Native basic-action events cannot queue or launch executable handlers.
//! Required pre-action protections fail closed, optional/completed handlers are
//! diagnosed without erasing effects, and pane/actual-shell integrations retain
//! their existing boundaries. Runtime action and approval ownership distinguish
//! semantic operations from legacy shell-shaped payloads before admission.

use super::commands::DeferredPromptAdmission;
use super::{
    AuditActor, BTreeSet, DEFAULT_PTY_READ_LIMIT_BYTES, Duration, EventKind, EventVisibility,
    HookEvent, HookExecutionPlan, HookExecutionResult, HookExecutionStatus, HookFailure,
    HookFailureDecision, HookFailureKind, HookOnFailure, Instant, MezError,
    PendingFocusedShellHookContinuation, PendingProgramHookContinuation, Result,
    RuntimeFocusedShellPaneExecutor, RuntimeHookPipelineBlock, RuntimeHookPipelineDecision,
    RuntimeSessionService, decide_hook_failure, execute_focused_shell_hook, execute_program_hook,
    focused_shell_pre_action_failed_result, focused_shell_pre_action_timeout_result,
    hook_execution_audit_record, plan_event, runtime_hook_event_for_lifecycle,
    runtime_hook_event_name, runtime_hook_target_pane_id,
};

/// Execution domain selected by the runtime caller, never by hook payload text.
#[derive(Clone, Copy)]
enum HookAdmissionDomain {
    /// Resolve existing pane and semantic action ownership at admission.
    CurrentPane,
    /// Retained prompt admission has no executable hook continuation.
    RetainedPrompt,
    /// An actual filesystem attempt cannot admit executable integrations.
    NativeFilesystem,
    /// This autonomous phase has no separate executable hook claim.
    StagedUnclaimed,
}

/// One reserved submission waiting for the result of exactly one program plan.
#[derive(Debug)]
pub(super) struct RetainedPromptHook {
    dispatch: super::RuntimeAgentPromptHistoryDispatch,
    plans: Vec<HookExecutionPlan>,
    plan_index: usize,
}

// Configured pre-action and completion hook execution.

impl RuntimeSessionService {
    /// Determines whether this agent event belongs to a native basic-action
    /// path. Runtime action/approval ownership overrides shell-shaped payload
    /// labels used by the legacy patch adapter. UI lifecycle integrations are
    /// outside this gate; actual shell-command hooks remain intentional work.
    fn native_basic_hook_path(&self, event: HookEvent, payload: &str) -> bool {
        if !matches!(
            event,
            HookEvent::UserPromptSubmit
                | HookEvent::AgentTurnStart
                | HookEvent::AgentTurnStop
                | HookEvent::PermissionRequest
                | HookEvent::PermissionDecision
                | HookEvent::PreShellCommand
                | HookEvent::PostShellCommand
                | HookEvent::PreMcpToolUse
                | HookEvent::PostMcpToolUse
        ) {
            return false;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
            return false;
        };
        let approval = value
            .get("approval_id")
            .and_then(serde_json::Value::as_str)
            .and_then(|id| self.blocked_approvals().get(id));
        let pane = runtime_hook_target_pane_id(payload)
            .or_else(|| {
                value
                    .get("turn_id")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|id| self.agent_turn_ledger().turn(id))
                    .map(|turn| turn.pane_id.clone())
            })
            .or_else(|| approval.map(|approval| approval.pane_id.clone()));
        let Some(pane) = pane else {
            return false;
        };
        if self.effective_agent_shell_mode_for_pane(&pane)
            != crate::runtime::config::ShellMode::Native
        {
            return false;
        }
        let action_kind = value
            .get("turn_id")
            .and_then(serde_json::Value::as_str)
            .zip(value.get("action_id").and_then(serde_json::Value::as_str))
            .and_then(|(turn, id)| {
                self.agent_turn_executions()
                    .get(turn)
                    .and_then(|execution| execution.response.action_batch.as_ref())
                    .and_then(|batch| batch.actions.iter().find(|action| action.id == id))
                    .map(|action| action.action_type())
            })
            .or_else(|| approval.map(|approval| approval.action_kind.as_str()))
            .or_else(|| {
                value
                    .get("semantic_action_type")
                    .and_then(serde_json::Value::as_str)
            })
            .or_else(|| value.get("action_type").and_then(serde_json::Value::as_str));
        action_kind != Some("shell_command")
    }

    /// Emits a bounded incompatibility diagnostic without running or queueing
    /// an executable handler. Completed effects are never rolled back.
    fn record_native_hook_incompatibility(&mut self, plan: &HookExecutionPlan) -> Result<()> {
        self.publish_native_hook_incompatibility(
            plan,
            Self::native_hook_incompatibility_payload(plan),
        )
    }

    fn native_hook_incompatibility_payload(plan: &HookExecutionPlan) -> String {
        serde_json::json!({
            "hook_id": plan.hook_id, "hook_event": runtime_hook_event_name(plan.event),
            "failure_kind": "native_process_incompatible", "retryable": false,
            "message": "executable hook unavailable on native basic-action path; no handler ran",
        })
        .to_string()
    }

    fn publish_native_hook_incompatibility(
        &mut self,
        plan: &HookExecutionPlan,
        payload: String,
    ) -> Result<()> {
        self.append_lifecycle_event(EventKind::HookFailed, payload)?;
        if let Some(pane) = plan.target_pane_id.as_deref() {
            self.append_agent_status_text_to_terminal_buffer(
                pane,
                &format!(
                    "agent: executable hook `{}` unavailable on native basic-action path",
                    plan.hook_id
                ),
            )?;
        }
        Ok(())
    }

    /// Runs the append primary lifecycle event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn append_primary_lifecycle_event(
        &mut self,
        kind: EventKind,
        payload: String,
    ) -> Result<()> {
        if let Some(event_log) = self.control.event_log_mut() {
            event_log.append(
                kind,
                Some(self.session.id.to_string()),
                EventVisibility::AllPrimaries,
                payload.clone(),
            )?;
        }
        if let Some(hook_event) = runtime_hook_event_for_lifecycle(kind, &payload) {
            self.run_configured_completed_hooks(hook_event, &payload)?;
        }
        Ok(())
    }

    /// Appends one event visible only to an exact attached primary client.
    pub(super) fn append_primary_client_event(
        &mut self,
        client_id: &mez_core::ids::ClientId,
        kind: EventKind,
        payload: String,
    ) -> Result<()> {
        if let Some(event_log) = self.control.event_log_mut() {
            event_log.append(
                kind,
                Some(self.session.id.to_string()),
                EventVisibility::PrimaryClient(client_id.clone()),
                payload,
            )?;
        }
        Ok(())
    }

    /// Runs the run configured completed hooks operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn run_configured_completed_hooks(
        &mut self,
        event: HookEvent,
        event_payload_json: &str,
    ) -> Result<()> {
        match self
            .run_configured_completed_hooks_with_audit_disposition(event, event_payload_json)?
        {
            Some((_, error)) => Err(error),
            None => Ok(()),
        }
    }

    /// Returns the exact unlaunched program plan only on the current writer's
    /// required-disabled pre-append refusal. Entered append errors remain errors.
    pub(super) fn run_configured_completed_hooks_with_audit_disposition(
        &mut self,
        event: HookEvent,
        event_payload_json: &str,
    ) -> Result<Option<(HookExecutionPlan, MezError)>> {
        if self.integration.hook_definitions().is_empty() {
            return Ok(None);
        }
        let event_plan = plan_event(
            self.integration.hook_definitions(),
            event,
            event_payload_json,
        )?;
        for mut plan in event_plan.plans {
            plan.target_pane_id = runtime_hook_target_pane_id(event_payload_json);
            if self.native_basic_hook_path(event, event_payload_json) {
                self.record_native_hook_incompatibility(&plan)?;
                continue;
            }
            if plan.run_in_focused_shell {
                let _ = self
                    .integration
                    .focused_shell_hook_queue_mut()
                    .enqueue(plan)?;
                continue;
            }
            if let Some(error) = self
                .persistence
                .audit_log()
                .and_then(crate::security::audit::AuditLog::required_disabled_refusal)
            {
                return Ok(Some((plan, error)));
            }
            self.append_program_hook_start_audit(&plan)?;
            if self.persistence.hook_uses_adapter() {
                self.defer_program_hook(plan, true, None);
                continue;
            }
            let result = match execute_program_hook(&plan) {
                Ok(result) => result,
                Err(error) => HookExecutionResult {
                    hook_id: plan.hook_id.clone(),
                    event: plan.event,
                    status: HookExecutionStatus::Failed,
                    exit_code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    stdout_bytes: 0,
                    stderr_bytes: 0,
                    stdout_truncated: false,
                    stderr_truncated: false,
                    failure: Some(HookFailure {
                        hook_id: plan.hook_id.clone(),
                        event: plan.event,
                        kind: HookFailureKind::Spawn,
                        message: error.to_string(),
                        retryable: false,
                    }),
                },
            };
            self.append_program_hook_audit(&plan, &result)?;
            let _ = self.record_hook_result(&plan, &result, true)?;
        }
        Ok(None)
    }

    /// A staged action receipt can settle, but it carries no grant for new
    /// executable completion handlers. Planning is only for a bounded diagnostic;
    /// neither planning nor publication can be used as a handler witness.
    pub(super) fn diagnose_unclaimed_staged_completed_hooks(
        &mut self,
        event: HookEvent,
        payload: &str,
    ) -> Result<()> {
        let plan = plan_event(self.integration.hook_definitions(), event, payload)?;
        if !plan.plans.is_empty() {
            self.append_lifecycle_event(EventKind::HookFailed, serde_json::json!({
                "hook_event": runtime_hook_event_name(event), "failure_kind": "policy_denied",
                "retryable": false,
                "message": "executable completion hooks are unsupported for this staged budget action; no handler ran",
            }).to_string())?;
        }
        Ok(())
    }

    /// Diagnoses frozen original filesystem completion plans without entering
    /// executable paths. Completion incompatibility never rolls back effects.
    /// Original ownership remains in each plan's semantic payload; stale pane
    /// conversations receive no terminal status paint. The inner error is only
    /// the exact serialized payload exceeding this actor's event-log limit
    /// before append. Other publication errors remain in the outer Result.
    pub(super) fn complete_native_filesystem_hook_plans(
        &mut self,
        plans: Vec<HookExecutionPlan>,
        paint_current_conversation: bool,
    ) -> Result<Option<MezError>> {
        for mut plan in plans {
            plan.target_pane_id = if paint_current_conversation {
                runtime_hook_target_pane_id(&plan.event_payload_json)
            } else {
                None
            };
            let payload = Self::native_hook_incompatibility_payload(&plan);
            if self
                .event_log()
                .is_some_and(|log| payload.len() > log.payload_limit())
            {
                return Ok(Some(MezError::invalid_args(
                    "event payload exceeds configured limit",
                )));
            }
            self.publish_native_hook_incompatibility(&plan, payload)?;
        }
        Ok(None)
    }

    /// Runs the run configured pre action hooks operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn run_configured_pre_action_hooks(
        &mut self,
        event: HookEvent,
        event_payload_json: &str,
    ) -> Result<Option<RuntimeHookPipelineBlock>> {
        self.admit_nondeferring_pre_action_hooks(
            event,
            event_payload_json,
            HookAdmissionDomain::CurrentPane,
        )
    }

    /// Evaluates a retained prompt without claiming an unavailable continuation.
    pub(super) fn admit_retained_prompt_hooks(
        &mut self,
        event_payload_json: &str,
    ) -> Result<Option<RuntimeHookPipelineBlock>> {
        self.admit_nondeferring_pre_action_hooks(
            HookEvent::UserPromptSubmit,
            event_payload_json,
            HookAdmissionDomain::RetainedPrompt,
        )
    }

    pub(super) fn start_retained_prompt_hook_pipeline(
        &mut self,
        dispatch: super::RuntimeAgentPromptHistoryDispatch,
    ) -> Result<DeferredPromptAdmission> {
        let payload = super::runtime_user_prompt_hook_payload(&dispatch.pane_id, &dispatch.prompt);
        match plan_event(
            self.integration.hook_definitions(),
            HookEvent::UserPromptSubmit,
            &payload,
        ) {
            Ok(planned) => self.advance_retained_prompt_hooks(dispatch, planned.plans, 0),
            Err(error) => {
                self.cancel_retained_hook_dispatch(&dispatch);
                Ok(DeferredPromptAdmission::Blocked(error))
            }
        }
    }

    /// Continue from the frozen position, never from the start of the event.
    fn advance_retained_prompt_hooks(
        &mut self,
        dispatch: super::RuntimeAgentPromptHistoryDispatch,
        plans: Vec<HookExecutionPlan>,
        start: usize,
    ) -> Result<DeferredPromptAdmission> {
        let mut pending_index = None;
        let decision = self.run_pre_action_hook_plans(
            HookEvent::UserPromptSubmit,
            plans.iter().cloned().enumerate().skip(start),
            None,
            HookAdmissionDomain::RetainedPrompt,
            Some((&dispatch, &mut pending_index)),
        );
        match decision {
            Ok(RuntimeHookPipelineDecision::Continue) => {
                self.publish_agent_prompt_history(dispatch);
                Ok(DeferredPromptAdmission::Queued)
            }
            Ok(RuntimeHookPipelineDecision::Pending) if pending_index.is_some() => {
                let _ = self.append_agent_status_text_to_terminal_buffer(
                    &dispatch.pane_id,
                    "agent: waiting for a submit hook",
                );
                self.integration.retained_prompt_hooks().insert(
                    dispatch.pane_id.clone(),
                    RetainedPromptHook {
                        dispatch,
                        plans,
                        plan_index: pending_index.unwrap_or_default(),
                    },
                );
                Ok(DeferredPromptAdmission::HookPending)
            }
            other => {
                self.cancel_retained_hook_dispatch(&dispatch);
                Ok(match other {
                    Ok(RuntimeHookPipelineDecision::Block(block)) => {
                        DeferredPromptAdmission::Blocked(MezError::forbidden(format!(
                            "user prompt blocked by hook `{}`: {}",
                            block.hook_id, block.message
                        )))
                    }
                    Err(error) => DeferredPromptAdmission::HookPipelineFailed(error),
                    _ => DeferredPromptAdmission::HookPipelineFailed(MezError::invalid_state(
                        "retained submit hook did not claim its position",
                    )),
                })
            }
        }
    }

    fn cancel_retained_hook_dispatch(
        &mut self,
        dispatch: &super::RuntimeAgentPromptHistoryDispatch,
    ) {
        self.agent.cancel_matching_agent_command(
            &dispatch.pane_id,
            &dispatch.conversation_id,
            dispatch.claim_generation,
        );
    }

    fn retained_hook_dispatch_is_current(
        &self,
        dispatch: &super::RuntimeAgentPromptHistoryDispatch,
    ) -> bool {
        self.agent.agent_command_is_queued(
            &dispatch.pane_id,
            &dispatch.conversation_id,
            dispatch.claim_generation,
        ) && self.retained_prompt_history_owner_is_current(dispatch)
            && self.session.config_generation == dispatch.config_generation
            && self.agent_compaction_epoch(&dispatch.pane_id) == dispatch.compaction_epoch
            && !self.agent_is_compacting(&dispatch.pane_id)
            && self.agent_effective_working_directory(&dispatch.pane_id)
                == dispatch.working_directory
            && self
                .agent_shell_store()
                .get(&dispatch.pane_id)
                .is_some_and(|session| session.session_id == dispatch.conversation_id)
            && self
                .deferred_steering_roots_are_current(&dispatch.pane_id, &dispatch.steering_receipts)
    }

    /// Recheck actor-owned and external policy before advancing an exact prompt.
    /// Local refusal is evidence about this prompt; a shared trust refresh
    /// can change runtime policy and remains in the outer error channel.
    fn check_retained_hook_authority(
        &mut self,
        dispatch: &super::RuntimeAgentPromptHistoryDispatch,
    ) -> Result<Option<MezError>> {
        if self.require_live().is_err() || !self.retained_hook_dispatch_is_current(dispatch) {
            return Ok(Some(MezError::conflict(
                "retained submit hook owner changed",
            )));
        }
        self.refresh_project_trust_store_from_disk_if_changed()?;
        if !self.retained_hook_dispatch_is_current(dispatch)
            || self.deferred_prompt_trust_pending().is_some()
        {
            return Ok(Some(MezError::conflict(
                "project trust changed during retained submission",
            )));
        }
        if let Some(cwd) = dispatch.working_directory.as_deref() {
            return Ok(self
                .check_prompt_overlay_sources_are_current(
                    cwd,
                    dispatch.resolved_overlay_sources.as_deref(),
                )
                .err());
        }
        Ok(None)
    }

    fn matching_retained_prompt_hook(
        &self,
        continuation: &super::ProgramHookContinuation,
    ) -> Option<&RetainedPromptHook> {
        let super::ProgramHookContinuation::RetainedPrompt {
            pane,
            conversation,
            command,
            plan_index,
        } = continuation
        else {
            return None;
        };
        self.integration
            .retained_prompt_hook_owners()
            .get(pane)
            .filter(|owner| {
                owner.dispatch.conversation_id == *conversation
                    && owner.dispatch.claim_generation == *command
                    && owner.plan_index == *plan_index
            })
    }

    /// Checks the live owner of a granted, still unconsumed launch permit.
    pub(crate) fn retained_prompt_hook_owner_is_current(
        &self,
        continuation: &super::ProgramHookContinuation,
    ) -> bool {
        self.require_live().is_ok()
            && self
                .matching_retained_prompt_hook(continuation)
                .is_some_and(|owner| self.retained_hook_dispatch_is_current(&owner.dispatch))
    }

    /// Retires only matching prompt custody on a proven no-launch or reap.
    pub(crate) fn cancel_retained_prompt_hook(
        &mut self,
        continuation: &super::ProgramHookContinuation,
    ) {
        let Some(pane) = self
            .matching_retained_prompt_hook(continuation)
            .map(|owner| owner.dispatch.pane_id.clone())
        else {
            return;
        };
        if let Some(owner) = self.integration.retained_prompt_hooks().remove(&pane) {
            self.cancel_retained_hook_dispatch(&owner.dispatch);
        }
    }

    /// Captures policy without reading it on the actor. A cancelled prompt's
    /// blocking check keeps its capacity until the physical worker returns.
    pub(crate) fn capture_retained_hook_policy(
        &self,
        continuation: &super::ProgramHookContinuation,
    ) -> Result<
        Option<(
            super::RuntimePromptHistoryPolicyWork,
            std::sync::Arc<tokio::sync::OwnedSemaphorePermit>,
        )>,
    > {
        let Some(owner) = self.matching_retained_prompt_hook(continuation) else {
            return Ok(None);
        };
        if self.require_live().is_err() || !self.retained_hook_dispatch_is_current(&owner.dispatch)
        {
            return Ok(None);
        }
        let permit = match &owner.dispatch.permit {
            Some(permit) => permit.clone(),
            None => self.reserve_agent_source_preparation()?,
        };
        Ok(Some((
            self.capture_prompt_history_policy_work(&owner.dispatch),
            permit,
        )))
    }

    /// An already offered effect still needs its original prompt owner to issue.
    pub(crate) fn authorize_retained_prompt_hook(
        &mut self,
        continuation: &super::ProgramHookContinuation,
        observation: Result<super::RuntimePromptHistoryPolicyObservation>,
    ) -> Result<bool> {
        let super::ProgramHookContinuation::RetainedPrompt {
            pane,
            conversation,
            command,
            plan_index,
        } = continuation
        else {
            return Ok(false);
        };
        let Some(owner) = self.integration.retained_prompt_hooks().get(pane) else {
            return Ok(false);
        };
        if owner.dispatch.conversation_id != *conversation
            || owner.dispatch.claim_generation != *command
            || owner.plan_index != *plan_index
        {
            return Ok(false);
        }
        let dispatch = owner.dispatch.clone();
        let authority = if self.require_live().is_err()
            || !self.retained_hook_dispatch_is_current(&dispatch)
        {
            Ok(Some(MezError::conflict(
                "retained submit hook owner changed",
            )))
        } else {
            match observation {
                Ok(observation) => self
                    .reconcile_prompt_policy_observation(observation, dispatch.config_generation),
                Err(error) => Ok(Some(error)),
            }
        };
        match authority {
            Ok(None) => Ok(true),
            refusal => {
                self.integration.retained_prompt_hooks().remove(pane);
                self.cancel_retained_hook_dispatch(&dispatch);
                if let Some(error) = refusal? {
                    self.report_retained_hook_refusal(&dispatch, &error);
                }
                Ok(false)
            }
        }
    }

    /// Binds the actor-issued grant before it is returned to the worker.
    pub(crate) fn bind_retained_hook_launch_permit(
        &mut self,
        owner: &super::ProgramHookContinuation,
        permit: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> bool {
        let super::ProgramHookContinuation::RetainedPrompt {
            pane,
            conversation,
            command,
            ..
        } = owner
        else {
            return false;
        };
        if !self.retained_prompt_hook_owner_is_current(owner) {
            return false;
        }
        self.agent
            .bind_retained_hook_launch_permit(pane, conversation, *command, permit);
        true
    }

    /// A late callback is audited, but cannot paint a replacement conversation.
    fn report_retained_hook_refusal(
        &mut self,
        dispatch: &super::RuntimeAgentPromptHistoryDispatch,
        error: &MezError,
    ) {
        if self
            .agent_shell_store()
            .get(&dispatch.pane_id)
            .is_some_and(|session| session.session_id == dispatch.conversation_id)
            && self
                .deferred_steering_roots_are_current(&dispatch.pane_id, &dispatch.steering_receipts)
        {
            self.report_retained_steering_refusal(&dispatch.pane_id, error);
        }
    }

    /// Called only after the actor has authenticated and audited the worker result.
    pub(super) fn complete_retained_prompt_submit_hook(
        &mut self,
        pane: &str,
        conversation: &str,
        command: u64,
        plan_index: usize,
        plan: &HookExecutionPlan,
        result: &HookExecutionResult,
    ) -> Result<bool> {
        let hooks = self.integration.retained_prompt_hooks();
        if !hooks.get(pane).is_some_and(|owner| {
            owner.dispatch.conversation_id == conversation
                && owner.dispatch.claim_generation == command
                && owner.plan_index == plan_index
        }) {
            return Ok(false);
        }
        let Some(owner) = hooks.remove(pane) else {
            return Ok(false);
        };
        let dispatch = owner.dispatch;
        let authority = self.check_retained_hook_authority(&dispatch);
        if !matches!(authority, Ok(None)) {
            self.cancel_retained_hook_dispatch(&dispatch);
            if let Some(error) = authority? {
                self.report_retained_hook_refusal(&dispatch, &error);
            }
            return Ok(false);
        }
        if let Some(failure) = result.failure.as_ref() {
            let _ = self.record_async_program_hook_diagnostic(plan, result, false);
            if decide_hook_failure(plan, failure, false) == HookFailureDecision::Block {
                self.cancel_retained_hook_dispatch(&dispatch);
                self.report_retained_steering_refusal(
                    pane,
                    &MezError::forbidden(format!(
                        "user prompt blocked by hook `{}`: {}",
                        plan.hook_id, failure.message,
                    )),
                );
                return Ok(true);
            }
        }
        match self.advance_retained_prompt_hooks(dispatch, owner.plans, plan_index + 1)? {
            DeferredPromptAdmission::Blocked(error) => {
                self.report_retained_steering_refusal(pane, &error)
            }
            DeferredPromptAdmission::HookPipelineFailed(error) => return Err(error),
            _ => {}
        }
        Ok(true)
    }

    /// A blocked autonomous action can request approval, but in staged mode
    /// its hooks need their own writer admission. Human decisions use a
    /// separate ingress and are not subject to this unsupported-phase fence.
    pub(super) fn admit_agent_permission_request_hooks(
        &mut self,
        event_payload_json: &str,
    ) -> Result<Option<RuntimeHookPipelineBlock>> {
        self.admit_autonomous_pre_action_hooks(
            HookEvent::PermissionRequest,
            event_payload_json,
            self.runtime_budget_assembly_enabled(),
        )
    }

    /// A staged action claim is not a grant for its executable hooks. The
    /// caller supplies the staged domain from runtime ownership.
    pub(super) fn admit_autonomous_pre_action_hooks(
        &mut self,
        event: HookEvent,
        event_payload_json: &str,
        staged: bool,
    ) -> Result<Option<RuntimeHookPipelineBlock>> {
        let domain = if staged {
            HookAdmissionDomain::StagedUnclaimed
        } else {
            HookAdmissionDomain::CurrentPane
        };
        self.admit_nondeferring_pre_action_hooks(event, event_payload_json, domain)
    }

    fn admit_nondeferring_pre_action_hooks(
        &mut self,
        event: HookEvent,
        event_payload_json: &str,
        domain: HookAdmissionDomain,
    ) -> Result<Option<RuntimeHookPipelineBlock>> {
        match self.run_pre_action_hooks_in_domain(event, event_payload_json, None, domain)? {
            RuntimeHookPipelineDecision::Continue => Ok(None),
            RuntimeHookPipelineDecision::Block(block) => Ok(Some(block)),
            RuntimeHookPipelineDecision::Pending => Err(MezError::invalid_state(
                "pre-action hook pipeline returned a pending decision without a continuation",
            )),
        }
    }

    /// Runs the run configured pre action hooks with continuation operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn run_configured_pre_action_hooks_with_continuation(
        &mut self,
        event: HookEvent,
        event_payload_json: &str,
        continuation: Option<PendingFocusedShellHookContinuation>,
    ) -> Result<RuntimeHookPipelineDecision> {
        self.run_pre_action_hooks_in_domain(
            event,
            event_payload_json,
            continuation,
            HookAdmissionDomain::CurrentPane,
        )
    }

    /// Classifies configured guards for an actual filesystem owner before
    /// issuance. This domain cannot queue program/focused-shell work, even if
    /// current pane presentation changes. Required incompatibilities block;
    /// optional incompatibilities only emit diagnostics. Errors deny admission.
    pub(super) fn admit_native_filesystem_hooks(
        &mut self,
        event_payload_json: &str,
    ) -> Result<Option<RuntimeHookPipelineBlock>> {
        match self.run_pre_action_hooks_in_domain(
            HookEvent::PreShellCommand,
            event_payload_json,
            None,
            HookAdmissionDomain::NativeFilesystem,
        )? {
            RuntimeHookPipelineDecision::Continue => Ok(None),
            RuntimeHookPipelineDecision::Block(block) => Ok(Some(block)),
            RuntimeHookPipelineDecision::Pending => Err(MezError::invalid_state(
                "native filesystem hook admission cannot defer executable work",
            )),
        }
    }

    /// A cold patch resolver can issue pane input before the generated phase
    /// exists. Without that phase's matcher payload, defer any enabled hook.
    pub(super) fn has_enabled_pre_shell_hook(&self) -> bool {
        self.integration
            .hook_definitions()
            .iter()
            .any(|hook| hook.enabled && hook.event == HookEvent::PreShellCommand)
    }

    /// Checks whether this staged phase would precede an applicable pre-shell
    /// hook. No hook has run and a planning error is not admission evidence.
    pub(super) fn has_unqualified_pre_shell_hooks(&self, payload: &str) -> bool {
        plan_event(
            self.integration.hook_definitions(),
            HookEvent::PreShellCommand,
            payload,
        )
        .map_or(true, |plan| !plan.plans.is_empty())
    }

    /// Shares existing hook planning and failure policy while keeping the
    /// caller's immutable native execution domain ahead of every launch path.
    fn run_pre_action_hooks_in_domain(
        &mut self,
        event: HookEvent,
        event_payload_json: &str,
        continuation: Option<PendingFocusedShellHookContinuation>,
        domain: HookAdmissionDomain,
    ) -> Result<RuntimeHookPipelineDecision> {
        if self.integration.hook_definitions().is_empty() {
            return Ok(RuntimeHookPipelineDecision::Continue);
        }
        let event_plan = plan_event(
            self.integration.hook_definitions(),
            event,
            event_payload_json,
        )?;
        self.run_pre_action_hook_plans(
            event,
            event_plan.plans.into_iter().enumerate(),
            continuation,
            domain,
            None,
        )
    }

    fn run_pre_action_hook_plans(
        &mut self,
        event: HookEvent,
        plans: impl Iterator<Item = (usize, HookExecutionPlan)>,
        continuation: Option<PendingFocusedShellHookContinuation>,
        domain: HookAdmissionDomain,
        mut retained_prompt: Option<(
            &super::RuntimeAgentPromptHistoryDispatch,
            &mut Option<usize>,
        )>,
    ) -> Result<RuntimeHookPipelineDecision> {
        for (index, mut plan) in plans {
            let event_payload_json = &plan.event_payload_json;
            plan.target_pane_id = runtime_hook_target_pane_id(event_payload_json);
            let native_incompatible = matches!(domain, HookAdmissionDomain::NativeFilesystem)
                || self.native_basic_hook_path(event, event_payload_json);
            let staged_unclaimed = matches!(domain, HookAdmissionDomain::StagedUnclaimed);
            if native_incompatible || staged_unclaimed {
                let required = self
                    .integration
                    .hook_definitions()
                    .iter()
                    .any(|definition| definition.id == plan.hook_id && definition.required);
                if !native_incompatible {
                    // No audit-start record, queued handler, or completion
                    // witness: the action cannot authorize its own hooks.
                    let message = "executable pre-action hooks are unsupported for this staged budget action; no handler ran";
                    self.append_lifecycle_event(
                        EventKind::HookFailed,
                        serde_json::json!({
                            "hook_event": runtime_hook_event_name(event), "failure_kind": "policy_denied",
                            "retryable": false, "message": message,
                        })
                        .to_string(),
                    )?;
                    if required || plan.on_failure == HookOnFailure::Block {
                        return Ok(RuntimeHookPipelineDecision::Block(
                            RuntimeHookPipelineBlock {
                                hook_id: plan.hook_id,
                                event,
                                failure_kind: HookFailureKind::PolicyDenied,
                                message: message.to_string(),
                            },
                        ));
                    }
                    continue;
                }
                self.record_native_hook_incompatibility(&plan)?;
                if required || plan.on_failure == HookOnFailure::Block {
                    return Ok(RuntimeHookPipelineDecision::Block(RuntimeHookPipelineBlock {
                        hook_id: plan.hook_id, event,
                        failure_kind: HookFailureKind::ShellUnavailable,
                        message: "required executable gate is incompatible with native basic-action execution; no handler ran".to_string(),
                    }));
                }
                continue;
            }
            if let Some(continuation) = continuation.as_ref()
                && self.agent_pre_shell_hook_completed(continuation, &plan.hook_id)
            {
                continue;
            }
            if plan.run_in_focused_shell {
                if plan.on_failure == HookOnFailure::Block {
                    let result = self
                        .execute_blocking_focused_shell_pre_action_hook_with_continuation(
                            &plan,
                            continuation.clone(),
                        )?;
                    if result.status == HookExecutionStatus::Queued {
                        return Ok(RuntimeHookPipelineDecision::Pending);
                    }
                    let decision = if matches!(domain, HookAdmissionDomain::RetainedPrompt) {
                        self.retained_prompt_hook_decision(&plan, &result)
                    } else {
                        self.record_hook_result(&plan, &result, false)?
                    };
                    if decision != HookFailureDecision::Block
                        && let Some(continuation) = continuation.as_ref()
                    {
                        self.record_agent_pre_shell_hook_completed(continuation, &plan.hook_id);
                    }
                    if decision == HookFailureDecision::Block {
                        return Ok(RuntimeHookPipelineDecision::Block(
                            RuntimeHookPipelineBlock::from_result(&result),
                        ));
                    }
                    continue;
                }
                let _ = self
                    .integration
                    .focused_shell_hook_queue_mut()
                    .enqueue(plan)?;
                continue;
            }
            if matches!(domain, HookAdmissionDomain::RetainedPrompt)
                && let Some(error) = self
                    .persistence
                    .audit_log()
                    .and_then(crate::security::audit::AuditLog::required_disabled_refusal)
            {
                // This policy check proves no audit append or child launch
                // entered. An error from an entered append remains shared.
                return Ok(RuntimeHookPipelineDecision::Block(
                    RuntimeHookPipelineBlock {
                        hook_id: plan.hook_id,
                        event,
                        failure_kind: HookFailureKind::PolicyDenied,
                        message: error.message().to_owned(),
                    },
                ));
            }
            if matches!(domain, HookAdmissionDomain::RetainedPrompt)
                && self.persistence.hook_uses_adapter()
                && plan.on_failure == HookOnFailure::Block
            {
                if let Some((dispatch, pending_index)) = retained_prompt.as_mut() {
                    self.append_program_hook_start_audit(&plan)?;
                    self.persistence
                        .queue_program_hook(super::RuntimeSideEffect::RunProgramHook {
                            plan: Box::new(plan),
                            triggering_event_completed: false,
                            continuation: Some(super::ProgramHookContinuation::RetainedPrompt {
                                pane: dispatch.pane_id.clone(),
                                conversation: dispatch.conversation_id.clone(),
                                command: dispatch.claim_generation,
                                plan_index: index,
                            }),
                        });
                    **pending_index = Some(index);
                    return Ok(RuntimeHookPipelineDecision::Pending);
                }
                return Ok(RuntimeHookPipelineDecision::Block(
                    RuntimeHookPipelineBlock {
                        hook_id: plan.hook_id,
                        event,
                        failure_kind: HookFailureKind::PolicyDenied,
                        message:
                            "blocking program hook has no async prompt continuation; no handler ran"
                                .to_string(),
                    },
                ));
            }
            if event == HookEvent::UserPromptSubmit
                && self.persistence.hook_uses_adapter()
                && plan.on_failure == HookOnFailure::Block
                && continuation.is_none()
            {
                // No prompt continuation can issue this plan. Preserve policy
                // denial precedence without recording a start for it.
                if let Some(error) = self
                    .persistence
                    .audit_log()
                    .and_then(crate::security::audit::AuditLog::required_disabled_refusal)
                {
                    return Err(error);
                }
                return Err(MezError::invalid_state(format!(
                    "blocking program hook `{}` has no async continuation for event {}",
                    plan.hook_id,
                    runtime_hook_event_name(plan.event)
                )));
            }
            self.append_program_hook_start_audit(&plan)?;
            if self.persistence.hook_uses_adapter() {
                if plan.on_failure == HookOnFailure::Block
                    && let Some(continuation) = continuation.as_ref()
                {
                    let pending =
                        PendingProgramHookContinuation::new(continuation, plan.hook_id.clone());
                    if self
                        .integration
                        .pending_program_hook_continuations_mut()
                        .insert(pending.clone())
                    {
                        self.defer_program_hook(plan, false, Some(pending));
                    }
                    return Ok(RuntimeHookPipelineDecision::Pending);
                }
                if plan.on_failure == HookOnFailure::Block {
                    return Err(MezError::invalid_state(format!(
                        "blocking program hook `{}` has no async continuation for event {}",
                        plan.hook_id,
                        runtime_hook_event_name(plan.event)
                    )));
                }
                if plan.on_failure != HookOnFailure::Block {
                    self.defer_program_hook(plan, false, None);
                    continue;
                }
            }
            let result = match execute_program_hook(&plan) {
                Ok(result) => result,
                Err(error) => HookExecutionResult {
                    hook_id: plan.hook_id.clone(),
                    event: plan.event,
                    status: HookExecutionStatus::Failed,
                    exit_code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    stdout_bytes: 0,
                    stderr_bytes: 0,
                    stdout_truncated: false,
                    stderr_truncated: false,
                    failure: Some(HookFailure {
                        hook_id: plan.hook_id.clone(),
                        event: plan.event,
                        kind: HookFailureKind::Spawn,
                        message: error.to_string(),
                        retryable: false,
                    }),
                },
            };
            self.append_program_hook_audit(&plan, &result)?;
            let decision = if matches!(domain, HookAdmissionDomain::RetainedPrompt) {
                self.retained_prompt_hook_decision(&plan, &result)
            } else {
                self.record_hook_result(&plan, &result, false)?
            };
            if decision != HookFailureDecision::Block
                && let Some(continuation) = continuation.as_ref()
            {
                self.record_agent_pre_shell_hook_completed(continuation, &plan.hook_id);
            }
            if decision == HookFailureDecision::Block {
                return Ok(RuntimeHookPipelineDecision::Block(
                    RuntimeHookPipelineBlock::from_result(&result),
                ));
            }
        }
        Ok(RuntimeHookPipelineDecision::Continue)
    }

    /// Runs the execute blocking focused shell pre action hook with continuation operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn execute_blocking_focused_shell_pre_action_hook_with_continuation(
        &mut self,
        plan: &HookExecutionPlan,
        continuation: Option<PendingFocusedShellHookContinuation>,
    ) -> Result<HookExecutionResult> {
        let Some(primary_client_id) = self.session.layout_owner_client_id().cloned() else {
            return Ok(focused_shell_pre_action_failed_result(
                plan,
                HookFailureKind::ShellUnavailable,
                "blocking focused-shell hook requires an attached primary client",
                true,
            ));
        };
        let target_async_owned = if let Some(target_pane_id) = plan.target_pane_id.as_deref() {
            self.pane_process_is_adapter_owned(target_pane_id)
        } else {
            self.active_window_pane_descriptor(None)
                .map(|descriptor| self.pane_process_is_adapter_owned(descriptor.pane_id.as_str()))
                .unwrap_or(false)
        };
        if target_async_owned && continuation.is_none() {
            return Ok(focused_shell_pre_action_failed_result(
                plan,
                HookFailureKind::ShellUnavailable,
                "blocking focused-shell hook cannot wait for an async-owned pane without a continuation",
                true,
            ));
        }
        let transaction_start = self
            .integration
            .focused_shell_hook_transactions()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        let mut executor = RuntimeFocusedShellPaneExecutor {
            service: self,
            continuation,
        };
        let initial = execute_focused_shell_hook(plan, &mut executor)?;
        executor
            .service
            .append_focused_shell_dispatch_audit(&primary_client_id, &initial)?;
        if initial.status != HookExecutionStatus::Queued {
            return Ok(initial);
        }
        if target_async_owned {
            return Ok(initial);
        }

        let marker = executor
            .service
            .integration
            .focused_shell_hook_transactions()
            .iter()
            .find(|(marker, pending)| {
                !transaction_start.contains(*marker)
                    && pending.plan.hook_id == plan.hook_id
                    && pending.plan.event == plan.event
            })
            .map(|(marker, _)| marker.clone())
            .ok_or_else(|| {
                MezError::invalid_state("focused-shell pre-action hook did not register a marker")
            })?;
        let pane_id = executor
            .service
            .integration
            .focused_shell_hook_transactions()
            .get(marker.as_str())
            .map(|pending| pending.pane_id.clone())
            .ok_or_else(|| {
                MezError::invalid_state("focused-shell pre-action hook marker lost dispatch state")
            })?;
        let deadline = Instant::now() + Duration::from_millis(plan.timeout_ms);
        loop {
            let activity_sequence = executor
                .service
                .pane_process_output_activity_sequence(pane_id.as_str());
            executor
                .service
                .poll_pane_outputs(DEFAULT_PTY_READ_LIMIT_BYTES)?;
            if !executor
                .service
                .integration
                .focused_shell_hook_transactions()
                .contains_key(&marker)
            {
                let result = executor
                    .service
                    .integration
                    .focused_shell_hook_results()
                    .iter()
                    .rev()
                    .find(|result| result.hook_id == plan.hook_id && result.event == plan.event)
                    .cloned()
                    .ok_or_else(|| {
                        MezError::invalid_state(
                            "focused-shell pre-action hook completed without a result",
                        )
                    })?;
                return Ok(result);
            }
            if Instant::now() >= deadline {
                executor
                    .service
                    .integration
                    .focused_shell_hook_transactions_mut()
                    .remove(&marker);
                let result = focused_shell_pre_action_timeout_result(plan);
                executor
                    .service
                    .append_focused_shell_dispatch_audit(&primary_client_id, &result)?;
                executor
                    .service
                    .push_focused_shell_hook_result(result.clone());
                return Ok(result);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if let Some(activity_sequence) = activity_sequence {
                let _ = executor
                    .service
                    .wait_for_pane_process_output_activity_after(
                        pane_id.as_str(),
                        activity_sequence,
                        remaining,
                    );
            } else {
                executor
                    .service
                    .integration
                    .focused_shell_hook_transactions_mut()
                    .remove(&marker);
                let result = focused_shell_pre_action_failed_result(
                    plan,
                    HookFailureKind::ShellUnavailable,
                    "focused-shell pre-action hook lost its pane output activity source",
                    true,
                );
                executor
                    .service
                    .append_focused_shell_dispatch_audit(&primary_client_id, &result)?;
                executor
                    .service
                    .push_focused_shell_hook_result(result.clone());
                return Ok(result);
            }
        }
    }

    /// Emits an audit record recording that a program hook started execution
    /// before its child process is spawned. This produces a "start" audit entry
    /// regardless of whether the hook succeeds, fails, or times out.
    pub(super) fn append_program_hook_start_audit(
        &mut self,
        plan: &HookExecutionPlan,
    ) -> Result<()> {
        let Some(audit_log) = self.persistence.audit_log_mut() else {
            return Ok(());
        };
        let actor = AuditActor {
            kind: "runtime".to_string(),
            id: "lifecycle".to_string(),
        };
        let record = hook_execution_audit_record(
            plan,
            &self.session.id.to_string(),
            actor,
            "runtime_lifecycle_program_hook_start",
            &HookExecutionResult {
                hook_id: plan.hook_id.clone(),
                event: plan.event,
                status: HookExecutionStatus::Queued,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                stdout_bytes: 0,
                stderr_bytes: 0,
                stdout_truncated: false,
                stderr_truncated: false,
                failure: None,
            },
        );
        let _ = audit_log.append(record)?;
        Ok(())
    }

    /// Runs the append program hook audit operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn append_program_hook_audit(
        &mut self,
        plan: &HookExecutionPlan,
        result: &HookExecutionResult,
    ) -> Result<()> {
        let Some(audit_log) = self.persistence.audit_log_mut() else {
            return Ok(());
        };
        let actor = AuditActor {
            kind: "runtime".to_string(),
            id: "lifecycle".to_string(),
        };
        let record = hook_execution_audit_record(
            plan,
            &self.session.id.to_string(),
            actor,
            "runtime_lifecycle_program_hook",
            result,
        );
        let _ = audit_log.append(record)?;
        Ok(())
    }

    /// Runs the record hook result operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn record_hook_result(
        &mut self,
        plan: &HookExecutionPlan,
        result: &HookExecutionResult,
        triggering_event_completed: bool,
    ) -> Result<HookFailureDecision> {
        let Some(failure) = result.failure.as_ref() else {
            return Ok(HookFailureDecision::Ignore);
        };
        self.append_lifecycle_event(EventKind::HookFailed, hook_failure_payload(plan, failure))?;
        Ok(decide_hook_failure(
            plan,
            failure,
            triggering_event_completed,
        ))
    }

    /// Preserve the known admission decision even if its optional diagnostic
    /// fails. Execution and required auditing remain separately fallible.
    fn retained_prompt_hook_decision(
        &mut self,
        plan: &HookExecutionPlan,
        result: &HookExecutionResult,
    ) -> HookFailureDecision {
        let _ = self.record_async_program_hook_diagnostic(plan, result, false);
        result
            .failure
            .as_ref()
            .map_or(HookFailureDecision::Ignore, |failure| {
                decide_hook_failure(plan, failure, false)
            })
    }

    /// Reports a worker result without letting diagnostic capacity change the
    /// decision for the original continuation. Required audit is separate.
    pub(super) fn record_async_program_hook_diagnostic(
        &mut self,
        plan: &HookExecutionPlan,
        result: &HookExecutionResult,
        triggering_event_completed: bool,
    ) -> Result<HookFailureDecision> {
        let Some(failure) = result.failure.as_ref() else {
            return Ok(HookFailureDecision::Ignore);
        };
        let decision = decide_hook_failure(plan, failure, triggering_event_completed);
        self.append_optional_hook_diagnostic(
            EventKind::HookFailed,
            failure.hook_id.len().saturating_add(failure.message.len()),
            r#"{"details_omitted":true}"#,
            || hook_failure_payload(plan, failure),
        )?;
        Ok(decision)
    }
}

fn hook_failure_payload(plan: &HookExecutionPlan, failure: &HookFailure) -> String {
    serde_json::json!({
        "hook_id": failure.hook_id,
        "hook_event": runtime_hook_event_name(failure.event),
        "failure_kind": format!("{:?}", failure.kind),
        "retryable": failure.retryable,
        "on_failure": format!("{:?}", plan.on_failure),
        "message": failure.message,
    })
    .to_string()
}
