//! Turn-local refusal when provider failure reporting cannot safely settle.
//!
//! Retain the original causal error and source before any reporting mutation.
//! This is bounded by admitted, fenced pane work, not an executable history or
//! retry queue. Existing physical workers and persistence obligations keep
//! their original owners; no effect or append is inferred complete. A refused
//! pane cannot create more work or discard its source, while other panes can
//! use the released provider capacity and control service.

use super::*;
use crate::runtime::RuntimeAgentProviderPersistenceOutcome;

/// Immutable pre-report source. Copies never acquire execution/publication
/// rights and are never installed as a replacement live context.
pub(super) struct ProviderFailureSource {
    turn: AgentTurnRecord,
    context: Option<AgentContext>,
    execution: Option<AgentTurnExecution>,
    history: Option<std::sync::Arc<crate::runtime::control::RuntimeAgentHistorySource>>,
    imported_high_water: u64,
    // Diagnostic custody only; never restored or submitted for execution.
    persistence_outcome: Option<Box<RuntimeAgentProviderPersistenceOutcome>>,
}

/// Required failure evidence remains available even when audit, transcript or
/// presentation failed. Repeated delivery cannot replace or grow this record.
pub(super) struct ProviderFailureRefusal {
    source: ProviderFailureSource,
    cause: MezError,
    settlement: MezError,
    local_errors: Vec<MezError>,
    pane_result_audit_error: Option<MezError>,
    pane_result_context_error: Option<MezError>,
}

impl std::fmt::Debug for ProviderFailureSource {
    /// Diagnostics describe custody without printing prompts, commands or rows.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderFailureSource")
            .field("turn", &self.turn)
            .field("has_context", &self.context.is_some())
            .field("has_execution", &self.execution.is_some())
            .field("has_history", &self.history.is_some())
            .field("imported_high_water", &self.imported_high_water)
            .field(
                "has_persistence_outcome",
                &self.persistence_outcome.is_some(),
            )
            .finish()
    }
}

impl std::fmt::Debug for ProviderFailureRefusal {
    /// Retained typed errors may include provider text; generic Debug is bounded
    /// to categories and ownership, independent of those diagnostic payloads.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderFailureRefusal")
            .field("source", &self.source)
            .field("cause_kind", &self.cause.kind())
            .field("settlement_kind", &self.settlement.kind())
            .field("local_errors", &self.local_errors.len())
            .finish()
    }
}

impl crate::runtime::service_state::BudgetCapabilityProbeOwner {
    /// Compares the full typed action and result; the group identity alone may
    /// summarize a command. Callers separately validate the live pane binding.
    pub(super) fn matches_occurrence(
        &self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        action: &AgentAction,
        slot: &ActionResult,
    ) -> bool {
        turn.agent_id == self.agent_id
            && turn.conversation_id == self.conversation_id
            && action == &self.action
            && slot == &self.slot
            && super::provider_execution::provider_log_execution_group_id(execution)
                .is_ok_and(|group| group == self.group)
    }
}

impl RuntimeSessionService {
    /// Models a required audit refusal after a fixture has registered an
    /// issued pane transaction. Its normal result must still be retained.
    #[cfg(test)]
    pub(crate) fn retain_issued_pane_audit_refusal_for_tests(&mut self, turn_id: &str) {
        let source = self.capture_provider_failure_source(turn_id).unwrap();
        self.retain_provider_failure_refusal(
            source,
            &MezError::forbidden("fixture refused the required dispatch audit"),
            MezError::invalid_state(
                "pane shell transfer already handed off; automatic replay disabled",
            ),
        );
    }

    #[cfg(test)]
    pub(crate) fn capture_budget_pane_occurrence_for_tests(
        &self,
        turn_id: &str,
    ) -> crate::runtime::service_state::BudgetCapabilityProbeOwner {
        let turn = self.agent_turn_ledger().turn(turn_id).unwrap();
        let execution = &self.agent_turn_executions()[turn_id];
        crate::runtime::service_state::BudgetCapabilityProbeOwner {
            agent_id: turn.agent_id.clone(),
            conversation_id: turn.conversation_id.clone(),
            group: super::provider_execution::provider_log_execution_group_id(execution).unwrap(),
            action: execution.response.action_batch.as_ref().unwrap().actions[0].clone(),
            slot: execution.action_results[0].clone(),
        }
    }

    /// Qualifies result adoption, not retirement of the original marker or
    /// admission of new work. An issued result can settle during a budget hold.
    pub(in crate::runtime) fn shell_action_occurrence_is_current(
        &self,
        transaction: &crate::runtime::RunningShellTransactionRef,
        action_id: &str,
    ) -> bool {
        let crate::runtime::RunningShellTransactionKind::BudgetAgentAction { owner } =
            &transaction.kind
        else {
            return true;
        };
        let turn_id = &transaction.turn_id;
        let Some(turn) = self.agent_turn_ledger().turn(turn_id) else {
            return false;
        };
        if action_id != owner.action.id
            || turn.pane_id != transaction.pane_id
            || !matches!(
                turn.state,
                AgentTurnState::Running | AgentTurnState::Blocked
            )
            || !self.completion_settlement_binding_current(turn_id)
            || !self
                .agent_shell_store()
                .get(&turn.pane_id)
                .is_some_and(|session| {
                    session.session_id == turn.conversation_id
                        && session.running_turn_id.as_ref() == Some(turn_id)
                })
        {
            return false;
        }
        let Some(execution) = self.agent_turn_executions().get(turn_id) else {
            return false;
        };
        let slot = execution
            .action_results
            .iter()
            .find(|slot| slot.action_id == action_id);
        let action = execution
            .response
            .action_batch
            .as_ref()
            .and_then(|batch| batch.actions.iter().find(|action| action.id == action_id));
        slot.zip(action).is_some_and(|(slot, action)| {
            slot.status == mez_agent::ActionStatus::Running
                && owner.matches_occurrence(turn, execution, action, slot)
        })
    }

    /// Fence only the original action after a writer-granted capability probe
    /// fails. A probe is not the shell action and cannot settle a replacement.
    pub(in crate::runtime) fn retain_budget_capability_probe_failure(
        &mut self,
        turn_id: &str,
        pane_id: &str,
        owner: &crate::runtime::service_state::BudgetCapabilityProbeOwner,
        reason: &str,
    ) {
        let Some(source) = self.capture_provider_failure_source(turn_id) else {
            return;
        };
        let Some(execution) = source.execution.as_ref() else {
            return;
        };
        let Some(slot) = execution
            .action_results
            .iter()
            .find(|slot| !slot.is_terminal())
        else {
            return;
        };
        let Some(action) = execution.response.action_batch.as_ref().and_then(|batch| {
            batch
                .actions
                .iter()
                .find(|action| action.id == owner.action.id)
        }) else {
            return;
        };
        if source.turn.pane_id != pane_id
            || !self.completion_settlement_binding_current(turn_id)
            || !owner.matches_occurrence(&source.turn, execution, action, slot)
        {
            return;
        }
        self.retain_provider_failure_refusal(
            source,
            &MezError::invalid_state(reason),
            MezError::invalid_state("issued pane capability probe failed; workload not issued"),
        );
    }

    /// Captures the actual pre-report owner without requesting another history
    /// read, fabricating a request, or mutating pending publication obligations.
    pub(in crate::runtime::agent) fn capture_provider_failure_source(
        &self,
        turn_id: &str,
    ) -> Option<ProviderFailureSource> {
        Some(ProviderFailureSource {
            turn: self.agent_turn_ledger().turn(turn_id)?.clone(),
            context: self.agent_turn_contexts().get(turn_id).cloned(),
            execution: self.agent_turn_executions().get(turn_id).cloned(),
            history: self.agent_turn_history_source(turn_id).cloned(),
            imported_high_water: self.agent_turn_imported_history_sequence_high_water(turn_id),
            persistence_outcome: None,
        })
    }

    /// Keeps already-issued worker results alongside the pre-adoption source.
    /// This is refusal evidence only: neither copy may be installed as a live
    /// execution, used to retry writes, or treated as an audit/publication ACK.
    pub(in crate::runtime::agent) fn capture_provider_persistence_failure_source(
        &self,
        turn: &AgentTurnRecord,
        outcome: &RuntimeAgentProviderPersistenceOutcome,
    ) -> ProviderFailureSource {
        ProviderFailureSource {
            turn: turn.clone(),
            context: self.agent_turn_contexts().get(&turn.turn_id).cloned(),
            execution: self.agent_turn_executions().get(&turn.turn_id).cloned(),
            history: self.agent_turn_history_source(&turn.turn_id).cloned(),
            imported_high_water: self
                .agent_turn_imported_history_sequence_high_water(&turn.turn_id),
            persistence_outcome: Some(Box::new(outcome.clone())),
        }
    }

    /// Contains an accepted outcome's adoption failure without regenerating a
    /// failed execution. An inner stage may already have retained a refusal;
    /// preserve its first source/cause and fill missing outcome custody only.
    pub(in crate::runtime::agent) fn retain_provider_persistence_adoption_refusal(
        &mut self,
        mut source: ProviderFailureSource,
        error: &MezError,
    ) {
        if let Some(refusal) = self
            .agent
            .provider_failure_refusals
            .get_mut(&source.turn.turn_id)
        {
            if refusal.source.turn.agent_id == source.turn.agent_id
                && refusal.source.turn.pane_id == source.turn.pane_id
                && refusal.source.turn.conversation_id == source.turn.conversation_id
                && refusal.source.persistence_outcome.is_none()
            {
                refusal.source.persistence_outcome = source.persistence_outcome.take();
            }
            return;
        }
        self.retain_provider_failure_refusal(
            source,
            error,
            MezError::invalid_state(
                "issued provider persistence results retained after adoption refusal; automatic replay disabled",
            ),
        );
    }

    /// Compares original retained evidence without exposing it or granting replay.
    #[cfg(test)]
    pub(crate) fn retained_persistence_outcome_matches_for_tests(
        &self,
        expected: &RuntimeAgentProviderPersistenceOutcome,
    ) -> bool {
        if self.agent.persistence_custody.matches(expected) {
            return true;
        }
        self.agent
            .provider_failure_refusals
            .get(&expected.turn.turn_id)
            .filter(|refusal| {
                if let Some(failure) = &expected.execution_failure {
                    refusal.cause.kind() == failure.error.kind()
                        && refusal.cause.message() == failure.error.message()
                } else {
                    refusal.cause.kind() == crate::error::MezErrorKind::Forbidden
                        && refusal
                            .cause
                            .message()
                            .contains("audit logging is required but disabled")
                }
            })
            .and_then(|refusal| refusal.source.persistence_outcome.as_deref())
            == Some(expected)
    }

    /// Tests only actual retained refusal ownership, never error text.
    #[cfg(test)]
    pub(crate) fn provider_failure_cause_for_tests(&self, turn: &str) -> Option<&MezError> {
        self.agent
            .provider_failure_refusals
            .get(turn)
            .map(|refusal| &refusal.cause)
    }

    #[cfg(test)]
    pub(crate) fn refused_pane_settlement_errors_for_tests(
        &self,
        turn: &str,
    ) -> (Option<&MezError>, Option<&MezError>) {
        let refusal = &self.agent.provider_failure_refusals[turn];
        (
            refusal.pane_result_audit_error.as_ref(),
            refusal.pane_result_context_error.as_ref(),
        )
    }

    /// Tests only actual retained refusal ownership, never error text.
    pub(in crate::runtime) fn agent_provider_failure_is_refused(&self, turn_id: &str) -> bool {
        self.agent.provider_failure_refusals.contains_key(turn_id)
    }

    /// Borrows the immutable pre-refusal execution solely to retain an already
    /// issued result. This does not restore live delivery, paint, publication,
    /// worker admission or continuation authority to the blocked turn.
    pub(in crate::runtime::agent) fn provider_failure_original_execution(
        &self,
        turn_id: &str,
    ) -> Option<(&AgentTurnRecord, &AgentTurnExecution)> {
        let source = &self.agent.provider_failure_refusals.get(turn_id)?.source;
        Some((&source.turn, source.execution.as_ref()?))
    }

    /// Observes retained custody without granting a restore/retry capability.
    #[cfg(test)]
    pub(crate) fn provider_failure_source_for_tests(
        &self,
        turn: &str,
    ) -> Option<(&AgentContext, Option<&AgentTurnExecution>)> {
        let refusal = self.agent.provider_failure_refusals.get(turn)?;
        Some((
            refusal.source.context.as_ref()?,
            refusal.source.execution.as_ref(),
        ))
    }

    /// Rejects new source consumers and destructive cleanup for the affected
    /// pane. A new CID cannot launder its unresolved original obligations.
    pub(in crate::runtime) fn ensure_provider_failure_pane_open(&self, pane: &str) -> Result<()> {
        if let Some(refusal) = self
            .agent
            .provider_failure_refusals
            .values()
            .find(|refusal| refusal.source.turn.pane_id == pane)
        {
            let mut diagnostic = format!(
                "provider failure settlement refused for {}; source retained, automatic retry disabled; settlement: {}",
                refusal.source.turn.turn_id, refusal.settlement
            );
            if let Some(error) = &refusal.pane_result_audit_error {
                diagnostic.push_str(&format!("; required pane result audit: {:?}", error.kind()));
            }
            if let Some(error) = &refusal.pane_result_context_error {
                diagnostic.push_str(&format!(
                    "; required pane result chronology: {:?}",
                    error.kind()
                ));
            }
            return Err(refusal.cause.clone().with_context(diagnostic));
        }
        Ok(())
    }

    /// Releases only inference scheduling capacity. All original context,
    /// execution, bookkeeping and issued-effect custody survives refusal.
    /// Optional reporting errors are retained without recursive reporting.
    pub(in crate::runtime::agent) fn retain_provider_failure_refusal(
        &mut self,
        source: ProviderFailureSource,
        cause: &MezError,
        settlement: MezError,
    ) {
        let turn = source.turn.clone();
        if self.agent_provider_failure_is_refused(&turn.turn_id) {
            return;
        }
        let diagnostic = format!(
            "agent: provider failure settlement refused; turn={} source retained; automatic retry disabled; retained_context={} retained_execution={} history_source={} imported_high_water={}; cause={}; settlement={}",
            turn.turn_id,
            source.context.is_some(),
            source.execution.is_some(),
            source.history.is_some(),
            source.imported_high_water,
            cause,
            settlement
        );
        self.agent.provider_failure_refusals.insert(
            turn.turn_id.clone(),
            ProviderFailureRefusal {
                source,
                cause: cause.clone(),
                settlement,
                local_errors: Vec::new(),
                pane_result_audit_error: None,
                pane_result_context_error: None,
            },
        );
        self.agent
            .pending_agent_provider_tasks
            .remove(&turn.turn_id);
        self.agent
            .claimed_agent_provider_tasks
            .remove(&turn.turn_id);
        let mut local_errors = Vec::new();
        if self
            .agent
            .agent_scheduler
            .running_turns()
            .any(|work| work.turn_id == turn.turn_id)
            && let Err(error) = self.agent.agent_scheduler.block_running(&turn.turn_id)
        {
            local_errors.push(error.into());
        }
        if self
            .agent_turn_ledger()
            .turn(&turn.turn_id)
            .is_some_and(|current| current.state == AgentTurnState::Running)
            && let Err(error) = self
                .agent_turn_ledger_mut()
                .finish_turn(&turn.turn_id, AgentTurnState::Blocked)
        {
            local_errors.push(error.into());
        }
        self.reconcile_active_turn_sleep_inhibition();
        if let Err(error) =
            self.append_agent_trace_turn_event(&turn.pane_id, &turn.turn_id, &diagnostic)
        {
            local_errors.push(error);
        }
        if let Err(error) =
            self.append_agent_error_text_to_terminal_buffer(&turn.pane_id, &diagnostic)
        {
            local_errors.push(error);
        }
        if let Err(error) = self.start_ready_agent_turns() {
            local_errors.push(error);
        }
        // A fixed number of one-shot local operations; no retries or growing
        // secondary-error ledger on duplicate failure delivery.
        if let Some(refusal) = self.agent.provider_failure_refusals.get_mut(&turn.turn_id) {
            refusal.local_errors = local_errors;
        }
    }

    /// Settles the original pane result as far as possible without reopening
    /// the refused turn. Required failures remain distinct from optional paint
    /// diagnostics. The live execution retains the observed result even if
    /// chronology cannot accept it; neither audit nor the action is replayed.
    pub(in crate::runtime) fn retain_refused_pane_result(
        &mut self,
        turn_id: &str,
        results: &[ActionResult],
    ) {
        if let Err(error) = self.commit_settled_action_results_context(turn_id, results)
            && let Some(refusal) = self.agent.provider_failure_refusals.get_mut(turn_id)
        {
            refusal.pane_result_context_error.get_or_insert(error);
        }
    }

    /// An entered fallback audit may have had effects. Keep its first error,
    /// but do not drop the actual pane result or try the audit again.
    pub(in crate::runtime) fn settle_pane_result_audit(
        &mut self,
        turn_id: &str,
        audit: Result<()>,
    ) -> Result<()> {
        match audit {
            Err(error) => match self.agent.provider_failure_refusals.get_mut(turn_id) {
                Some(refusal) => {
                    refusal.pane_result_audit_error.get_or_insert(error);
                    Ok(())
                }
                None => Err(error),
            },
            Ok(()) => Ok(()),
        }
    }
}
