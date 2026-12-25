//! Runtime agent shell-action dispatch helpers.
//!
//! This module owns pending shell dispatch detection, readiness/hook waiting,
//! shell action loop guards, apply-patch follow-up dispatch, and conversion of
//! shell dispatch failures into normal action results. It keeps pane-shell
//! execution orchestration out of the runtime agent facade while the low-level
//! pane transaction writer remains in the facade for now.

use super::completion::{CompletionScope, NativeCompletionKey, NativeCompletionPhase};
use super::{
    ActionResult, ActionStatus, AgentAction, AgentActionPayload, AgentTurnExecution,
    AgentTurnRecord, AgentTurnState, ApplyPatchPathBoundary, ApplyPatchTransactionPhase, BTreeSet,
    DEFAULT_COMMAND_SHELL_CLASSIFICATION, EventKind, HookEvent, MezError, PaneReadinessState,
    PendingFocusedShellHookContinuation, Result, RunningShellTransactionKind,
    RunningShellTransactionRef, RuntimeApplyPatchBatchState, RuntimeHookPipelineBlock,
    RuntimeHookPipelineDecision, RuntimePendingApplyPatchPhase, RuntimeSessionService,
    apply_patch_error_plan, apply_patch_read_plan_for_paths_with_boundary,
    apply_patch_touched_paths, apply_patch_transaction_phase,
    apply_patch_write_plan_from_read_outputs_with_boundary,
    decode_shell_output_transport_with_diagnostics, exact_command_sha256, json_escape,
    local_action_plan, runtime_action_result_is_suppressed_duplicate_file_mutation,
    runtime_agent_action_rejects_duplicate_success, runtime_agent_context_command,
    runtime_agent_execution_prompt_display_lines, runtime_agent_terminal_preview,
    runtime_agent_turn_state_from_action_results, runtime_agent_turn_state_name,
    runtime_execution_ready_for_provider_continuation, runtime_mezzanine_error_code,
    runtime_pane_readiness_state_name, runtime_pre_shell_hook_payload,
};
use crate::runtime::render::RuntimeAgentShellPreviewOwner;
use crate::runtime::{RuntimeSandboxFallbackAudit, SandboxConfig, runtime_post_shell_hook_payload};
use mez_agent::shell_observation::latest_agent_shell_transaction_output_lines;
use mez_agent::{
    ActionContentBlock, LocalExecutionOutput, local_execution_output_to_action_result,
    postprocess_local_shell_output,
};

const ALLOWED_EQUIVALENT_WEB_SEARCHES: usize = 3;
/// Maximum consecutive identical URL fetches before the no-progress guard fails
/// the request. One retrieval can be progress; repeating the same URL is not.
const ALLOWED_IDENTICAL_FETCHES: usize = 2;
const NETWORK_SEARCH_PROGRESS_GUIDANCE: &str = "Search results are already available. Process them now: fetch a selected URL, materially change source or scope, proceed with available evidence, choose another action path, or report a concrete blocker. Do not issue another paraphrased search.";

/// Describes why an `apply_patch` snapshot cannot safely reach write planning.
///
/// The message retains the generic safety boundary while naming the observed
/// transport fault so the terminal action result can guide a bounded retry or
/// subsequent manual recovery.
fn apply_patch_read_transport_failure_message(
    diagnostics: &mez_agent::ShellTransportDiagnostics,
    observed_output_truncated: bool,
) -> String {
    let cause = if diagnostics.missing_frame {
        "the transport frame was missing"
    } else if diagnostics.missing_end_marker {
        "the transport end marker was missing"
    } else if diagnostics.invalid_base64_blocks > 0 {
        "the transport contained invalid base64"
    } else if diagnostics.partial_base64_bytes_dropped > 0 {
        "the transport ended with a partial base64 block"
    } else if diagnostics.output_bytes_dropped > 0 {
        "the transport exceeded its output retention limit"
    } else if observed_output_truncated {
        "pane observation capture was truncated"
    } else {
        "the transport was incomplete"
    };
    format!(
        "apply_patch read phase output was truncated or transport-incomplete before Rust could build the write phase: {cause}"
    )
}

impl RuntimeSessionService {
    /// Reports whether a native action still belongs to a live turn execution.
    ///
    /// Joined parents release provider capacity by moving to ledger `Blocked`
    /// and scheduler `Waiting`, but sibling native actions from the same batch
    /// remain authorized and must continue to accept worker ownership/results.
    /// Approval-blocked and terminal turns are excluded because they do not own
    /// a dependency wait capable of preserving the in-flight execution.
    fn native_shell_action_turn_is_current(&self, turn_id: &str, action_id: &str) -> bool {
        let turn_is_live = self.agent_turn_ledger().turns().iter().any(|turn| {
            turn.turn_id == turn_id
                && !self.subagent_descendant_is_fenced(&turn.agent_id)
                && (turn.state == AgentTurnState::Running
                    || (turn.state == AgentTurnState::Blocked
                        && self
                            .agent
                            .agent_scheduler
                            .waiting_turns()
                            .any(|work| work.turn_id == turn_id)))
        });
        turn_is_live
            && self
                .agent_turn_executions()
                .get(turn_id)
                .is_some_and(|execution| {
                    execution.action_results.iter().any(|result| {
                        result.action_id == action_id && result.status == ActionStatus::Running
                    })
                })
    }

    /// Reports whether one native progress attempt still owns the exact action.
    pub(crate) fn native_shell_action_attempt_is_current(
        &self,
        turn_id: &str,
        action_id: &str,
        marker: &str,
    ) -> bool {
        let identity = (turn_id.to_string(), action_id.to_string());
        self.agent
            .claimed_native_shell_dispatches
            .get(&identity)
            .map(String::as_str)
            == Some(marker)
            && self
                .agent
                .pending_native_shell_dispatches
                .get(&identity)
                .map(|dispatch| dispatch.marker.as_str())
                == Some(marker)
            && self.native_shell_action_turn_is_current(turn_id, action_id)
    }

    /// Applies one fenced native-shell output preview to the transient pane tail.
    pub(crate) fn apply_native_shell_progress(
        &mut self,
        progress: crate::runtime::RuntimeNativeShellProgress,
    ) -> Result<bool> {
        let presentation = progress.presentation;
        if presentation.component == mez_agent::ActionPresentationComponentIdentity::ShellOutput {
            return self.apply_native_shell_output_progress(&presentation);
        }
        let applied = self.apply_action_presentation_progress(presentation.clone())?;
        if applied && presentation.component.is_confirmed() {
            let _ = self.promote_confirmed_action_presentation_progress(&presentation)?;
        }
        Ok(applied)
    }

    /// Returns native shell actions ready for external worker dispatch.
    pub(crate) fn pending_native_shell_actions(&self) -> Vec<(String, String)> {
        self.agent
            .pending_native_shell_dispatches
            .keys()
            .filter(|identity| {
                !self
                    .agent
                    .claimed_native_shell_dispatches
                    .contains_key(*identity)
            })
            .cloned()
            .collect()
    }

    /// Returns the exact marker of an unclaimed native phase, independently of
    /// temporary claim inhibition. Claimed phases are excluded even though the
    /// service retains their dispatch for outcome validation. This read neither
    /// reserves a completion nor grants worker execution authority.
    pub(crate) fn pending_native_shell_action_marker(
        &self,
        turn_id: &str,
        action_id: &str,
    ) -> Option<&str> {
        let identity = (turn_id.to_string(), action_id.to_string());
        if self
            .agent
            .claimed_native_shell_dispatches
            .contains_key(&identity)
        {
            return None;
        }
        self.agent
            .pending_native_shell_dispatches
            .get(&identity)
            .map(|dispatch| dispatch.marker.as_str())
    }

    /// Returns turns whose native shell work has a queued or active owner.
    pub(crate) fn native_shell_progress_turn_ids(&self) -> Vec<String> {
        self.agent
            .pending_native_shell_dispatches
            .keys()
            .chain(self.agent.claimed_native_shell_dispatches.keys())
            .map(|(turn_id, _)| turn_id.clone())
            .collect()
    }

    /// Reports whether a marker belongs to native work rather than pane input.
    pub(crate) fn native_shell_marker_has_worker_owner(&self, marker: &str) -> bool {
        self.agent
            .pending_native_shell_dispatches
            .values()
            .any(|dispatch| dispatch.marker == marker)
    }

    /// Captures exact issued attempt identities for user lifecycle revalidation.
    pub(crate) fn agent_worker_attempts_for_turn(&self, turn_id: &str) -> Vec<(String, String)> {
        self.agent
            .claimed_native_shell_dispatches
            .iter()
            .chain(self.agent.claimed_approved_external_actions.iter())
            .filter(|((owner, _), _)| owner == turn_id)
            .map(|((_, action), attempt)| (action.clone(), attempt.clone()))
            .collect()
    }

    /// Requests cancellation only for dispatches owning this exact marker.
    pub(crate) fn cancel_native_shell_dispatch_for_marker(&self, marker: &str) {
        for dispatch in self.agent.pending_native_shell_dispatches.values() {
            if dispatch.marker == marker {
                dispatch.cancellation.cancel();
            }
        }
    }

    /// Requests cancellation for every exact actor-owned token of one turn.
    /// Callers validate their target authority before entering this safety
    /// prefix. No pane-label expansion, claim removal, result classification,
    /// I/O, rendering or fallible handoff occurs here. Cancellation is not
    /// settlement/rollback; original attempt evidence remains available.
    pub(crate) fn request_agent_worker_cancellation_for_turn(&self, turn_id: &str) {
        self.agent.native_filesystem_actions.cancel_turn(turn_id);
        for ((owner, _), cancellation) in &self.agent.approved_external_cancellations {
            if owner == turn_id {
                cancellation.cancel();
            }
        }
        for ((owner, _), dispatch) in &self.agent.pending_native_shell_dispatches {
            if owner == turn_id {
                dispatch.cancellation.cancel();
            }
        }
    }

    /// A read-only capture of the exact still-unissued offer. Budget state is
    /// deliberately checked by native authorization, not this snapshot.
    pub(in crate::runtime::agent) fn budget_native_shell_candidate(
        &self,
        turn_id: &str,
        action_id: &str,
    ) -> Option<&crate::runtime::RuntimeNativeShellDispatch> {
        if self.agent_provider_failure_is_refused(turn_id)
            || self.agent_turn_is_human_paused(turn_id)
            || !self.native_shell_action_turn_is_current(turn_id, action_id)
            || self
                .agent
                .claimed_native_shell_dispatches
                .contains_key(&(turn_id.into(), action_id.into()))
        {
            return None;
        }
        self.agent
            .pending_native_shell_dispatches
            .get(&(turn_id.into(), action_id.into()))
    }

    /// Legacy/disabled assembly cannot bypass enabled native budget admission.
    pub(crate) fn claim_native_shell_action(
        &mut self,
        turn_id: &str,
        action_id: &str,
    ) -> Result<Option<crate::runtime::RuntimeNativeShellDispatch>> {
        if self.runtime_budget_assembly_enabled() {
            return Ok(None);
        }
        self.claim_native_shell_action_inner(turn_id, action_id, None)
    }

    /// Transfers only the writer-claimed original offer. This is not permission
    /// to reuse the witness for another marker, offer allocation or action.
    pub(in crate::runtime::agent) fn claim_native_shell_action_with_budget(
        &mut self,
        turn_id: &str,
        action_id: &str,
        marker: &str,
        claim: &crate::runtime::RuntimeBudgetEffectClaim,
        budget_root: super::token_budget::activity::RootKey,
    ) -> Result<Option<crate::runtime::RuntimeNativeShellDispatch>> {
        if !claim.transferred()
            || self
                .budget_native_shell_candidate(turn_id, action_id)
                .is_none_or(|candidate| {
                    candidate.marker != marker || candidate.budget_claim.as_ref() != Some(claim)
                })
        {
            return Ok(None);
        }
        self.claim_native_shell_action_inner(turn_id, action_id, Some(budget_root))
    }

    fn claim_native_shell_action_inner(
        &mut self,
        turn_id: &str,
        action_id: &str,
        budget_root: Option<super::token_budget::activity::RootKey>,
    ) -> Result<Option<crate::runtime::RuntimeNativeShellDispatch>> {
        if self.agent_provider_failure_is_refused(turn_id) {
            return Ok(None);
        }
        self.ensure_completion_admission_open()?;
        if self.agent_turn_is_human_paused(turn_id)
            || (budget_root.is_none() && self.budget_activity_inhibits_turn(turn_id))
        {
            return Ok(None);
        }
        let identity = (turn_id.to_string(), action_id.to_string());
        if self
            .agent
            .claimed_native_shell_dispatches
            .contains_key(&identity)
        {
            return Ok(None);
        }
        if !self.native_shell_action_turn_is_current(turn_id, action_id) {
            self.agent.pending_native_shell_dispatches.remove(&identity);
            return Ok(None);
        }
        let Some(mut dispatch) = self
            .agent
            .pending_native_shell_dispatches
            .get(&identity)
            .cloned()
        else {
            return Ok(None);
        };
        if budget_root
            .as_ref()
            .is_some_and(|root| !self.can_track_native_shell_join(root))
        {
            return Ok(None);
        }
        if budget_root.is_some() {
            dispatch.budget_worker_join =
                Some(crate::runtime::RuntimeNativeShellJoinWitness::default());
        }
        self.reserve_native_completion(&dispatch, budget_root.clone())?;
        if let (Some(root), Some(join)) = (budget_root, &dispatch.budget_worker_join) {
            self.track_native_shell_join(&root, join.clone());
        }
        self.agent
            .claimed_native_shell_dispatches
            .insert(identity, dispatch.marker.clone());
        Ok(Some(dispatch))
    }

    /// Applies one native shell worker result through actor-owned state.
    ///
    /// The exact turn, action, and marker must still own the pending work.
    /// Stale completions are discarded after releasing only their matching
    /// claim, so a cancelled or replaced turn cannot receive worker output.
    pub(crate) fn complete_native_shell_action(
        &mut self,
        mut outcome: crate::runtime::RuntimeNativeShellOutcome,
    ) -> Result<bool> {
        let key = (
            outcome.turn_id.clone(),
            outcome.action_id.clone(),
            outcome.marker.clone(),
        );
        if self.owns_detached_budget_shell_result(&key) {
            // Custody only: do not paint, run hooks or schedule a successor.
            self.retain_detached_budget_shell_result(&key, outcome);
            return Ok(false);
        }
        // The ordinary live path has its own exact actor-issued owner. Do not
        // carry the transport-only detached proof into its retained result.
        outcome.budget_worker_join = None;
        let refused = self.agent_provider_failure_is_refused(&outcome.turn_id);
        let duplicate = self.native_completion_duplicate(&key);
        if refused && duplicate.is_err() {
            // The exact receipt already retains its required error and raw
            // result. The pane refusal forbids retry; duplicate delivery must
            // not turn that retained local failure into a service failure.
            return Ok(false);
        }
        if let Some(changed) = duplicate? {
            return Ok(changed);
        }
        let identity = (outcome.turn_id.clone(), outcome.action_id.clone());
        let claimed_marker = self
            .agent
            .claimed_native_shell_dispatches
            .get(&identity)
            .cloned();
        let pending_marker = self
            .agent
            .pending_native_shell_dispatches
            .get(&identity)
            .map(|dispatch| dispatch.marker.clone());
        if claimed_marker.as_deref() != Some(outcome.marker.as_str())
            || pending_marker.as_deref() != Some(outcome.marker.as_str())
        {
            if claimed_marker.as_deref() == Some(outcome.marker.as_str()) {
                self.agent.claimed_native_shell_dispatches.remove(&identity);
            }
            return Ok(false);
        }
        if refused {
            // A producer may have applied effects before reporting was refused.
            // Keep its exact issued raw result without projection or replay;
            // Blocked ledger state is not proof that the worker never ran.
            self.retain_native_completion(outcome)?;
            self.agent.pending_native_shell_dispatches.remove(&identity);
            self.agent.claimed_native_shell_dispatches.remove(&identity);
            return Ok(true);
        }
        if !self.native_shell_action_turn_is_current(&outcome.turn_id, &outcome.action_id)
            || !self.issued_native_completion_is_current(&key)
        {
            self.agent.pending_native_shell_dispatches.remove(&identity);
            self.agent.claimed_native_shell_dispatches.remove(&identity);
            self.discard_issued_native_completion(&key);
            return Ok(false);
        }
        let key = self.retain_native_completion(outcome)?;
        // Raw ownership is installed before either exact delivery map retires.
        // No fallible operation or await separates retention and this transfer.
        self.agent.pending_native_shell_dispatches.remove(&identity);
        self.agent.claimed_native_shell_dispatches.remove(&identity);
        let scope = self.begin_completion_scope(&key.0, CompletionScope::Callback);
        let result = self.apply_retained_native_completion(&key);
        if let Err(error) = &result {
            self.fail_native_completion(&key, error);
        }
        self.end_completion_scope(scope, "native_callback", false, result)
    }

    /// Projects only a newly retained native phase. Duplicate ingress never
    /// enters this method and cannot rerun commands, probes, hooks or gates.
    fn apply_retained_native_completion(&mut self, key: &NativeCompletionKey) -> Result<bool> {
        self.native_completion_phase(key, NativeCompletionPhase::Projection)?;
        let outcome = self.retained_native_outcome(key)?.clone();
        let launch_trace = format!(
            "native_direct_launch_counts={}",
            serde_json::json!(&outcome.launch_counts)
        );
        if let Some(capability) = outcome.sandbox_capability.as_deref().cloned() {
            match capability {
                crate::security::sandbox::SandboxCapability::Bubblewrap(capability) => {
                    self.record_bubblewrap_capability(capability.cache_key.clone(), capability);
                }
                crate::security::sandbox::SandboxCapability::Seatbelt(capability) => {
                    self.record_seatbelt_capability(capability.cache_key.clone(), capability);
                }
            }
        }
        if outcome.capability_probe_only && outcome.result.is_ok() {
            if outcome.sandbox_capability.is_none() {
                return Err(MezError::invalid_state(
                    "native probe returned no capability owner",
                ));
            }
            let _ = self.dispatch_stored_running_shell_actions(&outcome.turn_id)?;
            self.accept_native_next_phase_owner(key)?;
            let trace = self.append_native_completion_launch_trace(&outcome.turn_id, &launch_trace);
            self.note_native_publication_error(key, trace);
            return Ok(true);
        }
        let Some(turn) = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == outcome.turn_id)
            .cloned()
        else {
            return Ok(false);
        };
        let Some(mut execution) = self.agent_turn_executions().get(&outcome.turn_id).cloned()
        else {
            return Ok(false);
        };
        let Some(action) = execution
            .response
            .action_batch
            .as_ref()
            .and_then(|batch| {
                batch
                    .actions
                    .iter()
                    .find(|action| action.id == outcome.action_id)
            })
            .cloned()
        else {
            return Ok(false);
        };
        if !matches!(action.payload, AgentActionPayload::ShellCommand { .. }) {
            return Err(MezError::invalid_state(
                "native shell completion cannot adopt a filesystem patch",
            ));
        }
        let Some(result_index) = execution
            .action_results
            .iter()
            .position(|result| result.action_id == outcome.action_id)
        else {
            return Ok(false);
        };
        if execution.action_results[result_index].status != ActionStatus::Running {
            return Ok(false);
        }
        let preview_owner = RuntimeAgentShellPreviewOwner {
            turn_id: outcome.turn_id.clone(),
            action_id: outcome.action_id.clone(),
            marker: outcome.marker.clone(),
        };

        let shell_output = match outcome.result {
            Ok(output) => output,
            Err(failure) => {
                self.settle_agent_shell_output_preview(&turn.pane_id, &preview_owner);
                let mut result = ActionResult::failed(
                    &turn,
                    &action,
                    ActionStatus::Failed,
                    failure.kind,
                    failure.message.clone(),
                )?;
                if let Some(lifecycle) = failure.lifecycle.as_ref()
                    && let Some(error) = result.error.as_mut()
                {
                    let model_guidance = lifecycle.permits_model_guidance();
                    error.code = if model_guidance {
                        "sandbox_lifecycle_incomplete"
                    } else {
                        "sandbox_lifecycle_untrusted"
                    }
                    .to_string();
                    error.data_json = Some(
                        serde_json::json!({
                            "sandbox_lifecycle": lifecycle,
                            "automatic_replay": false,
                            "partial_effect_warning": true,
                            "model_guidance": model_guidance,
                            "recovery_constraints": "Completion and effects are uncertain. Do not replay the original command. Choose a narrower read-only diagnostic, a sandbox-preserving alternative, or report a blocker. This evidence does not authorize host access, sandbox weakening, or an unsandboxed approval retry. Every new action remains subject to current permissions and approvals.",
                        })
                        .to_string(),
                    );
                }
                result.structured_content_json =
                    Some(mez_agent::shell_action_structured_content_json(
                        &action,
                        &local_action_plan(&action)?.ok_or_else(|| {
                            MezError::invalid_state(
                                "native shell completion does not match a local action plan",
                            )
                        })?,
                        Some("spawned_shell"),
                        false,
                        serde_json::Value::Null,
                        &[],
                        serde_json::json!({
                            "source": "spawned_shell_worker",
                            "marker": outcome.marker,
                            "boundary_state": "worker_failed",
                            "error": failure.message,
                            "sandbox_lifecycle": failure.lifecycle
                        }),
                    ));
                self.attach_effective_sandbox_to_shell_result(
                    &turn,
                    &action,
                    None,
                    execution.action_results[result_index]
                        .permission_evaluation
                        .as_deref(),
                    &mut result,
                );
                execution.action_results[result_index] = result.clone();
                execution.terminal_state = runtime_agent_turn_state_from_action_results(
                    &execution.action_results,
                    execution.final_turn,
                );
                self.retain_native_canonical_context(
                    key,
                    &turn,
                    &mut execution,
                    std::slice::from_ref(&result),
                )?;
                let paint = (|| -> Result<()> {
                    let _ = self.reconcile_action_presentation_progress_for_execution(
                        &turn.turn_id,
                        &action.id,
                        &mez_agent::ActionPresentationExecutionIdentity::Attempt(
                            outcome.marker.clone(),
                        ),
                        &result,
                    )?;
                    self.append_native_completion_launch_trace(&turn.turn_id, &launch_trace)?;
                    self.append_agent_trace_maap_action_results(
                        &turn.pane_id,
                        &turn.turn_id,
                        "spawned_shell_action_result",
                        std::slice::from_ref(&result),
                    )?;
                    Ok(())
                })();
                self.note_native_publication_error(key, paint);
                self.settle_native_shell_execution(key, &turn, execution, vec![result])?;
                return Ok(true);
            }
        };
        let exit_code = shell_output.exit_code;
        let output_truncated = shell_output.transport_diagnostics.output_bytes_dropped > 0;
        let shell_output = postprocess_local_shell_output(&action, shell_output);
        let combined_output = format!("{}{}", shell_output.stdout, shell_output.stderr);

        self.integration
            .runtime_metrics_mut()
            .record_shell_transaction_completion(
                outcome.started_at_unix_ms,
                super::current_unix_millis(),
                combined_output.len(),
                exit_code.unwrap_or(0),
            );
        if exit_code == Some(0) {
            self.record_shell_dispatch_success(&turn.turn_id, &outcome.command);
        }

        let marker = mez_agent::MarkerToken::new(&outcome.marker).map_err(|error| {
            MezError::invalid_state(format!(
                "spawned shell completion marker was invalid: {}",
                error.message()
            ))
        })?;
        let mut result = local_execution_output_to_action_result(
            &turn,
            &action,
            LocalExecutionOutput::spawned_shell(shell_output),
            &marker,
        )
        .map_err(|error| {
            MezError::invalid_state(format!(
                "spawned shell result projection failed: {}",
                error.message()
            ))
        })?;
        self.attach_effective_sandbox_to_shell_result(
            &turn,
            &action,
            None,
            execution.action_results[result_index]
                .permission_evaluation
                .as_deref(),
            &mut result,
        );
        execution.action_results[result_index] = result.clone();
        let mut settled_results = vec![result.clone()];
        if matches!(exit_code, Some(code) if code != 0)
            && matches!(action.payload, AgentActionPayload::ShellCommand { .. })
        {
            let batch = execution.response.action_batch.as_ref().ok_or_else(|| {
                MezError::invalid_state("native shell execution has no action batch")
            })?;
            let skipped_content = vec![format!(
                "shell command not run because `{}` exited with status {}",
                action.id,
                exit_code.unwrap_or(1)
            )];
            for pending in &mut execution.action_results {
                if pending.status != ActionStatus::Running || pending.action_id == action.id {
                    continue;
                }
                let Some(skipped_action) = batch
                    .actions
                    .iter()
                    .find(|candidate| candidate.id == pending.action_id)
                else {
                    continue;
                };
                if self.agent_action_has_native_owner(&turn.turn_id, &pending.action_id) {
                    continue;
                }
                if matches!(
                    skipped_action.payload,
                    AgentActionPayload::ApplyPatch { .. }
                ) {
                    *pending = ActionResult::succeeded(
                        &turn,
                        skipped_action,
                        skipped_content.clone(),
                        Some(
                            serde_json::json!({
                                "execution_target":"native_runtime", "sent_to_pane":false,
                                "dispatch_state":"skipped", "source":"runtime",
                                "boundary_state":"skipped-after-nonzero-shell-exit", "skipped":true,
                                "previous_action_id":action.id, "previous_exit_code":exit_code,
                            })
                            .to_string(),
                        ),
                    );
                    settled_results.push(pending.clone());
                    continue;
                }
                let Some(skipped_plan) = local_action_plan(skipped_action)? else {
                    continue;
                };
                *pending = ActionResult::succeeded(
                    &turn,
                    skipped_action,
                    skipped_content.clone(),
                    Some(mez_agent::shell_action_structured_content_json(
                        skipped_action,
                        &skipped_plan,
                        Some("spawned_shell"),
                        false,
                        serde_json::Value::Null,
                        &[],
                        serde_json::json!({
                            "source": "runtime",
                            "boundary_state": "skipped-after-nonzero-shell-exit",
                            "skipped": true,
                            "previous_action_id": action.id,
                            "previous_exit_code": exit_code
                        }),
                    )),
                );
                settled_results.push(pending.clone());
            }
        }
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );

        self.retain_native_canonical_context(key, &turn, &mut execution, &settled_results)?;
        let hook_payload =
            runtime_post_shell_hook_payload(&turn, &action, &result, exit_code.unwrap_or(0));
        if self.native_completion_has_staged_budget_claim(key)? {
            // The original shell grant does not authorize new subprocess or
            // pane work. Skipping unclaimed observers is not hook acceptance.
            let diagnostic = self.diagnose_unclaimed_staged_completed_hooks(
                HookEvent::PostShellCommand,
                &hook_payload,
            );
            self.note_native_publication_error(key, diagnostic);
        } else {
            self.native_completion_phase(key, NativeCompletionPhase::HooksEntered)?;
            if let Some((plan, error)) = self
                .run_configured_completed_hooks_with_audit_disposition(
                    HookEvent::PostShellCommand,
                    &hook_payload,
                )?
            {
                let source = self
                    .capture_provider_failure_source(&turn.turn_id)
                    .ok_or_else(|| {
                        MezError::invalid_state("native hook refusal lost its original turn")
                    })?;
                self.retain_native_hook_start_refusal(key, plan, &error)?;
                self.retain_provider_failure_refusal(
                    source,
                    &error,
                    MezError::forbidden(
                        "native shell post-hook start not audited; hook not launched",
                    ),
                );
                // No continuation offer or success transition. The original
                // receipt still owns the required failure and shell result.
                return Ok(false);
            }
            self.native_completion_phase(key, NativeCompletionPhase::HooksAccepted)?;
        }
        let shell_view = self.agent_shell_view_enabled(&turn.pane_id);
        if shell_view && !combined_output.trim().is_empty() {
            let publication = self.queue_ordered_provider_result_source(
                &turn.pane_id,
                &execution,
                &action,
                &result,
                (&combined_output, Some(&outcome.marker), shell_view),
            );
            if let Err(error) = publication {
                if !self.native_result_publication_is_owned(
                    key,
                    &action,
                    &result,
                    &combined_output,
                    shell_view,
                ) {
                    return Err(error);
                }
                self.note_native_publication_error(key, Err(error));
            }
        }
        let paint = (|| -> Result<()> {
            self.append_native_completion_launch_trace(&turn.turn_id, &launch_trace)?;
            if matches!(action.payload, AgentActionPayload::ShellCommand { .. }) {
                let lines = latest_agent_shell_transaction_output_lines(
                    &combined_output,
                    self.terminal_shell_output_preview_lines(),
                );
                if !lines.is_empty() {
                    let starts_at_entry = !output_truncated
                        && combined_output
                            .lines()
                            .filter(|line| !line.trim().is_empty())
                            .count()
                            <= self.terminal_shell_output_preview_lines();
                    self.update_agent_shell_output_preview_with_boundary(
                        &turn.pane_id,
                        preview_owner.clone(),
                        u64::MAX,
                        &lines,
                        starts_at_entry,
                    )?;
                }
                self.settle_agent_shell_output_preview(&turn.pane_id, &preview_owner);
                let retirement =
                    self.retire_action_presentation_progress_for_action(&turn.turn_id, &action.id);
                for (_, error) in retirement.errors {
                    self.note_native_publication_error(key, Err(error));
                }
            }
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                &turn.turn_id,
                &format!(
                    "action {} completed spawned_shell exit_code={:?} marker={}",
                    action.id, exit_code, outcome.marker
                ),
            )?;
            self.append_agent_trace_maap_action_results(
                &turn.pane_id,
                &turn.turn_id,
                "spawned_shell_action_result",
                &settled_results,
            )?;
            Ok(())
        })();
        self.note_native_publication_error(key, paint);
        self.settle_native_shell_execution(key, &turn, execution, settled_results)?;
        Ok(true)
    }

    /// Adopts actual native terminal output and context before fallible paint or
    /// hooks. Only group liveness is normalized; the action's Failed stays exact.
    fn retain_native_canonical_context(
        &mut self,
        key: &NativeCompletionKey,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
        settled_results: &[ActionResult],
    ) -> Result<()> {
        // Normalize only group liveness; the native action's actual Failed
        // result remains unchanged while an admitted external sibling runs.
        if execution.terminal_state == AgentTurnState::Failed
            && self.execution_has_running_external_sibling(&turn.turn_id, execution)
        {
            execution.terminal_state = AgentTurnState::Running;
        }
        // The native worker already performed this action. Preserve its exact
        // result/context before an external sibling's failed required gate can
        // stop group continuation; never discard or rerun this native effect.
        self.agent_turn_executions_mut()
            .insert(turn.turn_id.clone(), execution.clone());
        self.native_completion_phase(key, NativeCompletionPhase::CanonicalRetained)?;
        self.commit_settled_action_results_context(&turn.turn_id, settled_results)?;
        self.native_completion_phase(key, NativeCompletionPhase::ContextCommitted)?;
        self.ensure_completion_required_gates_ready(&turn.turn_id)?;
        Ok(())
    }

    /// Projects retained launch diagnostics without native execution.
    fn append_native_completion_launch_trace(&mut self, turn_id: &str, text: &str) -> Result<()> {
        let pane_id = self
            .agent_turn_ledger()
            .turn(turn_id)
            .map(|turn| turn.pane_id.clone())
            .ok_or_else(|| MezError::invalid_state("native launch evidence lost its turn"))?;
        self.append_agent_trace_turn_event(&pane_id, turn_id, text)
    }

    /// Publishes actual adoption before transferring further execution authority.
    /// An installed action prefix may hand off an admitted sibling while later
    /// output remains held; only whole-group acknowledgement permits the existing
    /// provider/terminal continuation path. Required gates precede either handoff.
    fn settle_native_shell_execution(
        &mut self,
        key: &NativeCompletionKey,
        turn: &AgentTurnRecord,
        execution: AgentTurnExecution,
        _settled_results: Vec<ActionResult>,
    ) -> Result<()> {
        self.ensure_completion_required_gates_ready(&turn.turn_id)?;
        self.record_runtime_agent_patch_results_for_turn(turn, &execution);
        let progress = self.publish_retained_native_completion(key)?;
        self.finish_native_completion_publication(key, progress)?;
        Ok(())
    }

    /// Continues from current canonical state only after every group receipt
    /// transfers publication; never re-enters native projection or its hooks.
    pub(super) fn continue_native_completion(&mut self, key: &NativeCompletionKey) -> Result<()> {
        if !self.completion_group_publication_ready(&key.0) {
            return Ok(());
        }
        let turn = self
            .agent_turn_ledger()
            .turn(&key.0)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("native continuation turn is unavailable"))?;
        let mut execution = self
            .agent_turn_executions()
            .get(&key.0)
            .cloned()
            .ok_or_else(|| {
                MezError::invalid_state("native continuation execution is unavailable")
            })?;
        let settled_results = execution
            .action_results
            .iter()
            .filter(|result| result.is_terminal())
            .cloned()
            .collect::<Vec<_>>();
        if self.agent_turn_is_human_paused(&turn.turn_id) {
            self.retain_human_paused_execution(&turn, execution, &settled_results)?;
            return Ok(());
        }
        if matches!(
            execution.terminal_state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) {
            let failure_feedback_queued = if execution.terminal_state == AgentTurnState::Failed {
                self.append_runtime_agent_execution_failure_audit(&turn, &execution)?;
                match self.settle_agent_failure_feedback_for_correction(
                    &turn,
                    &mut execution,
                    "spawned_shell_failed_action",
                )? {
                    super::CompletionSettlementDisposition::Queued => true,
                    super::CompletionSettlementDisposition::Declined => false,
                    super::CompletionSettlementDisposition::Retained => return Ok(()),
                }
            } else {
                false
            };
            if failure_feedback_queued {
                self.agent_turn_executions_mut().remove(&turn.turn_id);
                return Ok(());
            }
            self.complete_running_agent_turn_and_start_ready(
                &turn,
                execution.terminal_state,
                "spawned_shell_settled",
            )?;
            return Ok(());
        }

        self.agent_turn_executions_mut()
            .insert(turn.turn_id.clone(), execution.clone());
        if self.park_joined_coordination_after_settlement(&turn.turn_id)? {
            return Ok(());
        }
        if self.completion_provider_continuation_ready(&turn.turn_id) {
            if !self.resume_dependency_wait_if_ready(&turn.turn_id, "spawned_shell_result_ready")? {
                self.admit_completion_provider_continuation(&turn.turn_id)?;
                let trace = self.append_agent_trace_turn_event(
                    &turn.pane_id,
                    &turn.turn_id,
                    "provider_task queued reason=spawned_shell_result_ready",
                );
                self.note_native_publication_error(key, trace);
            }
        } else if self.execution_has_pending_shell_dispatch(&turn.turn_id, &execution) {
            let _ = self.dispatch_stored_running_shell_actions(&turn.turn_id)?;
        }
        Ok(())
    }

    /// Reports retained native shell or filesystem ownership, including queued
    /// work. It prevents competing dispatch/abandonment and proves no join.
    pub(crate) fn agent_action_has_native_owner(&self, turn_id: &str, action_id: &str) -> bool {
        let identity = (turn_id.to_string(), action_id.to_string());
        self.agent
            .native_filesystem_actions
            .owns_action(turn_id, action_id)
            || self
                .agent
                .pending_native_shell_dispatches
                .contains_key(&identity)
            || self
                .agent
                .claimed_native_shell_dispatches
                .contains_key(&identity)
    }

    /// Appends one transported read chunk to an active apply-patch batch.
    pub(crate) fn append_apply_patch_batch_transport(
        &mut self,
        state_key: &str,
        transport_chunk: &[u8],
    ) {
        if let Some(state) = self.agent.apply_patch_batch_states.get_mut(state_key) {
            state
                .current_read_transport
                .extend_from_slice(transport_chunk);
        }
    }

    /// Builds the state key for one batched shell-backed `apply_patch` action.
    pub(crate) fn apply_patch_batch_state_key(turn_id: &str, action_id: &str) -> String {
        format!("{turn_id}/{action_id}")
    }

    /// Replaces the initial shell-backed `apply_patch` read plan with the next
    /// one-path batch read plan.
    fn prepare_apply_patch_batched_read_plan(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        plan: &mut mez_agent::LocalActionPlan,
        path_boundary: &ApplyPatchPathBoundary,
    ) -> Result<()> {
        let AgentActionPayload::ApplyPatch { patch, .. } = &action.payload else {
            return Ok(());
        };
        let key = Self::apply_patch_batch_state_key(&turn.turn_id, &action.id);
        if !self.agent.apply_patch_batch_states.contains_key(&key) {
            self.agent.apply_patch_batch_states.insert(
                key.clone(),
                RuntimeApplyPatchBatchState {
                    path_boundary: path_boundary.clone(),
                    budget_origin: None,
                    remaining_paths: apply_patch_touched_paths(patch)?,
                    current_path: None,
                    current_path_read_retries: 0,
                    current_read_transport: Vec::new(),
                    read_outputs: Vec::new(),
                },
            );
        }
        if let Some(state) = self.agent.apply_patch_batch_states.get_mut(&key)
            && !state.remaining_paths.is_empty()
        {
            let path = state.remaining_paths.remove(0);
            let mut paths = BTreeSet::new();
            paths.insert(path.clone());
            state.current_path = Some(path);
            state.current_path_read_retries = 0;
            *plan = apply_patch_read_plan_for_paths_with_boundary(&paths, path_boundary);
        }
        Ok(())
    }

    /// Queues one generated apply-patch phase for ordinary shell dispatch.
    ///
    /// Generated read retries and write plans must re-enter the same hook and
    /// authorization path as provider-authored shell actions. The retained
    /// plan prevents the dispatcher from rebuilding the initial read phase.
    fn dispatch_generated_apply_patch_phase(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        plan: mez_agent::LocalActionPlan,
        path_boundary: ApplyPatchPathBoundary,
        budget_origin: Option<Box<crate::runtime::service_state::RuntimeBudgetPanePatchOrigin>>,
    ) -> Result<()> {
        let staged = budget_origin.is_some();
        self.agent.pending_apply_patch_phases.insert(
            Self::apply_patch_batch_state_key(&turn.turn_id, &action.id),
            RuntimePendingApplyPatchPhase {
                plan,
                path_boundary,
                budget_origin,
            },
        );
        self.set_pane_readiness(&turn.pane_id, PaneReadinessState::Ready);
        if staged {
            // Settlement owns the next plan, not the permission to send it.
            return Ok(());
        }
        let _ = self.dispatch_stored_running_shell_actions(&turn.turn_id)?;
        Ok(())
    }

    /// Preserve the exact read/write plan when the pane is not ready. The
    /// next readiness callback must not select another path or rebuild a read.
    #[cfg(test)]
    pub(crate) fn pane_patch_has_live_plan_for_tests(
        &self,
        turn_id: &str,
        action_id: &str,
    ) -> bool {
        let key = Self::apply_patch_batch_state_key(turn_id, action_id);
        self.agent.pending_apply_patch_phases.contains_key(&key)
            || self.agent.apply_patch_batch_states.contains_key(&key)
    }

    /// Inspects the exact unissued phase without exposing mutable patch custody.
    pub(in crate::runtime) fn pending_pane_patch_phase(
        &self,
        turn_id: &str,
        action_id: &str,
    ) -> Option<&RuntimePendingApplyPatchPhase> {
        self.agent
            .pending_apply_patch_phases
            .get(&Self::apply_patch_batch_state_key(turn_id, action_id))
    }

    /// Advances patch-phase custody only after the input was enqueued. A
    /// refused transfer must leave the original prepared phase untouched.
    pub(super) fn adopt_issued_budget_pane_patch_phase(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        boundary: ApplyPatchPathBoundary,
        origin: Box<crate::runtime::service_state::RuntimeBudgetPanePatchOrigin>,
        initial_target: Option<String>,
    ) {
        let key = Self::apply_patch_batch_state_key(&turn.turn_id, &action.id);
        if let Some(path) = initial_target {
            self.agent.apply_patch_batch_states.insert(
                key,
                RuntimeApplyPatchBatchState {
                    path_boundary: boundary,
                    budget_origin: Some(origin),
                    remaining_paths: Vec::new(),
                    current_path: Some(path),
                    current_path_read_retries: 0,
                    current_read_transport: Vec::new(),
                    read_outputs: Vec::new(),
                },
            );
        } else {
            self.agent.pending_apply_patch_phases.remove(&key);
        }
    }

    /// Retains the exact generated phase until the pane is ready.
    fn defer_apply_patch_for_pane_readiness(
        &mut self,
        is_apply_patch: bool,
        key: String,
        plan: mez_agent::LocalActionPlan,
        path_boundary: ApplyPatchPathBoundary,
    ) {
        if is_apply_patch {
            self.agent.pending_apply_patch_phases.insert(
                key,
                RuntimePendingApplyPatchPhase {
                    plan,
                    path_boundary,
                    budget_origin: None,
                },
            );
        }
    }

    /// Runs the execution has pending shell dispatch operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn execution_has_pending_shell_dispatch(
        &self,
        turn_id: &str,
        execution: &AgentTurnExecution,
    ) -> bool {
        self.next_pending_shell_dispatch(turn_id, execution)
            .is_some()
    }

    /// Recovery must not reoffer work solely because a pane action is retained.
    /// Check the first pending slot: a later native patch cannot overtake it.
    pub(crate) fn execution_has_retryable_shell_dispatch(
        &self,
        turn_id: &str,
        execution: &AgentTurnExecution,
    ) -> bool {
        let Some(action) = self.next_pending_shell_dispatch(turn_id, execution) else {
            return false;
        };
        !self.runtime_budget_assembly_enabled()
            || self.agent_turn_ledger().turn(turn_id).is_some_and(|turn| {
                self.effective_agent_shell_mode_for_pane(&turn.pane_id)
                    == crate::runtime::config::ShellMode::Native
                    || self.native_filesystem_action_requires_adapter(turn_id, &action.id)
            })
    }

    /// Selects only the first unsettled slot. A generated readiness probe is
    /// independent of the shell payload, but may not overtake its siblings.
    pub(in crate::runtime::agent) fn budget_pane_readiness_slot(
        &self,
        turn: &AgentTurnRecord,
    ) -> Option<(&AgentTurnExecution, &AgentAction, &ActionResult)> {
        matches!(
            self.pane_readiness_state(&turn.pane_id),
            PaneReadinessState::Unknown | PaneReadinessState::PromptCandidate
        )
        .then(|| self.budget_pane_shell_slot(turn))?
        .filter(|(_, action, _)| matches!(action.payload, AgentActionPayload::ShellCommand { .. }))
    }

    /// Common original-slot fence; selecting it grants neither probe input
    /// nor action dispatch. Each phase checks its own pane prerequisites.
    pub(in crate::runtime::agent) fn budget_pane_shell_slot(
        &self,
        turn: &AgentTurnRecord,
    ) -> Option<(&AgentTurnExecution, &AgentAction, &ActionResult)> {
        use crate::runtime::config::ShellMode;
        use crate::runtime::processes::RuntimePaneEnvironmentAuthority;
        let turn_id = &turn.turn_id;
        let pane = &turn.pane_id;
        let current = self.agent_turn_ledger().turn(turn_id)?;
        if self.require_live().is_err()
            || self.ensure_completion_admission_open().is_err()
            || !self.persistence_budget_subject_is_current(turn)
            || current.started_at_unix_seconds != turn.started_at_unix_seconds
            || current.deadline_at_unix_millis != turn.deadline_at_unix_millis
            || mez_agent::agent_shell_timeout_ms(
                current.started_at_unix_seconds,
                current.deadline_at_unix_millis,
                crate::runtime::current_unix_millis(),
                None,
            )
            .is_none()
            || self.agent_provider_task_is_owned(turn_id)
            || self.agent_is_compacting(pane)
            || self.subagent_descendant_is_fenced(&turn.agent_id)
            || !self.completion_settlement_binding_current(turn_id)
            || self.effective_agent_shell_mode_for_pane(pane) != ShellMode::Pane
            || self.adapter_owned_pane_process_instance(pane).is_none()
            || self.pane_environment_authority(pane) != RuntimePaneEnvironmentAuthority::Certified
            || self.pane_has_uncertified_foreign_shell_boundary(pane)
            || self.pane_has_running_shell_transaction(pane)
        {
            return None;
        }
        let execution = self.agent_turn_executions().get(turn_id)?;
        let slot = execution
            .action_results
            .iter()
            .find(|result| !result.is_terminal())?;
        let action = self.next_pending_shell_dispatch(turn_id, execution)?;
        let capability = match action.payload {
            AgentActionPayload::ShellCommand { .. } => mez_agent::AllowedAction::ShellCommand,
            AgentActionPayload::ApplyPatch { .. }
                if !self.native_filesystem_action_requires_adapter(turn_id, &action.id) =>
            {
                mez_agent::AllowedAction::ApplyPatch
            }
            _ => return None,
        };
        if action.id != slot.action_id
            || current.initial_capability.is_some_and(|current| {
                !mez_agent::AllowedActionSet::for_capability(current).contains(capability)
            })
            || !self.budget_pane_readiness_slot_is_authorized(turn, action, slot)
            || self
                .ensure_completion_settlement_source_current(turn, execution)
                .is_err()
        {
            return None;
        }
        Some((execution, action, slot))
    }

    #[cfg(test)]
    pub(crate) fn has_budget_pane_shell_slot_for_tests(&self, turn: &AgentTurnRecord) -> bool {
        self.budget_pane_shell_slot(turn).is_some()
    }

    /// Select only a missing request under explicit configured authority and
    /// current unconditional authorization. Implicit project trust and
    /// prompt resumption need their own fresh, exact authority evidence.
    pub(in crate::runtime::agent) fn budget_pane_resolution_request(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        slot: &ActionResult,
    ) -> Option<mez_agent::shell::PanePathResolutionRequest> {
        if matches!(action.payload, AgentActionPayload::ApplyPatch { .. }) {
            if self
                .pending_pane_patch_phase(&turn.turn_id, &action.id)
                .is_some()
            {
                return None;
            }
            let request = self.budget_pane_patch_request(turn, action, slot)?;
            return self
                .path_scopes_for_pane_request(&turn.pane_id, &request)
                .ok()?
                .is_none()
                .then_some(request);
        }
        let evaluation = self.budget_pane_scoped_shell_evaluation(turn, action, slot)?;
        self.next_bubblewrap_path_resolution_request(turn, &evaluation)
            .ok()
            .flatten()
    }

    /// Qualifies the semantic action before an independently claimed resolver
    /// may inspect its one relative target. Catalog-owned grants do not count.
    pub(super) fn budget_pane_patch_request(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        slot: &ActionResult,
    ) -> Option<mez_agent::shell::PanePathResolutionRequest> {
        let AgentActionPayload::ApplyPatch { patch, strip: None } = &action.payload else {
            return None;
        };
        let pane = &turn.pane_id;
        let bypass = (turn.turn_id.clone(), action.id.clone());
        if !matches!(
            self.sandbox_config_for_pane(pane),
            SandboxConfig::PolicyOnly
        ) || !self.pane_has_sandbox_override(pane)
            || self.pane_readiness_state(pane) != PaneReadinessState::Ready
            || self.agent_planning_enabled(pane)
            || self.subagent_scope_declaration_for_turn(turn).is_some()
            || self.subagent_lineage(&turn.agent_id).is_some()
            || self.agent.active_sandbox_bypasses.contains(&bypass)
            || self.agent.sandbox_bypass_after_approval.contains(&bypass)
            || self.has_enabled_pre_shell_hook()
        {
            return None;
        }
        self.budget_pane_patch_evaluation(turn, slot, None)?;
        let key = Self::apply_patch_batch_state_key(&turn.turn_id, &action.id);
        // Follow-ups never resolve again under a later context. An incomplete
        // legacy phase cannot be mistaken for an unissued first read.
        if self
            .agent
            .pending_apply_patch_phases
            .get(&key)
            .is_some_and(|phase| phase.budget_origin.is_none())
            || (self.agent.apply_patch_batch_states.contains_key(&key)
                && !self.agent.pending_apply_patch_phases.contains_key(&key))
        {
            return None;
        }
        let paths = apply_patch_touched_paths(patch).ok()?;
        if paths.len() != 1 || std::path::Path::new(&paths[0]).is_absolute() {
            return None;
        }
        mez_agent::shell::PanePathResolutionRequest::new(Vec::new(), Vec::new(), paths).ok()
    }

    /// A staged patch must be allowed without either prompt promotion or a
    /// stored approval. An independent current session denial still vetoes it.
    pub(super) fn budget_pane_patch_evaluation(
        &self,
        turn: &AgentTurnRecord,
        slot: &ActionResult,
        scopes: Option<&mez_agent::permissions::PathScopes>,
    ) -> Option<mez_agent::permissions::PermissionEvaluation> {
        use mez_agent::permissions::{ApprovalPolicy, RuleDecision};
        let policy = self.permission_policy_for_turn(turn);
        if policy.approval_bypass()
            || slot.permission_evaluation.as_deref()?.decision != RuleDecision::Allow
        {
            return None;
        }
        let policy = policy.with_approval_policy(ApprovalPolicy::Ask);
        let identity = self.shell_execution_identity_for_pane(&turn.pane_id).ok()?;
        let dialect = identity.classification().as_str();
        let evaluate =
            |approvals| {
                policy
            .evaluate_shell_command_structured_with_approvals_scoped_for_shell_classification(
                "apply_patch", approvals, scopes, dialect,
            )
            };
        let empty_approvals = Default::default();
        if evaluate(&empty_approvals).decision != RuleDecision::Allow {
            return None;
        }
        let live = evaluate(self.session_approvals());
        (live.decision == RuleDecision::Allow).then_some(live)
    }

    /// A capability grant needs positive evidence for the complete live scope,
    /// not merely the absence of another resolver request.
    pub(in crate::runtime::agent) fn budget_pane_capability_scopes(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        slot: &ActionResult,
    ) -> Option<mez_agent::permissions::PathScopes> {
        let evaluation = self.budget_pane_scoped_shell_evaluation(turn, action, slot)?;
        self.complete_bubblewrap_path_scopes_for_turn(turn, &evaluation)
            .ok()
    }

    /// Recheck the scoped, hook-free lane without issuing any prerequisite.
    /// A denied or unavailable evaluation is not proof of resolved paths.
    pub(in crate::runtime::agent) fn budget_pane_scoped_shell_evaluation(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        slot: &ActionResult,
    ) -> Option<mez_agent::permissions::PermissionEvaluation> {
        let pane = &turn.pane_id;
        let sandbox = self.sandbox_config_for_pane(pane);
        let policy = self.permission_policy_for_turn(turn);
        if !matches!(sandbox, crate::runtime::SandboxConfig::Bubblewrap(_))
            || !self
                .configured_permissions()
                .resources
                .has_user_path_scope_declarations()
            || !crate::runtime::config::sandbox_applies_to_policy(&sandbox, &policy)
        {
            return None;
        }
        self.budget_pane_workload_shell_evaluation(turn, action, slot, None)
    }

    /// Revalidate the exact command under current pane and delegated policy.
    /// A retained human decision can satisfy only this exact PolicyOnly prompt.
    /// This does not consume approvals, run hooks, or authorize a fallback.
    pub(super) fn budget_pane_workload_shell_evaluation(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        slot: &ActionResult,
        policy_only_scopes: Option<&mez_agent::permissions::PathScopes>,
    ) -> Option<mez_agent::permissions::PermissionEvaluation> {
        use mez_agent::permissions::RuleDecision;
        let pane = &turn.pane_id;
        let bypass = (turn.turn_id.clone(), action.id.clone());
        if self.pane_readiness_state(pane) != PaneReadinessState::Ready
            || self.agent.sandbox_bypass_after_approval.contains(&bypass)
            || self.agent.active_sandbox_bypasses.contains(&bypass)
        {
            return None;
        }
        let policy = self.permission_policy_for_turn(turn);
        if policy_only_scopes.is_some() && policy.approval_bypass() {
            return None;
        }
        let retained = slot.permission_evaluation.as_deref()?;
        let approved = retained.decision == RuleDecision::Prompt
            && policy_only_scopes.is_some_and(|scopes| {
                self.current_budget_pane_approval(turn, action, slot, scopes)
                    .is_some()
            });
        if retained.decision != RuleDecision::Allow && !approved {
            return None;
        }
        let AgentActionPayload::ShellCommand { command, .. } = &action.payload else {
            return None;
        };
        if self
            .has_unqualified_pre_shell_hooks(&runtime_pre_shell_hook_payload(turn, action, command))
        {
            return None;
        }
        let identity = self.shell_execution_identity_for_pane(pane).ok()?;
        let classification = identity.classification().as_str();
        let scope = self.subagent_scope_declaration_for_turn(turn);
        let filter_paths = crate::runtime::config::sandbox_applies_to_policy(
            &self.sandbox_config_for_pane(pane),
            &policy,
        );
        if let Some(scope) = &scope
            && !matches!(mez_agent::SubagentScopeEnforcement::shell_command_violation_for_shell_classification(
                mez_agent::subagent_scope_enforcement(filter_paths),
                scope,
                command,
                classification,
            ), Ok(None))
        {
            return None;
        }
        let scopes = (filter_paths && scope.is_none())
            .then(|| self.path_scopes_for_pane(pane))
            .flatten();
        if policy_only_scopes.is_some()
            && (scope.is_some()
                || policy
                    .clone()
                    .with_approval_policy(mez_agent::permissions::ApprovalPolicy::Ask)
                    .evaluate_shell_command_structured_with_approvals_scoped_for_shell_classification(
                        command,
                        &Default::default(),
                        scopes.as_ref(),
                        classification,
                    )
                    .decision
                    != if approved { RuleDecision::Prompt } else { RuleDecision::Allow })
        {
            return None;
        }
        // The baseline above cannot promote prompts; the live evaluation
        // still honors independent session denials.
        let current = policy
            .evaluate_shell_command_structured_with_approvals_scoped_for_shell_classification(
                command,
                self.session_approvals(),
                scopes.as_ref(),
                classification,
            );
        (current.decision == RuleDecision::Allow
            || (approved && current.decision == RuleDecision::Prompt))
            .then_some(current)
    }

    /// A Running slot is necessary but not an approval receipt. For Prompt,
    /// the runtime's resumption result names the particular decided request;
    /// model-authored text and other approval records cannot authorize it.
    fn budget_pane_readiness_slot_is_authorized(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        slot: &ActionResult,
    ) -> bool {
        use mez_agent::permissions::{ApprovalDecision, BlockedApprovalState, RuleDecision};
        match slot
            .permission_evaluation
            .as_ref()
            .map(|evaluation| evaluation.decision)
        {
            Some(RuleDecision::Allow) => true,
            Some(RuleDecision::Prompt) => {
                let Some(result) = slot
                    .structured_content_json
                    .as_deref()
                    .and_then(|source| serde_json::from_str::<serde_json::Value>(source).ok())
                else {
                    return false;
                };
                let approved = &result["approval"];
                let AgentActionPayload::ShellCommand { command, .. } = &action.payload else {
                    return false;
                };
                approved["state"].as_str() == Some("approved")
                    && approved["action_id"].as_str() == Some(&action.id)
                    && approved["command"].as_str() == Some(command.as_str())
                    && approved["approval_id"]
                        .as_str()
                        .and_then(|id| self.blocked_approvals().get(id))
                        .is_some_and(|receipt| {
                            receipt.pane_id == turn.pane_id
                                && receipt.requesting_agent_id == turn.agent_id
                                && receipt.action_kind == action.action_type()
                                && receipt.state == BlockedApprovalState::Approved
                                && receipt.decision == Some(ApprovalDecision::Approve)
                        })
            }
            _ => false,
        }
    }

    fn next_pending_shell_dispatch<'a>(
        &self,
        turn_id: &str,
        execution: &'a AgentTurnExecution,
    ) -> Option<&'a AgentAction> {
        if self.agent.sandbox_failure_assessments.contains_key(turn_id)
            || self.agent_provider_failure_is_refused(turn_id)
        {
            return None;
        }
        if execution.terminal_state != AgentTurnState::Running {
            return None;
        }
        let batch = execution.response.action_batch.as_ref()?;
        execution.action_results.iter().find_map(|result| {
            if result.status != ActionStatus::Running {
                return None;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == result.action_id)?;
            (matches!(
                action.payload,
                AgentActionPayload::ApplyPatch { .. } | AgentActionPayload::ShellCommand { .. }
            ) && !self.agent_action_has_pending_pre_shell_hook(turn_id, &result.action_id)
                && !self.agent_action_has_running_shell_transaction(turn_id, &result.action_id)
                && !self.agent_action_has_native_owner(turn_id, &result.action_id))
            .then_some(action)
        })
    }

    /// Runs the agent action has pending pre shell hook operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn agent_action_has_pending_pre_shell_hook(
        &self,
        turn_id: &str,
        action_id: &str,
    ) -> bool {
        self.integration
            .focused_shell_hook_transactions()
            .values()
            .any(|pending| {
                pending.continuation.as_ref().is_some_and(|continuation| {
                    continuation.turn_id == turn_id && continuation.action_id == action_id
                })
            })
            || self
                .integration
                .pending_program_hook_continuations()
                .iter()
                .any(|continuation| {
                    continuation.turn_id == turn_id && continuation.action_id == action_id
                })
    }

    /// Runs the turn has running readiness probe operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn turn_has_running_readiness_probe(&self, turn_id: &str) -> bool {
        self.turn_has_running_shell_transaction_kind(
            turn_id,
            &RunningShellTransactionKind::ReadinessProbe,
        )
    }

    /// Returns a local result when a shell-backed mutation has already
    /// succeeded with the exact same generated command in the current turn.
    ///
    /// This intentionally does not cap the number of shell dispatches in a
    /// turn. Failed shell commands are model-visible results, and large but
    /// finite inspection batches should be allowed to run.
    fn shell_dispatch_loop_guard_failure(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        command: &str,
    ) -> Result<Option<ActionResult>> {
        let history = self
            .agent
            .agent_turn_shell_dispatch_history
            .get(&turn.turn_id)
            .cloned()
            .unwrap_or_default();
        let dispatched_count = history.dispatched_count();
        let successful_duplicate_count = history.exact_success_count(command);
        let is_file_mutation = runtime_agent_action_rejects_duplicate_success(action)
            && apply_patch_transaction_phase(command) == Some(ApplyPatchTransactionPhase::Write);
        if is_file_mutation && successful_duplicate_count > 0 {
            let context_command = runtime_agent_context_command(action, command);
            return Ok(Some(ActionResult::succeeded(
                turn,
                action,
                vec![
                    "duplicate file mutation skipped because the same mutation already succeeded"
                        .to_string(),
                ],
                Some(format!(
                    r#"{{"guard":"shell_dispatch_loop","reason":"repeated_successful_file_mutation","command":"{}","dispatch_count":{},"successful_duplicate_count":{}}}"#,
                    json_escape(&context_command),
                    dispatched_count,
                    successful_duplicate_count
                )),
            )));
        }
        Ok(None)
    }

    /// Runs the record shell dispatch history operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn record_shell_dispatch_history(&mut self, turn_id: &str, command: &str) {
        self.agent
            .agent_turn_shell_dispatch_history
            .entry(turn_id.to_string())
            .or_default()
            .record(command.to_string());
    }

    /// Records a shell command that exited successfully for loop detection and
    /// mutation/validation phase tracking.
    pub(crate) fn record_shell_dispatch_success(&mut self, turn_id: &str, command: &str) {
        self.agent
            .agent_turn_shell_dispatch_history
            .entry(turn_id.to_string())
            .or_default()
            .record_success(command.to_string());
    }

    /// Stops sustained semantically equivalent search-only sequences before
    /// they consume the complete turn interaction budget.
    pub(super) fn network_action_loop_guard_failure(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        request: &str,
    ) -> Result<Option<ActionResult>> {
        let history = self
            .agent
            .agent_turn_network_action_history
            .get(&turn.turn_id)
            .cloned()
            .unwrap_or_default();
        let (reason, diagnostics, message) = match &action.payload {
            AgentActionPayload::WebSearch { query, domains, .. } => {
                let equivalent_searches = history.equivalent_search_streak(query, domains);
                if equivalent_searches < ALLOWED_EQUIVALENT_WEB_SEARCHES {
                    return Ok(None);
                }
                (
                    "equivalent_search_no_progress",
                    format!(r#""equivalent_searches":{equivalent_searches}"#),
                    "repeated equivalent web searches made no concrete progress; process existing results, fetch a selected URL, materially change source or scope, proceed with available evidence, or report a concrete blocker",
                )
            }
            AgentActionPayload::FetchUrl { .. } => {
                let repeated_fetches = history.equivalent_fetch_url_streak(request);
                if repeated_fetches < ALLOWED_IDENTICAL_FETCHES {
                    return Ok(None);
                }
                (
                    "identical_fetch_no_progress",
                    format!(r#""repeated_fetches":{repeated_fetches}"#),
                    "the same URL was fetched repeatedly without progress; use the retrieved content, change the URL or approach, continue with available evidence, or report a concrete blocker",
                )
            }
            _ => return Ok(None),
        };
        let mut result = ActionResult::failed(
            turn,
            action,
            ActionStatus::Failed,
            "network_action_no_progress",
            message,
        )
        .map_err(|error| MezError::invalid_state(error.to_string()))?;
        result.structured_content_json = Some(format!(
            r#"{{"guard":"network_action_loop","reason":"{reason}","request":"{}",{diagnostics},"guidance":"{}"}}"#,
            json_escape(request),
            json_escape(message)
        ));
        Ok(Some(result))
    }

    /// Adds one model-facing strategy-change instruction to the last allowed
    /// successful search before the next equivalent lookup is rejected.
    pub(super) fn append_network_action_progress_guidance(
        &self,
        turn_id: &str,
        action: &AgentAction,
        result: &mut ActionResult,
    ) {
        if result.status != ActionStatus::Succeeded {
            return;
        }
        let AgentActionPayload::WebSearch { query, domains, .. } = &action.payload else {
            return;
        };
        let equivalent_searches = self
            .agent
            .agent_turn_network_action_history
            .get(turn_id)
            .map(|history| history.equivalent_search_streak(query, domains))
            .unwrap_or(0);
        if equivalent_searches == ALLOWED_EQUIVALENT_WEB_SEARCHES {
            result
                .content
                .push(ActionContentBlock::text(NETWORK_SEARCH_PROGRESS_GUIDANCE));
        }
    }

    /// Records a runtime-owned network request for loop detection.
    pub(super) fn record_network_action_history(
        &mut self,
        turn_id: &str,
        action: &AgentAction,
        request: &str,
    ) {
        let history = self
            .agent
            .agent_turn_network_action_history
            .entry(turn_id.to_string())
            .or_default();
        match &action.payload {
            AgentActionPayload::WebSearch { query, domains, .. } => {
                history.record_web_search(request.to_string(), query, domains);
            }
            AgentActionPayload::FetchUrl { .. } => {
                history.record_fetch_url(request.to_string());
            }
            _ => {}
        }
    }

    /// Resets epoch-scoped network no-progress detection after another concrete
    /// task action. Identical-fetch streaks are epoch-independent and are not
    /// reset here; only a different URL or approach clears them.
    pub(super) fn mark_network_action_progress(&mut self, turn_id: &str) {
        if let Some(history) = self
            .agent
            .agent_turn_network_action_history
            .get_mut(turn_id)
        {
            history.mark_progress();
        }
    }

    /// Runs the dispatch stored running shell actions operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn dispatch_stored_running_shell_actions(
        &mut self,
        turn_id: &str,
    ) -> Result<Option<AgentTurnExecution>> {
        if self.agent_turn_is_human_paused(turn_id)
            || self.agent_provider_failure_is_refused(turn_id)
        {
            return Ok(None);
        }
        let Some(mut execution) = self.agent_turn_executions().get(turn_id).cloned() else {
            return Ok(None);
        };
        if !self.execution_has_pending_shell_dispatch(turn_id, &execution) {
            return Ok(None);
        }
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .cloned()
            .ok_or_else(|| MezError::new(crate::error::MezErrorKind::NotFound, "turn not found"))?;
        if self.subagent_descendant_is_fenced(&turn.agent_id) {
            let _ = self.interrupt_fenced_subagent_descendant_turns()?;
            return Ok(None);
        }
        let mut original_completion_source = None;
        if self.completion_owns_transcript_policy(turn_id) {
            self.ensure_completion_settlement_source_current(&turn, &execution)?;
            if !self.completion_settlement_binding_current(turn_id) {
                self.stage_completion_group_transcript(turn_id)?;
                return Ok(None);
            }
            original_completion_source = Some(execution.clone());
        }
        let trace = self.append_agent_trace_turn_event(
            &turn.pane_id,
            turn_id,
            "pending_shell_dispatch resume started",
        );
        if original_completion_source.is_some() {
            self.note_completion_optional_error(turn_id, trace);
        } else {
            trace?;
        }
        let mut dispatched = self.dispatch_running_shell_actions_to_panes(&turn, &mut execution)?;
        if self.agent_provider_failure_is_refused(turn_id) {
            return Ok(Some(execution));
        }
        // Budget-deferred pane patch steps retain their original phase. Do
        // not spin here on a phase that cannot obtain a pane transfer grant.
        let pane_transfer_deferred = self.runtime_budget_assembly_enabled()
            && self.effective_agent_shell_mode_for_pane(&turn.pane_id)
                != crate::runtime::config::ShellMode::Native;
        while !pane_transfer_deferred
            && (self.effective_agent_shell_mode_for_pane(&turn.pane_id)
                == crate::runtime::config::ShellMode::Native
                || self.pane_readiness_state(&turn.pane_id) == PaneReadinessState::Ready)
            && self
                .next_pending_shell_dispatch(turn_id, &execution)
                .is_some_and(|action| {
                    self.agent
                        .pending_apply_patch_phases
                        .contains_key(&Self::apply_patch_batch_state_key(turn_id, &action.id))
                })
        {
            let advanced = self.dispatch_running_shell_actions_to_panes(&turn, &mut execution)?;
            dispatched = dispatched.saturating_add(advanced);
            if self.agent_provider_failure_is_refused(turn_id) {
                return Ok(Some(execution));
            }
            if advanced == 0 {
                // Capacity/probe/hook waits are resumed by their owner, not
                // by immediately retrying an unchanged dispatch candidate.
                break;
            }
        }
        self.record_runtime_agent_patch_results_for_turn(&turn, &execution);
        if execution.terminal_state == AgentTurnState::Failed
            && let Some(expected) = &mut original_completion_source
        {
            self.adopt_completion_canonical_transition(&turn, expected, &execution)?;
            *expected = execution.clone();
        }
        // Routed workers own ephemeral presentation panes. A terminal dispatch
        // result settles the routed workflow and closes that pane below, so
        // action outcomes must be rendered while the worker still owns its
        // presentation target.
        let publication =
            self.present_agent_action_outcomes_to_terminal_buffer(&turn.pane_id, &execution);
        if original_completion_source.is_some()
            && execution.terminal_state == AgentTurnState::Failed
        {
            if let Err(error) = publication {
                self.hold_completion_settlement_publication(turn_id, error);
            }
        } else {
            publication?;
        }
        let mut terminal_state = execution.terminal_state;
        let mut transcript_entries = 0usize;
        if terminal_state == AgentTurnState::Blocked {
            self.apply_permission_request_hooks_for_execution(&turn, &mut execution)?;
            terminal_state = execution.terminal_state;
        }
        if matches!(
            terminal_state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) {
            let failure_feedback_queued = if terminal_state == AgentTurnState::Failed {
                if let Some(expected) = &original_completion_source {
                    self.adopt_completion_canonical_transition(&turn, expected, &execution)?;
                }
                self.append_runtime_agent_execution_failure_audit(&turn, &execution)?;
                match self.settle_agent_failure_feedback_for_correction(
                    &turn,
                    &mut execution,
                    "pending_shell_dispatch_failed_action",
                )? {
                    super::CompletionSettlementDisposition::Queued => true,
                    super::CompletionSettlementDisposition::Declined => false,
                    super::CompletionSettlementDisposition::Retained => return Ok(Some(execution)),
                }
            } else {
                false
            };
            if failure_feedback_queued {
                self.agent_turn_executions_mut().remove(turn_id);
                terminal_state = AgentTurnState::Running;
            } else {
                transcript_entries =
                    self.persist_runtime_agent_turn_execution_transcript(&turn, &execution)?;
                self.emit_subagent_task_result_for_execution(&turn, &execution)?;
                self.complete_running_agent_turn_and_start_ready(
                    &turn,
                    terminal_state,
                    "pending_shell_dispatch_settled",
                )?;
            }
        } else if terminal_state == AgentTurnState::Blocked {
            transcript_entries =
                self.persist_runtime_agent_turn_execution_transcript(&turn, &execution)?;
            self.queue_blocked_approvals_for_execution(&turn, &execution)?;
            self.agent_turn_executions_mut()
                .insert(turn_id.to_string(), execution.clone());
            let _ = self.agent.agent_scheduler.block_running(turn_id);
            self.agent.pending_agent_provider_tasks.remove(turn_id);
            self.agent_turn_ledger_mut()
                .finish_turn(turn_id, AgentTurnState::Blocked)?;
            self.reconcile_active_turn_sleep_inhibition();
            self.append_agent_trace_turn_transition(
                &turn,
                turn.state,
                AgentTurnState::Blocked,
                "sandbox_preparation_fallback_approval",
            )?;
            self.start_ready_agent_turns()?;
        } else {
            self.agent_turn_executions_mut()
                .insert(turn_id.to_string(), execution.clone());
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                turn_id,
                &format!(
                    "pending_shell_dispatch stored state={} dispatched={}",
                    runtime_agent_turn_state_name(terminal_state),
                    dispatched
                ),
            )?;
        }
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"{}","pending_shell_dispatch":true,"shell_actions_dispatched":{},"transcript_entries":{}}}"#,
                json_escape(&turn.pane_id),
                json_escape(turn_id),
                runtime_agent_turn_state_name(terminal_state),
                dispatched,
                transcript_entries
            ),
        )?;
        self.set_agent_prompt_display_lines_if_pane_present(
            &turn.pane_id,
            runtime_agent_execution_prompt_display_lines(
                turn_id,
                &execution.response.provider,
                &execution,
                dispatched,
                transcript_entries,
            ),
        )?;
        Ok(Some(execution))
    }

    /// Runs the fail pending shell action for hook block operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn fail_pending_shell_action_for_hook_block(
        &mut self,
        continuation: &PendingFocusedShellHookContinuation,
        block: &RuntimeHookPipelineBlock,
    ) -> Result<usize> {
        let Some(turn) = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == continuation.turn_id)
            .cloned()
        else {
            return Ok(0);
        };
        let Some(mut execution) = self
            .agent_turn_executions()
            .get(&continuation.turn_id)
            .cloned()
        else {
            return Ok(0);
        };
        let batch = execution.response.action_batch.as_ref().ok_or_else(|| {
            MezError::invalid_state("running agent execution has no action batch")
        })?;
        let action = batch
            .actions
            .iter()
            .find(|action| action.id == continuation.action_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("hook continuation action is unavailable"))?;
        let result_index = execution
            .action_results
            .iter()
            .position(|result| result.action_id == continuation.action_id)
            .ok_or_else(|| MezError::invalid_state("hook continuation result is unavailable"))?;
        if execution.action_results[result_index].status != ActionStatus::Running {
            return Ok(0);
        }
        // Resolve the boundary this hook-blocked denial settled under before the
        // terminal result is stored: the approved bypass marker is the remaining
        // proof that the action was admitted outside the sandbox.
        let sandbox_evidence = self.sandbox_evidence_for_action_id(&turn, &action.id, None, None);
        let mut blocked = ActionResult::failed(
            &turn,
            &action,
            ActionStatus::Denied,
            "hook_blocked",
            block.message.clone(),
        )?;
        blocked.structured_content_json = Some(block.structured_json());
        sandbox_evidence.attach_to_shell_result(&action, &mut blocked);
        execution.action_results[result_index] = blocked.clone();
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        self.agent_turn_executions_mut()
            .insert(continuation.turn_id.clone(), execution.clone());
        self.append_agent_error_text_to_terminal_buffer(
            &turn.pane_id,
            &format!(
                "agent: shell command blocked by hook {}: {}",
                block.hook_id, block.message
            ),
        )?;
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "action {} denied reason=pre_shell_hook hook={}",
                action.id, block.hook_id
            ),
        )?;
        self.present_agent_action_outcomes_to_terminal_buffer(&turn.pane_id, &execution)?;
        if matches!(
            execution.terminal_state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) {
            let transcript_entries =
                self.persist_runtime_agent_turn_execution_transcript(&turn, &execution)?;
            self.emit_subagent_task_result_for_execution(&turn, &execution)?;
            self.complete_running_agent_turn_and_start_ready(
                &turn,
                execution.terminal_state,
                "pre_shell_hook_blocked",
            )?;
            // Keep the original lifecycle payload for observer matching and
            // execution. Only the independent event-log projection may omit
            // the exact (possibly legacy) hook identity.
            let mut status = serde_json::json!({
                "pane_id": turn.pane_id,
                "agent_prompt_turn": turn.turn_id,
                "state": runtime_agent_turn_state_name(execution.terminal_state),
                "hook_blocked": true,
                "transcript_entries": transcript_entries,
            });
            status["hook_id"] = serde_json::Value::String(block.hook_id.clone());
            let payload = status.to_string();
            if let Some(limit) = self.event_log().map(|log| log.payload_limit()) {
                if payload.len() <= limit {
                    self.append_session_lifecycle_record(EventKind::AgentStatus, &payload)?;
                } else {
                    if let Some(fields) = status.as_object_mut() {
                        fields.remove("hook_id");
                    }
                    status["hook_details_omitted"] = true.into();
                    let projected = status.to_string();
                    if projected.len() <= limit {
                        self.append_session_lifecycle_record(EventKind::AgentStatus, &projected)?;
                    }
                }
            }
            self.run_configured_completed_hooks(HookEvent::AgentTurnStop, &payload)?;
        }
        Ok(1)
    }

    /// Runs the dispatch running shell actions to panes operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_running_shell_actions_to_panes(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        if self.agent_turn_is_human_paused(&turn.turn_id)
            || self.agent_provider_failure_is_refused(&turn.turn_id)
        {
            return Ok(0);
        }
        if execution.terminal_state != AgentTurnState::Running {
            return Ok(0);
        }
        let Some(batch) = execution.response.action_batch.clone() else {
            return Ok(0);
        };
        let mut dispatched = 0usize;
        for index in 0..execution.action_results.len() {
            if execution.action_results[index].status != ActionStatus::Running {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == execution.action_results[index].action_id)
                .ok_or_else(|| {
                    MezError::invalid_state("running shell result does not match an action")
                })?;
            if self.budget_pane_approval_pins_transport(&turn.turn_id, &action.id) {
                // This occurrence can be issued only by the independent pane
                // writer. Neither ordinary redispatch nor a mode change can
                // turn the retained human decision into a native grant.
                break;
            }
            if self.agent_action_has_native_owner(&turn.turn_id, &action.id) {
                continue;
            }
            let action_index = batch
                .actions
                .iter()
                .position(|candidate| candidate.id == action.id)
                .ok_or_else(|| {
                    MezError::invalid_state("running shell result action has no batch position")
                })?;
            let is_apply_patch = matches!(action.payload, AgentActionPayload::ApplyPatch { .. });
            let native_mode = self.effective_agent_shell_mode_for_pane(&turn.pane_id)
                == crate::runtime::config::ShellMode::Native;
            if (is_apply_patch || matches!(action.payload, AgentActionPayload::ShellCommand { .. }))
                && (self.agent_action_has_running_shell_transaction(&turn.turn_id, &action.id)
                    || self.agent_action_has_pending_pre_shell_hook(&turn.turn_id, &action.id))
            {
                // The original pane transaction or hook still owns this slot,
                // even when a sibling makes the batch eligible for redispatch.
                break;
            }
            let apply_patch_state_key =
                Self::apply_patch_batch_state_key(&turn.turn_id, &action.id);
            if is_apply_patch
                && native_mode
                && self
                    .agent
                    .pending_apply_patch_phases
                    .contains_key(&apply_patch_state_key)
            {
                // A retained plan belongs to the pane transport that selected
                // it. A new mode does not authorize a fresh native patch.
                execution.action_results[index] = self.shell_action_runtime_error_result(
                    turn,
                    action,
                    "apply_patch",
                    "apply_patch_authority_changed",
                    &MezError::conflict("pane shell mode changed before apply_patch dispatch"),
                )?;
                // Only unissued plans reach this point; the failure result is
                // the evidence carried into correction, not the old plan or
                // temporary snapshots used to build a write.
                self.agent
                    .pending_apply_patch_phases
                    .remove(&apply_patch_state_key);
                self.agent
                    .apply_patch_batch_states
                    .remove(&apply_patch_state_key);
                continue;
            }
            if self.native_filesystem_action_requires_adapter(&turn.turn_id, &action.id)
                || (is_apply_patch && native_mode)
            {
                match self.select_native_filesystem_action(turn, action, execution) {
                    Ok(super::native_filesystem::Selection::Queued) => {
                        dispatched = dispatched.saturating_add(1);
                        break;
                    }
                    Ok(super::native_filesystem::Selection::Pending) => break,
                    Ok(super::native_filesystem::Selection::Duplicate(result)) => {
                        self.append_action_result_context_if_absent(&turn.turn_id, &result)?;
                        execution.action_results[index] = *result;
                    }
                    Err(error) => {
                        self.agent
                            .native_filesystem_actions
                            .selection
                            .forget_waiter(&turn.turn_id, &action.id);
                        let mut result = ActionResult::failed(
                            turn,
                            action,
                            ActionStatus::Failed,
                            if error.kind() == crate::error::MezErrorKind::Forbidden {
                                "forbidden"
                            } else {
                                "native_patch_selection"
                            },
                            error.message(),
                        )?;
                        result.permission_evaluation = execution.action_results[index]
                            .permission_evaluation
                            .clone();
                        result.structured_content_json = Some(serde_json::json!({
                            "execution_target":"native_runtime", "sent_to_pane":false,
                            "dispatch_state":"not_dispatched", "effect_certainty":"unexecuted",
                            "enforcement":"runtime_filesystem_capabilities", "automatic_replay_allowed":false,
                        }).to_string());
                        execution.action_results[index] = result;
                    }
                }
                continue;
            }
            if !native_mode
                && self.runtime_budget_assembly_enabled()
                && (is_apply_patch
                    || matches!(action.payload, AgentActionPayload::ShellCommand { .. }))
            {
                // Leave the original slot and any retained patch phase intact.
                // Pane preparation may itself write to the PTY (for example,
                // a readiness probe), so defer before starting it.
                break;
            }
            let permission_evaluation = execution.action_results[index]
                .permission_evaluation
                .clone();
            let permission_policy = self.permission_policy_for_turn(turn);
            let sandbox_config = self.sandbox_config_for_pane(&turn.pane_id);
            let bubblewrap_applies = crate::runtime::config::sandbox_applies_to_policy(
                &sandbox_config,
                &permission_policy,
            );

            let mut sandbox_bypassed = is_apply_patch
                && bubblewrap_applies
                && self.activate_sandbox_bypass_after_approval(&turn.turn_id, &action.id);
            if is_apply_patch && bubblewrap_applies && !sandbox_bypassed && !native_mode {
                match self.ensure_bubblewrap_path_resolution_for_action(
                    turn,
                    &action.id,
                    permission_evaluation.as_deref(),
                ) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        execution.action_results[index] = self.shell_action_runtime_error_result(
                            turn,
                            action,
                            "apply_patch",
                            "bubblewrap_path_resolution",
                            &error,
                        )?;
                        continue;
                    }
                }
                let capability = match &sandbox_config {
                    crate::runtime::SandboxConfig::Bubblewrap(_) => self
                        .ensure_bubblewrap_capability_for_action_with_environment_profile_and_child_shell(
                            turn,
                            &action.id,
                            crate::runtime::BubblewrapEnvironmentProfile::SemanticPatchNoForwarding,
                            Some("/bin/sh"),
                        ),
                    crate::runtime::SandboxConfig::Seatbelt(_) => self
                        .ensure_seatbelt_capability_for_action(
                            turn,
                            &action.id,
                            Some("/bin/sh"),
                            true,
                        ),
                    crate::runtime::SandboxConfig::PolicyOnly => Ok(true),
                };
                match capability {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        execution.action_results[index] = self.shell_action_runtime_error_result(
                            turn,
                            action,
                            "apply_patch",
                            "sandbox_capability_probe",
                            &error,
                        )?;
                        continue;
                    }
                }
            }
            if !native_mode
                && (is_apply_patch
                    || matches!(action.payload, AgentActionPayload::ShellCommand { .. }))
            {
                let admission_command = match &action.payload {
                    AgentActionPayload::ShellCommand { command, .. } => command.as_str(),
                    _ => "apply_patch",
                };
                let approved_fallback = bubblewrap_applies
                    && self.sandbox_bypass_approved_for_action(&turn.turn_id, &action.id);
                if let Err(error) =
                    self.ensure_implicit_project_authority_for_action(turn, approved_fallback)
                {
                    execution.action_results[index] = self.shell_action_runtime_error_result(
                        turn,
                        action,
                        admission_command,
                        "implicit_project_authority",
                        &error,
                    )?;
                    continue;
                }
            }
            let path_boundary = if is_apply_patch {
                self.apply_patch_path_boundary_for_action(turn, &action.id)?
            } else {
                ApplyPatchPathBoundary::CurrentDirectoryOnly
            };
            if is_apply_patch {
                self.record_agent_loop_apply_patch_for_turn(&turn.turn_id);
            }
            let pending_apply_patch_phase = self
                .agent
                .pending_apply_patch_phases
                .remove(&apply_patch_state_key);
            let has_pending_apply_patch_phase = pending_apply_patch_phase.is_some();
            let mut plan = match pending_apply_patch_phase {
                Some(pending) => {
                    if pending.path_boundary != path_boundary {
                        execution.action_results[index] = self.shell_action_runtime_error_result(
                            turn,
                            action,
                            "apply_patch",
                            "apply_patch_authority_changed",
                            &MezError::conflict(
                                "apply_patch sandbox write authority changed before dispatch",
                            ),
                        )?;
                        continue;
                    }
                    pending.plan
                }
                None => match local_action_plan(action) {
                    Ok(Some(plan)) => plan,
                    Ok(None) => continue,
                    Err(error) => {
                        let error = MezError::from(error);
                        let command = match &action.payload {
                            AgentActionPayload::ShellCommand { command, .. } => command.as_str(),
                            _ => "",
                        };
                        execution.action_results[index] = self.shell_action_runtime_error_result(
                            turn,
                            action,
                            command,
                            "local_action_plan",
                            &error,
                        )?;
                        continue;
                    }
                },
            };
            if is_apply_patch && !has_pending_apply_patch_phase {
                self.prepare_apply_patch_batched_read_plan(
                    turn,
                    action,
                    &mut plan,
                    &path_boundary,
                )?;
            }
            let command = plan.command.as_str();
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                &turn.turn_id,
                &format!(
                    "action {} type={} readiness={}",
                    action.id,
                    action.action_type(),
                    runtime_pane_readiness_state_name(self.pane_readiness_state(&turn.pane_id))
                ),
            )?;
            if let Some(result) = self.shell_dispatch_loop_guard_failure(turn, action, command)? {
                let suppressed_duplicate =
                    runtime_action_result_is_suppressed_duplicate_file_mutation(&result);
                self.append_agent_trace_turn_event(
                    &turn.pane_id,
                    &turn.turn_id,
                    &format!(
                        "action {} {} reason=shell_dispatch_loop_guard",
                        action.id,
                        if suppressed_duplicate {
                            "succeeded"
                        } else {
                            "failed"
                        }
                    ),
                )?;
                if suppressed_duplicate {
                    self.append_agent_status_text_to_terminal_buffer(
                        &turn.pane_id,
                        "agent: duplicate file mutation skipped because the same mutation already succeeded",
                    )?;
                    self.append_action_result_context_if_absent(&turn.turn_id, &result)?;
                    self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        &format!(
                            "action {} continuing turn reason=duplicate_successful_file_mutation",
                            action.id
                        ),
                    )?;
                } else {
                    self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        &format!(
                            "action {} failed reason=shell_dispatch_loop_guard",
                            action.id
                        ),
                    )?;
                }
                execution.action_results[index] = result;
                continue;
            }
            match if native_mode {
                PaneReadinessState::Ready
            } else {
                self.pane_readiness_state(&turn.pane_id)
            } {
                PaneReadinessState::Ready => {}
                PaneReadinessState::Unknown
                | PaneReadinessState::PromptCandidate
                | PaneReadinessState::Degraded => {
                    if !self.turn_has_running_readiness_probe(&turn.turn_id) {
                        let status = if self.agent_verbose_enabled(&turn.pane_id)
                            || self.agent_trace_enabled(&turn.pane_id)
                        {
                            format!(
                                "agent: shell command waiting for shell readiness: {}",
                                runtime_agent_terminal_preview(command)
                            )
                        } else {
                            "agent: shell command waiting for shell readiness".to_string()
                        };
                        self.append_agent_status_text_to_terminal_buffer(&turn.pane_id, &status)?;
                        if let Err(error) = self.dispatch_readiness_probe_to_pane(turn) {
                            execution.action_results[index] = self
                                .shell_action_runtime_error_result(
                                    turn,
                                    action,
                                    command,
                                    "readiness_probe_dispatch",
                                    &error,
                                )?;
                            continue;
                        }
                        self.append_agent_trace_turn_event(
                            &turn.pane_id,
                            &turn.turn_id,
                            &format!("action {} waiting reason=readiness_probe_sent", action.id),
                        )?;
                    } else {
                        self.append_agent_trace_turn_event(
                            &turn.pane_id,
                            &turn.turn_id,
                            &format!(
                                "action {} waiting reason=readiness_probe_already_running",
                                action.id
                            ),
                        )?;
                    }
                    self.defer_apply_patch_for_pane_readiness(
                        is_apply_patch,
                        apply_patch_state_key,
                        plan,
                        path_boundary,
                    );
                    self.integration
                        .runtime_metrics_mut()
                        .record_shell_action_batch(dispatched);
                    return Ok(dispatched);
                }
                PaneReadinessState::Busy => {
                    match self.pane_foreground_certified_shell_state(&turn.pane_id) {
                        Some(true) => {
                            self.set_pane_readiness(
                                &turn.pane_id,
                                PaneReadinessState::PromptCandidate,
                            );
                            self.append_agent_status_text_to_terminal_buffer(
                                &turn.pane_id,
                                "agent: shell readiness looked stale; probing before pending shell command",
                            )?;
                            self.append_agent_trace_turn_event(
                                &turn.pane_id,
                                &turn.turn_id,
                                &format!(
                                    "pane_readiness busy -> prompt-candidate reason=stale_busy_dispatch_recovery action={}",
                                    action.id
                                ),
                            )?;
                            if let Err(error) = self.dispatch_readiness_probe_to_pane(turn) {
                                execution.action_results[index] = self
                                    .shell_action_runtime_error_result(
                                        turn,
                                        action,
                                        command,
                                        "readiness_probe_dispatch",
                                        &error,
                                    )?;
                                continue;
                            }
                            self.append_agent_trace_turn_event(
                                &turn.pane_id,
                                &turn.turn_id,
                                &format!(
                                    "action {} waiting reason=stale_busy_readiness_probe_sent",
                                    action.id
                                ),
                            )?;
                        }
                        None => {
                            self.set_pane_readiness(&turn.pane_id, PaneReadinessState::Degraded);
                            self.append_agent_status_text_to_terminal_buffer(
                                &turn.pane_id,
                                "agent: shell readiness metadata unavailable; probing before pending shell command",
                            )?;
                            self.append_agent_trace_turn_event(
                                &turn.pane_id,
                                &turn.turn_id,
                                &format!(
                                    "pane_readiness busy -> degraded reason=unknown_busy_dispatch_recovery action={}",
                                    action.id
                                ),
                            )?;
                            if let Err(error) = self.dispatch_readiness_probe_to_pane(turn) {
                                execution.action_results[index] = self
                                    .shell_action_runtime_error_result(
                                        turn,
                                        action,
                                        command,
                                        "readiness_probe_dispatch",
                                        &error,
                                    )?;
                                continue;
                            }
                            self.append_agent_trace_turn_event(
                                &turn.pane_id,
                                &turn.turn_id,
                                &format!(
                                    "action {} waiting reason=unknown_busy_readiness_probe_sent",
                                    action.id
                                ),
                            )?;
                        }
                        Some(false) => {
                            let attempts = self.pending_shell_dispatch_blocked_recovery_attempts(
                                &turn.turn_id,
                                &action.id,
                            );
                            let deadline_exhausted = self
                                .pending_shell_dispatch_blocked_recovery_deadline_exhausted(
                                    &turn.turn_id,
                                    &action.id,
                                );
                            if attempts >= 3 || deadline_exhausted {
                                let foreground_diagnostic =
                                    self.pane_foreground_process_diagnostic(&turn.pane_id);
                                let message = format!(
                                    "pane {} kept an uncertified foreground process group active; shell command was not dispatched ({})",
                                    turn.pane_id,
                                    foreground_diagnostic.summary(),
                                );
                                // Resolve the boundary this blocked dispatch reports
                                // before the terminal result is stored: the approved
                                // bypass marker is the remaining proof that the
                                // action was admitted outside the sandbox.
                                let sandbox_evidence = self
                                    .sandbox_evidence_for_action_id(turn, &action.id, None, None);
                                let mut result = ActionResult::failed(
                                    turn,
                                    action,
                                    ActionStatus::Denied,
                                    "foreground_process_blocked_dispatch",
                                    message.clone(),
                                )?;
                                result.structured_content_json = Some(
                                    serde_json::json!({
                                        "state": "dispatch_blocked",
                                        "reason": "uncertified_foreground_process",
                                        "confirmations": attempts,
                                        "deadline_exhausted": deadline_exhausted,
                                        "command": runtime_agent_context_command(action, command),
                                        "foreground_process": foreground_diagnostic.json(),
                                    })
                                    .to_string(),
                                );
                                sandbox_evidence.attach_to_shell_result(action, &mut result);
                                execution.action_results[index] = result;
                                self.clear_pending_shell_dispatch_blocked_recovery_attempt(
                                    &turn.turn_id,
                                    &action.id,
                                );
                                self.append_agent_error_text_to_terminal_buffer(
                                    &turn.pane_id,
                                    &format!("agent: {message}"),
                                )?;
                                self.append_agent_trace_turn_event(
                                    &turn.pane_id,
                                    &turn.turn_id,
                                    &format!(
                                        "action {} failed reason=foreground_process_blocked_dispatch confirmations={} deadline_exhausted={} {}",
                                        action.id, attempts, deadline_exhausted,
                                        foreground_diagnostic.summary(),
                                    ),
                                )?;
                                break;
                            }
                            self.append_agent_trace_turn_event(
                                &turn.pane_id,
                                &turn.turn_id,
                                &format!(
                                    "action {} waiting reason=pane_readiness_busy attempts={}",
                                    action.id, attempts
                                ),
                            )?;
                        }
                    }
                    self.defer_apply_patch_for_pane_readiness(
                        is_apply_patch,
                        apply_patch_state_key,
                        plan,
                        path_boundary,
                    );
                    self.integration
                        .runtime_metrics_mut()
                        .record_shell_action_batch(dispatched);
                    return Ok(dispatched);
                }
                PaneReadinessState::Probing => {
                    self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        &format!(
                            "action {} waiting reason=pane_readiness_{}",
                            action.id,
                            runtime_pane_readiness_state_name(
                                self.pane_readiness_state(&turn.pane_id)
                            )
                        ),
                    )?;
                    self.defer_apply_patch_for_pane_readiness(
                        is_apply_patch,
                        apply_patch_state_key,
                        plan,
                        path_boundary,
                    );
                    self.integration
                        .runtime_metrics_mut()
                        .record_shell_action_batch(dispatched);
                    return Ok(dispatched);
                }
                state @ (PaneReadinessState::FullScreen
                | PaneReadinessState::PasswordPrompt
                | PaneReadinessState::InteractiveBlocked)
                    if self.pane_foreground_certified_shell_state(&turn.pane_id) == Some(true) =>
                {
                    self.set_pane_readiness(&turn.pane_id, PaneReadinessState::PromptCandidate);
                    self.append_agent_status_text_to_terminal_buffer(
                        &turn.pane_id,
                        "agent: shell interactivity block looked stale; probing before pending shell command",
                    )?;
                    self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        &format!(
                            "pane_readiness {} -> prompt-candidate reason=stale_interactive_blocked_dispatch_recovery action={}",
                            runtime_pane_readiness_state_name(state),
                            action.id
                        ),
                    )?;
                    if !self.turn_has_running_readiness_probe(&turn.turn_id) {
                        if let Err(error) = self.dispatch_readiness_probe_to_pane(turn) {
                            execution.action_results[index] = self
                                .shell_action_runtime_error_result(
                                    turn,
                                    action,
                                    command,
                                    "readiness_probe_dispatch",
                                    &error,
                                )?;
                            continue;
                        }
                        self.append_agent_trace_turn_event(
                            &turn.pane_id,
                            &turn.turn_id,
                            &format!(
                                "action {} waiting reason=stale_interactive_blocked_readiness_probe_sent",
                                action.id
                            ),
                        )?;
                    } else {
                        self.append_agent_trace_turn_event(
                            &turn.pane_id,
                            &turn.turn_id,
                            &format!(
                                "action {} waiting reason=stale_interactive_blocked_readiness_probe_already_running",
                                action.id
                            ),
                        )?;
                    }
                    self.defer_apply_patch_for_pane_readiness(
                        is_apply_patch,
                        apply_patch_state_key,
                        plan,
                        path_boundary,
                    );
                    self.integration
                        .runtime_metrics_mut()
                        .record_shell_action_batch(dispatched);
                    return Ok(dispatched);
                }
                state => {
                    let foreground_diagnostic =
                        self.pane_foreground_process_diagnostic(&turn.pane_id);
                    let message = format!(
                        "pane {} is not ready for agent shell input: {} ({})",
                        turn.pane_id,
                        runtime_pane_readiness_state_name(state),
                        foreground_diagnostic.summary(),
                    );
                    // Resolve the boundary this not-ready dispatch reports before
                    // the terminal result is stored: the approved bypass marker is
                    // the remaining proof that the action was admitted outside the
                    // sandbox.
                    let sandbox_evidence =
                        self.sandbox_evidence_for_action_id(turn, &action.id, None, None);
                    let mut result = ActionResult::failed(
                        turn,
                        action,
                        ActionStatus::Failed,
                        "pane_not_ready",
                        message.clone(),
                    )?;
                    result.structured_content_json = Some(
                        serde_json::json!({
                            "state": "not_ready",
                            "readiness_state": runtime_pane_readiness_state_name(state),
                            "command": runtime_agent_context_command(action, command),
                            "foreground_process": foreground_diagnostic.json(),
                        })
                        .to_string(),
                    );
                    sandbox_evidence.attach_to_shell_result(action, &mut result);
                    execution.action_results[index] = result;
                    self.append_agent_error_text_to_terminal_buffer(
                        &turn.pane_id,
                        &format!("agent: {message}"),
                    )?;
                    self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        &format!(
                            "action {} failed reason=pane_not_ready readiness={} {}",
                            action.id,
                            runtime_pane_readiness_state_name(state),
                            foreground_diagnostic.summary(),
                        ),
                    )?;
                    break;
                }
            }
            let hook_payload = runtime_pre_shell_hook_payload(turn, action, command);
            let hook_decision = if native_mode && self.runtime_budget_assembly_enabled() {
                // This preparation has no writer claim for executable hooks.
                match self.admit_autonomous_pre_action_hooks(
                    HookEvent::PreShellCommand,
                    &hook_payload,
                    true,
                )? {
                    Some(block) => RuntimeHookPipelineDecision::Block(block),
                    None => RuntimeHookPipelineDecision::Continue,
                }
            } else {
                self.run_configured_pre_action_hooks_with_continuation(
                    HookEvent::PreShellCommand,
                    &hook_payload,
                    Some(PendingFocusedShellHookContinuation {
                        turn_id: turn.turn_id.clone(),
                        action_id: action.id.clone(),
                        phase_command_sha256: exact_command_sha256(
                            DEFAULT_COMMAND_SHELL_CLASSIFICATION,
                            command,
                        ),
                    }),
                )?
            };
            match hook_decision {
                RuntimeHookPipelineDecision::Continue => {}
                RuntimeHookPipelineDecision::Pending => {
                    if is_apply_patch {
                        self.agent.pending_apply_patch_phases.insert(
                            apply_patch_state_key.clone(),
                            RuntimePendingApplyPatchPhase {
                                plan: plan.clone(),
                                path_boundary: path_boundary.clone(),
                                budget_origin: None,
                            },
                        );
                    }
                    execution.action_results[index].structured_content_json =
                        Some(mez_agent::shell_action_structured_content_json(
                            action,
                            &plan,
                            Some("pane_shell"),
                            false,
                            serde_json::json!({
                                "state": "pre_shell_hook_pending",
                                "kind": action.action_type(),
                                "action_id": action.id.as_str(),
                                "command": runtime_agent_context_command(action, command)
                            }),
                            &[],
                            serde_json::json!({"state":"pre_shell_hook_pending"}),
                        ));
                    self.append_agent_status_text_to_terminal_buffer(
                        &turn.pane_id,
                        "agent: shell command waiting for pre-action hook",
                    )?;
                    self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        &format!("action {} waiting reason=pre_shell_hook_pending", action.id),
                    )?;
                    self.integration
                        .runtime_metrics_mut()
                        .record_shell_action_batch(dispatched);
                    return Ok(dispatched);
                }
                RuntimeHookPipelineDecision::Block(block) => {
                    // Resolve the boundary this hook-blocked denial settled under
                    // before the terminal result is stored: the approved bypass
                    // marker is the remaining proof that the action was admitted
                    // outside the sandbox.
                    let sandbox_evidence =
                        self.sandbox_evidence_for_action_id(turn, &action.id, None, None);
                    let mut blocked = ActionResult::failed(
                        turn,
                        action,
                        ActionStatus::Denied,
                        "hook_blocked",
                        block.message.clone(),
                    )?;
                    blocked.structured_content_json = Some(block.structured_json());
                    sandbox_evidence.attach_to_shell_result(action, &mut blocked);
                    execution.action_results[index] = blocked;
                    self.append_agent_error_text_to_terminal_buffer(
                        &turn.pane_id,
                        &format!(
                            "agent: shell command blocked by hook {}: {}",
                            block.hook_id, block.message
                        ),
                    )?;
                    self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        &format!(
                            "action {} denied reason=pre_shell_hook hook={}",
                            action.id, block.hook_id
                        ),
                    )?;
                    continue;
                }
            }
            if !is_apply_patch {
                sandbox_bypassed = bubblewrap_applies
                    && self.activate_sandbox_bypass_after_approval(&turn.turn_id, &action.id);
            }
            if !is_apply_patch && bubblewrap_applies && !sandbox_bypassed && !native_mode {
                match self.ensure_bubblewrap_path_resolution_for_action(
                    turn,
                    &action.id,
                    permission_evaluation.as_deref(),
                ) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        execution.action_results[index] = self.shell_action_runtime_error_result(
                            turn,
                            action,
                            command,
                            "bubblewrap_path_resolution",
                            &error,
                        )?;
                        continue;
                    }
                }
                match self.ensure_bubblewrap_environment_evidence_for_action(turn, &action.id) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        execution.action_results[index] = self.shell_action_runtime_error_result(
                            turn,
                            action,
                            command,
                            "bubblewrap_environment_evidence",
                            &error,
                        )?;
                        continue;
                    }
                }
                let capability = match &sandbox_config {
                    crate::runtime::SandboxConfig::Bubblewrap(_) => {
                        self.ensure_bubblewrap_capability_for_action(turn, &action.id)
                    }
                    crate::runtime::SandboxConfig::Seatbelt(_) => {
                        self.ensure_seatbelt_capability_for_action(turn, &action.id, None, false)
                    }
                    crate::runtime::SandboxConfig::PolicyOnly => Ok(true),
                };
                match capability {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        execution.action_results[index] = self.shell_action_runtime_error_result(
                            turn,
                            action,
                            command,
                            "sandbox_capability_probe",
                            &error,
                        )?;
                        continue;
                    }
                }
            }
            let dispatch_outcome = self.dispatch_shell_action_to_pane(
                turn,
                action,
                super::shell_state::ShellActionDispatch {
                    command,
                    execution: Some(execution),
                    preview_already_presented: self.agent_streaming_say_action_is_promoted(
                        &turn.pane_id,
                        &turn.turn_id,
                        action_index,
                    ),
                    input_sidecar: plan.input_sidecar.as_deref(),
                    program_dialect: plan.program_dialect,
                    stateful: plan.stateful,
                    interactive: plan.interactive,
                    timeout_ms: plan.timeout_ms,
                    permission_evaluation: permission_evaluation.as_deref(),
                },
            );
            match dispatch_outcome {
                Ok(super::shell_state::ShellActionDispatchOutcome::Dispatched) => {
                    self.record_shell_dispatch_history(&turn.turn_id, command);
                    dispatched = dispatched.saturating_add(1);
                    let trace = self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        &format!(
                            "action {} dispatched shell_transaction dispatched_count={}",
                            action.id, dispatched
                        ),
                    );
                    self.note_completion_optional_error(&turn.turn_id, trace);
                    break;
                }
                Ok(super::shell_state::ShellActionDispatchOutcome::NativeDispatched) => {
                    self.record_shell_dispatch_history(&turn.turn_id, command);
                    dispatched = dispatched.saturating_add(1);
                    self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        &format!(
                            "action {} dispatched spawned_shell dispatched_count={}",
                            action.id, dispatched
                        ),
                    )?;
                    break;
                }
                Ok(super::shell_state::ShellActionDispatchOutcome::BudgetPaneTransferDeferred) => {
                    break;
                }
                Ok(super::shell_state::ShellActionDispatchOutcome::PaneTransferAuditRefused(error)) => {
                    // The live transaction is the owner of the eventual result.
                    // Do not replace its Running slot with a dispatch failure.
                    self.record_shell_dispatch_history(&turn.turn_id, command);
                    execution.terminal_state = AgentTurnState::Running;
                    self.agent_turn_executions_mut()
                        .insert(turn.turn_id.clone(), execution.clone());
                    if let Some(source) = self.capture_provider_failure_source(&turn.turn_id) {
                        self.retain_provider_failure_refusal(
                            source,
                            &error,
                            MezError::invalid_state("pane shell transfer already handed off; automatic replay disabled"),
                        );
                    }
                    return Ok(dispatched.saturating_add(1));
                }
                Ok(fallback @ super::shell_state::ShellActionDispatchOutcome::SandboxFallbackEligible { .. }) => {
                    self.mark_sandbox_preparation_fallback_pending(
                        turn, action, execution, index, fallback,
                    )?;
                    continue;
                }
                Err(error) => {
                    execution.action_results[index] = self.shell_action_runtime_error_result(
                        turn,
                        action,
                        command,
                        "shell_dispatch",
                        &error,
                    )?;
                    continue;
                }
            }
        }
        if !self.turn_has_running_agent_action_shell_transaction(&turn.turn_id)
            && runtime_execution_ready_for_provider_continuation(execution)
        {
            self.queue_agent_provider_task(turn.turn_id.clone());
        }
        execution.terminal_state =
            if self.turn_has_running_agent_action_shell_transaction(&turn.turn_id) {
                AgentTurnState::Running
            } else {
                runtime_agent_turn_state_from_action_results(
                    &execution.action_results,
                    execution.final_turn,
                )
            };
        if execution.terminal_state == AgentTurnState::Failed
            && self.execution_has_running_external_sibling(&turn.turn_id, execution)
        {
            execution.terminal_state = AgentTurnState::Running;
        }
        self.integration
            .runtime_metrics_mut()
            .record_shell_action_batch(dispatched);
        Ok(dispatched)
    }

    /// Marks one typed sandbox preparation failure as approval-pending.
    ///
    /// The caller owns the in-flight execution, so this transition mutates
    /// that execution in place and records only the exact fallback identity.
    /// Ordinary provider or stored-dispatch settlement then persists the
    /// blocked execution and queues the approval through the shared path.
    fn mark_sandbox_preparation_fallback_pending(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        execution: &mut AgentTurnExecution,
        result_index: usize,
        fallback: super::shell_state::ShellActionDispatchOutcome,
    ) -> Result<()> {
        let super::shell_state::ShellActionDispatchOutcome::SandboxFallbackEligible {
            backend,
            marker,
            proof,
        } = fallback
        else {
            return Err(MezError::invalid_state(
                "sandbox preparation fallback outcome is not eligible",
            ));
        };
        let plan = local_action_plan(action)?.ok_or_else(|| {
            MezError::invalid_state("sandbox preparation fallback action is not shell-backed")
        })?;
        let evaluation = execution.action_results[result_index]
            .permission_evaluation
            .clone()
            .ok_or_else(|| {
                MezError::invalid_state(
                    "sandbox preparation fallback requires a permission evaluation",
                )
            })?;
        if evaluation.decision != mez_agent::permissions::RuleDecision::Allow {
            return Err(MezError::invalid_state(
                "sandbox preparation fallback requires an explicitly allowed action",
            ));
        }
        let backend_name = backend.as_str();
        let configured_intent = self.sandbox_config_for_pane(&turn.pane_id);
        let configured_intent = configured_intent.as_str();
        let mut blocked = ActionResult::blocked(
            turn,
            action,
            vec![
                format!(
                    "{backend_name} could not represent the approved policy requirements before payload execution"
                ),
                "approval is required for one exact unsandboxed retry".to_string(),
                format!(
                    "the configured {configured_intent} intent remains selected, but this approved retry runs unenforced and can reach host networking"
                ),
            ],
            mez_agent::shell_action_structured_content_json(
                action,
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
                        "reason": "preparation_failure",
                        "proof": proof.as_str(),
                        "payload_exec_proven": false,
                        "partial_effect_warning": false
                    }
                }),
                &evaluation.matched_rule_ids,
                serde_json::json!({
                    "source": "runtime",
                    "marker": marker.as_str(),
                    "boundary_state": "preparation_failure",
                    "payload_exec_proven": false,
                    "partial_effect_warning": false
                }),
            ),
        );
        blocked.permission_evaluation = Some(evaluation);
        execution.action_results[result_index] = blocked;
        self.agent.sandbox_fallback_audits.insert(
            (turn.turn_id.clone(), action.id.clone()),
            RuntimeSandboxFallbackAudit {
                backend,
                reason: "preparation_failure".to_string(),
                proof,
                partial_effect_warning: false,
                approving_client_id: None,
            },
        );
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "action {} blocked reason={backend_name}_preparation_failure marker={marker}",
                action.id,
            ),
        )?;
        Ok(())
    }

    /// Dispatches the verified write phase for a completed `apply_patch`
    /// snapshot transaction.
    ///
    /// `apply_patch` is multi-phase by design: the first shell transaction only
    /// snapshots remote file bytes, Rust applies the Mezzanine patch internally, and
    /// the second shell transaction verifies the snapshots and writes final bytes.
    /// Returning `true` means the original action remains running while the
    /// generated write transaction settles.
    ///
    /// # Parameters
    /// - `turn`: The running agent turn that owns the action.
    /// - `action_id`: The action whose read transaction completed.
    /// - `transaction`: The completed read transaction state.
    /// - `exit_code`: The shell exit status observed for the read transaction.
    pub(crate) fn dispatch_apply_patch_followup_if_needed(
        &mut self,
        turn: &AgentTurnRecord,
        action_id: &str,
        transaction: &RunningShellTransactionRef,
        exit_code: i32,
    ) -> Result<bool> {
        let state_key = Self::apply_patch_batch_state_key(&turn.turn_id, action_id);
        if exit_code != 0 {
            self.agent.apply_patch_batch_states.remove(&state_key);
            return Ok(false);
        }
        if apply_patch_transaction_phase(&transaction.command)
            != Some(ApplyPatchTransactionPhase::Read)
        {
            return Ok(false);
        }
        let execution = self
            .agent_turn_executions()
            .get(&turn.turn_id)
            .ok_or_else(|| MezError::invalid_state("running agent execution is unavailable"))?;
        let batch = execution.response.action_batch.as_ref().ok_or_else(|| {
            MezError::invalid_state("running agent execution has no action batch")
        })?;
        let Some(action) = batch
            .actions
            .iter()
            .find(|action| action.id == action_id)
            .cloned()
        else {
            self.agent.apply_patch_batch_states.remove(&state_key);
            return Ok(false);
        };
        let AgentActionPayload::ApplyPatch { patch, .. } = &action.payload else {
            return Ok(false);
        };
        let staged_state = self
            .agent
            .apply_patch_batch_states
            .get(&state_key)
            .filter(|state| state.budget_origin.is_some());
        let budget_origin = staged_state.and_then(|state| state.budget_origin.clone());
        let path_boundary = match staged_state {
            Some(state) => state.path_boundary.clone(),
            None => self.apply_patch_path_boundary_for_action(turn, &action.id)?,
        };
        let write_plan = if let Some(mut state) =
            self.agent.apply_patch_batch_states.remove(&state_key)
        {
            if state.path_boundary != path_boundary {
                return Err(MezError::conflict(
                    "apply_patch sandbox write authority changed after the read phase",
                ));
            }
            let retained_transport;
            let retained_transport = if state.current_read_transport.is_empty() {
                transaction.observed_output_preview.as_str()
            } else {
                retained_transport = String::from_utf8_lossy(&state.current_read_transport);
                retained_transport.as_ref()
            };
            let decoded_output = decode_shell_output_transport_with_diagnostics(retained_transport);
            if (state.current_read_transport.is_empty() && transaction.observed_output_truncated)
                || decoded_output.diagnostics.transport_incomplete()
                || decoded_output.diagnostics.output_truncated()
            {
                // A staged read has already crossed an exact writer handoff.
                // Preserve its transport failure rather than issuing it again.
                if budget_origin.is_none()
                    && state.current_path.is_some()
                    && state.current_path_read_retries == 0
                {
                    let mut paths = BTreeSet::new();
                    paths.insert(state.current_path.clone().unwrap_or_default());
                    state.current_path_read_retries = 1;
                    state.current_read_transport.clear();
                    let read_plan =
                        apply_patch_read_plan_for_paths_with_boundary(&paths, &path_boundary);
                    self.agent.apply_patch_batch_states.insert(state_key, state);
                    self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        &format!(
                            "action {} apply_patch_phase=read reason=retry_incomplete_transport",
                            action.id
                        ),
                    )?;
                    self.dispatch_generated_apply_patch_phase(
                        turn,
                        &action,
                        read_plan,
                        path_boundary,
                        budget_origin,
                    )?;
                    return Ok(true);
                }
                apply_patch_error_plan(&apply_patch_read_transport_failure_message(
                    &decoded_output.diagnostics,
                    transaction.observed_output_truncated,
                ))
            } else {
                state.read_outputs.push(decoded_output.output);
                state.current_read_transport.clear();
                state.current_path = None;
                if !state.remaining_paths.is_empty() {
                    let path = state.remaining_paths.remove(0);
                    let mut paths = BTreeSet::new();
                    paths.insert(path.clone());
                    state.current_path = Some(path);
                    state.current_path_read_retries = 0;
                    let read_plan =
                        apply_patch_read_plan_for_paths_with_boundary(&paths, &path_boundary);
                    self.agent.apply_patch_batch_states.insert(state_key, state);
                    self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        &format!(
                            "action {} apply_patch_phase=read reason=next_batch_read",
                            action.id
                        ),
                    )?;
                    self.dispatch_generated_apply_patch_phase(
                        turn,
                        &action,
                        read_plan,
                        path_boundary,
                        budget_origin,
                    )?;
                    return Ok(true);
                }
                apply_patch_write_plan_from_read_outputs_with_boundary(
                    patch,
                    &state.read_outputs,
                    &path_boundary,
                )
                .unwrap_or_else(|error| apply_patch_error_plan(error.message()))
            }
        } else {
            let decoded_output = decode_shell_output_transport_with_diagnostics(
                &transaction.observed_output_preview,
            );
            if transaction.observed_output_truncated
                || decoded_output.diagnostics.transport_incomplete()
                || decoded_output.diagnostics.output_truncated()
            {
                apply_patch_error_plan(&apply_patch_read_transport_failure_message(
                    &decoded_output.diagnostics,
                    transaction.observed_output_truncated,
                ))
            } else {
                apply_patch_write_plan_from_read_outputs_with_boundary(
                    patch,
                    std::slice::from_ref(&decoded_output.output),
                    &path_boundary,
                )
                .unwrap_or_else(|error| apply_patch_error_plan(error.message()))
            }
        };

        let staged = budget_origin.is_some();
        let trace = format!(
            "action {} apply_patch_phase=write reason=read_phase_completed",
            action.id
        );
        if staged {
            // Retirement has consumed the read. Preserve its exact successor
            // before any fallible presentation; a trace cannot authorize replay.
            self.dispatch_generated_apply_patch_phase(
                turn,
                &action,
                write_plan,
                path_boundary,
                budget_origin,
            )?;
            let result = self.append_agent_trace_turn_event(&turn.pane_id, &turn.turn_id, &trace);
            self.note_completion_optional_error(&turn.turn_id, result);
            return Ok(true);
        }
        self.append_agent_trace_turn_event(&turn.pane_id, &turn.turn_id, &trace)?;
        self.dispatch_generated_apply_patch_phase(
            turn,
            &action,
            write_plan,
            path_boundary,
            budget_origin,
        )?;
        Ok(true)
    }

    /// Converts a local shell dispatch failure into a normal agent action
    /// result instead of allowing the async provider service to fail upward.
    ///
    /// Runtime shell dispatch sits after provider completion, so pane I/O,
    /// readiness-probe, or terminal-presentation failures are actionable agent
    /// failures rather than daemon supervision failures. The returned result is
    /// structured for transcript/audit/debug consumers, and the best-effort pane
    /// log keeps the active user informed when the pane still exists.
    fn shell_action_runtime_error_result(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        command: &str,
        stage: &str,
        error: &MezError,
    ) -> Result<ActionResult> {
        // Resolve the boundary this dispatch failure settled under before the
        // fallback audit entry and active bypass marker are consumed: both are
        // the only evidence that an approved retry never reached the sandbox.
        let sandbox_evidence = self.sandbox_evidence_for_action_id(turn, &action.id, None, None);
        self.append_sandbox_fallback_result_audit(&turn.turn_id, &action.id, "failed")?;
        self.clear_sandbox_bypass_for_action(&turn.turn_id, &action.id);
        let error_kind = runtime_mezzanine_error_code(error.kind());
        let failure_message = if stage.starts_with("bubblewrap_")
            || (stage == "shell_dispatch"
                && matches!(
                    self.sandbox_config_for_pane(&turn.pane_id),
                    SandboxConfig::Bubblewrap(_)
                )) {
            crate::security::sandbox::bubblewrap_failure_remediation(error.message())
        } else {
            error.message().to_string()
        };
        let error_message = format!("{stage}: {failure_message}");
        let mut result = ActionResult::failed(
            turn,
            action,
            ActionStatus::Failed,
            error_kind,
            error_message.clone(),
        )?;
        let execution_transport = "pane_shell";
        let plan = local_action_plan(action)?.ok_or_else(|| {
            MezError::invalid_state("shell dispatch failure requires a shell-backed action")
        })?;
        result.structured_content_json = Some(mez_agent::shell_action_structured_content_json(
            action,
            &plan,
            Some(execution_transport),
            false,
            serde_json::Value::Null,
            &[],
            serde_json::json!({
                "state": "dispatch_failed",
                "stage": stage,
                "command": runtime_agent_context_command(action, command),
                "error": {
                    "kind": error_kind,
                    "message": failure_message
                }
            }),
        ));
        sandbox_evidence.attach_to_shell_result(action, &mut result);
        let _ = self.append_agent_error_text_to_terminal_buffer(
            &turn.pane_id,
            &format!(
                "agent: shell command failed before execution: {}",
                failure_message
            ),
        );
        let _ = self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "action {} failed reason={} error_kind={} message={}",
                action.id,
                stage,
                error_kind,
                error.message()
            ),
        );
        let _ = self.append_agent_shell_command_audit(turn, action, command, None, None, "failed");
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::apply_patch_read_transport_failure_message;
    use mez_agent::ShellTransportDiagnostics;

    /// Verifies terminal patch-read failures retain a specific decoded
    /// transport cause instead of collapsing it into generic truncation.
    #[test]
    fn apply_patch_read_transport_failure_message_prefers_detected_cause() {
        let diagnostics = ShellTransportDiagnostics {
            missing_end_marker: true,
            ..Default::default()
        };

        let message = apply_patch_read_transport_failure_message(&diagnostics, true);

        assert!(
            message.contains("transport end marker was missing"),
            "{message}"
        );
        assert!(
            !message.contains("pane observation capture was truncated"),
            "{message}"
        );
    }

    /// Verifies a capture-boundary failure remains actionable when decoding
    /// cannot identify a more specific transport fault.
    #[test]
    fn apply_patch_read_transport_failure_message_reports_capture_truncation() {
        let message =
            apply_patch_read_transport_failure_message(&ShellTransportDiagnostics::default(), true);

        assert!(
            message.contains("pane observation capture was truncated"),
            "{message}"
        );
    }
}
