//! Exact provider-persistence settlement ownership regressions.
//!
//! A worker generation identifies an immutable turn/conversation owner, not
//! whichever conversation a pane happens to display when settlement arrives.

use super::*;

/// Withdrawal is permanent only before the one original claim. The race has
/// exactly one winner, never reopens issuance, and does not cancel an issued
/// worker. This cell test is not per-action budget or physical-retirement proof.
#[test]
fn runtime_provider_persistence_withdrawal_orders_once_against_original_claim() {
    use crate::runtime::agent_state::RuntimeProviderPersistenceIssuance;
    let withdrawn = RuntimeProviderPersistenceIssuance::default();
    withdrawn.withdraw();
    assert!(withdrawn.withdrawn());
    assert!(!withdrawn.clone().claim());
    let issued = RuntimeProviderPersistenceIssuance::default();
    assert!(issued.claim());
    issued.withdraw();
    assert!(!issued.withdrawn());
    assert!(!issued.clone().claim());
    for _ in 0..32 {
        let original = RuntimeProviderPersistenceIssuance::default();
        let delivery = original.clone();
        let retirement = original.clone();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let other = barrier.clone();
        let claimed = std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                barrier.wait();
                delivery.claim()
            });
            other.wait();
            retirement.withdraw();
            worker.join().unwrap()
        });
        assert_eq!(original.withdrawn(), !claimed);
        assert!(!original.claim());
        original.withdraw();
        assert_eq!(original.withdrawn(), !claimed);
    }
}

/// A still-live persistence generation must not fail a replacement conversation
/// or leave the original turn stranded after its pane binding changes.
#[test]
fn runtime_provider_persistence_failure_rejects_replaced_conversation() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "persist original work")
        .unwrap();
    let generation = service.mark_agent_provider_persistence_pending(&started.turn_id);
    service
        .agent_shell_store_mut()
        .finish_turn("%1", &started.turn_id)
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "replacement-conversation", 0)
        .unwrap();
    let transition = service
        .apply_agent_provider_persistence_failed_transition(
            &started.turn_id,
            generation,
            "test",
            "worker_lost",
            "uncertain writes must not replay",
        )
        .unwrap();
    assert!(
        !transition.applied,
        "stale conversation failure must be rejected"
    );
    assert_eq!(
        service.agent_shell_store().get("%1").unwrap().session_id,
        "replacement-conversation"
    );
    assert_eq!(
        service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .transcript_entries,
        0
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turn(&started.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Interrupted
    );
    assert_eq!(
        service.agent_provider_persistence_generation(&started.turn_id),
        None
    );
    assert_replacement_can_start(&mut service, &started.turn_id);
}

/// A forged success identity cannot consume the genuine owner's generation;
/// cancellation then makes both late success and failure inert.
#[tokio::test]
async fn runtime_provider_persistence_mismatched_success_preserves_claim() {
    let (mut service, turn, generation) = persistence_fixture();
    let mut outcome = empty_persistence_outcome(&turn, generation);
    outcome.turn.conversation_id = "forged-conversation".to_string();
    assert!(
        !service
            .apply_agent_provider_persistence_settled_transition(outcome)
            .await
            .unwrap()
            .applied
    );
    assert_eq!(
        service.agent_provider_persistence_generation(&turn.turn_id),
        Some(generation)
    );
    service.stop_agent_turn_for_pane("%1").unwrap();
    assert!(
        !service
            .apply_agent_provider_persistence_settled_transition(empty_persistence_outcome(
                &turn, generation
            ),)
            .await
            .unwrap()
            .applied
    );
    assert!(
        !service
            .apply_agent_provider_persistence_failed_transition(
                &turn.turn_id,
                generation,
                "test",
                "late",
                "uncertain write",
            )
            .unwrap()
            .applied
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turn(&turn.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Interrupted
    );
}

/// Success uses the same detached-owner retirement as failure and cannot apply
/// returned action results to the pane's replacement conversation.
#[tokio::test]
async fn runtime_provider_persistence_success_rejects_replaced_conversation() {
    let (mut service, turn, generation) = persistence_fixture();
    service
        .agent_shell_store_mut()
        .finish_turn("%1", &turn.turn_id)
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "replacement", 0)
        .unwrap();
    assert!(
        !service
            .apply_agent_provider_persistence_settled_transition(empty_persistence_outcome(
                &turn, generation
            ),)
            .await
            .unwrap()
            .applied
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turn(&turn.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Interrupted
    );
    assert_eq!(
        service.agent_shell_store().get("%1").unwrap().session_id,
        "replacement"
    );
    assert_eq!(
        service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .transcript_entries,
        0
    );
    assert_eq!(
        service.agent_provider_persistence_generation(&turn.turn_id),
        None
    );
    assert_replacement_can_start(&mut service, &turn.turn_id);
}

/// Older worker failures cannot clear a later generation of the same owner.
#[test]
fn runtime_provider_persistence_failure_is_exact_generation_and_once() {
    let (mut service, turn, old) = persistence_fixture();
    let current = service.mark_agent_provider_persistence_pending(&turn.turn_id);
    assert!(
        !service
            .apply_agent_provider_persistence_failed_transition(
                &turn.turn_id,
                old,
                "test",
                "late",
                "old failure",
            )
            .unwrap()
            .applied
    );
    assert_eq!(
        service.agent_provider_persistence_generation(&turn.turn_id),
        Some(current)
    );
    assert!(
        service
            .apply_agent_provider_persistence_failed_transition(
                &turn.turn_id,
                current,
                "test",
                "lost",
                "writes may have committed",
            )
            .unwrap()
            .applied
    );
    assert!(
        !service
            .apply_agent_provider_persistence_failed_transition(
                &turn.turn_id,
                current,
                "test",
                "duplicate",
                "duplicate failure",
            )
            .unwrap()
            .applied
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turn(&turn.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Failed
    );
}

/// A genuine primary Pause arriving after one physical result must prevent
/// offering another original persistence action. Explicit Resume supersedes
/// that unissued sibling rather than implicitly executing it.
#[tokio::test]
async fn runtime_provider_persistence_step_honors_pause_before_next_offer() {
    let root = std::env::temp_dir().join(format!(
        "mez-persistence-pause-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    std::fs::create_dir(&root).unwrap();
    let client_root = root.clone();
    let result = tokio::spawn(async move {
        let root = client_root;
        let (mut service, turn, _) = persistence_fixture();
        service.set_config_root(root.clone());
        service.session.set_pane_live_state("%1", false).unwrap();
        service.use_provider_settlement_effect_adapter();
        service.clear_agent_provider_persistence_pending(&turn.turn_id);
        let primary = service
            .session()
            .clients()
            .iter()
            .find(|client| service.session().is_attached_primary(&client.id))
            .unwrap()
            .id
            .clone();
        let action = |id: &str, payload| mez_agent::AgentAction {
            id: id.into(),
            payload,
        };
        let actions = vec![
            action(
                "memory",
                mez_agent::AgentActionPayload::MemoryStore {
                    kind: "fact".into(),
                    priority: Some(50),
                    scope: Some("global".into()),
                    keywords: vec!["fixture".into()],
                    content: "Generated pause fixture fact.".into(),
                    expires_in_days: Some(1),
                },
            ),
            action(
                "issue",
                mez_agent::AgentActionPayload::IssueAdd {
                    kind: "task".into(),
                    state: None,
                    priority: None,
                    title: "Unissued fixture issue".into(),
                    body: None,
                    notes: None,
                    depends_on: Vec::new(),
                },
            ),
        ];
        let mut execution = empty_persistence_outcome(&turn, 0).execution;
        execution.final_turn = false;
        execution.terminal_state = AgentTurnState::Running;
        execution.action_results = actions
            .iter()
            .map(|action| mez_agent::ActionResult::running(&turn, action, Vec::new(), None))
            .collect();
        execution.response.action_batch.as_mut().unwrap().actions = actions;
        service
            .apply_agent_provider_execution_async_for_tests(
                &turn,
                &runtime_model_profile("runtime-batch", "test"),
                execution,
            )
            .await
            .unwrap();
        let work = service
            .drain_provider_settlement_transition()
            .side_effects
            .into_iter()
            .find_map(|effect| match effect {
                crate::runtime::RuntimeSideEffect::SettleAgentProviderPersistence { work } => {
                    Some(work)
                }
                _ => None,
            })
            .unwrap();
        let outcome = tokio::task::spawn_blocking(move || {
            crate::runtime::execute_agent_provider_persistence_work(*work)
        })
        .await
        .unwrap()
        .unwrap();
        let target = service
            .capture_agent_lifecycle_target(&primary, "%1")
            .unwrap();
        let generation = service
            .pause_agent_lifecycle_target(&primary, &target)
            .unwrap();
        assert!(
            service
                .apply_agent_provider_persistence_settled_transition(outcome)
                .await
                .unwrap()
                .applied
        );
        let paused = service.agent_human_pause_status("%1");
        let no_next_phase = service
            .drain_provider_settlement_transition()
            .side_effects
            .is_empty();
        let target = service
            .capture_agent_lifecycle_target(&primary, "%1")
            .unwrap();
        let resumed = service
            .resume_agent_lifecycle_target(&primary, &target, generation)
            .unwrap();
        let result = service.agent_turn_executions().get(&turn.turn_id).unwrap();
        let memory_kept = result.action_results[0].status == mez_agent::ActionStatus::Succeeded;
        let sibling_superseded =
            result.action_results[1].status == mez_agent::ActionStatus::Cancelled;
        drop(service);
        let connection = rusqlite::Connection::open_with_flags(
            root.join("memory.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let count = connection
            .query_row("SELECT COUNT(*) FROM memory_records", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        drop(connection);
        let no_issue_store = !root.join("issues.sqlite").exists();
        (
            paused,
            no_next_phase,
            resumed,
            memory_kept,
            sibling_superseded,
            no_issue_store,
            count,
        )
    })
    .await;
    std::fs::remove_dir_all(&root).unwrap();
    assert!(!root.exists());
    let (paused, no_next_phase, resumed, memory_kept, sibling_superseded, no_issue_store, count) =
        result.unwrap();
    assert_eq!(paused, Some("paused"));
    assert!(no_next_phase && resumed && memory_kept && sibling_superseded && no_issue_store);
    assert_eq!(count, 1);
}

/// A physically completed original phase remains diagnostic evidence after
/// Stop/rebind, never authority to run its unissued issue sibling or fence a
/// replacement conversation. This uses actual deferred Work and SQLite I/O;
/// it does not claim a full supervisor or a physically running Stop race.
#[tokio::test]
async fn runtime_provider_persistence_stale_issued_outcome_is_retained() {
    for stop in [false, true] {
        for panic_after_write in [false, true] {
            let root = std::env::temp_dir().join(format!(
                "mez-persistence-stale-{}",
                crate::storage::token_usage::new_token_usage_event_id()
            ));
            std::fs::create_dir(&root).unwrap();
            let path = root.clone();
            let result = tokio::spawn(async move {
                let (mut service, turn, _) = persistence_fixture();
                service.set_config_root(path.clone());
                service.session.set_pane_live_state("%1", false).unwrap();
                service.use_provider_settlement_effect_adapter();
                service.clear_agent_provider_persistence_pending(&turn.turn_id);
                let actions = vec![
                    mez_agent::AgentAction {
                        id: "original-memory".into(),
                        payload: mez_agent::AgentActionPayload::MemoryStore {
                            kind: "fact".into(),
                            priority: None,
                            scope: Some("global".into()),
                            keywords: Vec::new(),
                            content: "Generated stale outcome fact".into(),
                            expires_in_days: Some(1),
                        },
                    },
                    mez_agent::AgentAction {
                        id: "unissued-issue".into(),
                        payload: mez_agent::AgentActionPayload::IssueAdd {
                            kind: "task".into(),
                            state: None,
                            priority: None,
                            title: "Must never issue".into(),
                            body: None,
                            notes: None,
                            depends_on: Vec::new(),
                        },
                    },
                ];
                let mut execution = empty_persistence_outcome(&turn, 0).execution;
                execution.final_turn = false;
                execution.terminal_state = AgentTurnState::Running;
                execution.action_results = actions
                    .iter()
                    .map(|action| mez_agent::ActionResult::running(&turn, action, Vec::new(), None))
                    .collect();
                execution.response.action_batch.as_mut().unwrap().actions = actions;
                service
                    .apply_agent_provider_execution_async_for_tests(
                        &turn,
                        &runtime_model_profile("runtime-batch", "test"),
                        execution,
                    )
                    .await
                    .unwrap();
                let mut work = service
                    .drain_provider_settlement_transition()
                    .side_effects
                    .into_iter()
                    .find_map(|effect| match effect {
                        crate::runtime::RuntimeSideEffect::SettleAgentProviderPersistence {
                            work,
                        } => Some(work),
                        _ => None,
                    })
                    .unwrap();
                work.panic_at_effect_for_tests = panic_after_write.then_some(true);
                let duplicate = work.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    crate::runtime::execute_agent_provider_persistence_work(*work)
                })
                .await
                .unwrap()
                .unwrap();
                assert_eq!(outcome.execution_failure.is_some(), panic_after_write);
                let mut forged = outcome.clone();
                forged.issuance = Default::default();
                assert!(forged.issuance.claim());
                assert!(
                    !service
                        .apply_agent_provider_persistence_settled_transition(forged)
                        .await
                        .unwrap()
                        .applied
                );
                assert_eq!(
                    service.agent_provider_persistence_generation(&turn.turn_id),
                    Some(outcome.generation)
                );
                assert!(!service.retained_persistence_outcome_matches_for_tests(&outcome));
                if stop {
                    service.stop_agent_turn_for_pane("%1").unwrap();
                } else {
                    service
                        .agent_shell_store_mut()
                        .finish_turn("%1", &turn.turn_id)
                        .unwrap();
                }
                service
                    .agent_shell_store_mut()
                    .bind_conversation("%1", "replacement", 0)
                    .unwrap();
                for forged_cid in [false, true] {
                    let mut forged = outcome.clone();
                    if forged_cid {
                        forged.turn.conversation_id = "foreign".into();
                    } else {
                        forged.generation = forged.generation.saturating_add(1);
                    }
                    assert!(
                        !service
                            .apply_agent_provider_persistence_settled_transition(forged)
                            .await
                            .unwrap()
                            .applied
                    );
                    assert!(!service.retained_persistence_outcome_matches_for_tests(&outcome));
                }
                assert!(
                    !service
                        .apply_agent_provider_persistence_settled_transition(outcome.clone())
                        .await
                        .unwrap()
                        .applied
                );
                assert!(
                    service.retained_persistence_outcome_matches_for_tests(&outcome),
                    "genuine issued original outcome must survive stale-owner rejection"
                );
                assert_eq!(
                    service.agent_provider_persistence_generation(&turn.turn_id),
                    None
                );
                assert_replacement_can_start(&mut service, &turn.turn_id);
                let mut altered_duplicate = outcome.clone();
                altered_duplicate.memory_results.clear();
                altered_duplicate.execution_failure = None;
                assert!(
                    !service
                        .apply_agent_provider_persistence_settled_transition(altered_duplicate)
                        .await
                        .unwrap()
                        .applied
                );
                assert!(
                    !service
                        .apply_agent_provider_persistence_settled_transition(outcome.clone())
                        .await
                        .unwrap()
                        .applied
                );
                assert!(service.retained_persistence_outcome_matches_for_tests(&outcome));
                assert!(
                    crate::runtime::execute_agent_provider_persistence_work(*duplicate)
                        .unwrap()
                        .duplicate_delivery
                );
                // The one retained stale outcome is never evicted to make
                // room for replacement effects. Refuse before queue/issuance.
                service.set_persistence_custody_limit_for_tests(1);
                let next = service
                    .agent_turn_ledger()
                    .turns()
                    .iter()
                    .find(|next| {
                        next.turn_id != turn.turn_id && next.state == AgentTurnState::Running
                    })
                    .unwrap()
                    .clone();
                let action = outcome
                    .execution
                    .response
                    .action_batch
                    .as_ref()
                    .unwrap()
                    .actions[0]
                    .clone();
                let mut next_execution = empty_persistence_outcome(&next, 0).execution;
                next_execution.final_turn = false;
                next_execution.terminal_state = AgentTurnState::Running;
                next_execution.action_results = vec![mez_agent::ActionResult::running(
                    &next,
                    &action,
                    Vec::new(),
                    None,
                )];
                next_execution
                    .response
                    .action_batch
                    .as_mut()
                    .unwrap()
                    .actions = vec![action];
                let error = service
                    .apply_agent_provider_execution_async_for_tests(
                        &next,
                        &runtime_model_profile("runtime-batch", "test"),
                        next_execution,
                    )
                    .await
                    .unwrap_err();
                assert!(error.message().contains("custody full"));
                assert_eq!(
                    service.agent_provider_persistence_generation(&next.turn_id),
                    None
                );
                assert!(service.retained_persistence_outcome_matches_for_tests(&outcome));
                assert!(
                    service
                        .drain_provider_settlement_transition()
                        .side_effects
                        .is_empty()
                );
                let connection = rusqlite::Connection::open_with_flags(
                    path.join("memory.sqlite"),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .unwrap();
                assert_eq!(
                    connection
                        .query_row("SELECT COUNT(*) FROM memory_records", [], |row| row
                            .get::<_, i64>(0))
                        .unwrap(),
                    1
                );
                assert!(!path.join("issues.sqlite").exists());
            })
            .await;
            std::fs::remove_dir_all(&root).unwrap();
            assert!(!root.exists());
            result.unwrap();
        }
    }
}

/// Captures a live turn with one actor-owned persistence generation.
fn persistence_fixture() -> (RuntimeSessionService, AgentTurnRecord, u64) {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "persist original work")
        .unwrap();
    let turn = service
        .agent_turn_ledger()
        .turn(&started.turn_id)
        .unwrap()
        .clone();
    let generation = service.mark_agent_provider_persistence_pending(&turn.turn_id);
    (service, turn, generation)
}

/// Verifies detached cleanup releases capacity and exact agent/pane claims.
fn assert_replacement_can_start(service: &mut RuntimeSessionService, old_turn_id: &str) {
    assert!(
        service
            .agent_scheduler()
            .running_turns()
            .all(|work| work.turn_id != old_turn_id)
    );
    let next = service
        .start_agent_prompt_turn("%1", "start replacement work")
        .unwrap();
    assert!(service.agent_turn_is_running(&next.turn_id));
    assert!(
        service
            .agent_scheduler()
            .running_turns()
            .any(|work| work.turn_id == next.turn_id)
    );
}

/// Builds an outcome whose contents must never be inspected on rejected ownership.
fn empty_persistence_outcome(
    turn: &AgentTurnRecord,
    generation: u64,
) -> crate::runtime::RuntimeAgentProviderPersistenceOutcome {
    crate::runtime::RuntimeAgentProviderPersistenceOutcome {
        issuance: Default::default(),
        duplicate_delivery: false,
        withdrawn_delivery: false,
        execution_failure: None,
        context: None,
        turn: turn.clone(),
        generation,
        model_profile: runtime_model_profile("runtime-batch", "test"),
        provider_id: "runtime-batch".to_string(),
        execution: mez_agent::AgentTurnExecution {
            request: runtime_model_request_fixture(&turn.turn_id),
            response: runtime_say_response(&turn.turn_id, "ignored result", true),
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: Default::default(),
            action_results: Vec::new(),
            final_turn: true,
            terminal_state: AgentTurnState::Completed,
        },
        fork_read: None,
        fork_snapshot: None,
        bookkeeping_read: None,
        bookkeeping_history: None,
        memory_results: Vec::new(),
        issue_results: Vec::new(),
        issue_query_freshness: Default::default(),
        issue_records_changed: false,
        actions_executed_before_persistence: 0,
        settled_action_results_before_persistence: Vec::new(),
    }
}
