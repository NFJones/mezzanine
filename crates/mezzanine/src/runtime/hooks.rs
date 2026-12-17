//! Runtime Hooks implementation.
//!
//! This module owns the runtime hooks boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

use super::{
    AuditActor, AuditRecord, ClientId, EventKind, HookExecutionPlan, HookExecutionResult,
    HookFailureDecision, PendingProgramHookContinuation, Result, RuntimeHookPipelineBlock,
    RuntimeSessionService, json_escape, runtime_hook_execution_status_name,
};
#[cfg(test)]
use super::{
    FocusedShellExecutor, FocusedShellHookDispatch, FocusedShellHookDispatchStatus, HookDefinition,
    HookEvent, RuntimeFocusedShellHookRun, RuntimeFocusedShellPaneExecutor, plan_event,
    runtime_hook_target_pane_id,
};
use crate::runtime::{
    AsyncHookEvent, ProgramHookContinuation, RuntimeSideEffect, RuntimeTransition,
};
use crate::security::audit::{AuditAppendReceipt, AuditAppendStatus};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

// Focused shell hook queueing and lifecycle hook dispatch.

/// Defines the MAX FOCUSED SHELL HOOK RESULTS RETAINED const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
const MAX_FOCUSED_SHELL_HOOK_RESULTS_RETAINED: usize = 256;

/// One serial outcome, never a retry descriptor. A failed or revoked record
/// keeps its exact physical evidence but stops participating in actor wakeups.
#[derive(Debug)]
pub(super) struct PendingHookAudit {
    event: AsyncHookEvent,
    physical: AuditAppendReceipt,
    authority: Arc<AtomicBool>,
    /// Set only when the serial actor selects its own next envelope. A worker
    /// join racing an already selected duplicate cannot authorize that caller.
    dispatching: bool,
    failure: Option<crate::MezError>,
}

impl RuntimeSessionService {
    /// Checks the exact writer policy before entering the append (no I/O or
    /// allocation of an audit event has occurred at this boundary).
    fn hook_audit_required_but_disabled(&self) -> bool {
        self.persistence.audit_log().is_some_and(|writer| {
            let policy = writer.configuration();
            policy.required && !policy.enabled
        })
    }

    /// Revoke outstanding launch offers on required-disabled audit, without waiting
    /// for any worker that has already crossed the issuance boundary.
    pub(super) fn revoke_program_hook_launch_offers(&mut self) {
        let authority = self.integration.program_hook_launch_authority();
        authority.store(false, Ordering::SeqCst);
        *authority = Arc::new(AtomicBool::new(true));
    }

    pub(crate) fn program_hook_launch_authority(&mut self) -> Arc<AtomicBool> {
        Arc::clone(self.integration.program_hook_launch_authority())
    }

    /// A worker may start another child only when its settlement slot is clear.
    /// A writer configuration change does not settle an already required audit
    /// record. Polling never adopts or retries a retained result.
    pub(crate) fn program_hook_worker_can_drain(&mut self) -> Result<bool> {
        if self.integration.pending_hook_audit().is_some() {
            return Ok(false);
        }
        match self.integration.audit_refused_program_result() {
            Some((_, Some(error))) => Err(error.clone()),
            Some((_, None)) => Ok(false),
            None => Ok(!self.hook_audit_required_but_disabled()),
        }
    }

    /// A reported outcome owns the slot even if a stale cancellation arrives.
    pub(crate) fn has_retained_program_hook_result(&mut self) -> bool {
        self.integration.audit_refused_program_result().is_some()
            || self.integration.pending_hook_audit().is_some()
    }

    pub(crate) fn hook_audit_receipt(&mut self) -> Option<AuditAppendReceipt> {
        let pending = self.integration.pending_hook_audit().as_ref()?;
        pending.failure.is_none().then(|| pending.physical.clone())
    }

    pub(crate) fn dispatching_joined_hook(&mut self) -> bool {
        self.integration
            .pending_hook_audit()
            .as_ref()
            .is_some_and(|pending| pending.dispatching)
    }

    /// Re-enter event reconciliation with the original outcome only. Physical
    /// failure and a revoked generation are both terminal, not append retries.
    pub(crate) fn poll_hook_audit(&mut self) -> Option<AsyncHookEvent> {
        let physical = self.hook_audit_receipt()?;
        if !physical.worker_joined() {
            return None;
        }
        let pending = self.integration.pending_hook_audit().as_mut()?;
        let error = match physical.status() {
            AuditAppendStatus::Accepted if pending.authority.load(Ordering::SeqCst) => {
                pending.dispatching = true;
                return Some(pending.event.clone());
            }
            AuditAppendStatus::Accepted => {
                crate::MezError::conflict("hook policy revoked during audit")
            }
            AuditAppendStatus::ReturnedFailure(error) | AuditAppendStatus::Failed(error) => error,
            _ => crate::MezError::invalid_state("hook audit join has no physical outcome"),
        };
        pending.failure = Some(error);
        let _ = self.append_runtime_diagnostic_event(r#"{"hook_audit_unsettled":true}"#.into());
        None
    }

    /// Never release a continuation from shutdown. Revoke a queued write or
    /// join the original handle, keeping any first physical failure intact.
    pub(crate) async fn retire_hook_audit(&mut self) -> Result<()> {
        let Some(pending) = self.integration.pending_hook_audit() else {
            return Ok(());
        };
        let retirement = pending.physical.retire_hook_append().await;
        pending.failure.get_or_insert_with(|| {
            retirement.as_ref().err().cloned().unwrap_or_else(|| {
                crate::MezError::conflict("runtime stopped before hook adoption")
            })
        });
        retirement
    }

    /// Applies one hook-worker completion through the transport-neutral transition contract.
    pub(crate) fn apply_hook_transition(
        &mut self,
        event: AsyncHookEvent,
    ) -> Result<RuntimeTransition> {
        let already_audited = if let Some(pending) = self.integration.pending_hook_audit() {
            if !pending.dispatching || pending.event != event {
                return Ok(RuntimeTransition::default());
            }
            self.integration.pending_hook_audit().take();
            true
        } else {
            false
        };
        let applied = match event {
            AsyncHookEvent::ProgramCompleted {
                receipt,
                plan,
                result,
                triggering_event_completed,
                continuation,
            } => {
                if receipt.is_adopted() {
                    return Ok(RuntimeTransition::default());
                }
                if self.integration.audit_refused_program_result().is_some() {
                    // Only the recovery owner may retry a parked result.
                    return Ok(RuntimeTransition::default());
                }
                if self.hook_audit_required_but_disabled() {
                    let slot = self.integration.audit_refused_program_result();
                    *slot = Some((
                        AsyncHookEvent::ProgramCompleted {
                            receipt,
                            plan,
                            result,
                            triggering_event_completed,
                            continuation,
                        },
                        None,
                    ));
                    let _ = self.append_optional_hook_diagnostic(
                        EventKind::Diagnostic,
                        0,
                        r#"{"hook_audit_refused":true}"#,
                        || r#"{"hook_audit_refused":true}"#.into(),
                    );
                    return Ok(RuntimeTransition::default());
                }
                // An original outcome can arrive after Stop removed its live
                // continuation. Audit it once without reviving action authority.
                if !already_audited {
                    match self.append_program_hook_audit(&plan, &result) {
                        Ok(None) => {}
                        Ok(Some(physical)) => {
                            let authority = self.program_hook_launch_authority();
                            *self.integration.pending_hook_audit() =
                                Some(Box::new(PendingHookAudit {
                                    event: AsyncHookEvent::ProgramCompleted {
                                        receipt,
                                        plan,
                                        result,
                                        triggering_event_completed,
                                        continuation,
                                    },
                                    physical,
                                    authority,
                                    dispatching: false,
                                    failure: None,
                                }));
                            return Ok(RuntimeTransition::default());
                        }
                        Err(error) => {
                            // Unlike the policy refusal above, an append error can
                            // leave uncertainty about physical effects. Never retry.
                            *self.integration.audit_refused_program_result() = Some((
                                AsyncHookEvent::ProgramCompleted {
                                    receipt,
                                    plan,
                                    result,
                                    triggering_event_completed,
                                    continuation,
                                },
                                Some(error.clone()),
                            ));
                            return Err(error);
                        }
                    }
                }
                receipt.mark_adopted();
                if matches!(
                    continuation,
                    Some(ProgramHookContinuation::RetainedPrompt { .. })
                ) {
                    // Acknowledge the audited outcome. The actor separately
                    // prepares policy before allowing the continuation to run.
                    return Ok(RuntimeTransition {
                        applied: true,
                        side_effects: Vec::new(),
                    });
                }
                match self.apply_async_program_hook_result(
                    (*plan).clone(),
                    (*result).clone(),
                    triggering_event_completed,
                    continuation.clone(),
                ) {
                    Ok(applied) => applied,
                    Err(error) => {
                        *self.integration.audit_refused_program_result() = Some((
                            AsyncHookEvent::ProgramCompleted {
                                receipt,
                                plan,
                                result,
                                triggering_event_completed,
                                continuation,
                            },
                            Some(error.clone()),
                        ));
                        return Err(error);
                    }
                }
            }
            AsyncHookEvent::ProgramCancelled { .. }
            | AsyncHookEvent::RetainedPromptHookNotIssued { .. } => false,
            refused @ AsyncHookEvent::ProgramLaunchRefused { .. } => {
                let slot = self.integration.audit_refused_program_result();
                if slot.is_none() {
                    *slot = Some((refused, None));
                    let _ = self.append_runtime_diagnostic_event(
                        r#"{"hook_launch_refused":"audit_required_but_disabled"}"#.into(),
                    );
                }
                false
            }
            uncertain @ AsyncHookEvent::ProgramRetirementUnproven { .. } => {
                let slot = self.integration.audit_refused_program_result();
                if slot.is_none() {
                    // Keep the exact claim fenced, with no completion or audit
                    // acknowledgement and no authority to start a replacement.
                    *slot = Some((uncertain, None));
                    let _ = self.append_runtime_diagnostic_event(
                        r#"{"hook_retirement_unproven":true}"#.into(),
                    );
                }
                false
            }
            AsyncHookEvent::Completed {
                hook_id,
                exit_code,
                output_preview,
            } => self.apply_async_hook_completed_event(hook_id, exit_code, output_preview)?,
            #[cfg(test)]
            AsyncHookEvent::Failed { hook_id, error } => {
                self.apply_async_hook_failed_event(hook_id, error)?
            }
        };
        Ok(RuntimeTransition {
            applied,
            side_effects: Vec::new(),
        })
    }

    /// Drains queued program hooks through the runtime transition contract.
    #[cfg(test)]
    pub(crate) fn drain_program_hook_transition(&mut self) -> RuntimeTransition {
        RuntimeTransition {
            applied: false,
            side_effects: self.persistence.take_program_hook_effects(),
        }
    }

    /// Inspects exact refused result custody after the actor has stopped.
    #[cfg(test)]
    pub(crate) fn refused_program_hook_for_test(&mut self) -> Option<&AsyncHookEvent> {
        if self.integration.pending_hook_audit().is_some() {
            return self
                .integration
                .pending_hook_audit()
                .as_ref()
                .map(|pending| &pending.event);
        }
        self.integration
            .audit_refused_program_result()
            .as_ref()
            .map(|(event, _)| event)
    }

    /// Runs the focused shell hook queue len operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn focused_shell_hook_queue_len(&self) -> usize {
        self.integration.focused_shell_hook_queue().len()
    }

    /// Runs the focused shell hook results operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn focused_shell_hook_results(&self) -> &[HookExecutionResult] {
        self.integration.focused_shell_hook_results()
    }

    /// Runs the focused shell available operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn focused_shell_available(&self) -> bool {
        let Ok(descriptor) = self.active_window_pane_descriptor(None) else {
            return false;
        };
        self.primary_pid_for_live_pane_process(descriptor.pane_id.as_str())
            .is_some()
    }

    /// Runs the focused shell available for plan operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn focused_shell_available_for_plan(
        &self,
        plan: Option<&HookExecutionPlan>,
    ) -> bool {
        if let Some(target_pane_id) = plan.and_then(|plan| plan.target_pane_id.as_deref()) {
            return self
                .primary_pid_for_live_pane_process(target_pane_id)
                .is_some();
        }
        self.focused_shell_available()
    }

    /// Runs the enqueue focused shell hook operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn enqueue_focused_shell_hook(&mut self, plan: HookExecutionPlan) -> Result<u64> {
        self.require_live()?;
        self.integration
            .focused_shell_hook_queue_mut()
            .enqueue(plan)
    }

    /// Runs the defer program hook operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn defer_program_hook(
        &mut self,
        plan: HookExecutionPlan,
        triggering_event_completed: bool,
        continuation: Option<PendingProgramHookContinuation>,
    ) {
        self.persistence
            .queue_program_hook(RuntimeSideEffect::RunProgramHook {
                plan: Box::new(plan),
                triggering_event_completed,
                continuation: continuation.map(ProgramHookContinuation::Shell),
            });
    }

    /// Runs the push focused shell hook result operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn push_focused_shell_hook_result(&mut self, result: HookExecutionResult) {
        let results = self.integration.focused_shell_hook_results_mut();
        results.push(result);
        if results.len() > MAX_FOCUSED_SHELL_HOOK_RESULTS_RETAINED {
            let overflow = self
                .integration
                .focused_shell_hook_results()
                .len()
                .saturating_sub(MAX_FOCUSED_SHELL_HOOK_RESULTS_RETAINED);
            self.integration
                .focused_shell_hook_results_mut()
                .drain(0..overflow);
        }
    }

    /// Runs the dispatch focused shell hooks operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn dispatch_focused_shell_hooks(
        &mut self,
        executor: &mut impl FocusedShellExecutor,
    ) -> Result<Vec<FocusedShellHookDispatch>> {
        self.require_live()?;
        let mut dispatches = Vec::new();
        loop {
            let shell_available = self.focused_shell_available();
            let Some(dispatch) = self
                .integration
                .focused_shell_hook_queue_mut()
                .dispatch_next(shell_available, executor)?
            else {
                break;
            };
            let blocked = dispatch.status == FocusedShellHookDispatchStatus::BlockedOnShell;
            dispatches.push(dispatch);
            if blocked {
                break;
            }
        }
        Ok(dispatches)
    }

    /// Applies an async hook-worker completion event through actor-owned
    /// runtime ingress.
    ///
    /// The current async hook event shape carries completion diagnostics rather
    /// than enough state to resume a blocked hook pipeline. Recording the event
    /// as a session-visible diagnostic still makes completion ordered,
    /// replayable, and available to event subscribers while the hook worker
    /// ownership model is migrated.
    pub fn apply_async_hook_completed_event(
        &mut self,
        hook_id: impl AsRef<str>,
        exit_code: Option<i32>,
        output_preview: impl AsRef<str>,
    ) -> Result<bool> {
        let exit_code_json = exit_code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "null".to_string());
        self.append_lifecycle_event(
            EventKind::Diagnostic,
            format!(
                r#"{{"async_hook":"completed","hook_id":"{}","exit_code":{},"output_preview":"{}"}}"#,
                json_escape(hook_id.as_ref()),
                exit_code_json,
                json_escape(output_preview.as_ref())
            ),
        )?;
        Ok(true)
    }

    /// Applies an async hook-worker failure event through actor-owned runtime
    /// ingress.
    ///
    /// Failures are recorded as diagnostics so users and tests can distinguish
    /// worker failure from hook-program non-zero completion while later phases
    /// move hook scheduling and blocking decisions out of compatibility paths.
    #[cfg(test)]
    pub fn apply_async_hook_failed_event(
        &mut self,
        hook_id: impl AsRef<str>,
        error: impl AsRef<str>,
    ) -> Result<bool> {
        let hook_id = hook_id.as_ref();
        let error = error.as_ref();
        self.append_optional_hook_diagnostic(
            EventKind::Diagnostic,
            hook_id.len().saturating_add(error.len()),
            r#"{"async_hook":"failed","details_omitted":true}"#,
            || {
                serde_json::json!({"async_hook": "failed", "hook_id": hook_id, "error": error})
                    .to_string()
            },
        )?;
        Ok(true)
    }

    /// Publishes an optional diagnostic, never a truncated identity. Bound
    /// formatting work up front and check the actual escaped payload too.
    /// If even the omission notice cannot fit, leave settlement to the caller.
    pub(super) fn append_optional_hook_diagnostic(
        &mut self,
        kind: EventKind,
        detail_bytes: usize,
        omitted: &'static str,
        full: impl FnOnce() -> String,
    ) -> Result<()> {
        let Some(limit) = self.event_log().map(|log| log.payload_limit()) else {
            return Ok(());
        };
        if detail_bytes <= limit {
            let payload = full();
            if payload.len() <= limit {
                return self.append_lifecycle_event(kind, payload);
            }
        }
        if omitted.len() <= limit {
            self.append_lifecycle_event(kind, omitted.to_owned())?;
        }
        Ok(())
    }

    /// Settles the original action, after audit adoption has succeeded.
    fn apply_async_program_hook_result(
        &mut self,
        plan: HookExecutionPlan,
        result: HookExecutionResult,
        triggering_event_completed: bool,
        continuation: Option<ProgramHookContinuation>,
    ) -> Result<bool> {
        if let Some(ProgramHookContinuation::Shell(continuation)) = continuation {
            let pending = self
                .integration
                .pending_program_hook_continuations_mut()
                .remove(&continuation);
            if !pending {
                return Ok(false);
            }
            let decision = self.record_async_program_hook_diagnostic(
                &plan,
                &result,
                triggering_event_completed,
            )?;
            let shell_continuation = continuation.shell_continuation();
            if decision == HookFailureDecision::Block {
                let block = RuntimeHookPipelineBlock::from_result(&result);
                let _ =
                    self.fail_pending_shell_action_for_hook_block(&shell_continuation, &block)?;
            } else {
                self.record_agent_pre_shell_hook_completed(&shell_continuation, &plan.hook_id);
                let _ = self.dispatch_stored_running_shell_actions(&continuation.turn_id)?;
            }
        } else {
            let _ = self.record_async_program_hook_diagnostic(
                &plan,
                &result,
                triggering_event_completed,
            )?;
        }
        Ok(true)
    }

    /// Runs the dispatch focused shell hooks to active pane operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn dispatch_focused_shell_hooks_to_active_pane(
        &mut self,
        primary_client_id: &ClientId,
    ) -> Result<Vec<FocusedShellHookDispatch>> {
        self.require_live()?;
        let mut queue = std::mem::take(self.integration.focused_shell_hook_queue_mut());
        let result = (|| {
            let mut executor = RuntimeFocusedShellPaneExecutor {
                service: self,
                continuation: None,
            };
            let mut dispatches = Vec::new();
            loop {
                let shell_available = executor
                    .service
                    .focused_shell_available_for_plan(queue.front_plan());
                let Some(dispatch) = queue.dispatch_next(shell_available, &mut executor)? else {
                    break;
                };
                let blocked = dispatch.status == FocusedShellHookDispatchStatus::BlockedOnShell;
                if let Some(result) = dispatch.result.as_ref() {
                    executor
                        .service
                        .append_focused_shell_dispatch_audit(primary_client_id, result)?;
                } else {
                    executor.service.append_focused_shell_hook_start_audit(
                        primary_client_id,
                        &dispatch.hook_id,
                    )?;
                }
                dispatches.push(dispatch);
                if blocked {
                    break;
                }
            }
            Ok(dispatches)
        })();
        self.integration.replace_focused_shell_hook_queue(queue);
        result
    }

    /// Runs the append focused shell dispatch audit operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn append_focused_shell_dispatch_audit(
        &mut self,
        primary_client_id: &ClientId,
        result: &HookExecutionResult,
    ) -> Result<()> {
        let Some(audit_log) = self.persistence.audit_log_mut() else {
            return Ok(());
        };
        let mut record = AuditRecord::new(
            self.session.id.to_string(),
            AuditActor {
                kind: "client".to_string(),
                id: primary_client_id.to_string(),
            },
            "hook",
            "runtime_focused_shell_dispatch",
        )
        .with_metadata("hook_id", result.hook_id.clone())
        .with_metadata("hook_event", format!("{:?}", result.event))
        .with_metadata("status", runtime_hook_execution_status_name(result.status));
        if let Some(exit_code) = result.exit_code {
            record = record.with_metadata("exit_code", exit_code.to_string());
        }
        if let Some(failure) = &result.failure {
            record = record
                .with_metadata("failure_kind", format!("{:?}", failure.kind))
                .with_metadata("retryable", failure.retryable.to_string());
        }
        record.outcome = runtime_hook_execution_status_name(result.status).to_string();
        let _ = audit_log.append(record)?;
        Ok(())
    }

    /// Emits an audit record when a focused-shell hook is queued for
    /// asynchronous pane execution, before the marker transaction completes.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub(super) fn append_focused_shell_hook_start_audit(
        &mut self,
        primary_client_id: &ClientId,
        hook_id: &str,
    ) -> Result<()> {
        let Some(audit_log) = self.persistence.audit_log_mut() else {
            return Ok(());
        };
        let mut record = AuditRecord::new(
            self.session.id.to_string(),
            AuditActor {
                kind: "client".to_string(),
                id: primary_client_id.to_string(),
            },
            "hook",
            "runtime_focused_shell_hook_start",
        )
        .with_metadata("hook_id", hook_id.to_string())
        .with_metadata("status", "queued");
        record.outcome = "queued".to_string();
        let _ = audit_log.append(record)?;
        Ok(())
    }

    /// Runs the apply focused shell hooks for event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn apply_focused_shell_hooks_for_event(
        &mut self,
        definitions: &[HookDefinition],
        event: HookEvent,
        event_payload_json: &str,
        executor: &mut impl FocusedShellExecutor,
    ) -> Result<RuntimeFocusedShellHookRun> {
        self.require_live()?;
        let event_plan = plan_event(definitions, event, event_payload_json)?;
        let mut enqueued = Vec::new();
        let target_pane_id = runtime_hook_target_pane_id(event_payload_json);
        for mut plan in event_plan
            .plans
            .into_iter()
            .filter(|plan| plan.run_in_focused_shell)
        {
            plan.target_pane_id = target_pane_id.clone();
            enqueued.push(self.enqueue_focused_shell_hook(plan)?);
        }
        let dispatches = self.dispatch_focused_shell_hooks(executor)?;
        Ok(RuntimeFocusedShellHookRun {
            enqueued,
            dispatches,
            pending_hooks: self.integration.focused_shell_hook_queue().len(),
        })
    }
}
