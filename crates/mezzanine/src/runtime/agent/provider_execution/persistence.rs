//! Blocking provider-settlement persistence work.
//!
//! The serialized runtime actor validates provider completions and prepares
//! immutable repository/action context. This module prepares checked fork history
//! or performs SQLite-backed memory and issue actions in separate phases,
//! preserving family ordering before returning typed
//! results for actor-owned audit, presentation, scheduler, and continuation
//! application. The complete captured action identity frame is checked before
//! any memory/issue effects. This structural check is not budget admission,
//! argument validation, or permission to replay an issued action. Returned
//! executor errors retain preceding results and the original error; later
//! candidates remain unissued. Each ordinary phase executes at most one action
//! before returning to the actor; captured stores/scopes survive that boundary.
//! Executor unwind returns the same original phase as an uncertain local
//! refusal, not a fabricated failed action. Cancellation/observer custody and
//! physical worker retirement are separate obligations, not provided here.

use super::super::{
    ActionStatus, AgentActionPayload, AgentTurnState, MezError, Result,
    runtime_agent_turn_state_from_action_results,
};
use crate::runtime::{RuntimeAgentProviderPersistenceOutcome, RuntimeAgentProviderPersistenceWork};

/// Reads actor-captured fork history or settles memory and issue actions on a worker.
pub(crate) fn execute_agent_provider_persistence_work(
    work: RuntimeAgentProviderPersistenceWork,
) -> Result<RuntimeAgentProviderPersistenceOutcome> {
    if work.is_actor_phase() {
        return Err(MezError::invalid_state(
            "inline phase requires original actor custody",
        ));
    }
    if work
        .budget_claim
        .as_ref()
        .is_some_and(|claim| !claim.transferred())
        && !work.issuance.withdrawn()
    {
        // An accidental direct delivery must not consume issuance, perform I/O,
        // or turn a descriptive read into permission for this original phase.
        return Err(MezError::invalid_state(
            "provider persistence has no writer-ordered budget claim",
        ));
    }
    let RuntimeAgentProviderPersistenceWork {
        issuance,
        #[cfg(test)]
        panic_at_effect_for_tests,
        budget_claim: _,
        phase: _,
        turn,
        generation,
        model_profile,
        provider_id,
        execution,
        fork_read,
        bookkeeping_read,
        memory_enabled,
        memory_store,
        memory_scopes,
        memory_default_ttl_days,
        issues_enabled,
        issue_store,
        issue_project,
        mut issue_family_started,
        mut issue_query_freshness,
        actions_executed_before_persistence,
        settled_action_results_before_persistence,
    } = work;
    // Duplicate delivery is not failure of the genuine worker. Do not validate,
    // read, write, or emit an error that could consume its still-live generation.
    if !issuance.claim() {
        let withdrawn_delivery = issuance.withdrawn();
        return Ok(RuntimeAgentProviderPersistenceOutcome {
            issuance,
            duplicate_delivery: !withdrawn_delivery,
            withdrawn_delivery,
            execution_failure: None,
            context: None,
            turn,
            generation,
            model_profile,
            provider_id,
            execution,
            fork_read: None,
            fork_snapshot: None,
            bookkeeping_read: None,
            bookkeeping_history: None,
            memory_results: Vec::new(),
            issue_results: Vec::new(),
            issue_query_freshness,
            issue_records_changed: false,
            actions_executed_before_persistence,
            settled_action_results_before_persistence,
        });
    }
    // Only the successful single-use claimant reports executor exit, including
    // an error or unwind. Cloned or withdrawn deliveries cannot advance timing.
    let _return_observation = issuance.observe_worker_return();
    if let Some(fork) = fork_read {
        #[cfg(test)]
        fork.read.signal_worker_started();
        let snapshot = fork
            .read
            .execute()
            .map_err(|error| error.message().to_string());
        return Ok(RuntimeAgentProviderPersistenceOutcome {
            issuance,
            duplicate_delivery: false,
            withdrawn_delivery: false,
            execution_failure: None,
            turn,
            generation,
            model_profile,
            provider_id,
            execution,
            fork_read: Some(fork),
            fork_snapshot: Some(snapshot),
            context: None,
            bookkeeping_read: None,
            bookkeeping_history: None,
            memory_results: Vec::new(),
            issue_results: Vec::new(),
            issue_query_freshness,
            issue_records_changed: false,
            actions_executed_before_persistence,
            settled_action_results_before_persistence,
        });
    }
    if let Some(read) = bookkeeping_read {
        let (history, sequence) =
            read.execute_provider_read(|| issuance.bookkeeping_lock_cancelled())?;
        if read.reuse_terminal {
            issuance.retain_terminal_read(&history, sequence);
        }
        return Ok(RuntimeAgentProviderPersistenceOutcome {
            issuance,
            duplicate_delivery: false,
            withdrawn_delivery: false,
            execution_failure: None,
            turn,
            generation,
            model_profile,
            provider_id,
            execution,
            fork_read: None,
            fork_snapshot: None,
            bookkeeping_read: Some(read),
            bookkeeping_history: Some((history, sequence)),
            context: None,
            memory_results: Vec::new(),
            issue_results: Vec::new(),
            issue_query_freshness,
            issue_records_changed: false,
            actions_executed_before_persistence,
            settled_action_results_before_persistence,
        });
    }
    let Some(batch) = execution.response.action_batch.as_ref() else {
        if !execution.action_results.is_empty() {
            return Err(MezError::invalid_state(
                "provider persistence results have no captured action batch",
            ));
        }
        return Ok(RuntimeAgentProviderPersistenceOutcome {
            issuance,
            duplicate_delivery: false,
            withdrawn_delivery: false,
            execution_failure: None,
            context: None,
            turn,
            generation,
            model_profile,
            provider_id,
            execution,
            fork_read: None,
            fork_snapshot: None,
            bookkeeping_read: None,
            bookkeeping_history: None,
            memory_results: Vec::new(),
            issue_results: Vec::new(),
            issue_query_freshness,
            issue_records_changed: false,
            actions_executed_before_persistence,
            settled_action_results_before_persistence,
        });
    };

    // A late missing/aliased/foreign result must not turn an earlier committed
    // action into an error with no returned result. Qualify the entire captured
    // frame before either family; later execution still uses original indexes.
    if execution.request.turn_id != turn.turn_id || execution.request.agent_id != turn.agent_id {
        return Err(MezError::invalid_state(
            "provider persistence execution owner does not match captured turn",
        ));
    }
    let mut actions = std::collections::BTreeMap::new();
    for action in &batch.actions {
        if action.id.is_empty() || actions.insert(action.id.as_str(), action).is_some() {
            return Err(MezError::invalid_state(
                "provider persistence action identity is empty or duplicated",
            ));
        }
    }
    let mut result_ids = std::collections::BTreeSet::new();
    for pending in &execution.action_results {
        let action = actions.get(pending.action_id.as_str()).ok_or_else(|| {
            MezError::invalid_state("provider persistence result does not match an action")
        })?;
        if pending.turn_id != turn.turn_id
            || pending.agent_id != turn.agent_id
            || pending.action_type != action.action_type()
            || !result_ids.insert(pending.action_id.as_str())
        {
            return Err(MezError::invalid_state(
                "provider persistence result identity does not match captured action",
            ));
        }
    }
    if result_ids.len() != actions.len() {
        return Err(MezError::invalid_state(
            "provider persistence action is missing its captured result",
        ));
    }

    let mut memory_results = Vec::new();
    let mut issue_results = Vec::new();
    let mut issue_records_changed = false;
    let mut result_index = 0;
    // Keep the partial outcome outside the fallible suffix. A returned error
    // is not proof the failing executor had no effects, and never grants replay.
    // The boundary owns no reusable mutable store transaction: executors own
    // their local connections, which unwind normally. Retained vectors and the
    // index are diagnostic evidence only after unwind; no continuation context
    // or retry permission is returned. Do not format arbitrary panic payloads.
    let executed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
        for (index, pending) in execution.action_results.iter().enumerate() {
            if pending.status != ActionStatus::Running
                || !matches!(pending.action_type, "memory_search" | "memory_store")
            {
                continue;
            }
            result_index = index;
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == pending.action_id)
                .ok_or_else(|| {
                    MezError::invalid_state("running memory result does not match an action")
                })?;
            #[cfg(test)]
            if panic_at_effect_for_tests == Some(false) {
                panic!("fixture persistence executor before effect");
            }
            let run = || super::super::memory::execute_memory_action_with_context(
                &turn,
                action,
                memory_enabled,
                memory_store.as_ref(),
                &memory_scopes,
                memory_default_ttl_days,
            );
            #[cfg(test)]
            let result = crate::storage::memory::with_memory_contention_gate(
                issuance.take_memory_contention_gate_for_tests(), run,
            )?;
            #[cfg(not(test))]
            let result = run()?;
            #[cfg(test)]
            if panic_at_effect_for_tests == Some(true) {
                panic!("fixture persistence executor after effect");
            }
            memory_results.push((index, result));
            return Ok(());
        }

        let projected_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        if issue_family_started
            || projected_state == AgentTurnState::Running
            || crate::runtime::RuntimeSessionService::search_local_suffix_eligible(&execution)
        {
            for (index, pending) in execution.action_results.iter().enumerate() {
                if pending.status != ActionStatus::Running
                    || !matches!(
                        pending.action_type,
                        "issue_add" | "issue_update" | "issue_query" | "issue_delete"
                    )
                {
                    continue;
                }
                result_index = index;
                let action = batch
                    .actions
                    .iter()
                    .find(|action| action.id == pending.action_id)
                    .ok_or_else(|| {
                        MezError::invalid_state("running issue result does not match an action")
                    })?;
                if !matches!(
                    action.payload,
                    AgentActionPayload::IssueAdd { .. }
                        | AgentActionPayload::IssueUpdate { .. }
                        | AgentActionPayload::IssueQuery { .. }
                        | AgentActionPayload::IssueDelete { .. }
                ) {
                    return Err(MezError::invalid_state(
                        "running issue result has a non-issue action payload",
                    ));
                }
                #[cfg(test)]
                if panic_at_effect_for_tests == Some(false) {
                    panic!("fixture persistence executor before effect");
                }
                let (result, changed) = super::super::issues::execute_issue_action_with_context(
                    &turn,
                    action,
                    issues_enabled,
                    issue_store.as_ref(),
                    &issue_project,
                    &mut issue_query_freshness,
                )?;
                #[cfg(test)]
                if panic_at_effect_for_tests == Some(true) {
                    panic!("fixture persistence executor after effect");
                }
                issue_records_changed = issue_records_changed || changed;
                issue_results.push((index, result));
                issue_family_started = true;
                return Ok(());
            }
        }
        Ok(())
    }))
    .unwrap_or_else(|_| {
        Err(MezError::invalid_state(
            "provider persistence executor panicked; effects may be uncertain; automatic replay disabled",
        ))
    });
    let execution_failure = executed.err().map(|error| {
        crate::runtime::agent_state::RuntimeProviderPersistenceFailure {
            result_index,
            error: std::sync::Arc::new(error),
        }
    });
    let context = execution_failure.is_none().then_some(
        crate::runtime::agent_state::RuntimeProviderPersistenceContext {
            memory_enabled,
            memory_store,
            memory_scopes,
            memory_default_ttl_days,
            issues_enabled,
            issue_store,
            issue_project,
            issue_family_started,
        },
    );

    Ok(RuntimeAgentProviderPersistenceOutcome {
        issuance,
        duplicate_delivery: false,
        withdrawn_delivery: false,
        execution_failure,
        context,
        turn,
        generation,
        model_profile,
        provider_id,
        execution,
        fork_read: None,
        fork_snapshot: None,
        bookkeeping_read: None,
        bookkeeping_history: None,
        memory_results,
        issue_results,
        issue_query_freshness,
        issue_records_changed,
        actions_executed_before_persistence,
        settled_action_results_before_persistence,
    })
}

/// Preserve memory-before-issue ordering, including the existing rule that
/// remaining memory actions settle before a failed memory family skips issues.
pub(super) fn persistence_action_pending(
    execution: &super::super::AgentTurnExecution,
    issue_family_started: bool,
) -> bool {
    execution.action_results.iter().any(|result| {
        result.status == ActionStatus::Running
            && (matches!(result.action_type, "memory_search" | "memory_store")
                || ((issue_family_started
                    || execution.terminal_state == AgentTurnState::Running
                    || crate::runtime::RuntimeSessionService::search_local_suffix_eligible(
                        execution,
                    ))
                    && matches!(
                        result.action_type,
                        "issue_add" | "issue_update" | "issue_query" | "issue_delete"
                    )))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{RuntimeSessionService, RuntimeSideEffect};
    use crate::test_support::runtime::RuntimeServiceFixture;
    use mez_agent::{ActionResult, AgentAction, AgentTurnExecution, ModelProfile};

    /// Reserves the exact production completion group before original worker
    /// issuance, as mixed native batches do. This isolates the persistence and
    /// recovery ports; it does not claim stored-send or full supervisor coverage.
    #[tokio::test]
    async fn persistence_failed_prefix_cannot_race_completion_recovery() {
        for memory in [false, true] {
            let root = std::env::temp_dir().join(format!(
                "mez-persistence-recovery-{}",
                crate::storage::token_usage::new_token_usage_event_id()
            ));
            std::fs::create_dir(&root).unwrap();
            let owned = root.clone();
            let result = tokio::spawn(async move {
                let mut service = RuntimeServiceFixture::new()
                    .control_socket(owned.join("control.sock"))
                    .build();
                service.set_config_root(owned.clone());
                service.use_provider_settlement_effect_adapter();
                service
                    .attach_primary(
                        "primary",
                        true,
                        mez_mux::layout::Size::new(80, 24).unwrap(),
                        120,
                    )
                    .unwrap();
                service.session.set_pane_live_state("%1", false).unwrap();
                service
                    .agent_shell_store_mut()
                    .enter_or_resume("%1")
                    .unwrap();
                let started = service
                    .start_agent_prompt_turn("%1", "original persistence")
                    .unwrap();
                let turn = service
                    .agent_turn_ledger()
                    .turn(&started.turn_id)
                    .unwrap()
                    .clone();
                service.remove_pending_agent_provider_task(&turn.turn_id);
                let profile = ModelProfile {
                    provider: "runtime-batch".into(),
                    model: "test".into(),
                    ..Default::default()
                };
                let request = crate::integrations::agent::context::assemble_model_request(
                    &profile,
                    mez_agent::ProviderApiCompatibility::OpenAiResponses,
                    &turn,
                    &service.agent_turn_contexts()[&turn.turn_id],
                )
                .unwrap();
                let action = |failed: bool| AgentAction {
                    id: if failed { "failed" } else { "remaining" }.into(),
                    payload: if memory {
                        AgentActionPayload::MemoryStore {
                            kind: "fact".into(),
                            priority: None,
                            scope: Some("global".into()),
                            keywords: Vec::new(),
                            content: if failed { "" } else { "Recovery fixture fact" }.into(),
                            expires_in_days: Some(1),
                        }
                    } else {
                        AgentActionPayload::IssueAdd {
                            kind: "task".into(),
                            state: None,
                            priority: None,
                            title: "Recovery fixture issue".into(),
                            body: None,
                            notes: None,
                            depends_on: if failed {
                                vec!["missing-fixture-dependency".into()]
                            } else {
                                Vec::new()
                            },
                        }
                    },
                };
                let actions = vec![action(true), action(false)];
                let execution = AgentTurnExecution {
                    request,
                    response: mez_agent::ModelResponse {
                        provider: profile.provider.clone(),
                        model: profile.model.clone(),
                        raw_text: "original persistence".into(),
                        usage: Default::default(),
                        latest_request_usage: None,
                        quota_usage: Default::default(),
                        provider_transcript_events: Vec::new(),
                        action_batch: Some(mez_agent::MaapBatch {
                            rationale: "original persistence".into(),
                            actions: actions.clone(),
                        }),
                    },
                    action_results: actions
                        .iter()
                        .map(|action| ActionResult::running(&turn, action, Vec::new(), None))
                        .collect(),
                    final_turn: false,
                    terminal_state: AgentTurnState::Running,
                    latest_response_usage: Default::default(),
                    routing_token_usage_by_model: Default::default(),
                };
                service
                    .apply_agent_provider_execution_async_for_tests(&turn, &profile, execution)
                    .await
                    .unwrap();
                let first = next_work(&mut service);
                service
                    .agent_turn_executions_mut()
                    .insert(turn.turn_id.clone(), first.execution.clone());
                let group =
                    super::super::provider_log_execution_group_id(&first.execution).unwrap();
                service
                    .reserve_completion_group(&turn.turn_id, &group)
                    .unwrap();
                let outcome = tokio::task::spawn_blocking(move || {
                    execute_agent_provider_persistence_work(*first)
                })
                .await
                .unwrap()
                .unwrap();
                assert_eq!(
                    outcome
                        .memory_results
                        .iter()
                        .chain(&outcome.issue_results)
                        .next()
                        .unwrap()
                        .1
                        .status,
                    ActionStatus::Failed
                );
                service
                    .apply_agent_provider_persistence_settled_transition(outcome)
                    .await
                    .unwrap();
                let remaining = next_work(&mut service);
                let generation = remaining.generation;
                let prefix = service.agent_turn_executions()[&turn.turn_id].clone();
                assert!(service.completion_group_publication_ready(&turn.turn_id));
                assert_recovery_inert(&mut service, &turn.turn_id, generation, &prefix);
                // Before the worker returns, an owned issue sibling must not
                // be relabeled as skipped by a failure continuation.
                if !memory {
                    assert_skipped_issue_settlement_inert(&service, &turn, &prefix);
                }
                let retired_fixture = (!memory).then(|| (*remaining).clone());
                let outcome = tokio::task::spawn_blocking(move || {
                    execute_agent_provider_persistence_work(*remaining)
                })
                .await
                .unwrap()
                .unwrap();
                assert!(!outcome.withdrawn_delivery && outcome.execution_failure.is_none());
                assert_eq!(
                    outcome
                        .memory_results
                        .iter()
                        .chain(&outcome.issue_results)
                        .next()
                        .unwrap()
                        .1
                        .status,
                    ActionStatus::Succeeded
                );
                assert_recovery_inert(&mut service, &turn.turn_id, generation, &prefix);
                if !memory {
                    assert!(outcome.issuance.claimed());
                    assert_skipped_issue_settlement_inert(&service, &turn, &prefix);
                }
                service
                    .apply_agent_provider_persistence_settled_transition(outcome.clone())
                    .await
                    .unwrap();
                assert!(
                    !service
                        .apply_agent_provider_persistence_settled_transition(outcome)
                        .await
                        .unwrap()
                        .applied
                );
                for _ in 0..4 {
                    let effects = service.drain_provider_settlement_transition().side_effects;
                    if effects.is_empty() {
                        break;
                    }
                    for effect in effects {
                        let RuntimeSideEffect::SettleAgentProviderPersistence { work } = effect
                        else {
                            continue;
                        };
                        let outcome = tokio::task::spawn_blocking(move || {
                            execute_agent_provider_persistence_work(*work)
                        })
                        .await
                        .unwrap()
                        .unwrap();
                        service
                            .apply_agent_provider_persistence_settled_transition(outcome)
                            .await
                            .unwrap();
                    }
                }
                assert_eq!(
                    service.pending_agent_provider_tasks().len(),
                    usize::from(!memory),
                    "settled correction: memory={memory}, state={:?}, failures={:?}",
                    service
                        .agent_turn_ledger()
                        .turn(&turn.turn_id)
                        .map(|turn| turn.state),
                    service.completion_required_failures_for_tests(&turn.turn_id),
                );
                assert_eq!(
                    service
                        .agent_turn_ledger()
                        .turn(&turn.turn_id)
                        .unwrap()
                        .state,
                    if memory {
                        AgentTurnState::Failed
                    } else {
                        AgentTurnState::Running
                    }
                );
                assert!(
                    service
                        .completion_required_failures_for_tests(&turn.turn_id)
                        .is_empty()
                );
                assert!(!service.completion_admission_is_inhibited());
                if let Some(mut work) = retired_fixture {
                    // Model an issued delivery whose outcome has not returned
                    // after removal of the live owner. Only custody remains.
                    let (generation, issuance) =
                        service.mark_agent_provider_persistence_phase(&turn.turn_id);
                    work.generation = generation;
                    work.issuance = issuance;
                    service.agent.persistence_custody.reserve(&work).unwrap();
                    assert!(work.issuance.claim());
                    assert!(service.clear_agent_provider_persistence_pending(&turn.turn_id));
                    assert_eq!(
                        service.agent_provider_persistence_generation(&turn.turn_id),
                        None
                    );
                    assert_skipped_issue_settlement_inert(&service, &turn, &prefix);
                    service
                        .agent
                        .persistence_custody
                        .release(&turn.turn_id, generation);
                }
                drop(service);
                let (file, table) = if memory {
                    ("memory.sqlite", "memory_records")
                } else {
                    ("issues.sqlite", "issues")
                };
                let connection = rusqlite::Connection::open_with_flags(
                    owned.join(file),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .unwrap();
                assert_eq!(
                    connection
                        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row
                            .get::<_, i64>(0))
                        .unwrap(),
                    1
                );
            })
            .await;
            std::fs::remove_dir_all(&root).unwrap();
            assert!(!root.exists());
            result.unwrap();
        }
    }

    fn assert_skipped_issue_settlement_inert(
        service: &RuntimeSessionService,
        turn: &mez_agent::AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) {
        assert_eq!(execution.terminal_state, AgentTurnState::Failed);
        assert!(execution.action_results.iter().any(|result| {
            result.action_type == "issue_add" && result.status == ActionStatus::Running
        }));
        let mut proposed = execution.clone();
        assert!(!service.settle_skipped_issue_actions(turn, &mut proposed));
        assert_eq!(&proposed, execution);
    }

    fn next_work(service: &mut RuntimeSessionService) -> Box<RuntimeAgentProviderPersistenceWork> {
        service
            .drain_provider_settlement_transition()
            .side_effects
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                _ => None,
            })
            .expect("original persistence phase")
    }

    fn assert_recovery_inert(
        service: &mut RuntimeSessionService,
        turn: &str,
        generation: u64,
        prefix: &AgentTurnExecution,
    ) {
        service.retry_completion_publications();
        assert_eq!(
            service.agent_provider_persistence_generation(turn),
            Some(generation)
        );
        assert_eq!(
            service.agent_turn_executions().get(turn),
            Some(prefix),
            "completion recovery consumed a persistence-owned prefix"
        );
        assert_eq!(service.completion_failure_audit_phase_for_tests(turn), None);
        assert!(!service.agent_provider_task_is_pending(turn));
        assert!(service.agent_turn_is_running(turn));
        assert!(!service.completion_admission_is_inhibited());
    }
}
