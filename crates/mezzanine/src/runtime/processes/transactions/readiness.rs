//! Passive shell readiness and readiness-probe transitions.

use super::{
    AgentTurnRecord, AgentTurnState, ClipboardAuthorization, ClipboardDecision, EventKind,
    MezError, PaneReadinessState, RUNTIME_READINESS_PROBE_TIMEOUT_MS, ReadinessOverrideRevocation,
    Result, RunningShellTransactionKind, RunningShellTransactionRef, RuntimeSessionService,
    ShellTransaction, TerminalClipboardOperation, TerminalClipboardRequest, TerminalOscEvent,
    current_unix_millis, json_escape, plan_terminal_clipboard_request,
    readiness_probe_command_for_classification, runtime_execution_ready_for_provider_continuation,
    runtime_marker_for_action, runtime_pane_readiness_state_name,
};
use crate::runtime::processes::{
    RuntimeForeignShellBootstrapPhase, RuntimePaneEnvironmentAuthority,
};
use mez_agent::ShellClassification;
use mez_mux::process::ShellInputDelivery;

/// One rendered probe, not permission to transfer it. Preparing this value
/// does not publish a marker, acquire an input lease, or write to a pane.
pub(in crate::runtime) struct PreparedReadinessProbe {
    marker_id: String,
    turn_id: String,
    agent_id: String,
    pane_id: String,
    conversation_id: String,
    adapter_instance: Option<crate::runtime::PaneProcessInstance>,
    shell_identity: crate::runtime::processes::RuntimePaneShellExecutionIdentity,
    command: &'static str,
    wrapper: ShellInputDelivery,
    payload: Option<ShellInputDelivery>,
    receiver_payload: Option<ShellInputDelivery>,
    requires_payload_receiver_ready: bool,
}

impl std::fmt::Debug for PreparedReadinessProbe {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Rendered receiver frames can include managed-shell authentication.
        out.debug_struct("PreparedReadinessProbe")
            .finish_non_exhaustive()
    }
}

impl RuntimeSessionService {
    /// Runs the apply terminal osc events operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn apply_terminal_osc_events(
        &mut self,
        events: &[TerminalOscEvent],
    ) -> Result<usize> {
        let mut applied = 0usize;
        for event in events {
            match event {
                TerminalOscEvent::Clipboard(request) => {
                    let operation = match request {
                        TerminalClipboardRequest::Write { .. } => TerminalClipboardOperation::Write,
                        TerminalClipboardRequest::Query { .. } => TerminalClipboardOperation::Query,
                    };
                    let decision = plan_terminal_clipboard_request(
                        self.terminal_clipboard(),
                        ClipboardAuthorization::Allowed,
                        operation,
                    );
                    if let (
                        ClipboardDecision::Write(plan),
                        TerminalClipboardRequest::Write { selection, content },
                    ) = (decision, request)
                    {
                        self.apply_clipboard_write_plan(
                            "osc52",
                            content.as_str(),
                            format!("terminal-osc52:{}", selection.as_str()),
                            &plan,
                            false,
                        )?;
                        applied = applied.saturating_add(1);
                    }
                }
                TerminalOscEvent::TitleChanged { .. }
                | TerminalOscEvent::Progress(_)
                | TerminalOscEvent::ShellIntegration { .. }
                | TerminalOscEvent::ManagedShell { .. }
                | TerminalOscEvent::ShellPromptStart
                | TerminalOscEvent::ShellPromptEnd
                | TerminalOscEvent::ShellCommandOutputStart
                | TerminalOscEvent::ShellCommandFinished { .. }
                | TerminalOscEvent::ShellReceiverReady { .. }
                | TerminalOscEvent::ShellParentRestored { .. }
                | TerminalOscEvent::ShellReceiverInstalled { .. }
                | TerminalOscEvent::ShellReceiverComplete { .. }
                | TerminalOscEvent::ForeignShellLoaderReady { .. }
                | TerminalOscEvent::ForeignShellLoaderExited { .. }
                | TerminalOscEvent::ShellTransactionPayloadReceiverReady { .. }
                | TerminalOscEvent::ShellTransactionStart { .. }
                | TerminalOscEvent::ShellTransactionEnd { .. } => {}
            }
        }
        Ok(applied)
    }

    /// Runs the observe passive shell prompt candidate operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn observe_passive_shell_prompt_candidate(
        &mut self,
        pane_id: &str,
        source: &str,
    ) -> Result<usize> {
        let previous = self.pane_readiness_state(pane_id);
        let foreground_primary_shell = self.pane_foreground_certified_shell_state(pane_id);
        let may_recover_interactive_block = matches!(
            previous,
            PaneReadinessState::FullScreen
                | PaneReadinessState::PasswordPrompt
                | PaneReadinessState::InteractiveBlocked
        ) && foreground_primary_shell == Some(true);
        let may_recover_degraded =
            previous == PaneReadinessState::Degraded && foreground_primary_shell != Some(false);
        let interaction_generation = self
            .process
            .pane_shell_interaction_generations
            .get(pane_id)
            .copied();
        let rearm_identity_bootstrap = may_recover_degraded
            && self
                .settled_pane_shell_identity_unknown(pane_id, interaction_generation)
                .is_none()
            && matches!(
                self.pane_environment_authority(pane_id),
                RuntimePaneEnvironmentAuthority::Unavailable(
                    super::RuntimePaneEnvironmentAuthorityUnavailableReason::ShellIdentityProbeFailed
                )
            );
        if !matches!(
            previous,
            PaneReadinessState::Unknown | PaneReadinessState::Busy
        ) && !may_recover_interactive_block
            && !may_recover_degraded
        {
            return Ok(0);
        }
        if rearm_identity_bootstrap {
            self.clear_pane_environment_authority_failure(pane_id);
            if let Some(boundary) = self.process.pane_foreign_shell_boundaries.get_mut(pane_id) {
                boundary.phase = RuntimeForeignShellBootstrapPhase::AwaitingPrompt;
                boundary.phase_started_at_unix_ms = current_unix_millis();
                boundary.loader_marker = None;
                boundary.loader_payload = None;
                boundary.loader_ready = false;
                boundary.identity_marker = None;
            }
            self.process
                .pane_bootstrap_pending
                .insert(pane_id.to_string());
        }
        self.set_pane_readiness(pane_id, PaneReadinessState::PromptCandidate);
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","readiness_event":"prompt_candidate","source":"{}","previous_state":"{}","state":"prompt-candidate"}}"#,
                json_escape(pane_id),
                json_escape(source),
                runtime_pane_readiness_state_name(previous)
            ),
        )?;
        let queued =
            self.queue_waiting_agent_turn_for_passive_readiness(pane_id, "prompt_candidate")?;
        Ok(1usize.saturating_add(queued))
    }

    /// Runs the observe passive shell busy operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn observe_passive_shell_busy(
        &mut self,
        pane_id: &str,
        source: &str,
    ) -> Result<usize> {
        let previous = self.pane_readiness_state(pane_id);
        let waiting_turn_id = if source == "osc133-command-start" {
            self.pane_agent_turn_waiting_for_provider_or_shell_dispatch(pane_id)
        } else {
            None
        };
        if matches!(
            previous,
            PaneReadinessState::Probing
                | PaneReadinessState::FullScreen
                | PaneReadinessState::PasswordPrompt
                | PaneReadinessState::InteractiveBlocked
        ) {
            if let Some(turn_id) = waiting_turn_id {
                self.append_agent_trace_turn_event(
                    pane_id,
                    &turn_id,
                    "passive command-start ignored reason=agent_turn_waiting",
                )?;
            }
            return Ok(0);
        }
        let revoked = self
            .process
            .pane_readiness_overrides
            .revoke(pane_id, ReadinessOverrideRevocation::CommandStartMetadata)
            .is_some();
        if previous == PaneReadinessState::Busy && !revoked {
            if let Some(turn_id) = waiting_turn_id {
                self.append_agent_trace_turn_event(
                    pane_id,
                    &turn_id,
                    "passive command-start ignored reason=agent_turn_waiting",
                )?;
            }
            return Ok(0);
        }
        self.set_pane_readiness(pane_id, PaneReadinessState::Busy);
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","readiness_event":"busy","source":"{}","previous_state":"{}","state":"busy","override_revoked":{}}}"#,
                json_escape(pane_id),
                json_escape(source),
                runtime_pane_readiness_state_name(previous),
                revoked
            ),
        )?;
        if let Some(turn_id) = waiting_turn_id {
            self.append_agent_trace_turn_event(
                pane_id,
                &turn_id,
                "passive command-start ignored reason=agent_turn_waiting",
            )?;
        }
        Ok(1)
    }

    /// Runs the record running shell transaction output operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn dispatch_readiness_probe_to_pane(
        &mut self,
        turn: &AgentTurnRecord,
    ) -> Result<()> {
        if self
            .process
            .running_shell_transactions
            .values()
            .any(|transaction| transaction.pane_id == turn.pane_id)
        {
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                &turn.turn_id,
                "readiness_probe dispatch skipped reason=shell_transaction_running",
            )?;
            return Ok(());
        }
        if self
            .process
            .running_shell_transactions
            .values()
            .any(|transaction| {
                transaction.turn_id == turn.turn_id
                    && transaction.kind == RunningShellTransactionKind::ReadinessProbe
            })
        {
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                &turn.turn_id,
                "readiness_probe dispatch skipped reason=already_running",
            )?;
            return Ok(());
        }
        let prepared = self.prepare_pane_readiness_probe(turn)?;
        self.transfer_prepared_pane_readiness_probe(turn, prepared)
    }

    pub(in crate::runtime) fn prepare_pane_readiness_probe(
        &self,
        turn: &AgentTurnRecord,
    ) -> Result<PreparedReadinessProbe> {
        let adapter_instance = self.adapter_owned_pane_process_instance(&turn.pane_id);
        let marker = runtime_marker_for_action(turn, "readiness-probe")?;
        let marker_id = marker.as_str().to_string();
        let shell_identity = self.shell_execution_identity_for_pane(&turn.pane_id)?;
        let classification = shell_identity.classification();
        let probe_command = readiness_probe_command_for_classification(classification);
        let transaction = self.configure_shell_transaction_for_pane(
            &turn.pane_id,
            ShellTransaction::new(
                marker,
                &turn.turn_id,
                &turn.agent_id,
                &turn.pane_id,
                shell_identity.shell_path(),
                probe_command,
            )?,
        );
        let transaction_input = transaction.render_for_classification_input(classification);
        self.require_generated_shell_input(&transaction_input)?;
        let receiver_payload = (!transaction_input.receiver_payload.is_empty()).then(|| {
            ShellInputDelivery::receiver_acknowledged(
                transaction_input.receiver_payload.into_bytes(),
                marker_id.clone(),
                true,
            )
        });
        let mut wrapper = transaction_input.wrapper;
        if !wrapper.ends_with('\n') {
            wrapper.push('\n');
        }
        let requires_payload_receiver_ready =
            classification == ShellClassification::Fish && !transaction_input.payload.is_empty();
        let payload = (!transaction_input.payload.is_empty()).then(|| {
            ShellInputDelivery::receiver_acknowledged(
                transaction_input.payload.into_bytes(),
                marker_id.clone(),
                transaction_input.payload_receiver_acknowledgements,
            )
        });
        let wrapper = ShellInputDelivery::generated_source_for_transaction(
            wrapper.into_bytes(),
            marker_id.clone(),
        );
        Ok(PreparedReadinessProbe {
            marker_id,
            turn_id: turn.turn_id.clone(),
            agent_id: turn.agent_id.clone(),
            pane_id: turn.pane_id.clone(),
            conversation_id: turn.conversation_id.clone(),
            adapter_instance,
            shell_identity,
            command: probe_command,
            wrapper,
            payload,
            receiver_payload,
            requires_payload_receiver_ready,
        })
    }

    /// Publish and enqueue only the rendered marker and endpoint captured by
    /// preparation. This synchronous caller still owns ordinary admission.
    #[cfg(test)]
    pub(crate) fn transfer_readiness_probe_after_for_tests(
        &mut self,
        turn: &AgentTurnRecord,
        before_transfer: impl FnOnce(&mut Self, &mut AgentTurnRecord),
    ) -> Result<()> {
        let prepared = self.prepare_pane_readiness_probe(turn)?;
        let mut current_turn = turn.clone();
        before_transfer(self, &mut current_turn);
        self.transfer_prepared_pane_readiness_probe(&current_turn, prepared)
    }

    /// Registers the probe before enqueueing its exact wrapper.
    fn transfer_prepared_pane_readiness_probe(
        &mut self,
        turn: &AgentTurnRecord,
        prepared: PreparedReadinessProbe,
    ) -> Result<()> {
        let timing = self.qualify_prepared_readiness_probe(turn, &prepared)?;
        self.enqueue_prepared_readiness_probe(turn, prepared, timing)
    }

    /// The writer can grant the original probe, not the current pane state.
    /// Only pre-enqueue qualification can defer this unissued occurrence.
    pub(in crate::runtime) fn transfer_claimed_pane_readiness_probe(
        &mut self,
        turn: &AgentTurnRecord,
        prepared: PreparedReadinessProbe,
    ) -> Result<()> {
        let Ok(timing) = self.qualify_prepared_readiness_probe(turn, &prepared) else {
            return Ok(());
        };
        self.enqueue_prepared_readiness_probe(turn, prepared, timing)
    }

    fn qualify_prepared_readiness_probe(
        &self,
        turn: &AgentTurnRecord,
        prepared: &PreparedReadinessProbe,
    ) -> Result<(PaneReadinessState, u64, u64)> {
        // The marker encodes the original owner. Even a still-ready pane with
        // the same shell instance cannot transfer it for a replacement turn.
        if turn.turn_id != prepared.turn_id
            || turn.agent_id != prepared.agent_id
            || turn.pane_id != prepared.pane_id
            || turn.conversation_id != prepared.conversation_id
        {
            return Err(MezError::conflict("prepared readiness probe owner changed"));
        }
        if self.adapter_owned_pane_process_instance(&turn.pane_id) != prepared.adapter_instance
            || prepared
                .adapter_instance
                .as_ref()
                .is_some_and(|instance| !self.pane_process_instance_is_current(instance))
        {
            return Err(MezError::conflict(
                "prepared readiness probe target changed",
            ));
        }
        self.ensure_new_pane_shell_input_owner(
            &prepared.marker_id,
            prepared.adapter_instance.as_ref(),
        )?;
        let previous_readiness = self.pane_readiness_state(&turn.pane_id);
        if !matches!(
            previous_readiness,
            PaneReadinessState::Unknown
                | PaneReadinessState::PromptCandidate
                | PaneReadinessState::Degraded
        ) || self.shell_execution_identity_for_pane(&turn.pane_id)? != prepared.shell_identity
            || self
                .process
                .running_shell_transactions
                .values()
                .any(|transaction| transaction.pane_id == turn.pane_id)
        {
            return Err(MezError::conflict(
                "prepared readiness probe is no longer eligible",
            ));
        }
        // Use one clock sample for both registration and the remaining budget.
        let started_at_unix_ms = current_unix_millis();
        let timeout_ms = mez_agent::agent_shell_timeout_ms(
            turn.started_at_unix_seconds,
            turn.deadline_at_unix_millis,
            started_at_unix_ms,
            Some(RUNTIME_READINESS_PROBE_TIMEOUT_MS),
        )
        .ok_or_else(|| {
            MezError::invalid_state("agent turn deadline expired before readiness probe")
        })?;
        Ok((previous_readiness, started_at_unix_ms, timeout_ms))
    }

    /// Consumes the prepared delivery immediately after actor qualification.
    fn enqueue_prepared_readiness_probe(
        &mut self,
        turn: &AgentTurnRecord,
        prepared: PreparedReadinessProbe,
        (previous_readiness, started_at_unix_ms, timeout_ms): (PaneReadinessState, u64, u64),
    ) -> Result<()> {
        let PreparedReadinessProbe {
            marker_id,
            adapter_instance,
            command,
            wrapper,
            payload,
            receiver_payload,
            requires_payload_receiver_ready,
            ..
        } = prepared;
        self.remember_mez_wrapper_filter_command(&turn.pane_id, command);
        self.process
            .pane_readiness_overrides
            .record_pending_probe(&turn.pane_id, &marker_id)?;
        self.set_pane_readiness(&turn.pane_id, PaneReadinessState::Probing);
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "pane_readiness {} -> probing reason=readiness_probe_sent marker={}",
                runtime_pane_readiness_state_name(previous_readiness),
                marker_id
            ),
        )?;
        self.register_running_shell_transaction(
            marker_id.clone(),
            RunningShellTransactionRef {
                turn_id: turn.turn_id.clone(),
                kind: RunningShellTransactionKind::ReadinessProbe,
                pane_id: turn.pane_id.clone(),
                command: command.to_string(),
                started_at_unix_ms,
                timeout_ms: Some(timeout_ms),
                pending_input_payload: payload,
                observed_output_bytes: 0,
                observed_output_preview: String::new(),
                observed_output_truncated: false,
            },
            true,
        );
        if requires_payload_receiver_ready {
            self.require_shell_transaction_payload_receiver_ready(&marker_id);
        }
        if let Some(receiver_payload) = receiver_payload {
            self.register_shell_receiver_payload(&marker_id, receiver_payload);
        }
        let write = match adapter_instance {
            Some(instance) => self.write_pane_shell_delivery_to_instance(instance, wrapper),
            None => self.write_runtime_pane_shell_delivery(&turn.pane_id, wrapper),
        };
        if let Err(error) = write {
            self.fail_shell_transactions_for_pane_write_failure(&turn.pane_id, error.message())?;
            return Err(error);
        }
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"probing","readiness_probe":"sent","marker":"{}"}}"#,
                json_escape(&turn.pane_id),
                json_escape(&turn.turn_id),
                json_escape(&marker_id)
            ),
        )?;
        Ok(())
    }

    /// Runs the observe readiness probe transaction end operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn observe_readiness_probe_transaction_end(
        &mut self,
        marker: &str,
        turn_id: &str,
        agent_id: &str,
        pane_id: &str,
        exit_code: i32,
    ) -> Result<usize> {
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .cloned()
            .ok_or_else(|| MezError::new(crate::error::MezErrorKind::NotFound, "turn not found"))?;
        if turn.agent_id != agent_id || turn.pane_id != pane_id {
            return Err(MezError::invalid_state(
                "readiness probe marker identity does not match agent turn",
            ));
        }
        if !self
            .process
            .pane_readiness_overrides
            .clear_pending_probe_if_matches(pane_id, marker)
        {
            self.append_agent_trace_turn_event(
                pane_id,
                turn_id,
                &format!("readiness_probe ignored reason=stale_marker marker={marker}"),
            )?;
            return Ok(0);
        }
        if exit_code == 0 {
            let previous_readiness = self.pane_readiness_state(pane_id);
            self.set_pane_readiness(pane_id, PaneReadinessState::Ready);
            self.append_agent_trace_turn_event(
                pane_id,
                turn_id,
                &format!(
                    "pane_readiness {} -> ready reason=readiness_probe_completed marker={}",
                    runtime_pane_readiness_state_name(previous_readiness),
                    marker
                ),
            )?;
            self.append_lifecycle_event(
                EventKind::AgentStatus,
                format!(
                    r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"ready","readiness_probe":"completed","marker":"{}","exit_code":0}}"#,
                    json_escape(pane_id),
                    json_escape(turn_id),
                    json_escape(marker)
                ),
            )?;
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
                    "pending_shell_dispatch available reason=readiness_probe_completed",
                )?;
                let _ = self.dispatch_stored_running_shell_actions(turn_id)?;
            } else if self
                .agent_turn_ledger()
                .turns()
                .iter()
                .any(|turn| turn.turn_id == turn_id && turn.state == AgentTurnState::Running)
                && self
                    .agent_turn_executions()
                    .get(turn_id)
                    .is_some_and(runtime_execution_ready_for_provider_continuation)
            {
                self.queue_agent_provider_task(turn_id.to_string());
                self.append_agent_trace_turn_event(
                    pane_id,
                    turn_id,
                    "provider_task queued reason=readiness_probe_completed",
                )?;
            }
        } else {
            self.process
                .pane_readiness_overrides
                .revoke(pane_id, ReadinessOverrideRevocation::ReadinessProbeFailed);
            let previous_readiness = self.pane_readiness_state(pane_id);
            self.set_pane_readiness(pane_id, PaneReadinessState::Degraded);
            self.append_agent_trace_turn_event(
                pane_id,
                turn_id,
                &format!(
                    "pane_readiness {} -> degraded reason=readiness_probe_failed marker={} exit_code={}",
                    runtime_pane_readiness_state_name(previous_readiness),
                    marker,
                    exit_code
                ),
            )?;
            self.append_lifecycle_event(
                EventKind::AgentStatus,
                format!(
                    r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"degraded","readiness_probe":"failed","marker":"{}","exit_code":{}}}"#,
                    json_escape(pane_id),
                    json_escape(turn_id),
                    json_escape(marker),
                    exit_code
                ),
            )?;
        }
        Ok(1)
    }
}
