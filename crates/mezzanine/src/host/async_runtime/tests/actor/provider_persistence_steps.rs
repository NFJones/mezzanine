//! Actual actor/worker boundaries between individual memory and issue actions.
//! A phase is not a batch-wide effect grant: each result must return before the
//! next original action is offered. These tests do not enable budget assembly.

use super::super::*;

#[tokio::test(flavor = "current_thread")]
async fn async_actor_persistence_actions_return_between_original_effects() {
    Box::pin(qualify(false, false)).await;
    Box::pin(qualify(true, false)).await;
    Box::pin(qualify(false, true)).await;
}

async fn qualify(stop_after_memory: bool, failed_issue: bool) {
    let root = std::env::temp_dir().join(format!(
        "mez-persistence-steps-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    std::fs::create_dir(&root).unwrap();
    struct RetainedRoot(Option<std::path::PathBuf>);
    impl Drop for RetainedRoot {
        fn drop(&mut self) {
            if let Some(root) = &self.0 {
                eprintln!("persistence steps fixture retained: {}", root.display());
            }
        }
    }
    let mut retained = RetainedRoot(Some(root.clone()));
    let mut service = test_service();
    service.set_config_root(root.clone());
    service.set_agent_transcript_store(AgentTranscriptStore::new(root.join("transcripts")));
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "persist then inspect original issues")
        .unwrap();
    let task = service.pending_agent_provider_tasks()[0].clone();
    let turn = service
        .agent_turn_ledger()
        .turn(&task.turn_id)
        .unwrap()
        .clone();
    let mut execution = super::provider_forks::fork_issue_execution(&task, &turn);
    let mut issue = execution.response.action_batch.as_ref().unwrap().actions[1].clone();
    if failed_issue {
        // The old issue-family loop continues after a returned Failed result,
        // unlike a returned executor Err. Preserve that distinction per phase.
        let mez_agent::AgentActionPayload::IssueAdd { depends_on, .. } = &mut issue.payload else {
            panic!("fixture issue must be an add");
        };
        depends_on.push("missing-fixture-dependency".into());
    }
    let memory = mez_agent::AgentAction {
        id: "step-memory".into(),
        payload: mez_agent::AgentActionPayload::MemoryStore {
            kind: "fact".into(),
            priority: Some(50),
            scope: Some("global".into()),
            keywords: vec!["fixture".into()],
            content: "Generated step fixture fact.".into(),
            expires_in_days: Some(1),
        },
    };
    let query = mez_agent::AgentAction {
        id: "step-query".into(),
        payload: mez_agent::AgentActionPayload::IssueQuery {
            kind: None,
            state: Some("open".into()),
            text: None,
            limit: Some(20),
            refresh: false,
        },
    };
    let mut repeated = query.clone();
    repeated.id = "step-query-repeated".into();
    let actions = vec![memory, issue, query, repeated];
    execution.request.memory_actions_enabled = true;
    execution.action_results = actions
        .iter()
        .map(|action| mez_agent::ActionResult::running(&turn, action, Vec::new(), None))
        .collect();
    execution.response.action_batch.as_mut().unwrap().actions = actions;
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    // Actor shutdown is not physical history-task retirement. Keep the actual
    // handles while they may still append receipts beneath this fixture root.
    let history_workers = actor.retain_history_workers_for_tests();
    let shutdown = handle.clone();
    let client_root = root.clone();
    let client = tokio::spawn(async move {
        super::super::actor_fixture::settle_startup_retention(&handle).await;
        handle
            .record_claimed_agent_provider_task_for_tests(task.turn_id.clone(), 1)
            .await
            .unwrap();
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
            agent_id: AgentId::opaque(task.agent_id.clone()).unwrap(),
            turn_id: task.turn_id.clone(),
            claim_generation: 1,
            execution: Box::new(execution),
        }));
        assert_eq!(
            handle.submit_runtime_events(batch).await.unwrap().applied,
            1
        );
        let mut original_deadline = None;
        let mut previous_generation = None;
        for step in 0..4 {
            let timers = handle.drain_timer_side_effects(64).await.unwrap();
            let (key, deadline) = timers
                .into_iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::ScheduleTimerAt { key, deadline }
                        if key.kind == RuntimeTimerKind::ProviderPersistence =>
                    {
                        Some((key, deadline))
                    }
                    _ => None,
                })
                .expect("each exact phase keeps a deadline");
            assert_eq!(*original_deadline.get_or_insert(deadline), deadline);
            assert_ne!(previous_generation, Some(key.generation));
            previous_generation = Some(key.generation);
            let work = super::super::actor_fixture::drain_after_metadata(&handle)
                .await
                .into_iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                    _ => None,
                })
                .expect("next original action needs its own phase");
            assert!(
                work.fork_read.is_none() && work.bookkeeping_read.is_none(),
                "a persistence sibling was skipped for finalization"
            );
            assert_eq!(
                work.memory_store.as_ref().unwrap().path(),
                client_root.join("memory.sqlite")
            );
            assert_eq!(
                work.issue_store.as_ref().unwrap().path(),
                client_root.join("issues.sqlite")
            );
            assert_eq!(
                work.execution
                    .action_results
                    .iter()
                    .filter(|r| r.status == mez_agent::ActionStatus::Succeeded)
                    .count(),
                step - usize::from(failed_issue && step > 1)
            );
            if stop_after_memory && step == 1 {
                handle
                    .execute_agent_shell_command(primary.clone(), "/stop".into())
                    .await
                    .unwrap();
            } else {
                assert!(
                    handle
                        .drain_agent_provider_dispatch_side_effects(64)
                        .await
                        .unwrap()
                        .is_empty(),
                    "a pending persistence sibling admitted inference"
                );
            }
            let duplicate_work = work.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                crate::runtime::execute_agent_provider_persistence_work(*work)
            })
            .await
            .unwrap()
            .unwrap();
            assert!(
                crate::host::async_runtime::side_effects::settle_agent_provider_persistence(
                    duplicate_work
                )
                .await
                .unwrap()
                .is_none()
            );
            if stop_after_memory && step == 1 {
                assert!(outcome.withdrawn_delivery);
                assert!(outcome.memory_results.is_empty() && outcome.issue_results.is_empty());
            } else {
                assert_eq!(
                    outcome.memory_results.len() + outcome.issue_results.len(),
                    1,
                    "one phase issued more than one original action"
                );
                assert!(outcome.execution_failure.is_none());
                if failed_issue && step == 1 {
                    assert_eq!(
                        outcome.issue_results[0].1.status,
                        mez_agent::ActionStatus::Failed
                    );
                }
                if step == 3 {
                    let result = &outcome.issue_results[0].1;
                    let data: serde_json::Value =
                        serde_json::from_str(result.structured_content_json.as_deref().unwrap())
                            .unwrap();
                    assert_eq!(data["code"], "unchanged_issue_query");
                    assert_eq!(data["reused_action_id"], "step-query");
                }
            }
            for applied in [usize::from(!(stop_after_memory && step == 1)), 0] {
                let mut batch = RuntimeEventBatch::new();
                batch.push(RuntimeEvent::AgentProvider(
                    AgentProviderEvent::PersistenceSettled {
                        outcome: Box::new(outcome.clone()),
                    },
                ));
                assert_eq!(
                    handle.submit_runtime_events(batch).await.unwrap().applied,
                    applied
                );
            }
            if stop_after_memory && step == 1 {
                break;
            }
        }
        let memory = rusqlite::Connection::open_with_flags(
            client_root.join("memory.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        assert_eq!(
            memory
                .query_row("SELECT COUNT(*) FROM memory_records", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        if stop_after_memory {
            assert!(!client_root.join("issues.sqlite").exists());
            assert!(!handle.agent_turn_is_running(&task.turn_id).await.unwrap());
        } else {
            let issues = rusqlite::Connection::open_with_flags(
                client_root.join("issues.sqlite"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            assert_eq!(
                issues
                    .query_row("SELECT COUNT(*) FROM issues", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                i64::from(!failed_issue)
            );
            assert_eq!(
                handle
                    .drain_agent_provider_dispatch_side_effects(64)
                    .await
                    .unwrap()
                    .len(),
                1,
                "all settled siblings must admit one ordinary continuation"
            );
        }
        assert_eq!(
            handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    });
    // Keep the actor future and its large exit value out of the join frame.
    let actor = Box::pin(async move { Box::new(actor.run().await) });
    let (result, mut exit) = tokio::join!(
        async {
            let result = client.await;
            shutdown.shutdown().await.unwrap();
            result
        },
        actor
    );
    let history_result =
        tokio::time::timeout(Duration::from_secs(10), history_workers.join()).await;
    exit.service.terminate_all_pane_processes().unwrap();
    drop(exit);
    history_result
        .expect("original history tasks must retire before cleanup")
        .unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert!(!root.exists());
    retained.0 = None;
    result.unwrap();
}
