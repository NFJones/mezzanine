//! Executor unwind must return original phase custody, not an empty substitute
//! failed execution. A post-I/O panic can leave a real SQLite mutation without
//! a returned result; this is uncertain completion, never permission to replay.

use super::super::*;

#[tokio::test(flavor = "current_thread")]
async fn async_actor_persistence_executor_panic_retains_original_source_without_replay() {
    for issue in [false, true] {
        for after in [false, true] {
            qualify(issue, after, 0).await;
        }
    }
}

/// Real actor ingress must retain the original issued executor failure even
/// after Stop or the exact persistence timer retired its live generation.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_persistence_stale_outcome_survives_stop_and_timeout() {
    for stale in [1, 2] {
        qualify(false, true, stale).await;
    }
}

async fn qualify(issue: bool, after: bool, stale: u8) {
    let root = std::env::temp_dir().join(format!(
        "mez-persistence-panic-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    std::fs::create_dir(&root).unwrap();
    struct RetainedRoot(Option<std::path::PathBuf>);
    impl Drop for RetainedRoot {
        fn drop(&mut self) {
            if let Some(root) = &self.0 {
                eprintln!("persistence panic fixture retained: {}", root.display());
            }
        }
    }
    let mut retained = RetainedRoot(Some(root.clone()));
    let mut service = test_service();
    service.set_config_root(root.clone());
    service.set_agent_transcript_store(AgentTranscriptStore::new(root.join("transcripts")));
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "retain original executor evidence")
        .unwrap();
    let task = service.pending_agent_provider_tasks()[0].clone();
    let turn = service
        .agent_turn_ledger()
        .turn(&task.turn_id)
        .unwrap()
        .clone();
    let mut execution = super::provider_forks::fork_issue_execution(&task, &turn);
    let first_issue = execution.response.action_batch.as_ref().unwrap().actions[1].clone();
    let mut second_issue = first_issue.clone();
    second_issue.id = "unissued-later-issue".into();
    let memory = mez_agent::AgentAction {
        id: "original-memory".into(),
        payload: mez_agent::AgentActionPayload::MemoryStore {
            kind: "fact".into(),
            priority: None,
            scope: Some("global".into()),
            keywords: Vec::new(),
            content: "Generated panic fixture fact".into(),
            expires_in_days: Some(1),
        },
    };
    let actions = vec![memory, first_issue, second_issue];
    execution.request.memory_actions_enabled = true;
    execution.action_results = actions
        .iter()
        .map(|action| mez_agent::ActionResult::running(&turn, action, Vec::new(), None))
        .collect();
    execution.response.action_batch.as_mut().unwrap().actions = actions;
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let history = actor.retain_history_workers_for_tests();
    let shutdown = handle.clone();
    let path = root.clone();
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
        let mut original = None;
        for step in 0..=usize::from(issue) {
            let mut work = super::super::actor_fixture::drain_after_metadata(&handle)
                .await
                .into_iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                    _ => None,
                })
                .expect("original actor phase");
            if step == usize::from(issue) {
                work.panic_at_effect_for_tests = Some(after);
                original = Some(work);
                break;
            }
            let outcome =
                crate::host::async_runtime::side_effects::settle_agent_provider_persistence(work)
                    .await
                    .unwrap()
                    .unwrap();
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::AgentProvider(
                AgentProviderEvent::PersistenceSettled {
                    outcome: Box::new(outcome),
                },
            ));
            assert_eq!(
                handle.submit_runtime_events(batch).await.unwrap().applied,
                1
            );
        }
        let work = original.unwrap();
        let duplicate = work.clone();
        let expected = work.execution.clone();
        let outcome =
            crate::host::async_runtime::side_effects::settle_agent_provider_persistence(work)
                .await
                .expect("executor panic must return retained original outcome")
                .unwrap();
        assert_eq!(outcome.execution, expected);
        assert!(outcome.memory_results.is_empty() && outcome.issue_results.is_empty());
        assert!(outcome.context.is_none());
        let failure = outcome
            .execution_failure
            .as_ref()
            .expect("original executor failure");
        assert_eq!(failure.result_index, usize::from(issue));
        assert!(failure.error.message().contains("effects may be uncertain"));
        assert!(!failure.error.message().contains("fixture"));
        if stale == 1 {
            handle
                .execute_agent_shell_command(primary.clone(), "/stop".into())
                .await
                .unwrap();
        } else if stale == 2 {
            let key = RuntimeTimerKey::new(
                RuntimeTimerKind::ProviderPersistence,
                &task.turn_id,
                outcome.generation,
            );
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(121)).await;
            let mut expired = RuntimeEventBatch::new();
            expired.push(RuntimeEvent::Timer(TimerEvent { key, now_ms: 1 }));
            assert_eq!(
                handle.submit_runtime_events(expired).await.unwrap().applied,
                1
            );
            tokio::time::resume();
        }
        if stale != 0 {
            handle
                .replace_persistence_binding_for_tests("%1".into(), "replacement".into())
                .await
                .unwrap();
            handle.drain_timer_side_effects(64).await.unwrap();
            for selector in 0..3 {
                let mut forged = outcome.clone();
                match selector {
                    0 => {
                        forged.issuance = Default::default();
                        assert!(forged.issuance.claim());
                    }
                    1 => forged.generation += 1,
                    _ => forged.turn.conversation_id = "foreign".into(),
                }
                let mut batch = RuntimeEventBatch::new();
                batch.push(RuntimeEvent::AgentProvider(
                    AgentProviderEvent::PersistenceSettled {
                        outcome: Box::new(forged),
                    },
                ));
                assert_eq!(
                    handle.submit_runtime_events(batch).await.unwrap().applied,
                    0
                );
                assert!(
                    !handle
                        .provider_persistence_audit_probe_for_tests(outcome.clone(), None)
                        .await
                        .unwrap()
                );
            }
        }
        assert!(
            crate::host::async_runtime::side_effects::settle_agent_provider_persistence(duplicate)
                .await
                .unwrap()
                .is_none()
        );
        for applied in [usize::from(stale == 0), 0] {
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
            assert!(
                handle
                    .provider_persistence_audit_probe_for_tests(outcome.clone(), None)
                    .await
                    .unwrap()
            );
        }
        assert!(
            handle
                .drain_agent_provider_dispatch_side_effects(64)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            handle
                .drain_persistence_side_effects(64)
                .await
                .unwrap()
                .into_iter()
                .all(|effect| !matches!(
                    effect,
                    RuntimeSideEffect::SettleAgentProviderPersistence { .. }
                ))
        );
        assert_eq!(
            handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        let count = |name: &str, table: &str| {
            let file = path.join(name);
            if !file.exists() {
                return 0;
            }
            let connection = rusqlite::Connection::open_with_flags(
                file,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        assert_eq!(
            count("memory.sqlite", "memory_records"),
            i64::from(issue || after)
        );
        assert_eq!(count("issues.sqlite", "issues"), i64::from(issue && after));
        if stale != 0 {
            assert!(
                handle
                    .drain_timer_side_effects(64)
                    .await
                    .unwrap()
                    .is_empty(),
                "stale outcome must not cancel or rearm timers"
            );
            handle
                .execute_agent_shell_command(primary, "replacement must remain usable".into())
                .await
                .unwrap();
            assert!(
                handle
                    .pending_agent_provider_tasks()
                    .await
                    .unwrap()
                    .iter()
                    .any(|next| next.turn_id != task.turn_id)
            );
        }
    });
    let (result, mut exit) = tokio::join!(
        async {
            let result = client.await;
            shutdown.shutdown().await.unwrap();
            result
        },
        actor.run()
    );
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    exit.service.terminate_all_pane_processes().unwrap();
    drop(exit);
    joined.expect("original history tasks must retire").unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert!(!root.exists());
    retained.0 = None;
    result.unwrap();
}
