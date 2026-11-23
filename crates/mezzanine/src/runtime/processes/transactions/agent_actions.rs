//! Agent shell transaction start and completion.

use super::super::{
    ManagedShellHandoffEffect, ManagedShellHandoffEvent, ManagedShellHandoffIdentity,
    ManagedShellKind, ManagedShellSettlementRenderPolicy, PaneProcessIoEffect,
    RuntimeForeignShellBootstrapPhase, RuntimePendingAgentSubshellStartObservation,
    RuntimePendingDeferredForeignTransactionEnd, RuntimeSideEffect, reduce_managed_shell_handoff,
};
use super::{
    ActionContentBlock, ActionResult, ActionStatus, AgentActionPayload, AgentTurnState,
    ApplyPatchTransactionPhase, EventKind, HookEvent, MezError, PaneReadinessState, Result,
    RunningShellTransactionKind, RuntimePaneEnvironmentAuthorityUnavailableReason,
    RuntimeSessionService, RuntimeShellTransactionActionFailure, apply_patch_transaction_phase,
    current_unix_millis, decode_shell_output_transport_with_diagnostics, json_escape,
    local_action_plan, postprocess_shell_action_success_output,
    runtime_agent_turn_state_from_action_results, runtime_agent_turn_state_name,
    runtime_execution_ready_for_provider_continuation, runtime_post_shell_hook_payload,
    runtime_running_shell_transaction_kind_name, shell_action_failure_diagnostic,
    shell_command_result_content,
};
use crate::runtime::render::RuntimeAgentShellPreviewOwner;
use mez_agent::semantic_patch_planning::{
    APPLY_PATCH_RESULT_MARKER, ApplyPatchFileOutcome, parse_apply_patch_file_outcomes,
};

/// Additional facts used while settling one observed shell transaction.
struct ShellTransactionSettlement<'a> {
    /// Exit status reported by the pane transaction.
    exit_code: i32,
    /// Optional sandbox assessment retained for model recovery.
    sandbox_assessment: Option<&'a mez_agent::SandboxFailureAssessment>,
    /// Backend that produced the retained assessment, when present.
    sandbox_backend: Option<crate::runtime::SandboxBackend>,
    /// Whether foreign identity settlement must be recorded for the deferred
    /// pass instead of running inline under the pane-output observation frame.
    defer_foreign_settlement: bool,
}

fn is_budget_claimed_pane_transaction(kind: &RunningShellTransactionKind) -> bool {
    matches!(
        kind,
        RunningShellTransactionKind::PathResolution {
            budget_claimed: true,
            ..
        }
    ) || kind.requires_exact_pane_delivery()
}

fn receiver_rebases_timeout(kind: &RunningShellTransactionKind) -> bool {
    *kind != RunningShellTransactionKind::ReadinessProbe
        && !is_budget_claimed_pane_transaction(kind)
}

fn budget_receiver_deadline_elapsed(
    transaction: &crate::runtime::RunningShellTransactionRef,
    now: u64,
) -> bool {
    is_budget_claimed_pane_transaction(&transaction.kind)
        && super::runtime_shell_transaction_effective_timeout_ms(transaction)
            .is_none_or(|timeout| now.saturating_sub(transaction.started_at_unix_ms) >= timeout)
}

impl RuntimeSessionService {
    /// Foreign or late callbacks cannot consume staged protocol state or
    /// report a violation against the original transaction's pane.
    fn staged_probe_ignores_callback(
        &self,
        transaction: &crate::runtime::RunningShellTransactionRef,
        output_pane_id: &str,
        marker: &str,
        now: u64,
    ) -> bool {
        is_budget_claimed_pane_transaction(&transaction.kind)
            && (transaction.pane_id != output_pane_id
                || !self.shell_input_lease_is_current(marker)
                || (matches!(
                    transaction.kind,
                    RunningShellTransactionKind::BudgetAgentAction { .. }
                ) && !self
                    .process
                    .shell_transaction_input_leases
                    .contains_key(marker))
                || budget_receiver_deadline_elapsed(transaction, now))
    }

    /// Applies one versioned shell-neutral adapter event.
    pub(crate) fn observe_managed_shell_protocol_event(
        &mut self,
        output_pane_id: &str,
        version: u16,
        shell: mez_terminal::ManagedShellAdapter,
        token: &str,
        event: &mez_terminal::ManagedShellProtocolEvent,
    ) -> Result<usize> {
        if version != mez_terminal::MANAGED_SHELL_PROTOCOL_VERSION {
            return Ok(0);
        }
        if self
            .process
            .pane_foreign_shell_boundaries
            .contains_key(output_pane_id)
        {
            return match event {
                mez_terminal::ManagedShellProtocolEvent::EditorClearRequested { marker }
                    if self.active_managed_shell_token_matches(output_pane_id, shell, token) =>
                {
                    self.observe_managed_shell_editor_clear_requested(
                        output_pane_id,
                        match shell {
                            mez_terminal::ManagedShellAdapter::Fish => ManagedShellKind::Fish,
                            mez_terminal::ManagedShellAdapter::Zsh => ManagedShellKind::Zsh,
                            mez_terminal::ManagedShellAdapter::Bash
                            | mez_terminal::ManagedShellAdapter::Posix => return Ok(0),
                        },
                        marker.as_deref(),
                    )
                }
                mez_terminal::ManagedShellProtocolEvent::EditorCleared { marker }
                    if self.active_managed_shell_token_matches(output_pane_id, shell, token) =>
                {
                    self.observe_managed_shell_editor_cleared(
                        output_pane_id,
                        match shell {
                            mez_terminal::ManagedShellAdapter::Fish => ManagedShellKind::Fish,
                            mez_terminal::ManagedShellAdapter::Zsh => ManagedShellKind::Zsh,
                            mez_terminal::ManagedShellAdapter::Bash
                            | mez_terminal::ManagedShellAdapter::Posix => return Ok(0),
                        },
                        marker.as_deref(),
                    )
                }
                mez_terminal::ManagedShellProtocolEvent::EditorHeld { marker }
                    if self.active_managed_shell_token_matches(output_pane_id, shell, token) =>
                {
                    self.observe_managed_shell_editor_held(
                        output_pane_id,
                        match shell {
                            mez_terminal::ManagedShellAdapter::Fish => ManagedShellKind::Fish,
                            mez_terminal::ManagedShellAdapter::Zsh => ManagedShellKind::Zsh,
                            mez_terminal::ManagedShellAdapter::Bash
                            | mez_terminal::ManagedShellAdapter::Posix => return Ok(0),
                        },
                        token,
                        marker,
                    )
                }
                mez_terminal::ManagedShellProtocolEvent::ReceiverAwaiting
                    if matches!(
                        shell,
                        mez_terminal::ManagedShellAdapter::Fish
                            | mez_terminal::ManagedShellAdapter::Zsh
                    ) && self.active_managed_shell_token_matches(
                        output_pane_id,
                        shell,
                        token,
                    ) =>
                {
                    self.observe_managed_shell_receiver_awaiting(
                        output_pane_id,
                        match shell {
                            mez_terminal::ManagedShellAdapter::Fish => ManagedShellKind::Fish,
                            mez_terminal::ManagedShellAdapter::Zsh => ManagedShellKind::Zsh,
                            mez_terminal::ManagedShellAdapter::Bash
                            | mez_terminal::ManagedShellAdapter::Posix => return Ok(0),
                        },
                        token,
                    )
                }
                mez_terminal::ManagedShellProtocolEvent::FrameAdmitted { marker }
                    if self.active_managed_shell_token_matches(output_pane_id, shell, token) =>
                {
                    self.observe_shell_receiver_ready(output_pane_id, token, marker)
                }
                mez_terminal::ManagedShellProtocolEvent::ChildInstalled { marker }
                    if self
                        .process
                        .pane_foreign_shell_boundaries
                        .get(output_pane_id)
                        .is_some_and(|boundary| boundary.child_shell == Some(shell))
                        && self
                            .foreign_child_token_for_pane(output_pane_id)
                            .is_some_and(|expected| expected.as_str() == token) =>
                {
                    // Token equality is in-band admission, not attestation. The
                    // dependency-free staging payload carrying this token is typed
                    // into the same PTY, so whatever owns the pane can read and
                    // replay it. Environment and path authority stay withheld for
                    // every dependency-free handoff regardless of this admission.
                    self.observe_shell_receiver_installed(output_pane_id, token, marker)
                }
                mez_terminal::ManagedShellProtocolEvent::ChildPromptReady { marker }
                    if shell == mez_terminal::ManagedShellAdapter::Fish
                        && self.active_managed_shell_token_matches(
                            output_pane_id,
                            shell,
                            token,
                        ) =>
                {
                    self.observe_managed_fish_child_prompt_ready(output_pane_id, marker)
                }
                mez_terminal::ManagedShellProtocolEvent::ReceiverRejected {
                    marker: Some(marker),
                    reason,
                } if shell == mez_terminal::ManagedShellAdapter::Bash
                    && self.active_bash_receiver_token_matches(output_pane_id, token) =>
                {
                    self.observe_shell_receiver_rejected(
                        output_pane_id,
                        marker,
                        "foreign-bash-receiver-rejected",
                        format!("managed foreign Bash receiver rejected admission ({reason})"),
                    )
                }
                mez_terminal::ManagedShellProtocolEvent::ParentReady {
                    marker,
                    outcome,
                    exit_code,
                    proof: None,
                } if matches!(
                    shell,
                    mez_terminal::ManagedShellAdapter::Fish
                        | mez_terminal::ManagedShellAdapter::Zsh
                ) && self.active_managed_shell_token_matches(output_pane_id, shell, token) =>
                {
                    self.observe_foreign_fish_or_zsh_parent_ready(
                        output_pane_id,
                        shell,
                        token,
                        marker,
                        *outcome,
                        *exit_code,
                    )
                }
                mez_terminal::ManagedShellProtocolEvent::ParentReady {
                    marker,
                    outcome,
                    exit_code,
                    proof,
                } if shell == mez_terminal::ManagedShellAdapter::Bash
                    && self.active_bash_receiver_token_matches(output_pane_id, token) =>
                {
                    if let Some(proof) = proof {
                        self.observe_managed_shell_parent_ready(
                            output_pane_id,
                            ManagedShellKind::Bash,
                            token,
                            marker,
                            Some(proof),
                        )
                    } else if matches!(
                        outcome,
                        mez_terminal::ManagedShellParentOutcome::Completed
                            | mez_terminal::ManagedShellParentOutcome::SourceFailed
                    ) {
                        self.observe_shell_receiver_complete(
                            output_pane_id,
                            token,
                            marker,
                            *exit_code,
                        )
                    } else {
                        Ok(0)
                    }
                }
                _ => Ok(0),
            };
        }
        if shell == mez_terminal::ManagedShellAdapter::Posix {
            if !self.active_managed_shell_token_matches(output_pane_id, shell, token) {
                return Ok(0);
            }
            return match event {
                mez_terminal::ManagedShellProtocolEvent::AdapterAvailable { trigger: None } => Ok(
                    usize::from(self.begin_managed_agent_surface_bootstrap(output_pane_id)?),
                ),
                mez_terminal::ManagedShellProtocolEvent::AdapterUnavailable { reason } => {
                    self.fail_runtime_agent_surface_startup(output_pane_id, reason)?;
                    Ok(1)
                }
                _ => Ok(0),
            };
        }
        let managed_shell = match shell {
            mez_terminal::ManagedShellAdapter::Bash
                if self
                    .bash_receiver_token_for_pane(output_pane_id)
                    .is_some_and(|expected| expected.as_str() == token) =>
            {
                ManagedShellKind::Bash
            }
            mez_terminal::ManagedShellAdapter::Fish
                if self
                    .fish_receiver_token_for_pane(output_pane_id)
                    .is_some_and(|expected| expected.as_str() == token) =>
            {
                ManagedShellKind::Fish
            }
            mez_terminal::ManagedShellAdapter::Zsh
                if self
                    .zsh_history_token_for_pane(output_pane_id)
                    .is_some_and(|expected| expected.as_str() == token) =>
            {
                ManagedShellKind::Zsh
            }
            _ => return Ok(0),
        };
        match event {
            mez_terminal::ManagedShellProtocolEvent::AdapterAvailable { trigger } => {
                if managed_shell == ManagedShellKind::Zsh {
                    let Some(trigger) = trigger.as_deref() else {
                        return Ok(0);
                    };
                    return self.observe_zsh_shell_receiver_available(
                        output_pane_id,
                        token,
                        trigger,
                    );
                }
                if managed_shell == ManagedShellKind::Fish {
                    let Some(primary_process_id) =
                        self.primary_pid_for_live_pane_process(output_pane_id)
                    else {
                        return Ok(0);
                    };
                    let newly_ready = matches!(
                        self.process.pane_fish_admissions.get(output_pane_id),
                        Some(crate::runtime::processes::RuntimeManagedFishAdmission::Pending {
                            primary_process_id: expected,
                        }) if *expected == primary_process_id
                    );
                    let already_ready = matches!(
                        self.process.pane_fish_admissions.get(output_pane_id),
                        Some(crate::runtime::processes::RuntimeManagedFishAdmission::AwaitingPrompt {
                            primary_process_id: expected,
                            ..
                        }) if *expected == primary_process_id
                    ) || matches!(
                        self.process.pane_fish_admissions.get(output_pane_id),
                        Some(crate::runtime::processes::RuntimeManagedFishAdmission::Ready {
                            primary_process_id: expected,
                            ..
                        }) if *expected == primary_process_id
                    );
                    if !newly_ready && !already_ready {
                        return Ok(0);
                    }
                    if newly_ready {
                        self.process.pane_fish_admissions.insert(
                            output_pane_id.to_string(),
                            crate::runtime::processes::RuntimeManagedFishAdmission::AwaitingPrompt {
                                primary_process_id,
                                version,
                            },
                        );
                    }
                    return Ok(1);
                }
                let Some(primary_process_id) =
                    self.primary_pid_for_live_pane_process(output_pane_id)
                else {
                    return Ok(0);
                };
                let admission_matches = matches!(
                    self.process.pane_bash_admissions.get(output_pane_id),
                    Some(crate::runtime::processes::RuntimeManagedBashAdmission::Pending {
                        primary_process_id: expected,
                        ..
                    }) if *expected == primary_process_id
                );
                if !admission_matches {
                    return Ok(0);
                }
                self.process.pane_bash_admissions.insert(
                    output_pane_id.to_string(),
                    crate::runtime::processes::RuntimeManagedBashAdmission::Ready {
                        primary_process_id,
                        version,
                    },
                );
                if self.begin_managed_agent_surface_bootstrap(output_pane_id)? {
                    return Ok(1);
                }
                if self.agent_subshell_entry_is_deferred(output_pane_id) {
                    let _ = self.enter_agent_subshell_if_needed(output_pane_id)?;
                }
                Ok(1)
            }
            mez_terminal::ManagedShellProtocolEvent::AdapterUnavailable { reason } => {
                if managed_shell == ManagedShellKind::Zsh {
                    return self.observe_zsh_shell_receiver_unavailable(
                        output_pane_id,
                        token,
                        reason,
                    );
                }
                Ok(0)
            }
            mez_terminal::ManagedShellProtocolEvent::ReceiverAwaiting => {
                if matches!(
                    managed_shell,
                    ManagedShellKind::Fish | ManagedShellKind::Zsh
                ) {
                    return self.observe_managed_shell_receiver_awaiting(
                        output_pane_id,
                        managed_shell,
                        token,
                    );
                }
                Ok(0)
            }
            mez_terminal::ManagedShellProtocolEvent::EditorClearRequested { marker } => self
                .observe_managed_shell_editor_clear_requested(
                    output_pane_id,
                    managed_shell,
                    marker.as_deref(),
                ),
            mez_terminal::ManagedShellProtocolEvent::EditorCleared { marker } => self
                .observe_managed_shell_editor_cleared(
                    output_pane_id,
                    managed_shell,
                    marker.as_deref(),
                ),
            mez_terminal::ManagedShellProtocolEvent::FrameAdmitted { marker } => {
                if matches!(
                    managed_shell,
                    ManagedShellKind::Fish | ManagedShellKind::Zsh
                ) && self
                    .process
                    .pane_managed_shell_handoffs
                    .get(output_pane_id)
                    .is_some_and(|handoff| {
                        handoff.shell() == managed_shell
                            && handoff.identity().marker == *marker
                            && handoff.exit_requested()
                    })
                {
                    return self.observe_managed_shell_frame_admitted_cancellation(
                        output_pane_id,
                        managed_shell,
                        token,
                        marker,
                    );
                }
                self.observe_shell_receiver_ready(output_pane_id, token, marker)
            }
            mez_terminal::ManagedShellProtocolEvent::ChildInstalled { marker } => {
                self.observe_shell_receiver_installed(output_pane_id, token, marker)
            }
            mez_terminal::ManagedShellProtocolEvent::ChildPromptReady { marker }
                if managed_shell == ManagedShellKind::Fish =>
            {
                self.observe_managed_fish_child_prompt_ready(output_pane_id, marker)
            }
            mez_terminal::ManagedShellProtocolEvent::ParentReady {
                marker,
                outcome,
                exit_code,
                proof,
            } => {
                if matches!(
                    managed_shell,
                    ManagedShellKind::Fish | ManagedShellKind::Zsh
                ) && proof.is_none()
                {
                    self.observe_managed_shell_parent_ready(
                        output_pane_id,
                        managed_shell,
                        token,
                        marker,
                        None,
                    )
                } else if managed_shell == ManagedShellKind::Bash
                    && let Some(proof) = proof
                {
                    self.observe_managed_shell_parent_ready(
                        output_pane_id,
                        ManagedShellKind::Bash,
                        token,
                        marker,
                        Some(proof),
                    )
                } else if managed_shell == ManagedShellKind::Bash
                    && matches!(
                        outcome,
                        mez_terminal::ManagedShellParentOutcome::Completed
                            | mez_terminal::ManagedShellParentOutcome::SourceFailed
                    )
                {
                    self.observe_shell_receiver_complete(output_pane_id, token, marker, *exit_code)
                } else {
                    Ok(0)
                }
            }
            mez_terminal::ManagedShellProtocolEvent::ReceiverRejected {
                marker: Some(marker),
                reason,
            } => self.observe_shell_receiver_rejected(
                output_pane_id,
                marker,
                "managed-receiver-rejected",
                format!("managed {shell:?} receiver rejected admission ({reason})"),
            ),
            mez_terminal::ManagedShellProtocolEvent::EditorHeld { marker } => {
                if matches!(
                    managed_shell,
                    ManagedShellKind::Fish | ManagedShellKind::Zsh
                ) {
                    return self.observe_managed_shell_editor_held(
                        output_pane_id,
                        managed_shell,
                        token,
                        marker,
                    );
                }
                let Some(handoff) = self
                    .process
                    .pane_managed_shell_handoffs
                    .get_mut(output_pane_id)
                else {
                    return Ok(0);
                };
                if handoff.shell() != managed_shell {
                    return Ok(0);
                }
                let transition = reduce_managed_shell_handoff(
                    handoff,
                    ManagedShellHandoffEvent::EditorHeld {
                        marker: marker.clone(),
                    },
                );
                Ok(usize::from(transition.applied))
            }
            mez_terminal::ManagedShellProtocolEvent::ReceiverRejected { marker: None, .. }
            | mez_terminal::ManagedShellProtocolEvent::ChildPromptReady { .. }
            | mez_terminal::ManagedShellProtocolEvent::ChildExited { .. } => Ok(0),
        }
    }

    /// Applies one authenticated managed-Fish post-bootstrap prompt event.
    fn observe_managed_fish_child_prompt_ready(
        &mut self,
        pane_id: &str,
        marker: &str,
    ) -> Result<usize> {
        let Some(exit_requested) = self.mark_managed_fish_child_prompt_ready(pane_id, marker)
        else {
            return Ok(0);
        };
        if exit_requested && self.request_managed_shell_handoff_exit(pane_id)? {
            return Ok(2);
        }
        Ok(1)
    }

    /// Routes foreign Fish/Zsh restoration to its identity or child-handoff owner.
    fn observe_foreign_fish_or_zsh_parent_ready(
        &mut self,
        pane_id: &str,
        shell: mez_terminal::ManagedShellAdapter,
        token: &str,
        marker: &str,
        outcome: mez_terminal::ManagedShellParentOutcome,
        exit_code: i32,
    ) -> Result<usize> {
        let identity_owned = self
            .process
            .pane_foreign_shell_boundaries
            .get(pane_id)
            .is_some_and(|boundary| {
                boundary.phase == RuntimeForeignShellBootstrapPhase::IdentityProbing
                    && boundary.identity_marker.as_deref() == Some(marker)
            });
        if identity_owned {
            return self.observe_foreign_identity_parent_ready(
                pane_id, shell, token, marker, outcome, exit_code,
            );
        }
        if !matches!(
            outcome,
            mez_terminal::ManagedShellParentOutcome::Completed
                | mez_terminal::ManagedShellParentOutcome::SourceFailed
        ) {
            return Ok(0);
        }
        let shell = match shell {
            mez_terminal::ManagedShellAdapter::Fish => ManagedShellKind::Fish,
            mez_terminal::ManagedShellAdapter::Zsh => ManagedShellKind::Zsh,
            mez_terminal::ManagedShellAdapter::Bash | mez_terminal::ManagedShellAdapter::Posix => {
                return Ok(0);
            }
        };
        self.observe_managed_shell_parent_ready(pane_id, shell, token, marker, None)
    }

    /// Settles one Fish or Zsh identity transaction after native editor restoration.
    fn observe_foreign_identity_parent_ready(
        &mut self,
        pane_id: &str,
        shell: mez_terminal::ManagedShellAdapter,
        token: &str,
        marker: &str,
        outcome: mez_terminal::ManagedShellParentOutcome,
        exit_code: i32,
    ) -> Result<usize> {
        if !matches!(
            outcome,
            mez_terminal::ManagedShellParentOutcome::Completed
                | mez_terminal::ManagedShellParentOutcome::SourceFailed
        ) {
            return Ok(0);
        }
        let matches_identity = self
            .process
            .pane_foreign_shell_boundaries
            .get(pane_id)
            .is_some_and(|boundary| {
                boundary.phase == RuntimeForeignShellBootstrapPhase::IdentityProbing
                    && boundary.identity_marker.as_deref() == Some(marker)
            });
        if !matches_identity || !self.active_managed_shell_token_matches(pane_id, shell, token) {
            return Ok(0);
        }
        if self
            .process
            .pane_managed_shell_handoffs
            .get(pane_id)
            .is_none_or(|handoff| handoff.identity().marker != marker)
        {
            return Ok(0);
        }
        self.process.pane_managed_shell_handoffs.remove(pane_id);
        if let Some(boundary) = self.process.pane_foreign_shell_boundaries.get_mut(pane_id) {
            boundary.identity_marker = None;
        }
        self.observe_shell_receiver_complete(pane_id, token, marker, exit_code)
    }

    /// Releases a trigger-only post-repaint confirmation stage.
    fn observe_managed_shell_editor_clear_requested(
        &mut self,
        output_pane_id: &str,
        shell: ManagedShellKind,
        marker: Option<&str>,
    ) -> Result<usize> {
        if !matches!(shell, ManagedShellKind::Fish | ManagedShellKind::Zsh) {
            return Ok(0);
        }
        let Some(handoff) = self.process.pane_managed_shell_handoffs.get(output_pane_id) else {
            return Ok(0);
        };
        if handoff.shell() != shell || !handoff.editor_clear_is_pending() {
            return Ok(0);
        }
        let expected_marker = handoff.identity().marker.clone();
        if shell == ManagedShellKind::Fish && marker != Some(expected_marker.as_str()) {
            return Ok(0);
        }
        if shell == ManagedShellKind::Zsh && marker.is_some() {
            return Ok(0);
        }
        if !self.shell_input_lease_is_current(&expected_marker) {
            return Ok(0);
        }
        if shell == ManagedShellKind::Zsh {
            let Some(trigger) = self.active_zsh_trigger_for_pane(output_pane_id) else {
                return Ok(0);
            };
            if let Err(error) =
                self.write_runtime_pane_shell_input(output_pane_id, trigger.input().as_bytes())
            {
                self.fail_shell_transactions_for_pane_write_failure(
                    output_pane_id,
                    error.message(),
                )?;
                return Err(error);
            }
            return Ok(1);
        }
        let Some(transaction) = self
            .process
            .running_shell_transactions
            .get(&expected_marker)
            .cloned()
        else {
            return Ok(0);
        };
        let confirmation = self
            .process
            .shell_receiver_pending_payloads
            .get_mut(&expected_marker)
            .and_then(std::collections::VecDeque::pop_front);
        let Some(confirmation) = confirmation else {
            return self.fail_shell_transaction_protocol_violation(
                &expected_marker,
                transaction,
                "managed-editor-clear-without-confirmation",
                "managed Fish clear request has no pending trigger-only confirmation",
            );
        };
        if self
            .process
            .shell_receiver_pending_payloads
            .get(&expected_marker)
            .is_none_or(|pending| pending.len() < 2)
        {
            return self.fail_shell_transaction_protocol_violation(
                &expected_marker,
                transaction,
                "managed-editor-clear-without-staged-frame",
                "managed Fish clear confirmation has no pending BEGIN and DATA/END stages",
            );
        }
        let confirmation_len = confirmation.bytes.len();
        if let Err(error) =
            self.write_leased_shell_payload(&expected_marker, output_pane_id, confirmation)
        {
            self.settle_shell_delivery_enqueue_failure(
                output_pane_id,
                &expected_marker,
                error.message(),
            )?;
            return Err(error);
        }
        self.append_agent_trace_turn_event(
            output_pane_id,
            &transaction.turn_id,
            &format!(
                "managed_shell editor_clear_requested shell=Fish marker={expected_marker} confirmation_bytes={confirmation_len}"
            ),
        )?;
        Ok(1)
    }

    /// Exposes one authenticated native-editor clear before receiver traffic is hidden.
    fn observe_managed_shell_editor_cleared(
        &mut self,
        output_pane_id: &str,
        shell: ManagedShellKind,
        marker: Option<&str>,
    ) -> Result<usize> {
        if !matches!(shell, ManagedShellKind::Fish | ManagedShellKind::Zsh) {
            return Ok(0);
        }
        let Some(handoff) = self.process.pane_managed_shell_handoffs.get(output_pane_id) else {
            return Ok(0);
        };
        if handoff.shell() != shell {
            return Ok(0);
        }
        let expected_marker = handoff.identity().marker.clone();
        if shell == ManagedShellKind::Fish && marker != Some(expected_marker.as_str()) {
            return Ok(0);
        }
        if shell == ManagedShellKind::Zsh && marker.is_some() {
            return Ok(0);
        }
        if !self.shell_input_lease_is_current(&expected_marker) {
            return Ok(0);
        }
        let Some(handoff) = self
            .process
            .pane_managed_shell_handoffs
            .get_mut(output_pane_id)
        else {
            return Ok(0);
        };
        let transition = reduce_managed_shell_handoff(
            handoff,
            ManagedShellHandoffEvent::EditorCleared {
                marker: expected_marker,
            },
        );
        if !transition.applied {
            return Ok(0);
        }
        self.discard_unsubmitted_process_input(output_pane_id);
        if shell == ManagedShellKind::Zsh {
            let Some(trigger) = self.active_zsh_trigger_for_pane(output_pane_id) else {
                return Ok(0);
            };
            if let Err(error) =
                self.write_runtime_pane_shell_input(output_pane_id, trigger.input().as_bytes())
            {
                self.fail_shell_transactions_for_pane_write_failure(
                    output_pane_id,
                    error.message(),
                )?;
                return Err(error);
            }
        }
        Ok(1)
    }

    /// Releases an authenticated BEGIN stage after native editor hold.
    fn observe_managed_shell_editor_held(
        &mut self,
        output_pane_id: &str,
        shell: ManagedShellKind,
        token: &str,
        marker: &str,
    ) -> Result<usize> {
        if !self.shell_input_lease_is_current(marker) {
            return Ok(0);
        }
        let Some(transaction) = self.process.running_shell_transactions.get(marker).cloned() else {
            return Ok(0);
        };
        let token_matches = match shell {
            ManagedShellKind::Fish => self.active_managed_shell_token_matches(
                output_pane_id,
                mez_terminal::ManagedShellAdapter::Fish,
                token,
            ),
            ManagedShellKind::Zsh => self.active_managed_shell_token_matches(
                output_pane_id,
                mez_terminal::ManagedShellAdapter::Zsh,
                token,
            ),
            ManagedShellKind::Bash => false,
        };
        if transaction.pane_id != output_pane_id || !token_matches {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "managed-editor-held-metadata-mismatch",
                "managed-shell editor-held metadata does not match runtime dispatch state",
            );
        }
        let transition = {
            let Some(handoff) = self
                .process
                .pane_managed_shell_handoffs
                .get_mut(output_pane_id)
            else {
                return Ok(0);
            };
            if handoff.shell() != shell {
                return Ok(0);
            }
            reduce_managed_shell_handoff(
                handoff,
                ManagedShellHandoffEvent::EditorHeld {
                    marker: marker.to_string(),
                },
            )
        };
        if !transition.applied {
            return Ok(0);
        }
        let admission = self
            .process
            .shell_receiver_pending_payloads
            .get_mut(marker)
            .and_then(std::collections::VecDeque::pop_front);
        let Some(admission) = admission else {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "managed-editor-held-before-admission",
                "managed shell held its editor without a pending frame admission stage",
            );
        };
        if self
            .process
            .shell_receiver_pending_payloads
            .get(marker)
            .is_none_or(std::collections::VecDeque::is_empty)
        {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "managed-editor-held-without-payload",
                "managed-shell frame admission has no pending DATA and END payload",
            );
        }
        let admission_len = admission.bytes.len();
        if let Err(error) = self.write_leased_shell_payload(marker, output_pane_id, admission) {
            self.settle_shell_delivery_enqueue_failure(output_pane_id, marker, error.message())?;
            return Ok(0);
        }
        self.append_agent_trace_turn_event(
            output_pane_id,
            &transaction.turn_id,
            &format!(
                "managed_shell editor_held shell={shell:?} marker={marker} admission_bytes={admission_len}"
            ),
        )?;
        Ok(1)
    }

    /// Cancels a managed frame after BEGIN admission but before DATA delivery.
    fn observe_managed_shell_frame_admitted_cancellation(
        &mut self,
        output_pane_id: &str,
        shell: ManagedShellKind,
        token: &str,
        marker: &str,
    ) -> Result<usize> {
        if !self.shell_input_lease_is_current(marker) {
            return Ok(0);
        }
        let Some(transaction) = self.process.running_shell_transactions.get(marker).cloned() else {
            return Ok(0);
        };
        let token_matches = match shell {
            ManagedShellKind::Fish => self.fish_receiver_token_for_pane(output_pane_id),
            ManagedShellKind::Zsh => self.zsh_history_token_for_pane(output_pane_id),
            ManagedShellKind::Bash => None,
        }
        .is_some_and(|expected| expected.as_str() == token);
        if !token_matches {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "managed-frame-admitted-cancellation-metadata-mismatch",
                "managed-shell frame admission does not match deferred cancellation ownership",
            );
        }
        if transaction.pane_id != output_pane_id {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "managed-frame-admitted-cancellation-metadata-mismatch",
                "managed-shell frame admission does not match deferred cancellation ownership",
            );
        }
        let Some(handoff_after_request) = self
            .process
            .pane_managed_shell_handoffs
            .get(output_pane_id)
            .cloned()
        else {
            return Ok(0);
        };
        let mut handoff_after_admission = handoff_after_request;
        let admission = reduce_managed_shell_handoff(
            &mut handoff_after_admission,
            ManagedShellHandoffEvent::FrameAdmitted {
                marker: marker.to_string(),
            },
        );
        if !admission.applied {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "managed-frame-admitted-cancellation-phase-mismatch",
                "managed-shell frame admission reached cancellation outside its owned handoff phase",
            );
        }
        self.process
            .pane_managed_shell_handoffs
            .insert(output_pane_id.to_string(), handoff_after_admission.clone());
        if !self.complete_managed_shell_admission_cancellation(
            output_pane_id,
            handoff_after_admission,
        )? {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "managed-frame-admitted-cancellation-phase-mismatch",
                "managed-shell cancellation reached frame admission outside pre-DATA ownership",
            );
        }
        self.append_agent_trace_turn_event(
            output_pane_id,
            &transaction.turn_id,
            &format!(
                "managed_shell receiver_cancelled shell={shell:?} marker={marker} before_data=true"
            ),
        )?;
        Ok(1)
    }

    /// Re-enters ordinary shell settlement after an internal sandbox-failure
    /// assessment declines or cannot safely request an approval.
    pub(crate) fn settle_sandbox_failure_assessment_as_command_failure(
        &mut self,
        pending: crate::runtime::RuntimeSandboxFailureAssessment,
        reason: &str,
        assessment: Option<&mez_agent::SandboxFailureAssessment>,
    ) -> Result<()> {
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == pending.transaction.turn_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("sandbox assessment turn is unavailable"))?;
        self.append_agent_trace_turn_event(
            &pending.transaction.pane_id,
            &pending.transaction.turn_id,
            &format!(
                "sandbox_failure_assessment settled action={} reason={} automatic_replay=false",
                pending.action_id, reason
            ),
        )?;
        self.process
            .running_shell_transactions
            .insert(pending.marker.clone(), pending.transaction.clone());
        let _ = self.observe_agent_shell_transaction_end_with_sandbox_assessment(
            &pending.transaction.pane_id,
            &pending.marker,
            &pending.transaction.turn_id,
            &turn.agent_id,
            &pending.transaction.pane_id,
            ShellTransactionSettlement {
                exit_code: pending.exit_code,
                sandbox_assessment: assessment,
                sandbox_backend: Some(pending.backend),
                defer_foreign_settlement: false,
            },
        )?;
        Ok(())
    }

    /// Sends any deferred transaction payload after the shell wrapper receiver
    /// has started.
    pub(crate) fn observe_agent_shell_transaction_start(
        &mut self,
        output_pane_id: &str,
        marker: &str,
        turn_id: &str,
        _agent_id: &str,
        pane_id: &str,
    ) -> Result<usize> {
        if !self.shell_input_lease_is_current(marker) {
            return Ok(0);
        }
        let Some(transaction) = self.process.running_shell_transactions.get(marker).cloned() else {
            return Ok(0);
        };
        if self.staged_probe_ignores_callback(
            &transaction,
            output_pane_id,
            marker,
            current_unix_millis(),
        ) {
            return Ok(0);
        }
        if transaction.turn_id != turn_id
            || transaction.pane_id != pane_id
            || output_pane_id != pane_id
        {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "start-marker-metadata-mismatch",
                "shell transaction start marker metadata does not match runtime dispatch state",
            );
        }
        if self
            .process
            .shell_transaction_started_markers
            .contains(marker)
        {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "duplicate-start-marker",
                "shell transaction emitted a duplicate start marker",
            );
        }
        self.process
            .shell_transaction_started_markers
            .insert(marker.to_string());
        if transaction.kind == RunningShellTransactionKind::Bootstrap
            && self.observe_agent_subshell_bootstrap_start(pane_id, marker)
        {
            return Ok(1);
        }
        if self
            .process
            .shell_transaction_payload_receiver_ready_required
            .contains(marker)
        {
            return Ok(1);
        }
        self.release_agent_shell_transaction_payload_after_start(marker, pane_id)?;
        Ok(1)
    }

    /// Releases a Fish payload only after its correlated start and receiver-ready events.
    pub(crate) fn observe_shell_transaction_payload_receiver_ready(
        &mut self,
        output_pane_id: &str,
        marker: &str,
        turn_id: &str,
        _agent_id: &str,
        pane_id: &str,
    ) -> Result<usize> {
        if !self.shell_input_lease_is_current(marker) {
            return Ok(0);
        }
        let Some(transaction) = self.process.running_shell_transactions.get(marker).cloned() else {
            return Ok(0);
        };
        if self.staged_probe_ignores_callback(
            &transaction,
            output_pane_id,
            marker,
            current_unix_millis(),
        ) {
            return Ok(0);
        }
        if transaction.turn_id != turn_id
            || transaction.pane_id != pane_id
            || output_pane_id != pane_id
            || !self
                .process
                .shell_transaction_started_markers
                .contains(marker)
            || !self
                .process
                .shell_transaction_payload_receiver_ready_required
                .remove(marker)
        {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "payload-receiver-ready-metadata-mismatch",
                "Fish payload receiver-ready event does not match runtime dispatch state",
            );
        }
        self.release_agent_shell_transaction_payload_after_start(marker, pane_id)?;
        Ok(1)
    }

    /// Handles a rejection after the output pane's receiver token was checked.
    fn observe_shell_receiver_rejected(
        &mut self,
        output_pane_id: &str,
        marker: &str,
        boundary_state: &'static str,
        message: String,
    ) -> Result<usize> {
        let Some(transaction) = self.process.running_shell_transactions.get(marker).cloned() else {
            return Ok(0);
        };
        if self.staged_probe_ignores_callback(
            &transaction,
            output_pane_id,
            marker,
            current_unix_millis(),
        ) {
            return Ok(0);
        }
        self.fail_shell_transaction_protocol_violation(marker, transaction, boundary_state, message)
    }

    /// Releases authenticated managed-shell source frames after frame admission.
    pub(crate) fn observe_shell_receiver_ready(
        &mut self,
        output_pane_id: &str,
        token: &str,
        marker: &str,
    ) -> Result<usize> {
        if !self.shell_input_lease_is_current(marker) {
            return Ok(0);
        }
        let Some(transaction) = self.process.running_shell_transactions.get(marker).cloned() else {
            return Ok(0);
        };
        let now = current_unix_millis();
        if self.staged_probe_ignores_callback(&transaction, output_pane_id, marker, now) {
            // Leave the marker and deferred records to the original timer's cleanup.
            return Ok(0);
        }
        let receiver_token_matches = [
            mez_terminal::ManagedShellAdapter::Bash,
            mez_terminal::ManagedShellAdapter::Fish,
            mez_terminal::ManagedShellAdapter::Zsh,
        ]
        .into_iter()
        .any(|shell| self.active_managed_shell_token_matches(output_pane_id, shell, token));
        if transaction.pane_id != output_pane_id || !receiver_token_matches {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "receiver-ready-metadata-mismatch",
                "managed-shell frame admission metadata does not match runtime dispatch state",
            );
        }
        if transaction.kind.agent_action_id().is_some_and(|action_id| {
            !self.shell_action_occurrence_is_current(&transaction, action_id)
        }) {
            // The original marker still owns retirement, but a replaced
            // action cannot receive another frame from it.
            return Ok(0);
        }
        let payload = self
            .process
            .shell_receiver_pending_payloads
            .get_mut(marker)
            .and_then(std::collections::VecDeque::pop_front);
        let Some(payload) = payload else {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "unexpected-receiver-ready",
                "managed shell admitted a frame without pending private source records",
            );
        };
        if self
            .process
            .shell_receiver_pending_payloads
            .get(marker)
            .is_some_and(std::collections::VecDeque::is_empty)
        {
            self.process.shell_receiver_pending_payloads.remove(marker);
        }
        let payload_len = payload.bytes.len();
        if payload.receiver_acknowledgements {
            let acknowledgement_count = payload
                .bytes
                .split_inclusive(|byte| *byte == b'\n')
                .filter(|record| mez_mux::process::receiver_input_record_requires_ack(record))
                .count();
            self.process
                .shell_transaction_receiver_acknowledgements
                .insert(marker.to_string(), acknowledgement_count);
        }
        if receiver_rebases_timeout(&transaction.kind)
            && let Some(transaction) = self.process.running_shell_transactions.get_mut(marker)
        {
            transaction.started_at_unix_ms = now;
        }
        if let Err(error) = self.write_leased_shell_payload(marker, output_pane_id, payload) {
            self.settle_shell_delivery_enqueue_failure(output_pane_id, marker, error.message())?;
            return Ok(0);
        }
        if self
            .process
            .pane_managed_shell_handoffs
            .get(output_pane_id)
            .is_some_and(|handoff| handoff.identity().marker == marker)
        {
            self.mark_managed_shell_payload_released(output_pane_id, marker);
        }
        self.append_agent_trace_turn_event(
            output_pane_id,
            &transaction.turn_id,
            &format!("shell_receiver admitted marker={marker} bytes={payload_len}"),
        )?;
        Ok(1)
    }

    /// Records authenticated availability of a non-destructive managed-zsh trigger.
    pub(crate) fn observe_zsh_shell_receiver_available(
        &mut self,
        output_pane_id: &str,
        token: &str,
        trigger: &str,
    ) -> Result<usize> {
        if self
            .zsh_history_token_for_pane(output_pane_id)
            .is_none_or(|expected| expected.as_str() != token)
        {
            return Ok(0);
        }
        let Some(trigger) = mez_agent::ManagedZshTrigger::from_protocol_str(trigger) else {
            return Ok(0);
        };
        let Some(primary_process_id) = self.primary_pid_for_live_pane_process(output_pane_id)
        else {
            return Ok(0);
        };
        self.process.pane_zsh_admissions.insert(
            output_pane_id.to_string(),
            crate::runtime::processes::RuntimeManagedZshAdmission::Ready {
                primary_process_id,
                trigger,
            },
        );
        if self.begin_managed_agent_surface_bootstrap(output_pane_id)? {
            return Ok(1);
        }
        let _ =
            self.observe_passive_shell_prompt_candidate(output_pane_id, "managed-zsh-line-init")?;
        if self.agent_subshell_entry_is_deferred(output_pane_id)
            && self
                .agent_shell_store()
                .get(output_pane_id)
                .is_some_and(|session| {
                    session.visibility == mez_agent::AgentShellVisibility::Visible
                })
        {
            let _ = self.enter_agent_subshell_if_needed(output_pane_id)?;
        }
        Ok(1)
    }

    /// Records an authenticated managed-zsh admission failure without touching the parent shell.
    pub(crate) fn observe_zsh_shell_receiver_unavailable(
        &mut self,
        output_pane_id: &str,
        token: &str,
        reason: &str,
    ) -> Result<usize> {
        if self
            .zsh_history_token_for_pane(output_pane_id)
            .is_none_or(|expected| expected.as_str() != token)
        {
            return Ok(0);
        }
        self.process.pane_zsh_admissions.insert(
            output_pane_id.to_string(),
            crate::runtime::processes::RuntimeManagedZshAdmission::Unavailable {
                reason: reason.to_string(),
            },
        );
        if self.clear_deferred_agent_subshell_entry(output_pane_id) {
            self.append_agent_status_text_to_terminal_buffer(
                output_pane_id,
                &format!("agent: managed zsh integration unavailable ({reason})"),
            )?;
        }
        Ok(1)
    }

    /// Releases authenticated HOLD metadata after a managed editor starts its fixed receiver.
    fn observe_managed_shell_receiver_awaiting(
        &mut self,
        output_pane_id: &str,
        shell: ManagedShellKind,
        token: &str,
    ) -> Result<usize> {
        let adapter = match shell {
            ManagedShellKind::Fish => mez_terminal::ManagedShellAdapter::Fish,
            ManagedShellKind::Zsh => mez_terminal::ManagedShellAdapter::Zsh,
            ManagedShellKind::Bash => return Ok(0),
        };
        if !self.active_managed_shell_token_matches(output_pane_id, adapter, token) {
            return Ok(0);
        }
        let Some(marker) = self
            .process
            .pane_managed_shell_handoffs
            .get(output_pane_id)
            .filter(|handoff| handoff.shell() == shell)
            .map(|handoff| handoff.identity().marker.clone())
        else {
            return Ok(0);
        };
        if !self.shell_input_lease_is_current(&marker) {
            return Ok(0);
        }
        let Some(transaction) = self
            .process
            .running_shell_transactions
            .get(&marker)
            .cloned()
        else {
            return Ok(0);
        };
        if transaction.pane_id != output_pane_id {
            return self.fail_shell_transaction_protocol_violation(
                &marker,
                transaction,
                "managed-receiver-awaiting-pane-mismatch",
                "managed receiver-awaiting event does not match the pending subshell handoff",
            );
        }
        let payload = self
            .process
            .shell_receiver_pending_payloads
            .get_mut(&marker)
            .and_then(std::collections::VecDeque::pop_front);
        let Some(payload) = payload else {
            return self.fail_shell_transaction_protocol_violation(
                &marker,
                transaction,
                "unexpected-managed-receiver-awaiting",
                "managed receiver emitted awaiting without pending HOLD metadata",
            );
        };
        let remaining_stages = if shell == ManagedShellKind::Fish {
            3
        } else {
            2
        };
        if self
            .process
            .shell_receiver_pending_payloads
            .get(&marker)
            .is_none_or(|pending| pending.len() < remaining_stages)
        {
            return self.fail_shell_transaction_protocol_violation(
                &marker,
                transaction,
                "managed-receiver-awaiting-without-staged-frame",
                "managed HOLD metadata has incomplete pending receiver stages",
            );
        }
        let payload_len = payload.bytes.len();
        if let Err(error) = self.write_leased_shell_payload(&marker, output_pane_id, payload) {
            self.settle_shell_delivery_enqueue_failure(output_pane_id, &marker, error.message())?;
            return Err(error);
        }
        self.append_agent_trace_turn_event(
            output_pane_id,
            &transaction.turn_id,
            &format!(
                "managed_shell receiver_awaiting shell={shell:?} marker={marker} bytes={payload_len}"
            ),
        )?;
        Ok(1)
    }

    /// Releases a deferred agent-subshell bootstrap trigger after the managed
    /// child proves that its private receiver is installed and waiting.
    pub(crate) fn observe_shell_receiver_installed(
        &mut self,
        output_pane_id: &str,
        token: &str,
        marker: &str,
    ) -> Result<usize> {
        let Some(transaction) = self.process.running_shell_transactions.get(marker).cloned() else {
            return Ok(0);
        };
        let fish_receiver_installed = self.active_managed_shell_token_matches(
            output_pane_id,
            mez_terminal::ManagedShellAdapter::Fish,
            token,
        );
        let zsh_receiver_installed = self.active_managed_shell_token_matches(
            output_pane_id,
            mez_terminal::ManagedShellAdapter::Zsh,
            token,
        );
        let handoff_matches = self
            .process
            .pane_shell_handoffs
            .get(output_pane_id)
            .is_some_and(|handoff| handoff.bootstrap_marker.as_deref() == Some(marker));
        let receiver_token_matches = [
            mez_terminal::ManagedShellAdapter::Bash,
            mez_terminal::ManagedShellAdapter::Fish,
            mez_terminal::ManagedShellAdapter::Zsh,
        ]
        .into_iter()
        .any(|shell| self.active_managed_shell_token_matches(output_pane_id, shell, token));
        if transaction.pane_id != output_pane_id || !receiver_token_matches || !handoff_matches {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "receiver-installed-metadata-mismatch",
                "managed receiver-installed metadata does not match the pending subshell handoff",
            );
        }
        let managed_handoff_installed = self
            .process
            .pane_managed_shell_handoffs
            .get(output_pane_id)
            .is_some_and(|handoff| handoff.identity().marker == marker);
        let managed_exit_requested = if managed_handoff_installed {
            let Some(exit_requested) =
                self.mark_managed_shell_child_installed(output_pane_id, marker)
            else {
                return self.fail_shell_transaction_protocol_violation(
                    marker,
                    transaction,
                    "receiver-installed-phase-mismatch",
                    "managed receiver-installed event arrived outside source-delivery ownership",
                );
            };
            exit_requested
        } else {
            false
        };
        if managed_exit_requested {
            let Some(mut cancelled_bootstrap) =
                self.cancel_agent_subshell_bootstrap_for_exit(output_pane_id)
            else {
                return self.fail_shell_transaction_protocol_violation(
                    marker,
                    transaction,
                    "receiver-installed-exit-settlement-mismatch",
                    "managed child installation could not settle its deferred bootstrap on exit",
                );
            };
            self.enter_agent_subshell(output_pane_id);
            self.mark_agent_subshell_command_exit(output_pane_id.to_string());
            self.remember_hidden_shell_render_suppression(output_pane_id);
            self.remember_agent_subshell_exit_echo(output_pane_id);
            if fish_receiver_installed {
                cancelled_bootstrap.extend_from_slice(mez_agent::fish_agent_subshell_exit_input());
            } else {
                cancelled_bootstrap.extend_from_slice(b"exit\n");
            }
            self.write_runtime_pane_input(output_pane_id, &cancelled_bootstrap)?;
            return Ok(1);
        }
        let deferred_wrapper_exists = self
            .process
            .pane_shell_handoffs
            .get(output_pane_id)
            .is_some_and(|handoff| handoff.deferred_bootstrap_wrapper.is_some());
        if deferred_wrapper_exists {
            if let Some(instance) = self.adapter_owned_pane_process_instance(output_pane_id) {
                let observation_id = format!("{marker}:receiver-install:{}", instance.generation);
                self.process
                    .pending_agent_subshell_start_observations
                    .insert(
                        output_pane_id.to_string(),
                        RuntimePendingAgentSubshellStartObservation {
                            instance: instance.clone(),
                            observation_id: observation_id.clone(),
                            marker: marker.to_string(),
                            release_deferred_bootstrap_wrapper: true,
                        },
                    );
                self.persistence
                    .queue_pane_observation(RuntimeSideEffect::PaneProcessIo {
                        instance,
                        effect: PaneProcessIoEffect::ObserveForegroundProcess {
                            observation_id,
                            expected_process_group_id: None,
                        },
                    });
            } else {
                let process_group_id = self
                    .pane_foreground_process_group_observation(output_pane_id)
                    .0;
                self.record_agent_subshell_bootstrap_start_observation(
                    output_pane_id,
                    marker,
                    process_group_id,
                );
                self.release_deferred_agent_subshell_bootstrap_wrapper(output_pane_id, marker)?;
            }
        } else {
            let bootstrap_was_prebuffered = self
                .process
                .pane_foreign_shell_boundaries
                .get(output_pane_id)
                .is_some_and(|boundary| {
                    boundary.phase == RuntimeForeignShellBootstrapPhase::BootstrappingChild
                        && boundary.loader_ready
                        && boundary.loader_marker.is_some()
                });
            if !bootstrap_was_prebuffered {
                return self.fail_shell_transaction_protocol_violation(
                    marker,
                    transaction,
                    "unexpected-receiver-installed",
                    "managed child reported receiver installation without a deferred or prebuffered bootstrap trigger",
                );
            }
        }
        self.enter_agent_subshell(output_pane_id);
        if fish_receiver_installed || zsh_receiver_installed {
            self.mark_agent_subshell_command_exit(output_pane_id.to_string());
        } else {
            self.take_agent_subshell_command_exit(output_pane_id);
        }
        self.remember_hidden_shell_render_suppression(output_pane_id);
        Ok(1)
    }

    /// Sends the deferred bootstrap wrapper after the authenticated receiver's
    /// foreground process group has been captured for certification.
    pub(crate) fn release_deferred_agent_subshell_bootstrap_wrapper(
        &mut self,
        pane_id: &str,
        marker: &str,
    ) -> Result<()> {
        let wrapper = self
            .process
            .pane_shell_handoffs
            .get_mut(pane_id)
            .filter(|handoff| handoff.bootstrap_marker.as_deref() == Some(marker))
            .and_then(|handoff| handoff.deferred_bootstrap_wrapper.take());
        let Some(wrapper) = wrapper else {
            return Ok(());
        };
        if let Err(error) = self.write_runtime_pane_shell_input(pane_id, wrapper.as_bytes()) {
            self.fail_shell_transactions_for_pane_write_failure(pane_id, error.message())?;
            return Err(error);
        }
        self.record_bootstrap_sent(pane_id, marker)
    }

    /// Settles a managed receiver transaction only after callback cleanup completes.
    pub(crate) fn observe_shell_receiver_complete(
        &mut self,
        output_pane_id: &str,
        token: &str,
        marker: &str,
        receiver_exit_code: i32,
    ) -> Result<usize> {
        let Some(transaction) = self.process.running_shell_transactions.get(marker).cloned() else {
            return Ok(0);
        };
        if self.staged_probe_ignores_callback(
            &transaction,
            output_pane_id,
            marker,
            current_unix_millis(),
        ) {
            return Ok(0);
        }
        let receiver_token_matches = [
            mez_terminal::ManagedShellAdapter::Bash,
            mez_terminal::ManagedShellAdapter::Fish,
            mez_terminal::ManagedShellAdapter::Zsh,
        ]
        .into_iter()
        .any(|shell| self.active_managed_shell_token_matches(output_pane_id, shell, token));
        if transaction.pane_id != output_pane_id
            || !receiver_token_matches
            || !self
                .process
                .shell_receiver_completion_required
                .remove(marker)
        {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "receiver-complete-metadata-mismatch",
                "managed receiver-complete metadata does not match runtime dispatch state",
            );
        }
        if !self
            .process
            .shell_receiver_pending_ends
            .contains_key(marker)
        {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction,
                "receiver-complete-before-end",
                "managed receiver completed before the evaluated transaction emitted its end marker",
            );
        }
        if transaction.kind.agent_action_id().is_none_or(|action_id| {
            self.shell_action_occurrence_is_current(&transaction, action_id)
        }) {
            self.append_agent_trace_turn_event(
                output_pane_id,
                &transaction.turn_id,
                &format!(
                    "shell_receiver completed marker={marker} receiver_exit_code={receiver_exit_code}"
                ),
            )?;
        }
        // The inner end marker stays pending here; the reconciliation pump
        // settles the transaction off this deep observation stack.
        Ok(1)
    }

    /// Settles receiver-completed transactions whose end marker already arrived.
    ///
    /// The pane-output application frame calls this after the event handlers
    /// unwind, so the large transaction-end frame never stacks on top of the
    /// deep output-observation chain. The reconciliation pump uses the same
    /// helper for adapter-driven events.
    pub(crate) fn settle_ready_receiver_ends(&mut self) -> Result<usize> {
        let ready_ends = self
            .process
            .shell_receiver_pending_ends
            .iter()
            .filter(|(marker, _)| {
                !self
                    .process
                    .shell_receiver_completion_required
                    .contains(*marker)
            })
            .map(|(marker, end)| (marker.clone(), end.clone()))
            .collect::<Vec<_>>();
        let mut settled = 0usize;
        for (marker, (turn_id, agent_id, pane_id, exit_code)) in ready_ends {
            self.process.shell_receiver_pending_ends.remove(&marker);
            // The deferred entry point keeps ordinary agent-action ends inline
            // and records foreign identity/bootstrap ends for the
            // reconciliation pass, whose typed identity resolution must never
            // nest under the pane-output apply frame.
            settled = settled.saturating_add(
                self.observe_agent_shell_transaction_end_with_sandbox_assessment(
                    &pane_id,
                    &marker,
                    &turn_id,
                    &agent_id,
                    &pane_id,
                    ShellTransactionSettlement {
                        exit_code,
                        sandbox_assessment: None,
                        sandbox_backend: None,
                        defer_foreign_settlement: true,
                    },
                )?,
            );
        }
        Ok(settled)
    }

    /// Settles receiver-completed transactions owned by one pane after its
    /// output handlers have unwound.
    pub(crate) fn settle_ready_receiver_ends_for_pane(&mut self, pane_id: &str) -> Result<usize> {
        let ready_ends = self
            .process
            .shell_receiver_pending_ends
            .iter()
            .filter(|(marker, (_, _, end_pane_id, _))| {
                end_pane_id == pane_id
                    && !self
                        .process
                        .shell_receiver_completion_required
                        .contains(*marker)
            })
            .map(|(marker, end)| (marker.clone(), end.clone()))
            .collect::<Vec<_>>();
        let mut settled = 0usize;
        for (marker, (turn_id, agent_id, end_pane_id, exit_code)) in ready_ends {
            self.process.shell_receiver_pending_ends.remove(&marker);
            settled = settled.saturating_add(
                self.observe_agent_shell_transaction_end_with_sandbox_assessment(
                    &end_pane_id,
                    &marker,
                    &turn_id,
                    &agent_id,
                    &end_pane_id,
                    ShellTransactionSettlement {
                        exit_code,
                        sandbox_assessment: None,
                        sandbox_backend: None,
                        defer_foreign_settlement: true,
                    },
                )?,
            );
        }
        Ok(settled)
    }

    /// Defers only the matching Fish bootstrap while receiver cleanup still
    /// owns foreground input. The existing transaction deadline stays active.
    fn fish_bootstrap_end_awaits_prompt(&self, pane_id: &str, marker: &str) -> bool {
        self.process
            .running_shell_transactions
            .get(marker)
            .is_some_and(|transaction| {
                transaction.pane_id == pane_id
                    && transaction.kind == RunningShellTransactionKind::Bootstrap
            })
            && self
                .process
                .pane_managed_shell_handoffs
                .get(pane_id)
                .is_some_and(|handoff| {
                    handoff.identity().marker == marker && handoff.child_prompt_is_pending()
                })
    }

    /// Settles foreign transaction ends recorded by the pane-output frame.
    ///
    /// The identity-probe end and the bootstrap end both resolve typed shell
    /// identity evidence against the host kernel, so the pane-output
    /// observation frame records them instead of settling them inline and this
    /// pass runs the settlement after the observation handlers unwind.
    pub(crate) fn settle_deferred_foreign_transaction_ends(&mut self) -> Result<usize> {
        let mut settled = 0usize;
        // Drain one end at a time and keep every end that has not settled yet,
        // including the one that just failed: dropping the remainder would
        // strand their still-running transactions with no recorded end left to
        // settle them.
        let mut pending =
            std::mem::take(&mut self.process.pending_deferred_foreign_transaction_ends);
        while let Some((marker, end)) = pending.pop_first() {
            if self.fish_bootstrap_end_awaits_prompt(&end.output_pane_id, &marker) {
                self.process
                    .pending_deferred_foreign_transaction_ends
                    .insert(marker, end);
                continue;
            }
            match self.observe_agent_shell_transaction_end(
                &end.output_pane_id,
                &marker,
                &end.turn_id,
                &end.agent_id,
                &end.pane_id,
                end.exit_code,
            ) {
                Ok(observed) => settled = settled.saturating_add(observed),
                Err(error) => {
                    pending.insert(marker, end);
                    self.process
                        .pending_deferred_foreign_transaction_ends
                        .extend(pending);
                    return Err(error);
                }
            }
        }
        Ok(settled)
    }

    /// Settles deferred foreign transaction ends observed in one pane's output.
    pub(crate) fn settle_deferred_foreign_transaction_ends_for_pane(
        &mut self,
        pane_id: &str,
    ) -> Result<usize> {
        let pending = self
            .process
            .pending_deferred_foreign_transaction_ends
            .iter()
            .filter(|(_, end)| end.output_pane_id == pane_id)
            .map(|(marker, end)| (marker.clone(), end.clone()))
            .collect::<Vec<_>>();
        let mut settled = 0usize;
        for (marker, end) in pending {
            if self.fish_bootstrap_end_awaits_prompt(&end.output_pane_id, &marker) {
                continue;
            }
            self.process
                .pending_deferred_foreign_transaction_ends
                .remove(&marker);
            match self.observe_agent_shell_transaction_end(
                &end.output_pane_id,
                &marker,
                &end.turn_id,
                &end.agent_id,
                &end.pane_id,
                end.exit_code,
            ) {
                Ok(observed) => settled = settled.saturating_add(observed),
                Err(error) => {
                    self.process
                        .pending_deferred_foreign_transaction_ends
                        .insert(marker, end);
                    return Err(error);
                }
            }
        }
        Ok(settled)
    }

    /// Settles managed-shell parent restoration independently from bootstrap completion.
    ///
    /// Fish sources the persistent child synchronously, so its bootstrap
    /// transaction normally settles long before control returns to the parent
    /// line editor. The authenticated restoration event therefore owns queued
    /// foreground input even when no shell transaction remains.
    pub(crate) fn observe_shell_parent_restored(
        &mut self,
        output_pane_id: &str,
        token: &str,
        marker: &str,
        receiver_exit_code: i32,
    ) -> Result<usize> {
        let fish_token_matches = self.active_managed_shell_token_matches(
            output_pane_id,
            mez_terminal::ManagedShellAdapter::Fish,
            token,
        );
        let zsh_token_matches = self.active_managed_shell_token_matches(
            output_pane_id,
            mez_terminal::ManagedShellAdapter::Zsh,
            token,
        );
        if !fish_token_matches && !zsh_token_matches {
            return self.observe_shell_receiver_complete(
                output_pane_id,
                token,
                marker,
                receiver_exit_code,
            );
        }
        let shell = if fish_token_matches {
            ManagedShellKind::Fish
        } else if zsh_token_matches {
            ManagedShellKind::Zsh
        } else {
            return self.observe_shell_receiver_complete(
                output_pane_id,
                token,
                marker,
                receiver_exit_code,
            );
        };
        self.observe_managed_shell_parent_ready(output_pane_id, shell, token, marker, None)
    }

    /// Settles one identity-fenced managed-shell parent-ready event.
    fn observe_managed_shell_parent_ready(
        &mut self,
        output_pane_id: &str,
        shell: ManagedShellKind,
        token: &str,
        marker: &str,
        parent_proof: Option<&str>,
    ) -> Result<usize> {
        let Some(handoff) = self
            .process
            .pane_managed_shell_handoffs
            .get(output_pane_id)
            .cloned()
        else {
            return Ok(0);
        };
        let current_primary_process_id = self.primary_pid_for_live_pane_process(output_pane_id);
        let current_interaction_generation = self
            .process
            .pane_shell_interaction_generations
            .get(output_pane_id)
            .copied();
        let shell_token_matches = self.active_managed_shell_token_matches(
            output_pane_id,
            match handoff.shell() {
                ManagedShellKind::Bash => mez_terminal::ManagedShellAdapter::Bash,
                ManagedShellKind::Fish => mez_terminal::ManagedShellAdapter::Fish,
                ManagedShellKind::Zsh => mez_terminal::ManagedShellAdapter::Zsh,
            },
            token,
        );
        if handoff.shell() != shell || !shell_token_matches {
            return Ok(0);
        }
        let current_identity = ManagedShellHandoffIdentity {
            marker: marker.to_string(),
            process_instance: self.adapter_owned_pane_process_instance(output_pane_id),
            primary_process_id: current_primary_process_id,
            interaction_generation: current_interaction_generation,
            parent_proof: parent_proof.map(ToOwned::to_owned),
        };
        let transition = {
            let Some(current) = self
                .process
                .pane_managed_shell_handoffs
                .get_mut(output_pane_id)
            else {
                return Ok(0);
            };
            reduce_managed_shell_handoff(
                current,
                ManagedShellHandoffEvent::ParentReady {
                    identity: current_identity,
                },
            )
        };
        let Some(pending_input) = transition
            .effects
            .into_iter()
            .find_map(|effect| match effect {
                ManagedShellHandoffEffect::Settle { pending_input, .. } => Some(pending_input),
                _ => None,
            })
        else {
            return Ok(0);
        };
        let bootstrap_rejected = self
            .process
            .running_shell_transactions
            .get(marker)
            .is_some_and(|transaction| {
                transaction.pane_id == output_pane_id
                    && transaction.kind == RunningShellTransactionKind::Bootstrap
            });
        let resume_deferred_entry = !bootstrap_rejected
            && self.agent_subshell_entry_is_deferred(output_pane_id)
            && self
                .agent_shell_store()
                .get(output_pane_id)
                .is_some_and(|session| {
                    session.visibility == mez_agent::AgentShellVisibility::Visible
                });
        if bootstrap_rejected {
            self.remove_running_shell_transaction(marker);
            self.clear_shell_transaction_protocol_state(marker);
            self.process.pane_bootstrap_pending.remove(output_pane_id);
        }
        self.clear_agent_subshell_shell_identity(output_pane_id);
        if bootstrap_rejected {
            self.mark_pane_environment_authority_unavailable(
                output_pane_id,
                RuntimePaneEnvironmentAuthorityUnavailableReason::BootstrapTransactionFailed,
            );
            self.set_pane_readiness(output_pane_id, PaneReadinessState::Degraded);
            self.append_agent_status_text_to_terminal_buffer(
                output_pane_id,
                "agent: managed shell parent rejected the private shell handoff",
            )?;
        } else if self
            .process
            .pane_environment_authority_failures
            .contains_key(output_pane_id)
        {
            self.set_pane_readiness(output_pane_id, PaneReadinessState::Degraded);
        } else {
            self.set_pane_readiness(output_pane_id, PaneReadinessState::PromptCandidate);
        }

        self.settle_managed_shell_runtime_ownership(
            output_pane_id,
            pending_input,
            ManagedShellSettlementRenderPolicy::RetainManagedBashRepaintSuppression,
        )?;
        if resume_deferred_entry {
            let _ = self.enter_agent_subshell_if_needed(output_pane_id)?;
        }
        Ok(1)
    }

    /// Releases a deferred transaction payload after its start proof settles.
    pub(crate) fn release_agent_shell_transaction_payload_after_start(
        &mut self,
        marker: &str,
        pane_id: &str,
    ) -> Result<()> {
        if !self.shell_input_lease_is_current(marker) {
            return Ok(());
        }
        let Some(transaction) = self.process.running_shell_transactions.get(marker).cloned() else {
            return Ok(());
        };
        let now = current_unix_millis();
        if self.staged_probe_ignores_callback(&transaction, pane_id, marker, now)
            || transaction.kind.agent_action_id().is_some_and(|action_id| {
                !self.shell_action_occurrence_is_current(&transaction, action_id)
            })
        {
            return Ok(());
        }
        let kind_name = runtime_running_shell_transaction_kind_name(&transaction.kind).to_string();
        let payload = self
            .process
            .running_shell_transactions
            .get_mut(marker)
            .and_then(|transaction| transaction.pending_input_payload.take());
        if receiver_rebases_timeout(&transaction.kind)
            && let Some(transaction) = self.process.running_shell_transactions.get_mut(marker)
        {
            transaction.started_at_unix_ms = now;
        }
        let Some(payload) = payload else {
            return Ok(());
        };
        let payload_len = payload.bytes.len();
        if payload.receiver_acknowledgements {
            let acknowledgement_count = payload
                .bytes
                .split_inclusive(|byte| *byte == b'\n')
                .filter(|record| mez_mux::process::receiver_input_record_requires_ack(record))
                .count();
            self.process
                .shell_transaction_receiver_acknowledgements
                .insert(marker.to_string(), acknowledgement_count);
        }
        if let Err(error) = self.write_leased_shell_payload(marker, pane_id, payload) {
            self.settle_shell_delivery_enqueue_failure(pane_id, marker, error.message())?;
            return Ok(());
        }
        self.append_agent_trace_turn_event(
            pane_id,
            &transaction.turn_id,
            &format!(
                "shell_transaction payload_sent marker={} kind={} bytes={}",
                marker, kind_name, payload_len
            ),
        )?;
        Ok(())
    }

    /// Runs the observe agent shell transaction end operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn observe_agent_shell_transaction_end(
        &mut self,
        output_pane_id: &str,
        marker: &str,
        turn_id: &str,
        agent_id: &str,
        pane_id: &str,
        exit_code: i32,
    ) -> Result<usize> {
        self.observe_agent_shell_transaction_end_with_sandbox_assessment(
            output_pane_id,
            marker,
            turn_id,
            agent_id,
            pane_id,
            ShellTransactionSettlement {
                exit_code,
                sandbox_assessment: None,
                sandbox_backend: None,
                defer_foreign_settlement: false,
            },
        )
    }

    /// Settles one shell transaction end observed inside the pane-output frame.
    ///
    /// The identity-probe end and the bootstrap end both resolve typed shell
    /// identity evidence against the host kernel. The observation frame only
    /// records the end; [`Self::settle_deferred_foreign_transaction_ends`]
    /// runs the settlement after the observation handlers unwind.
    pub(crate) fn observe_agent_shell_transaction_end_deferred(
        &mut self,
        output_pane_id: &str,
        marker: &str,
        turn_id: &str,
        agent_id: &str,
        pane_id: &str,
        exit_code: i32,
    ) -> Result<usize> {
        self.observe_agent_shell_transaction_end_with_sandbox_assessment(
            output_pane_id,
            marker,
            turn_id,
            agent_id,
            pane_id,
            ShellTransactionSettlement {
                exit_code,
                sandbox_assessment: None,
                sandbox_backend: None,
                defer_foreign_settlement: true,
            },
        )
    }

    /// Settles one shell transaction while optionally retaining a bounded
    /// sandbox assessment for the acting model's next recovery decision.
    fn observe_agent_shell_transaction_end_with_sandbox_assessment(
        &mut self,
        output_pane_id: &str,
        marker: &str,
        turn_id: &str,
        agent_id: &str,
        pane_id: &str,
        settlement: ShellTransactionSettlement<'_>,
    ) -> Result<usize> {
        let ShellTransactionSettlement {
            exit_code,
            sandbox_assessment,
            sandbox_backend: assessment_backend,
            defer_foreign_settlement,
        } = settlement;
        let Some(transaction_ref) = self.process.running_shell_transactions.get(marker).cloned()
        else {
            return Ok(0);
        };
        if self.staged_probe_ignores_callback(
            &transaction_ref,
            output_pane_id,
            marker,
            current_unix_millis(),
        ) {
            return Ok(0);
        }
        if defer_foreign_settlement
            && matches!(
                &transaction_ref.kind,
                RunningShellTransactionKind::Bootstrap
                    | RunningShellTransactionKind::ShellIdentityProbe { .. }
            )
        {
            // The pane-output observation frame only records the raw end so
            // none of this settlement's frames nest under the observation
            // chain; the post-unwind apply frame and the reconciliation pump
            // re-enter this same handler with the deferral disabled.
            if self
                .process
                .shell_receiver_completion_required
                .contains(marker)
            {
                // A transaction that still requires receiver completion keeps
                // the receiver-pending contract: retain the end here so a
                // later receiver completion can never precede its recorded
                // end, then let the deferred pass settle it once the receiver
                // completes.
                if self
                    .process
                    .shell_receiver_pending_ends
                    .contains_key(marker)
                {
                    return self.fail_shell_transaction_protocol_violation(
                        marker,
                        transaction_ref,
                        "duplicate-end-before-receiver-complete",
                        "Bash transaction emitted duplicate end markers before receiver completion",
                    );
                }
                self.process.shell_receiver_pending_ends.insert(
                    marker.to_string(),
                    (
                        turn_id.to_string(),
                        agent_id.to_string(),
                        pane_id.to_string(),
                        exit_code,
                    ),
                );
                return Ok(1);
            }
            // A duplicate end inside the deferral window must not override the
            // recorded settlement.
            if self
                .process
                .pending_deferred_foreign_transaction_ends
                .contains_key(marker)
            {
                return Ok(0);
            }
            self.process
                .pending_deferred_foreign_transaction_ends
                .insert(
                    marker.to_string(),
                    RuntimePendingDeferredForeignTransactionEnd {
                        output_pane_id: output_pane_id.to_string(),
                        turn_id: turn_id.to_string(),
                        agent_id: agent_id.to_string(),
                        pane_id: pane_id.to_string(),
                        exit_code,
                    },
                );
            return Ok(1);
        }
        let staged_workload = matches!(
            transaction_ref.kind,
            RunningShellTransactionKind::BudgetAgentAction { .. }
        );
        if !staged_workload {
            self.append_agent_trace_turn_event(
                pane_id,
                turn_id,
                &format!(
                    "shell_transaction observed marker={} kind={} exit_code={}",
                    marker,
                    runtime_running_shell_transaction_kind_name(&transaction_ref.kind),
                    exit_code
                ),
            )?;
        }
        if transaction_ref.turn_id != turn_id
            || transaction_ref.pane_id != pane_id
            || output_pane_id != pane_id
        {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction_ref,
                "end-marker-metadata-mismatch",
                "shell transaction marker metadata does not match runtime dispatch state",
            );
        }
        if self
            .process
            .shell_transaction_require_start_markers
            .contains(marker)
            && !self
                .process
                .shell_transaction_started_markers
                .contains(marker)
        {
            return self.fail_shell_transaction_protocol_violation(
                marker,
                transaction_ref,
                "end-marker-before-start-marker",
                "shell transaction end marker arrived before the start marker",
            );
        }
        if self
            .process
            .shell_receiver_completion_required
            .contains(marker)
        {
            if self
                .process
                .shell_receiver_pending_ends
                .contains_key(marker)
            {
                return self.fail_shell_transaction_protocol_violation(
                    marker,
                    transaction_ref,
                    "duplicate-end-before-receiver-complete",
                    "Bash transaction emitted duplicate end markers before receiver completion",
                );
            }
            self.process.shell_receiver_pending_ends.insert(
                marker.to_string(),
                (
                    turn_id.to_string(),
                    agent_id.to_string(),
                    pane_id.to_string(),
                    exit_code,
                ),
            );
            return Ok(1);
        }
        if self
            .process
            .shell_receiver_pending_ends
            .contains_key(marker)
        {
            // Receiver completion already removed its requirement and retained
            // the original end for the deferred settlement pass. A replayed or
            // duplicate end inside that window must not settle with its own exit
            // code and discard the recorded end; before deferral the duplicate
            // arrived with no running transaction left and was ignored.
            return Ok(0);
        }
        let Some(mut transaction_ref) = self.remove_running_shell_transaction(marker) else {
            return Ok(0);
        };
        let sandbox_plan = self
            .process
            .sandboxed_shell_transaction_plans
            .get(marker)
            .cloned();
        let sandbox_backend = sandbox_plan.as_ref().map(|summary| summary.backend);
        self.clear_shell_transaction_protocol_state(marker);
        if transaction_ref.kind == RunningShellTransactionKind::FocusedShellHook {
            return self.observe_focused_shell_hook_transaction_end(
                output_pane_id,
                marker,
                pane_id,
                exit_code,
            );
        }
        if transaction_ref.kind == RunningShellTransactionKind::ReadinessProbe {
            return self.observe_readiness_probe_transaction_end(
                marker, turn_id, agent_id, pane_id, exit_code,
            );
        }
        if transaction_ref.kind == RunningShellTransactionKind::Bootstrap {
            return self.observe_bootstrap_transaction_end(
                marker,
                pane_id,
                exit_code,
                &transaction_ref.observed_output_preview,
                transaction_ref.observed_output_truncated,
            );
        }
        if matches!(
            transaction_ref.kind,
            RunningShellTransactionKind::ShellIdentityProbe { .. }
        ) {
            return self.observe_shell_identity_probe_transaction_end(
                marker,
                exit_code,
                &transaction_ref,
            );
        }
        if let RunningShellTransactionKind::PathResolution {
            cache_key, waiters, ..
        } = transaction_ref.kind.clone()
        {
            let observed = self.observe_path_resolution_transaction_end(
                marker,
                pane_id,
                exit_code,
                cache_key.clone(),
                &transaction_ref.observed_output_preview,
                transaction_ref.observed_output_truncated,
            )?;
            if !waiters.is_empty() {
                return self.settle_action_path_resolution_transaction(
                    marker,
                    &transaction_ref,
                    &cache_key,
                    &waiters,
                );
            }
            return Ok(observed);
        }
        if let RunningShellTransactionKind::EnvironmentEvidence { cache_key, waiters } =
            transaction_ref.kind.clone()
        {
            return self.observe_environment_evidence_transaction_end(
                marker,
                &transaction_ref,
                exit_code,
                &cache_key,
                &waiters,
            );
        }
        if matches!(
            transaction_ref.kind,
            RunningShellTransactionKind::BubblewrapCapabilityProbe { .. }
        ) {
            return self.observe_bubblewrap_capability_probe_transaction_end(
                marker,
                transaction_ref,
                exit_code,
            );
        }
        if matches!(
            transaction_ref.kind,
            RunningShellTransactionKind::SeatbeltCapabilityProbe { .. }
        ) {
            return self.observe_seatbelt_capability_probe_transaction_end(
                marker,
                transaction_ref,
                exit_code,
            );
        }
        let Some(action_id) = transaction_ref.kind.agent_action_id() else {
            return Err(MezError::invalid_state(
                "shell transaction kind was not handled",
            ));
        };
        if !self.shell_action_occurrence_is_current(&transaction_ref, action_id) {
            return Ok(0);
        }
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .cloned()
            .ok_or_else(|| MezError::new(crate::error::MezErrorKind::NotFound, "turn not found"))?;
        if turn.agent_id != agent_id || turn.pane_id != pane_id {
            return Err(MezError::invalid_state(
                "shell transaction marker identity does not match agent turn",
            ));
        }
        if staged_workload {
            self.append_agent_trace_turn_event(
                pane_id,
                turn_id,
                &format!("shell_transaction observed marker={marker} kind=budget_agent_action exit_code={exit_code}"),
            )?;
        }
        let preview_owner = RuntimeAgentShellPreviewOwner {
            turn_id: turn_id.to_string(),
            action_id: action_id.clone(),
            marker: marker.to_string(),
        };
        let dispatch_refused = self.agent_provider_failure_is_refused(turn_id);
        // An issued staged workload can settle, but its writer claim cannot
        // authorize a legacy unsandboxed retry or a new assessment request.
        let sandbox_recovery_allowed = !dispatch_refused
            && !matches!(
                transaction_ref.kind,
                RunningShellTransactionKind::BudgetAgentAction { .. }
            );
        if let Some(sandbox_backend) = sandbox_backend {
            let backend_name = sandbox_backend.as_str();
            let status = if transaction_ref.observed_output_truncated {
                Err(format!("{backend_name} status transport was truncated"))
            } else {
                mez_agent::decode_shell_status_transport(&transaction_ref.observed_output_preview)
                    .map_err(|error| error.message().to_string())
                    .and_then(|status| {
                        crate::security::sandbox::parse_sandbox_lifecycle_status(
                            sandbox_backend,
                            &status,
                        )
                        .map_err(|error| error.message().to_string())
                    })
            };
            match status {
                Ok(status)
                    if sandbox_backend == crate::runtime::SandboxBackend::Seatbelt
                        && status.payload_established()
                        && status.exit_code().is_none() =>
                {
                    self.set_pane_readiness(pane_id, PaneReadinessState::Ready);
                    return self.fail_running_shell_transaction_action(
                        &transaction_ref,
                        marker,
                        RuntimeShellTransactionActionFailure {
                            action_id: action_id.clone(),
                            status: ActionStatus::Failed,
                            code: "seatbelt_established_payload_incomplete".to_string(),
                            message: "Seatbelt payload execution was established but lifecycle completion was not proven".to_string(),
                            sent_to_pane: true,
                            terminal_observation: serde_json::json!({
                                "source": "seatbelt_status",
                                "marker": marker,
                                "exit_code": null,
                                "payload_exec_proven": true,
                                "boundary_state": "seatbelt-established-payload-incomplete"
                            }),
                            trace_reason: "seatbelt_established_payload_incomplete".to_string(),
                        },
                    );
                }
                Ok(status) if status.exit_code().is_none() => {
                    self.set_pane_readiness(pane_id, PaneReadinessState::Ready);
                    if sandbox_recovery_allowed
                        && self.offer_sandbox_pre_payload_fallback_approval(
                            sandbox_backend,
                            marker,
                            turn_id,
                            action_id,
                            "trusted_status_closed_without_exit_code",
                        )?
                    {
                        return Ok(1);
                    }
                    let message = match sandbox_backend {
                        crate::runtime::SandboxBackend::Bubblewrap => {
                            crate::security::sandbox::bubblewrap_failure_remediation(
                                "Bubblewrap failed before payload execution",
                            )
                        }
                        crate::runtime::SandboxBackend::Seatbelt => {
                            crate::security::sandbox::seatbelt_failure_remediation(
                                "Seatbelt failed before payload execution",
                            )
                        }
                    };
                    let code = format!("{backend_name}_pre_payload_failure");
                    return self.fail_running_shell_transaction_action(
                        &transaction_ref,
                        marker,
                        RuntimeShellTransactionActionFailure {
                            action_id: action_id.clone(),
                            status: ActionStatus::Failed,
                            code: code.clone(),
                            message,
                            sent_to_pane: true,
                            terminal_observation: serde_json::json!({
                                "source": format!("{backend_name}_status"),
                                "marker": marker,
                                "exit_code": null,
                                "payload_exec_proven": false,
                                "boundary_state": format!("{backend_name}-pre-payload-failure")
                            }),
                            trace_reason: code,
                        },
                    );
                }
                Ok(status) if status.exit_code() != Some(exit_code) => {
                    let message = match sandbox_backend {
                        crate::runtime::SandboxBackend::Bubblewrap => {
                            crate::security::sandbox::bubblewrap_failure_remediation(
                                "Bubblewrap status exit code contradicts the shell transaction",
                            )
                        }
                        crate::runtime::SandboxBackend::Seatbelt => {
                            crate::security::sandbox::seatbelt_failure_remediation(
                                "Seatbelt status exit code contradicts the shell transaction",
                            )
                        }
                    };
                    let code = format!("{backend_name}_status_mismatch");
                    return self.fail_running_shell_transaction_action(
                        &transaction_ref,
                        marker,
                        RuntimeShellTransactionActionFailure {
                            action_id: action_id.clone(),
                            status: ActionStatus::Failed,
                            code: code.clone(),
                            message,
                            sent_to_pane: true,
                            terminal_observation: serde_json::json!({
                                "source": format!("{backend_name}_status"),
                                "marker": marker,
                                "exit_code": exit_code,
                                "reported_exit_code": status.exit_code(),
                                "boundary_state": format!("{backend_name}-status-mismatch")
                            }),
                            trace_reason: code,
                        },
                    );
                }
                Err(message) => {
                    let failure_message = match sandbox_backend {
                        crate::runtime::SandboxBackend::Bubblewrap => {
                            crate::security::sandbox::bubblewrap_failure_remediation(&format!(
                                "Bubblewrap status was invalid: {message}"
                            ))
                        }
                        crate::runtime::SandboxBackend::Seatbelt => {
                            crate::security::sandbox::seatbelt_failure_remediation(&format!(
                                "Seatbelt status was invalid: {message}"
                            ))
                        }
                    };
                    let code = format!("{backend_name}_status_invalid");
                    return self.fail_running_shell_transaction_action(
                        &transaction_ref,
                        marker,
                        RuntimeShellTransactionActionFailure {
                            action_id: action_id.clone(),
                            status: ActionStatus::Failed,
                            code: code.clone(),
                            message: failure_message,
                            sent_to_pane: true,
                            terminal_observation: serde_json::json!({
                                "source": format!("{backend_name}_status"),
                                "marker": marker,
                                "exit_code": exit_code,
                                "boundary_state": format!("{backend_name}-status-invalid"),
                                "status_error": message
                            }),
                            trace_reason: code,
                        },
                    );
                }
                Ok(_) => {
                    if sandbox_recovery_allowed
                        && exit_code != 0
                        && self.queue_sandbox_failure_assessment(
                            sandbox_backend,
                            &turn,
                            action_id,
                            marker,
                            transaction_ref.clone(),
                            exit_code,
                        )?
                    {
                        return Ok(1);
                    }
                }
            }
        }
        if dispatch_refused
            && exit_code == 0
            && apply_patch_transaction_phase(&transaction_ref.command)
                == Some(ApplyPatchTransactionPhase::Read)
            && self
                .agent_turn_executions()
                .get(turn_id)
                .is_some_and(|execution| {
                    execution
                        .response
                        .action_batch
                        .as_ref()
                        .is_some_and(|batch| {
                            batch.actions.iter().any(|action| {
                                &action.id == action_id
                                    && matches!(
                                        action.payload,
                                        AgentActionPayload::ApplyPatch { .. }
                                    )
                            })
                        })
                })
        {
            // This end marker settles only the issued read, not the patch.
            self.set_pane_readiness(pane_id, PaneReadinessState::Ready);
            return self.fail_running_shell_transaction_action(
                &transaction_ref,
                marker,
                RuntimeShellTransactionActionFailure {
                    action_id: action_id.clone(),
                    status: ActionStatus::Failed,
                    code: "patch_followup_refused".to_string(),
                    message:
                        "Patch read completed; required dispatch audit prevents the next phase"
                            .to_string(),
                    sent_to_pane: true,
                    terminal_observation: serde_json::json!({
                        "source": "pty", "marker": marker, "exit_code": exit_code,
                        "boundary_state": "patch-read-completed-followup-refused"
                    }),
                    trace_reason: "patch_followup_refused".to_string(),
                },
            );
        }
        if !dispatch_refused
            && self.dispatch_apply_patch_followup_if_needed(
                &turn,
                action_id,
                &transaction_ref,
                exit_code,
            )?
        {
            return Ok(1);
        }
        // Resolve the effective boundary before the fallback audit entry and
        // active bypass marker are consumed: clearing them first would erase
        // the only evidence that this retry executed outside the sandbox.
        let sandbox_evaluation = self
            .agent_turn_executions()
            .get(turn_id)
            .and_then(|execution| {
                execution
                    .action_results
                    .iter()
                    .find(|result| result.action_id == action_id.as_str())
                    .and_then(|result| result.permission_evaluation.clone())
            });
        let sandbox_evidence = self.sandbox_evidence_for_action_id(
            &turn,
            action_id,
            sandbox_plan.as_ref(),
            sandbox_evaluation.as_deref(),
        );
        let audit = self.append_sandbox_fallback_result_audit(
            turn_id,
            action_id,
            if exit_code == 0 {
                "succeeded"
            } else {
                "failed"
            },
        );
        self.settle_pane_result_audit(turn_id, audit)?;
        self.clear_sandbox_bypass_for_action(turn_id, action_id);

        let (
            mut terminal_state,
            ready_for_provider_continuation,
            post_shell_hook_payload,
            action_transition_trace,
            observed_result,
            observed_results,
            observed_action,
            display_output_after_completion,
            apply_patch_file_outcomes,
            confirmed_patch_sections,
        ) = {
            let execution = self
                .agent_turn_executions_mut()
                .get_mut(turn_id)
                .ok_or_else(|| MezError::invalid_state("running agent execution is unavailable"))?;
            let batch = execution.response.action_batch.as_ref().ok_or_else(|| {
                MezError::invalid_state("running agent execution has no action batch")
            })?;
            let Some(action) = batch
                .actions
                .iter()
                .find(|action| action.id == action_id.as_str())
                .cloned()
            else {
                // A delayed marker for an already-superseded action is stale.
                return Ok(0);
            };
            let mut shell_backed_actions = Vec::new();
            for candidate in &batch.actions {
                let result_is_running = execution.action_results.iter().any(|result| {
                    result.action_id == candidate.id && result.status == ActionStatus::Running
                });
                if result_is_running && local_action_plan(candidate)?.is_some() {
                    shell_backed_actions.push(candidate.clone());
                }
            }
            let Some(result_index) = execution
                .action_results
                .iter()
                .position(|result| result.action_id == action_id.as_str())
            else {
                // A delayed marker for an already-superseded result is stale.
                return Ok(0);
            };
            if execution.action_results[result_index].status != ActionStatus::Running {
                return Ok(0);
            }
            let Some(local_plan) = local_action_plan(&action)? else {
                return Err(MezError::invalid_state(
                    "shell transaction does not match shell-backed action payload",
                ));
            };
            let raw_output_preview = transaction_ref.observed_output_preview.clone();
            let decoded_transport =
                decode_shell_output_transport_with_diagnostics(&raw_output_preview);
            let transport_diagnostics = decoded_transport.diagnostics.clone();
            transaction_ref.observed_output_preview = if transport_diagnostics.saw_begin_marker {
                decoded_transport.output
            } else {
                raw_output_preview.clone()
            };
            let is_apply_patch_write =
                matches!(action.payload, AgentActionPayload::ApplyPatch { .. })
                    && apply_patch_transaction_phase(&transaction_ref.command)
                        == Some(ApplyPatchTransactionPhase::Write);
            let confirmed_patch_sections = if is_apply_patch_write
                && !transaction_ref.observed_output_truncated
                && !transport_diagnostics.output_truncated()
                && !transport_diagnostics.transport_incomplete()
            {
                let mut decoder =
                    mez_agent::semantic_patch_planning::ApplyPatchProgressDecoder::new();
                decoder
                    .push(transaction_ref.observed_output_preview.as_bytes())
                    .and_then(|mut progress| {
                        progress.extend(decoder.finish()?);
                        Ok(progress.confirmed_sections)
                    })
                    .ok()
            } else {
                None
            };
            let apply_patch_file_outcomes = if is_apply_patch_write
                && !transaction_ref.observed_output_truncated
                && !transport_diagnostics.output_truncated()
                && !transport_diagnostics.transport_incomplete()
            {
                parse_apply_patch_file_outcomes(&transaction_ref.observed_output_preview)
                    .ok()
                    .filter(|outcomes| !outcomes.is_empty())
            } else {
                None
            };
            if apply_patch_file_outcomes.is_some() {
                transaction_ref.observed_output_preview = transaction_ref
                    .observed_output_preview
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .lines()
                    .filter(|line| !line.starts_with(APPLY_PATCH_RESULT_MARKER))
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            transaction_ref.observed_output_bytes = transaction_ref.observed_output_preview.len();
            if exit_code == 0 {
                let processed_output = postprocess_shell_action_success_output(
                    &action,
                    transaction_ref.observed_output_preview.clone(),
                );
                transaction_ref.observed_output_preview = processed_output;
                transaction_ref.observed_output_bytes =
                    transaction_ref.observed_output_preview.len();
            }
            let signal: Option<i32> = if exit_code > 128 && exit_code < 256 {
                Some(exit_code - 128)
            } else {
                None
            };
            let sandbox_assessment = sandbox_assessment.map(|assessment| {
                serde_json::json!({
                    "backend": assessment_backend.map(|backend| backend.as_str()),
                    "class": assessment.class.as_str(),
                    "decision": assessment.decision.as_str(),
                    "confidence": assessment.confidence,
                    "rationale": assessment.rationale,
                    "restriction_id": assessment.restriction_id,
                    "sandboxed_recovery_exhausted": assessment.sandboxed_recovery_exhausted,
                    "sandbox_status": "payload_executed_nonzero",
                    "partial_effect_warning": true,
                    "automatic_replay": false
                })
            });
            let structured_content = mez_agent::shell_action_structured_content_json(
                &action,
                &local_plan,
                Some("pane_shell"),
                true,
                serde_json::Value::Null,
                &[],
                serde_json::json!({
                    "source": "pty",
                    "stream": "pty_combined",
                    "marker": marker,
                    "exit_code": exit_code,
                    "signal": signal,
                    "timed_out": false,
                    "combined_output_bytes": transaction_ref.observed_output_bytes,
                    "combined_output_preview": transaction_ref.observed_output_preview,
                    "boundary_state": "end-marker-observed",
                    "output_truncated": transaction_ref.observed_output_truncated || transport_diagnostics.output_truncated(),
                    "transport_incomplete": transport_diagnostics.transport_incomplete(),
                    "transport_diagnostics": transport_diagnostics.to_json(),
                    "sandbox_assessment": sandbox_assessment
                }),
            );
            let structured_content =
                mez_agent::shell_structured_content_with_sandbox_effective_json(
                    &structured_content,
                    sandbox_evidence.resolve().structured_json(),
                );
            let plain_shell_command =
                matches!(action.payload, AgentActionPayload::ShellCommand { .. });
            execution.action_results[result_index] = if exit_code == 0 || plain_shell_command {
                let success_content = if plain_shell_command && exit_code != 0 {
                    shell_command_result_content(
                        &transaction_ref.observed_output_preview,
                        Some(exit_code),
                        false,
                        false,
                    )
                } else if local_plan.display_output_after_completion
                    && !transaction_ref.observed_output_preview.trim().is_empty()
                {
                    vec![transaction_ref.observed_output_preview.clone()]
                } else {
                    vec!["shell command exited with status 0".to_string()]
                };
                ActionResult::succeeded(&turn, &action, success_content, Some(structured_content))
            } else {
                let (failure_code, failure_message) = shell_action_failure_diagnostic(
                    &action,
                    exit_code,
                    &transaction_ref.observed_output_preview,
                    &transaction_ref.command,
                );
                let mut result = ActionResult::failed(
                    &turn,
                    &action,
                    ActionStatus::Failed,
                    failure_code,
                    failure_message,
                )?;
                if !transaction_ref.observed_output_preview.trim().is_empty() {
                    result.content = vec![ActionContentBlock::text(
                        transaction_ref.observed_output_preview.clone(),
                    )];
                }
                result.structured_content_json = Some(structured_content);
                result
            };
            let shell_command_nonzero_result = exit_code != 0 && plain_shell_command;
            execution.terminal_state = if shell_command_nonzero_result {
                AgentTurnState::Running
            } else {
                runtime_agent_turn_state_from_action_results(
                    &execution.action_results,
                    execution.final_turn,
                )
            };
            let mut observed_results = vec![execution.action_results[result_index].clone()];
            if shell_command_nonzero_result {
                let skipped_content = vec![format!(
                    "shell command not run because `{action_id}` exited with status {exit_code}"
                )];
                for result in &mut execution.action_results {
                    if result.status != ActionStatus::Running
                        || result.action_id == action_id.as_str()
                    {
                        continue;
                    }
                    let Some(skipped_action) = shell_backed_actions
                        .iter()
                        .find(|candidate| candidate.id == result.action_id)
                    else {
                        continue;
                    };
                    let skipped_plan = local_action_plan(skipped_action)?.ok_or_else(|| {
                        MezError::invalid_state(
                            "pending shell result does not match shell-backed action payload",
                        )
                    })?;
                    let structured_content = mez_agent::shell_action_structured_content_json(
                        skipped_action,
                        &skipped_plan,
                        Some("pane_shell"),
                        false,
                        serde_json::Value::Null,
                        &[],
                        serde_json::json!({
                            "source": "runtime",
                            "stream": "pty_input",
                            "marker": marker,
                            "exit_code": null,
                            "signal": null,
                            "timed_out": false,
                            "combined_output_bytes": 0,
                            "combined_output_preview": "",
                            "boundary_state": "skipped-after-nonzero-shell-exit",
                            "output_truncated": false,
                            "skipped": true,
                            "previous_action_id": action_id,
                            "previous_exit_code": exit_code
                        }),
                    );
                    *result = ActionResult::succeeded(
                        &turn,
                        skipped_action,
                        skipped_content.clone(),
                        Some(structured_content),
                    );
                    observed_results.push(result.clone());
                }
            }
            let action_transition_trace = format!(
                "action {} {} reason=shell_transaction_exit terminal_state={}",
                action_id,
                if execution.action_results[result_index].status == ActionStatus::Succeeded {
                    "succeeded"
                } else {
                    "failed"
                },
                runtime_agent_turn_state_name(execution.terminal_state)
            );
            let observed_result = execution.action_results[result_index].clone();
            let post_shell_hook_payload =
                runtime_post_shell_hook_payload(&turn, &action, &observed_result, exit_code);
            let ready_for_provider_continuation = shell_command_nonzero_result
                || runtime_execution_ready_for_provider_continuation(execution);
            (
                execution.terminal_state,
                ready_for_provider_continuation,
                post_shell_hook_payload,
                action_transition_trace,
                observed_result,
                observed_results,
                action,
                local_plan.display_output_after_completion,
                apply_patch_file_outcomes,
                confirmed_patch_sections,
            )
        };
        if dispatch_refused {
            self.set_pane_readiness(pane_id, PaneReadinessState::Ready);
            self.settle_agent_shell_output_preview(pane_id, &preview_owner);
            self.retain_refused_pane_result(turn_id, &observed_results);
            if let Some(execution) = self.agent_turn_executions().get(turn_id).cloned() {
                self.record_runtime_agent_patch_results_for_turn(&turn, &execution);
            }
            return Ok(1);
        }
        if matches!(
            observed_action.payload,
            AgentActionPayload::ShellCommand { .. }
        ) {
            let lines = mez_agent::shell_observation::latest_agent_shell_transaction_output_lines(
                &transaction_ref.observed_output_preview,
                self.terminal_shell_output_preview_lines(),
            );
            if !lines.is_empty() {
                let starts_at_entry = !transaction_ref.observed_output_truncated
                    && transaction_ref
                        .observed_output_preview
                        .lines()
                        .filter(|line| !line.trim().is_empty())
                        .count()
                        <= self.terminal_shell_output_preview_lines();
                self.update_agent_shell_output_preview_with_boundary(
                    pane_id,
                    preview_owner.clone(),
                    u64::MAX,
                    &lines,
                    starts_at_entry,
                )?;
            }
            self.settle_agent_shell_output_preview(pane_id, &preview_owner);
        }
        self.integration
            .runtime_metrics_mut()
            .record_shell_transaction_completion(
                transaction_ref.started_at_unix_ms,
                current_unix_millis(),
                transaction_ref.observed_output_bytes,
                exit_code,
            );
        if exit_code == 0 {
            self.record_shell_dispatch_success(turn_id, &transaction_ref.command);
        }
        let confirmed_partial_apply = apply_patch_file_outcomes.as_ref().is_some_and(|outcomes| {
            outcomes
                .iter()
                .any(|outcome| matches!(outcome, ApplyPatchFileOutcome::Applied { .. }))
        });
        let is_apply_patch_write = matches!(
            observed_action.payload,
            AgentActionPayload::ApplyPatch { .. }
        ) && apply_patch_transaction_phase(&transaction_ref.command)
            == Some(ApplyPatchTransactionPhase::Write);
        if is_apply_patch_write && (exit_code == 0 || confirmed_partial_apply) {
            self.record_agent_modified_files_from_diff(
                pane_id,
                &transaction_ref.observed_output_preview,
            );
        }
        let progress_identity =
            mez_agent::ActionPresentationExecutionIdentity::Transaction(marker.to_string());
        let matching_promoted_patch = confirmed_patch_sections.as_ref().is_some_and(|sections| {
            !sections.is_empty()
                && self.promoted_action_patch_sections_match(
                    turn_id,
                    action_id,
                    &progress_identity,
                    sections,
                )
        }) || (exit_code == 0
            && self.promoted_action_patch_output_matches(
                turn_id,
                action_id,
                &progress_identity,
                &transaction_ref.observed_output_preview,
            ));
        self.append_agent_trace_turn_event(pane_id, turn_id, &action_transition_trace)?;
        self.append_agent_trace_maap_action_results(
            pane_id,
            turn_id,
            "shell_transaction_action_result",
            &observed_results,
        )?;
        if let Some(execution) = self.agent_turn_executions().get(turn_id).cloned() {
            self.record_runtime_agent_patch_results_for_turn(&turn, &execution);
        }
        if (exit_code == 0 || confirmed_partial_apply)
            && display_output_after_completion
            && (self.agent_debug_enabled(pane_id)
                || self.agent_action_result_renders_in_normal_mode(&observed_action))
            && !self.agent_shell_view_enabled(pane_id)
            && !transaction_ref.observed_output_preview.trim().is_empty()
            && !matching_promoted_patch
        {
            if let Some(execution) = self.agent_turn_executions().get(turn_id).cloned() {
                self.append_activity_result_for_execution(
                    pane_id,
                    &execution,
                    &observed_action,
                    &observed_result,
                    &transaction_ref.observed_output_preview,
                    Some(marker),
                )?;
            } else {
                self.append_agent_action_result_text_to_terminal_buffer(
                    pane_id,
                    &observed_action,
                    &observed_result,
                    &transaction_ref.observed_output_preview,
                )?;
            }
        }
        if self.agent_verbose_enabled(pane_id)
            && let Some(outcomes) = &apply_patch_file_outcomes
        {
            for outcome in outcomes {
                if let ApplyPatchFileOutcome::Failed { path, diagnostic } = outcome {
                    let diagnostic = diagnostic.trim();
                    let message = if diagnostic.is_empty() {
                        format!("agent: apply patch failed: {path}")
                    } else {
                        format!("agent: apply patch failed: {path}: {diagnostic}")
                    };
                    self.append_agent_error_text_to_terminal_buffer(pane_id, &message)?;
                }
            }
        }

        if self.agent_turn_is_human_paused(turn_id) {
            let execution = self
                .agent_turn_executions()
                .get(turn_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("paused managed execution is unavailable")
                })?;
            self.set_pane_readiness(pane_id, PaneReadinessState::Ready);
            self.retain_human_paused_execution(&turn, execution, &observed_results)?;
            return Ok(1);
        }
        if staged_workload {
            // The issued transaction owns its settlement, not new observer work.
            if self
                .diagnose_unclaimed_staged_completed_hooks(
                    HookEvent::PostShellCommand,
                    &post_shell_hook_payload,
                )
                .is_err()
            {
                // This marker has no dedicated completion receipt. Never
                // attribute its optional error to another action in the turn.
                let _ = self.append_agent_trace_turn_event(
                    pane_id,
                    turn_id,
                    &format!(
                        "shell_transaction marker={marker} post-shell hook diagnostic unavailable"
                    ),
                );
            }
        } else {
            self.run_configured_completed_hooks(
                HookEvent::PostShellCommand,
                &post_shell_hook_payload,
            )?;
        }

        let mut transcript_entries = 0usize;
        // A failed sibling can make the batch state Failed before an external
        // action has settled. Inactive sequential shell siblings are instead
        // handled by the normal bounded failure-feedback path.
        if terminal_state == AgentTurnState::Failed
            && self
                .agent_turn_executions()
                .get(turn_id)
                .is_some_and(|execution| {
                    self.execution_has_running_external_sibling(turn_id, execution)
                })
        {
            terminal_state = AgentTurnState::Running;
        }
        if matches!(
            terminal_state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) {
            self.set_pane_readiness(pane_id, PaneReadinessState::Ready);
            let mut execution = self
                .agent_turn_executions()
                .get(turn_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("observed agent execution was not stored")
                })?;
            let failure_feedback_queued = if terminal_state == AgentTurnState::Failed {
                self.append_runtime_agent_execution_failure_audit(&turn, &execution)?;
                match self.settle_agent_failure_feedback_for_correction(
                    &turn,
                    &mut execution,
                    "shell_transaction_failed_action",
                )? {
                    crate::runtime::agent::CompletionSettlementDisposition::Queued => true,
                    crate::runtime::agent::CompletionSettlementDisposition::Declined => false,
                    crate::runtime::agent::CompletionSettlementDisposition::Retained => {
                        return Ok(1);
                    }
                }
            } else {
                false
            };
            if failure_feedback_queued {
                self.agent_turn_executions_mut().remove(turn_id);
                terminal_state = AgentTurnState::Running;
            } else {
                self.flush_ordered_provider_headers(pane_id, &execution)?;
                self.present_deferred_agent_say_actions_to_terminal_buffer(pane_id, &execution)?;
                transcript_entries =
                    self.persist_runtime_agent_turn_execution_transcript(&turn, &execution)?;
                self.emit_subagent_task_result_for_execution(&turn, &execution)?;
                self.complete_running_agent_turn_and_start_ready(
                    &turn,
                    terminal_state,
                    "shell_transaction_settled",
                )?;
            }
        } else if terminal_state == AgentTurnState::Running {
            self.commit_settled_action_results_context(turn_id, &observed_results)?;
            if let Some(execution) = self.agent_turn_executions().get(turn_id).cloned() {
                self.flush_ordered_provider_headers(pane_id, &execution)?;
                self.present_deferred_agent_say_actions_to_terminal_buffer(pane_id, &execution)?;
            }
            self.set_pane_readiness(pane_id, PaneReadinessState::Ready);
            let coordination_parked = self.park_joined_coordination_after_settlement(turn_id)?;
            if !coordination_parked && ready_for_provider_continuation {
                if !self
                    .resume_dependency_wait_if_ready(turn_id, "shell_transaction_result_ready")?
                {
                    if !self.admit_completion_provider_continuation(turn_id)? {
                        return Ok(1);
                    }
                    self.append_agent_trace_turn_event(
                        pane_id,
                        turn_id,
                        "provider_task queued reason=shell_transaction_result_ready",
                    )?;
                }
            } else if !coordination_parked {
                let should_dispatch_stored_shell = self
                    .agent_turn_executions()
                    .get(turn_id)
                    .is_some_and(|execution| {
                        self.execution_has_pending_shell_dispatch(turn_id, execution)
                    });
                if should_dispatch_stored_shell {
                    self.append_agent_trace_turn_event(
                        pane_id,
                        turn_id,
                        "pending_shell_dispatch available reason=shell_transaction_result",
                    )?;
                    let _ = self.dispatch_stored_running_shell_actions(turn_id)?;
                }
            }
        } else {
            self.set_pane_readiness(pane_id, PaneReadinessState::Ready);
        }

        let status_payload = format!(
            r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"{}","shell_transaction":"observed","marker":"{}","exit_code":{},"transcript_entries":{}}}"#,
            json_escape(pane_id),
            json_escape(turn_id),
            runtime_agent_turn_state_name(terminal_state),
            json_escape(marker),
            exit_code,
            transcript_entries
        );
        if staged_workload {
            // Issuance classifies this report, not live budget policy or JSON text.
            self.append_session_lifecycle_record(EventKind::AgentStatus, &status_payload)?;
            if matches!(
                terminal_state,
                AgentTurnState::Completed | AgentTurnState::Failed
            ) && self
                .diagnose_unclaimed_staged_completed_hooks(
                    HookEvent::AgentTurnStop,
                    &status_payload,
                )
                .is_err()
            {
                let _ = self.append_agent_trace_turn_event(
                    pane_id,
                    turn_id,
                    &format!("shell_transaction marker={marker} stop hook diagnostic unavailable"),
                );
            }
        } else {
            self.append_lifecycle_event(EventKind::AgentStatus, status_payload)?;
        }
        Ok(1)
    }
}
