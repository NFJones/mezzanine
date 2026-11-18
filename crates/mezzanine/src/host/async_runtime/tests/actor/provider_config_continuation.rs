//! A detached config action owns its remaining response, not a cloned cache
//! from which later families may run early. All resources are generated here.

use super::super::*;

/// A failed join/setup must disclose evidence rather than delete live stores.
struct RetainedRoot(std::path::PathBuf);

impl Drop for RetainedRoot {
    fn drop(&mut self) {
        if self.0.exists() {
            eprintln!("retained config fixture: {}", self.0.display());
        }
    }
}

/// Direct production-port controls complement the real actor/initialize test.
/// No provider transport is issued and queued side effects are never executed.
#[tokio::test]
async fn detached_config_suffix_respects_human_resume_and_replaced_binding() {
    use futures_util::FutureExt;
    for case in ["pause", "replace", "canonical", "expired"] {
        let root = std::env::temp_dir().join(format!(
            "mez-config-control-{}",
            crate::storage::token_usage::new_token_usage_event_id()
        ));
        std::fs::create_dir(&root).unwrap();
        let _retained_root = RetainedRoot(root.clone());
        let mut service = test_service();
        service.set_config_root(root.clone());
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
            .execute_agent_shell_command(&primary, "retain config")
            .unwrap();
        let task = service.pending_agent_provider_tasks()[0].clone();
        let turn = service
            .agent_turn_ledger()
            .turn(&task.turn_id)
            .unwrap()
            .clone();
        let mut execution = super::provider_forks::fork_issue_execution(&task, &turn);
        let actions = vec![mez_agent::AgentAction {
            id: "held-config".into(),
            payload: mez_agent::AgentActionPayload::ConfigChange {
                setting_path: "history.lines".into(),
                operation: "set".into(),
                value: Some("7".into()),
            },
        }];
        execution.action_results = actions
            .iter()
            .map(|action| mez_agent::ActionResult::running(&turn, action, Vec::new(), None))
            .collect();
        execution.response.action_batch.as_mut().unwrap().actions = actions;
        service.remove_pending_agent_provider_task(&turn.turn_id);
        service
            .detach_primary(&primary, Size::new(100, 30).unwrap())
            .unwrap();
        let exercise = std::panic::AssertUnwindSafe(async {
            service
                .apply_agent_provider_execution_async_for_tests(
                    &turn,
                    &task.model_profile,
                    execution,
                )
                .await
                .unwrap();
            assert!(service.retained_config_continuation_owns_turn(&turn.turn_id));
            let primary = service
                .attach_primary("reattach", true, Size::new(100, 30).unwrap(), 120)
                .unwrap();
            assert!(
                !root.join("config.toml").exists(),
                "sync attach replayed a clone"
            );
            if matches!(case, "canonical" | "expired") {
                if case == "canonical" {
                    service
                        .agent_turn_executions_mut()
                        .get_mut(&turn.turn_id)
                        .unwrap()
                        .response
                        .raw_text
                        .push_str("changed canonical source");
                } else {
                    service
                        .agent_turn_ledger_mut()
                        .set_turn_deadline(&turn.turn_id, 1)
                        .unwrap();
                }
                // Refusal is diagnostic custody, not a stale owner to retire
                // on the next reconciliation and not permission to dispatch.
                for _ in 0..2 {
                    assert_eq!(
                        service
                            .resume_retained_config_continuations()
                            .await
                            .unwrap(),
                        0
                    );
                    assert!(service.retained_config_continuation_owns_turn(&turn.turn_id));
                    assert_eq!(
                        service
                            .agent_turn_ledger()
                            .turn(&turn.turn_id)
                            .unwrap()
                            .state,
                        mez_agent::AgentTurnState::Blocked
                    );
                    assert!(!root.join("config.toml").exists());
                }
                return;
            } else if case == "replace" {
                service
                    .agent_shell_store_mut()
                    .finish_turn("%1", &turn.turn_id)
                    .unwrap();
                service
                    .agent_shell_store_mut()
                    .bind_conversation("%1", "replacement", 0)
                    .unwrap();
                assert_eq!(
                    service
                        .resume_retained_config_continuations()
                        .await
                        .unwrap(),
                    1
                );
                assert_eq!(
                    service.agent_shell_store().get("%1").unwrap().session_id,
                    "replacement"
                );
                assert_eq!(
                    service
                        .agent_turn_ledger()
                        .turn(&turn.turn_id)
                        .unwrap()
                        .state,
                    mez_agent::AgentTurnState::Interrupted
                );
            } else {
                let target = service
                    .capture_agent_lifecycle_target(&primary, "%1")
                    .unwrap();
                let generation = service
                    .pause_agent_lifecycle_target(&primary, &target)
                    .unwrap();
                assert_eq!(service.agent_human_pause_status("%1"), Some("paused"));
                assert_eq!(
                    service
                        .resume_retained_config_continuations()
                        .await
                        .unwrap(),
                    0
                );
                let target = service
                    .capture_agent_lifecycle_target(&primary, "%1")
                    .unwrap();
                assert!(
                    service
                        .resume_agent_lifecycle_target(&primary, &target, generation)
                        .unwrap()
                );
                assert!(
                    service
                        .agent_turn_executions()
                        .get(&turn.turn_id)
                        .unwrap()
                        .action_results
                        .iter()
                        .all(|result| result.status == mez_agent::ActionStatus::Cancelled)
                );
            }
            assert!(!service.retained_config_continuation_owns_turn(&turn.turn_id));
            assert_eq!(
                service
                    .resume_retained_config_continuations()
                    .await
                    .unwrap(),
                0
            );
            assert!(!root.join("config.toml").exists());
        })
        .catch_unwind()
        .await;
        service.terminate_all_pane_processes().unwrap();
        drop(service);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(!root.exists());
        if let Err(error) = exercise {
            std::panic::resume_unwind(error);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn async_actor_detached_config_retains_original_response_suffix() {
    Box::pin(qualify(false, false)).await;
    Box::pin(qualify(true, false)).await;
    Box::pin(qualify(false, true)).await;
}

async fn qualify(stop: bool, expire: bool) {
    let root = std::env::temp_dir().join(format!(
        "mez-config-continuation-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    std::fs::create_dir(&root).unwrap();
    let _retained_root = RetainedRoot(root.clone());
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
        .execute_agent_shell_command(&primary, "apply config before persistence")
        .unwrap();
    let task = service.pending_agent_provider_tasks()[0].clone();
    let turn = service
        .agent_turn_ledger()
        .turn(&task.turn_id)
        .unwrap()
        .clone();
    let mut execution = super::provider_forks::fork_issue_execution(&task, &turn);
    let actions = vec![
        mez_agent::AgentAction {
            id: "config".into(),
            payload: mez_agent::AgentActionPayload::ConfigChange {
                setting_path: "history.lines".into(),
                operation: "set".into(),
                value: Some("7".into()),
            },
        },
        execution.response.action_batch.as_ref().unwrap().actions[1].clone(),
    ];
    execution.action_results = actions
        .iter()
        .map(|action| mez_agent::ActionResult::running(&turn, action, Vec::new(), None))
        .collect();
    execution.response.action_batch.as_mut().unwrap().actions = actions;
    service
        .detach_primary(&primary, Size::new(100, 30).unwrap())
        .unwrap();
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let history = actor.retain_history_workers_for_tests();
    let shutdown = handle.clone();
    let client = tokio::spawn(async move {
        handle
            .record_claimed_agent_provider_task_for_tests(task.turn_id.clone(), 1)
            .await
            .unwrap();
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
            agent_id: AgentId::opaque(task.agent_id).unwrap(),
            turn_id: task.turn_id.clone(),
            claim_generation: 1,
            execution: Box::new(execution),
        }));
        assert_eq!(
            handle.submit_runtime_events(batch).await.unwrap().applied,
            1
        );
        assert!(
            handle
                .drain_persistence_side_effects(64)
                .await
                .unwrap()
                .iter()
                .all(|effect| !matches!(
                    effect,
                    RuntimeSideEffect::SettleAgentProviderPersistence { .. }
                )),
            "later persistence overtook the detached original config action"
        );
        assert!(
            handle
                .drain_agent_provider_dispatch_side_effects(64)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(handle.agent_turn_is_running(&task.turn_id).await.unwrap());
        let initialize = crate::control::encode_control_body(
            r#"{"jsonrpc":"2.0","id":"reattach","method":"control/initialize","params":{"requested_role":"primary","requested_version":2,"client_name":"reattach","client":{"name":"reattach","interactive":true,"terminal":{"columns":100,"rows":30,"term":"xterm-256color"}}}}"#,
        );
        let result = handle
            .handle_control_input_for_connection(
                initialize,
                1024 * 1024,
                ControlConnectionState::new(true, true),
            )
            .await
            .unwrap();
        let (body, _) = crate::control::decode_control_frame(&result.output, 1024 * 1024).unwrap();
        assert!(body.contains(r#""granted_role":"primary""#), "{body}");
        let key = handle
            .drain_timer_side_effects(64)
            .await
            .unwrap()
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimer { key, .. }
                    if key.kind == RuntimeTimerKind::IdleCleanup =>
                {
                    Some(key)
                }
                _ => None,
            })
            .expect("reattachment must enroll the retained suffix wake");
        if stop {
            handle
                .execute_agent_shell_command(
                    result.connection.caller_client_id().unwrap().clone(),
                    "/stop".into(),
                )
                .await
                .unwrap();
        }
        for expected in [usize::from(!stop), 0] {
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::Timer(TimerEvent {
                key: key.clone(),
                now_ms: 1,
            }));
            assert_eq!(
                handle.submit_runtime_events(batch).await.unwrap().applied,
                expected
            );
        }
        if stop {
            assert!(!handle.agent_turn_is_running(&task.turn_id).await.unwrap());
            assert!(
                handle
                    .drain_persistence_side_effects(64)
                    .await
                    .unwrap()
                    .iter()
                    .all(|effect| !matches!(
                        effect,
                        RuntimeSideEffect::SettleAgentProviderPersistence { .. }
                    ))
            );
            return;
        }
        let work = handle
            .drain_persistence_side_effects(64)
            .await
            .unwrap()
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                _ => None,
            })
            .expect("original issue suffix resumes after config");
        assert_eq!(work.turn.turn_id, task.turn_id);
        let (persistence_key, deadline) = handle
            .drain_timer_side_effects(64)
            .await
            .unwrap()
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimerAt { key, deadline }
                    if key.kind == RuntimeTimerKind::ProviderPersistence
                        && key.owner_id == work.turn.turn_id
                        && key.generation == work.generation =>
                {
                    Some((key, deadline))
                }
                _ => None,
            })
            .expect("resumed original persistence must own its deadline before issuance");
        assert_eq!(
            work.execution.action_results[0].status,
            mez_agent::ActionStatus::Succeeded
        );
        assert_eq!(work.actions_executed_before_persistence, 1);
        assert_eq!(work.settled_action_results_before_persistence.len(), 1);
        if expire {
            tokio::time::pause();
            tokio::time::advance(
                deadline.saturating_duration_since(tokio::time::Instant::now())
                    + Duration::from_millis(1),
            )
            .await;
            for expected in [1, 0] {
                let mut batch = RuntimeEventBatch::new();
                batch.push(RuntimeEvent::Timer(TimerEvent {
                    key: persistence_key.clone(),
                    now_ms: 1,
                }));
                assert_eq!(
                    handle.submit_runtime_events(batch).await.unwrap().applied,
                    expected
                );
            }
            tokio::time::resume();
            assert!(!handle.agent_turn_is_running(&task.turn_id).await.unwrap());
            let late = tokio::task::spawn_blocking(move || {
                crate::runtime::execute_agent_provider_persistence_work(*work)
            })
            .await
            .unwrap()
            .unwrap();
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::AgentProvider(
                AgentProviderEvent::PersistenceSettled {
                    outcome: Box::new(late),
                },
            ));
            assert_eq!(
                handle.submit_runtime_events(batch).await.unwrap().applied,
                0
            );
            assert!(
                handle
                    .drain_agent_provider_dispatch_side_effects(64)
                    .await
                    .unwrap()
                    .is_empty()
            );
            handle
                .execute_agent_shell_command(
                    result.connection.caller_client_id().unwrap().clone(),
                    "new human turn".into(),
                )
                .await
                .unwrap();
            return;
        }
        let outcome = tokio::task::spawn_blocking(move || {
            crate::runtime::execute_agent_provider_persistence_work(*work)
        })
        .await
        .unwrap()
        .unwrap();
        for expected in [1, 0] {
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::AgentProvider(
                AgentProviderEvent::PersistenceSettled {
                    outcome: Box::new(outcome.clone()),
                },
            ));
            assert_eq!(
                handle.submit_runtime_events(batch).await.unwrap().applied,
                expected
            );
        }
        assert_eq!(
            handle
                .drain_agent_provider_dispatch_side_effects(64)
                .await
                .unwrap()
                .len(),
            1
        );
    });
    let (result, mut exit) = tokio::join!(
        async {
            let result = client.await;
            shutdown.shutdown().await.unwrap();
            result
        },
        actor.run()
    );
    tokio::time::timeout(Duration::from_secs(10), history.join())
        .await
        .unwrap()
        .unwrap();
    exit.service.terminate_all_pane_processes().unwrap();
    drop(exit);
    std::fs::remove_dir_all(&root).unwrap();
    assert!(!root.exists());
    result.unwrap();
}
