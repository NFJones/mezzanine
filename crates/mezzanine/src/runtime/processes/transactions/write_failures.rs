//! Protocol violations and pane input write-failure settlement.

use super::super::RuntimeForeignShellBootstrapPhase;
use super::{
    ActionStatus, EventKind, PaneReadinessState, Result, RunningShellTransactionKind,
    RunningShellTransactionRef, RuntimeSessionService, RuntimeShellTransactionActionFailure,
    current_unix_millis, json_escape, pane_write_failure_terminal_observation,
    runtime_pane_readiness_state_name, shell_transaction_protocol_violation_observation,
};

impl RuntimeSessionService {
    /// Fails one live shell transaction because its wrapper marker protocol
    /// reached an impossible state.
    pub(crate) fn fail_shell_transaction_protocol_violation(
        &mut self,
        marker: &str,
        transaction: RunningShellTransactionRef,
        boundary_state: &'static str,
        message: impl Into<String>,
    ) -> Result<usize> {
        if transaction.kind.requires_exact_pane_delivery()
            && !self.shell_input_lease_is_current(marker)
        {
            return Ok(0);
        }
        let message = message.into();
        self.integration
            .runtime_metrics_mut()
            .record_shell_transaction_protocol_violation();
        self.cancel_runtime_pane_shell_delivery(&transaction.pane_id, marker);
        self.remove_running_shell_transaction(marker);
        self.clear_shell_transaction_protocol_state(marker);
        if let Some(action_id) = transaction.kind.agent_action_id()
            && !self.shell_action_occurrence_is_current(&transaction, action_id)
        {
            return Ok(0);
        }
        self.interrupt_shell_transaction_pane_if_live(&transaction.pane_id)?;
        let previous = self.pane_readiness_state(&transaction.pane_id);
        self.set_pane_readiness(&transaction.pane_id, PaneReadinessState::Degraded);
        self.append_agent_trace_turn_event(
            &transaction.pane_id,
            &transaction.turn_id,
            &format!(
                "pane_readiness {} -> degraded reason=shell_protocol_violation marker={}",
                runtime_pane_readiness_state_name(previous),
                marker
            ),
        )?;
        match transaction.kind.clone() {
            RunningShellTransactionKind::AgentAction { .. }
            | RunningShellTransactionKind::BudgetAgentAction { .. } => {
                let Some(action_id) = transaction.kind.agent_action_id().cloned() else {
                    return Ok(0);
                };
                let terminal_observation = shell_transaction_protocol_violation_observation(
                    marker,
                    &transaction,
                    boundary_state,
                    &message,
                );
                self.fail_running_shell_transaction_action(
                    &transaction,
                    marker,
                    RuntimeShellTransactionActionFailure {
                        action_id,
                        status: ActionStatus::Failed,
                        code: "shell_protocol_violation".to_string(),
                        message,
                        sent_to_pane: true,
                        terminal_observation,
                        trace_reason: "shell_protocol_violation".to_string(),
                    },
                )
            }
            RunningShellTransactionKind::FocusedShellHook => self
                .observe_focused_shell_hook_transaction_end(
                    &transaction.pane_id,
                    marker,
                    &transaction.pane_id,
                    1,
                ),
            RunningShellTransactionKind::ReadinessProbe => {
                if !self
                    .process
                    .pane_readiness_overrides
                    .clear_pending_probe_if_matches(&transaction.pane_id, marker)
                {
                    self.append_agent_trace_turn_event(
                        &transaction.pane_id,
                        &transaction.turn_id,
                        &format!(
                            "readiness_probe ignored reason=stale_protocol_violation marker={marker}"
                        ),
                    )?;
                    return Ok(0);
                }
                if let Some(action_id) = self.pending_shell_action_id_for_turn(&transaction.turn_id)
                {
                    let terminal_observation = shell_transaction_protocol_violation_observation(
                        marker,
                        &transaction,
                        boundary_state,
                        &message,
                    );
                    self.fail_running_shell_transaction_action(
                        &transaction,
                        marker,
                        RuntimeShellTransactionActionFailure {
                            action_id,
                            status: ActionStatus::Failed,
                            code: "shell_protocol_violation".to_string(),
                            message,
                            sent_to_pane: false,
                            terminal_observation,
                            trace_reason: "shell_protocol_violation".to_string(),
                        },
                    )
                } else {
                    self.append_agent_error_text_to_terminal_buffer(
                        &transaction.pane_id,
                        &format!("agent: shell readiness probe protocol violation: {message}"),
                    )?;
                    Ok(1)
                }
            }
            RunningShellTransactionKind::Bootstrap
            | RunningShellTransactionKind::ShellIdentityProbe { .. } => {
                self.process
                    .pane_bootstrap_pending
                    .remove(&transaction.pane_id);
                self.process
                    .pane_probed_shell_identities
                    .remove(&transaction.pane_id);
                self.clear_agent_subshell_shell_identity(&transaction.pane_id);
                self.mark_pane_environment_authority_unavailable(
                    &transaction.pane_id,
                    super::RuntimePaneEnvironmentAuthorityUnavailableReason::BootstrapProtocolViolation,
                );
                self.append_agent_error_text_to_terminal_buffer(
                    &transaction.pane_id,
                    &format!("agent: shell bootstrap protocol violation: {message}"),
                )?;
                self.append_lifecycle_event(
                    EventKind::AgentStatus,
                    format!(
                        r#"{{"pane_id":"{}","bootstrap":"protocol_violation","marker":"{}","state":"degraded","error":"{}"}}"#,
                        json_escape(&transaction.pane_id),
                        json_escape(marker),
                        json_escape(&message)
                    ),
                )?;
                Ok(1)
            }
            RunningShellTransactionKind::PathResolution { ref waiters, .. } => {
                self.fail_path_resolution_transaction(marker, &transaction, &message)?;
                if !waiters.is_empty() {
                    self.resume_action_path_resolution_waiters(waiters)?;
                    Ok(1)
                } else {
                    Ok(1)
                }
            }
            RunningShellTransactionKind::EnvironmentEvidence { .. } => {
                self.degrade_environment_evidence_transaction(
                    marker,
                    &transaction,
                    "protocol_invalid",
                )?;
                Ok(1)
            }
            RunningShellTransactionKind::BubblewrapCapabilityProbe { .. } => {
                self.fail_bubblewrap_capability_probe_transaction(
                    marker,
                    transaction,
                    "bubblewrap_probe_protocol_violation",
                    &message,
                    true,
                    false,
                )?;
                Ok(1)
            }
            RunningShellTransactionKind::SeatbeltCapabilityProbe { .. } => {
                self.fail_seatbelt_capability_probe_transaction(
                    marker,
                    transaction,
                    "seatbelt_probe_protocol_violation",
                    &message,
                    true,
                    false,
                )?;
                Ok(1)
            }
        }
    }

    /// Settles a staged capability write only under its exact adapter lease.
    /// A retired or foreign marker must never fall back to pane-wide failure.
    pub(crate) fn settle_budget_capability_write_failure(
        &mut self,
        instance: &crate::runtime::PaneProcessInstance,
        marker: &str,
        error: &str,
    ) -> Result<bool> {
        self.require_pane_settlement_admissible()?;
        let Some(transaction) = self.process.running_shell_transactions.get(marker) else {
            return Ok(false);
        };
        if transaction.pane_id != instance.pane_id
            || !transaction.kind.requires_exact_pane_delivery()
            || self.process.shell_transaction_input_leases.get(marker) != Some(instance)
            || !self.shell_input_lease_is_current(marker)
            || super::runtime_shell_transaction_effective_timeout_ms(transaction).is_none_or(
                |timeout| {
                    current_unix_millis().saturating_sub(transaction.started_at_unix_ms) >= timeout
                },
            )
        {
            return Ok(false);
        }
        let action_id = transaction.kind.agent_action_id().cloned();
        let may_update_pane = action_id
            .as_ref()
            .is_none_or(|id| self.shell_action_occurrence_is_current(transaction, id));
        self.cancel_runtime_pane_shell_delivery(&instance.pane_id, marker);
        if may_update_pane
            && self
                .process
                .shell_transaction_started_markers
                .contains(marker)
        {
            self.interrupt_shell_transaction_pane_if_live(&instance.pane_id)?;
        }
        let Some(transaction) = self.remove_running_shell_transaction(marker) else {
            return Ok(false);
        };
        self.clear_shell_transaction_protocol_state(marker);
        if let Some(action_id) = action_id {
            if may_update_pane {
                self.fail_agent_action_for_pane_write_failure(
                    marker,
                    transaction,
                    &action_id,
                    error,
                )?;
            }
            return Ok(true);
        }
        self.fail_bubblewrap_capability_probe_transaction(
            marker,
            transaction,
            "bubblewrap_probe_write_failed",
            error,
            true,
            false,
        )?;
        Ok(true)
    }

    /// An enqueue caller knows the original marker. Use it for staged probes;
    /// keep the existing compatibility path for other shell deliveries.
    pub(super) fn settle_shell_delivery_enqueue_failure(
        &mut self,
        pane_id: &str,
        marker: &str,
        error: &str,
    ) -> Result<()> {
        if self
            .process
            .running_shell_transactions
            .get(marker)
            .is_some_and(|tx| tx.kind.requires_exact_pane_delivery())
        {
            if let Some(instance) = self.adapter_owned_pane_process_instance(pane_id) {
                self.settle_budget_capability_write_failure(&instance, marker, error)?;
            }
        } else {
            self.fail_shell_transactions_for_pane_write_failure(pane_id, error)?;
        }
        Ok(())
    }

    /// Fails live shell transactions for a pane whose PTY input write failed.
    pub(crate) fn fail_shell_transactions_for_pane_write_failure(
        &mut self,
        pane_id: &str,
        error: &str,
    ) -> Result<usize> {
        let failed_transactions = self
            .process
            .running_shell_transactions
            .iter()
            .filter(|(_, transaction)| {
                transaction.pane_id == pane_id && !transaction.kind.requires_exact_pane_delivery()
            })
            .map(|(marker, transaction)| (marker.clone(), transaction.clone()))
            .collect::<Vec<_>>();
        let receiver_may_be_blocked = failed_transactions.iter().any(|(marker, _)| {
            self.process
                .shell_transaction_started_markers
                .contains(marker)
        });
        for (marker, transaction) in &failed_transactions {
            if matches!(
                transaction.kind,
                RunningShellTransactionKind::Bootstrap
                    | RunningShellTransactionKind::ShellIdentityProbe { .. }
            ) {
                let _ = self.observe_managed_shell_transport_failure(&transaction.pane_id, marker);
            }
            self.cancel_runtime_pane_shell_delivery(&transaction.pane_id, marker);
        }
        if receiver_may_be_blocked {
            self.interrupt_shell_transaction_pane_if_live(pane_id)?;
        }
        let mut failed_count = 0usize;
        for (marker, transaction) in failed_transactions {
            if self.remove_running_shell_transaction(&marker).is_none() {
                continue;
            }
            self.clear_shell_transaction_protocol_state(&marker);
            failed_count = failed_count.saturating_add(1);
            if matches!(
                transaction.kind,
                RunningShellTransactionKind::Bootstrap
                    | RunningShellTransactionKind::ShellIdentityProbe { .. }
            ) && !self.managed_shell_handoff_is_pending(pane_id)
            {
                self.clear_agent_subshell_shell_identity(pane_id);
                self.process.pane_probed_shell_identities.remove(pane_id);
            }
            match transaction.kind.clone() {
                RunningShellTransactionKind::AgentAction { action_id } => {
                    self.fail_agent_action_for_pane_write_failure(
                        &marker,
                        transaction,
                        &action_id,
                        error,
                    )?;
                }
                RunningShellTransactionKind::BudgetAgentAction { .. } => {
                    // Exact deliveries were excluded before retirement.
                }
                RunningShellTransactionKind::FocusedShellHook => {
                    let _ = self
                        .observe_focused_shell_hook_transaction_end(pane_id, &marker, pane_id, 1)?;
                }
                RunningShellTransactionKind::ReadinessProbe => {
                    self.fail_readiness_probe_for_pane_write_failure(&marker, transaction, error)?;
                }
                RunningShellTransactionKind::Bootstrap => {
                    self.fail_bootstrap_for_pane_write_failure(&marker, transaction, error)?;
                }
                RunningShellTransactionKind::ShellIdentityProbe { .. } => {
                    self.fail_bootstrap_for_pane_write_failure(&marker, transaction, error)?;
                }
                RunningShellTransactionKind::PathResolution { .. } => {
                    self.fail_path_resolution_for_pane_write_failure(&marker, transaction, error)?;
                }
                RunningShellTransactionKind::EnvironmentEvidence { .. } => {
                    self.degrade_environment_evidence_transaction(
                        &marker,
                        &transaction,
                        "pane_write_failed",
                    )?;
                }
                RunningShellTransactionKind::BubblewrapCapabilityProbe { .. } => {
                    self.fail_bubblewrap_capability_probe_transaction(
                        &marker,
                        transaction,
                        "bubblewrap_probe_write_failed",
                        &format!("pane input write failed while sending Bubblewrap capability probe: {error}"),
                        true,
                        false,
                    )?;
                }
                RunningShellTransactionKind::SeatbeltCapabilityProbe { .. } => {
                    self.fail_seatbelt_capability_probe_transaction(
                        &marker,
                        transaction,
                        "seatbelt_probe_write_failed",
                        &format!("pane input write failed while sending Seatbelt capability probe: {error}"),
                        true,
                        false,
                    )?;
                }
            }
        }
        let failed_foreign_bootstrap = self
            .process
            .pane_foreign_shell_boundaries
            .get(pane_id)
            .is_some_and(|boundary| {
                matches!(
                    boundary.phase,
                    RuntimeForeignShellBootstrapPhase::IdentityProbing
                        | RuntimeForeignShellBootstrapPhase::ChildLaunchPending
                        | RuntimeForeignShellBootstrapPhase::BootstrappingChild
                )
            });
        if failed_foreign_bootstrap {
            if let Some(boundary) = self.process.pane_foreign_shell_boundaries.get_mut(pane_id) {
                boundary.phase = RuntimeForeignShellBootstrapPhase::Failed;
                boundary.phase_started_at_unix_ms = current_unix_millis();
                boundary.child_token = None;
                boundary.child_shell = None;
                boundary.loader_marker = None;
                boundary.loader_payload = None;
                boundary.loader_ready = false;
                boundary.child_staging_source = None;
                boundary.identity_marker = None;
            }
            self.process.pane_managed_shell_handoffs.remove(pane_id);
            self.process.pane_shell_handoffs.remove(pane_id);
            self.process
                .pane_agent_subshell_parent_return_pending
                .remove(pane_id);
            self.process
                .pending_agent_subshell_start_observations
                .remove(pane_id);
            self.process
                .pending_agent_subshell_certifications
                .remove(pane_id);
            self.process.pane_bootstrap_pending.remove(pane_id);
            self.process.pane_probed_shell_identities.remove(pane_id);
            self.clear_agent_subshell_shell_identity(pane_id);
        }
        Ok(failed_count)
    }

    /// Fails one running agent action when its pane input cannot be written.
    pub(super) fn fail_agent_action_for_pane_write_failure(
        &mut self,
        marker: &str,
        transaction: RunningShellTransactionRef,
        action_id: &str,
        error: &str,
    ) -> Result<()> {
        let previous = self.pane_readiness_state(&transaction.pane_id);
        self.set_pane_readiness(&transaction.pane_id, PaneReadinessState::Degraded);
        self.append_agent_trace_turn_event(
            &transaction.pane_id,
            &transaction.turn_id,
            &format!(
                "pane_readiness {} -> degraded reason=pane_input_write_failed marker={}",
                runtime_pane_readiness_state_name(previous),
                marker
            ),
        )?;
        let terminal_observation = pane_write_failure_terminal_observation(
            marker,
            &transaction,
            "pane-input-write-failed",
            error,
        );
        let _ = self.fail_running_shell_transaction_action(
            &transaction,
            marker,
            RuntimeShellTransactionActionFailure {
                action_id: action_id.to_string(),
                status: ActionStatus::Failed,
                code: "pane_input_write_failed".to_string(),
                message: format!("pane input write failed while sending shell action: {error}"),
                sent_to_pane: false,
                terminal_observation,
                trace_reason: "pane_input_write_failed".to_string(),
            },
        )?;
        Ok(())
    }

    /// Fails a pending shell action when its readiness probe cannot be written.
    pub(super) fn fail_readiness_probe_for_pane_write_failure(
        &mut self,
        marker: &str,
        transaction: RunningShellTransactionRef,
        error: &str,
    ) -> Result<()> {
        if !self
            .process
            .pane_readiness_overrides
            .clear_pending_probe_if_matches(&transaction.pane_id, marker)
        {
            self.append_agent_trace_turn_event(
                &transaction.pane_id,
                &transaction.turn_id,
                &format!("readiness_probe ignored reason=stale_write_failure marker={marker}"),
            )?;
            return Ok(());
        }
        let previous = self.pane_readiness_state(&transaction.pane_id);
        self.set_pane_readiness(&transaction.pane_id, PaneReadinessState::Degraded);
        self.append_agent_trace_turn_event(
            &transaction.pane_id,
            &transaction.turn_id,
            &format!(
                "pane_readiness {} -> degraded reason=readiness_probe_pane_input_write_failed marker={}",
                runtime_pane_readiness_state_name(previous),
                marker
            ),
        )?;
        if let Some(action_id) = self.pending_shell_action_id_for_turn(&transaction.turn_id) {
            let terminal_observation = pane_write_failure_terminal_observation(
                marker,
                &transaction,
                "readiness-probe-pane-input-write-failed",
                error,
            );
            let _ = self.fail_running_shell_transaction_action(
                &transaction,
                marker,
                RuntimeShellTransactionActionFailure {
                    action_id,
                    status: ActionStatus::Failed,
                    code: "pane_input_write_failed".to_string(),
                    message: format!(
                        "pane input write failed while sending shell readiness probe: {error}"
                    ),
                    sent_to_pane: false,
                    terminal_observation,
                    trace_reason: "readiness_probe_pane_input_write_failed".to_string(),
                },
            )?;
        } else {
            self.append_agent_error_text_to_terminal_buffer(
                &transaction.pane_id,
                &format!("agent: shell readiness probe write failed: {error}"),
            )?;
            self.append_lifecycle_event(
                EventKind::AgentStatus,
                format!(
                    r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"degraded","readiness_probe":"write_failed","marker":"{}","error":"{}"}}"#,
                    json_escape(&transaction.pane_id),
                    json_escape(&transaction.turn_id),
                    json_escape(marker),
                    json_escape(error)
                ),
            )?;
        }
        Ok(())
    }

    /// Marks a bootstrap transaction degraded when its pane input cannot write.
    pub(super) fn fail_bootstrap_for_pane_write_failure(
        &mut self,
        marker: &str,
        transaction: RunningShellTransactionRef,
        error: &str,
    ) -> Result<()> {
        self.process
            .pane_bootstrap_pending
            .remove(&transaction.pane_id);
        self.mark_pane_environment_authority_unavailable(
            &transaction.pane_id,
            super::RuntimePaneEnvironmentAuthorityUnavailableReason::BootstrapWriteFailed,
        );
        let previous = self.pane_readiness_state(&transaction.pane_id);
        self.set_pane_readiness(&transaction.pane_id, PaneReadinessState::Degraded);
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","bootstrap":"write_failed","marker":"{}","previous_state":"{}","state":"degraded","error":"{}"}}"#,
                json_escape(&transaction.pane_id),
                json_escape(marker),
                runtime_pane_readiness_state_name(previous),
                json_escape(error)
            ),
        )?;
        Ok(())
    }
}
