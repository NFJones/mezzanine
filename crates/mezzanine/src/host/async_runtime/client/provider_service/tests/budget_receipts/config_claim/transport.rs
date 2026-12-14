//! Original parsed response through actor ingress and the supervised phase.
use super::*;
use crate::host::async_runtime::{
    AsyncRuntimeSessionActor, AsyncRuntimeSessionHandle, AsyncRuntimeSideEffectServiceConfig,
    persistence_retirement::ProviderPhaseCustody,
    run_async_persistence_side_effect_service,
    tests::actor_fixture::{drain_after_metadata, settle_startup_retention},
};

/// Real Completed ingress parks the discovery prefix at its own claim boundary.
/// After it settles, the frozen theme group crosses the original accounting
/// reader and actor effect boundary once.
/// This does not manufacture a completion group or qualify stored-message
/// receipt ownership; that mixed-source seam has separate coverage requirements.
#[tokio::test]
async fn budget_config_transport_mixed_prefix_keeps_atomic_theme_group() {
    Box::pin(qualify_mixed_prefix(false, false)).await;
}

#[tokio::test]
async fn budget_config_transport_metadata_survives_fork_read() {
    Box::pin(qualify_mixed_prefix(true, false)).await;
}

/// A returned publication fault must preserve the real spawn result and stop
/// the unissued config suffix, including when the fork descriptor is redelivered.
#[tokio::test]
async fn budget_config_transport_retains_spawn_result_after_publication_fault() {
    Box::pin(qualify_mixed_prefix(true, true)).await;
}

#[tokio::test]
async fn budget_config_transport_first_close_keeps_stored_send_and_spawn_prefix() {
    Box::pin(qualify_first_close(false)).await;
}

#[tokio::test]
async fn budget_config_transport_first_close_missing_canonical_refuses_before_spawn() {
    Box::pin(qualify_first_close(true)).await;
}

async fn qualify_first_close(lose_canonical: bool) {
    use crate::host::async_runtime::mmp_custody::{CustodyWorkerStatus, MmpCustodyRoot};
    use crate::runtime::RuntimeBudgetNativeClaimPreparation;

    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let turn = &dispatch.turn;
    service.permission_policy_mut().set_approval_bypass(true);
    let original_child = service
        .execute_spawn_action_for_turn(
            turn,
            &mez_agent::AgentAction {
                id: "first-close-fixture-child".into(),
                payload: mez_agent::AgentActionPayload::SpawnAgent {
                    role: "default".into(),
                    placement: "new-window".into(),
                    cooperation_mode: "explore-only".into(),
                    read_scopes: None,
                    write_scopes: None,
                    session_mode: None,
                    size: None,
                    reasoning_effort: None,
                    lifetime: mez_agent::SubagentLifetime::Persistent,
                    objective: Some("Idle original close target".into()),
                    task_prompt: String::new(),
                },
            },
        )
        .unwrap();
    let child: serde_json::Value =
        serde_json::from_str(original_child.structured_content_json.as_deref().unwrap()).unwrap();
    let old_child = child["spawn"]["agent"]["id"].as_str().unwrap();
    let old_pane = old_child.strip_prefix("agent-").unwrap();
    let pane_count = |service: &RuntimeSessionService| {
        service
            .session()
            .windows()
            .iter()
            .map(|window| window.panes().len())
            .sum::<usize>()
    };
    let initial_panes = pane_count(&service);
    let target =
        service
            .message_service_mut()
            .register_agent(None, None, "first-close-target", vec![]);
    service
        .message_service_mut()
        .subscribe(&target.agent_id)
        .unwrap();
    let mut spawn = serde_json::json!({"type":"spawn_agent","role":"default","lifetime":"persistent","objective":"Idle later child","task_prompt":""});
    if lose_canonical {
        spawn["session"] = serde_json::json!("fork");
        service.inject_config_phase_fault_for_tests(&turn.turn_id, "fork_canonical_loss");
    }
    let response = parsed_config_execution(&dispatch, serde_json::json!([
        {"type":"send_message","recipient":format!("agent:{}", target.agent_id),"scope":"session","content_type":"text/plain; charset=utf-8","payload":"first close stored prefix"},
        spawn,
        {"type":"close_agent","agent_id":old_child}
    ])).await;
    let custody = MmpCustodyRoot::open(
        root.0.as_ref().unwrap().join("first-close-store"),
        "first-close-store".into(),
        Default::default(),
        tokio::runtime::Handle::current(),
    );
    assert_eq!(custody.observe().await.unwrap(), CustodyWorkerStatus::Idle);
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    actor.register_message_custody(custody.clone()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let exercise = std::panic::AssertUnwindSafe(async {
            settle_startup_retention(&handle).await;
            let mut events = RuntimeEventBatch::new();
            events.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: AgentId::opaque(turn.agent_id.clone()).unwrap(),
                turn_id: turn.turn_id.clone(),
                claim_generation: dispatch.claim_generation,
                execution: Box::new(response),
            }));
            assert_eq!(
                handle.submit_runtime_events(events).await.unwrap().applied,
                1
            );
            let mut effects = drain_after_metadata(&handle).await;
            if lose_canonical {
                let index = effects
                    .iter()
                    .position(|effect| {
                        matches!(effect,
                            RuntimeSideEffect::SettleAgentProviderPersistence { work }
                            if work.turn.turn_id == turn.turn_id && work.fork_read.is_some()
                        )
                    })
                    .expect("the stored send prefix must yield to the real fork read");
                let RuntimeSideEffect::SettleAgentProviderPersistence { work } =
                    effects.remove(index)
                else {
                    unreachable!()
                };
                assert_eq!(
                    work.execution.action_results[1].status,
                    mez_agent::ActionStatus::Running
                );
                ProviderPhaseCustody::default()
                    .execute(&handle, work)
                    .await
                    .unwrap();
                assert!(
                    !handle
                        .drain_persistence_side_effects(128)
                        .await
                        .unwrap()
                        .iter()
                        .any(|effect| matches!(effect,
                            RuntimeSideEffect::SettleAgentProviderPersistence { work }
                            if work.turn.turn_id == turn.turn_id
                        )),
                    "a missing canonical source cannot issue a close claim"
                );
                handle.queue_runtime_side_effects(effects).await.unwrap();
                return None;
            }
            let spawn_index = effects
                .iter()
                .position(|effect| {
                    matches!(effect,
                RuntimeSideEffect::SettleAgentProviderPersistence { work }
                if work.turn.turn_id == turn.turn_id && work.is_metadata_phase())
                })
                .expect("the original spawn must be offered before close");
            let RuntimeSideEffect::SettleAgentProviderPersistence { work: spawn } =
                effects.remove(spawn_index)
            else {
                unreachable!()
            };
            assert_eq!(
                spawn.execution.action_results[1].status,
                mez_agent::ActionStatus::Running
            );
            assert!(
                !handle
                    .drain_persistence_side_effects(128)
                    .await
                    .unwrap()
                    .iter()
                    .any(|effect| matches!(effect,
                        RuntimeSideEffect::SettleAgentProviderPersistence { work }
                        if work.turn.turn_id == turn.turn_id
                    )),
                "the spawn claim must precede the close offer"
            );
            let phase = ProviderPhaseCustody::default();
            assert_eq!(
                phase.execute(&handle, spawn.clone()).await.unwrap().failed,
                0
            );
            assert_eq!(phase.execute(&handle, spawn).await.unwrap().failed, 0);
            effects.extend(drain_after_metadata(&handle).await);
            let index = effects
                .iter()
                .position(|effect| {
                    matches!(effect,
                        RuntimeSideEffect::SettleAgentProviderPersistence { work }
                        if work.turn.turn_id == turn.turn_id && work.is_metadata_phase()
                    )
                })
                .expect("the first close must be offered after the real spawn");
            let RuntimeSideEffect::SettleAgentProviderPersistence { work } = effects.remove(index)
            else {
                unreachable!()
            };
            let results = &work.execution.action_results;
            assert_eq!(results[0].status, mez_agent::ActionStatus::Running);
            assert!(
                results[0]
                    .structured_content_json
                    .as_deref()
                    .unwrap()
                    .contains("pending")
            );
            assert_eq!(results[1].status, mez_agent::ActionStatus::Succeeded);
            assert_eq!(results[2].status, mez_agent::ActionStatus::Running);
            let spawn: serde_json::Value =
                serde_json::from_str(results[1].structured_content_json.as_deref().unwrap())
                    .unwrap();
            let new_child = spawn["spawn"]["agent"]["id"].as_str().unwrap().to_owned();
            let send_id = format!("{}:{}", turn.turn_id, results[0].action_id);
            policy(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Unlimited,
            )
            .await;
            let RuntimeBudgetNativeClaimPreparation::Work(query) = handle
                .prepare_budget_persistence_work(work.clone())
                .await
                .unwrap()
            else {
                panic!("original close writer query")
            };
            let denied = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(denied.writer_numerically_denied_for_tests());
            assert!(
                handle
                    .finish_budget_persistence_work(denied)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                handle
                    .pane_certification_snapshot(old_pane)
                    .await
                    .unwrap()
                    .pane_present
            );
            assert!(
                handle
                    .message_fanout_ready_for(target.agent_id.clone(), u64::MAX, 10)
                    .await
                    .unwrap()
                    .is_none()
            );
            policy(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            // The queued send cannot start while the original persistence
            // phase owns the turn. A lift alone does not remove that fence.
            let phase = ProviderPhaseCustody::default();
            assert_eq!(
                phase.execute(&handle, work.clone()).await.unwrap().failed,
                0
            );
            assert_eq!(phase.execute(&handle, work).await.unwrap().failed, 0);
            assert!(
                !handle
                    .pane_certification_snapshot(old_pane)
                    .await
                    .unwrap()
                    .pane_present
            );
            handle.queue_runtime_side_effects(effects).await.unwrap();
            let delivered = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if let Some(delivery) = handle
                        .message_fanout_ready_for(target.agent_id.clone(), u64::MAX, 10)
                        .await
                        .unwrap()
                    {
                        break delivery;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the original stored send must retain its delivery owner");
            assert_eq!(delivered.messages, 1);
            assert!(String::from_utf8_lossy(&delivered.frame).contains(&send_id));
            Some(new_child)
        })
        .catch_unwind()
        .await;
        (exercise, handle.shutdown().await)
    };
    let actor = Box::pin(actor.run());
    let ((exercise, shutdown), mut exit) =
        tokio::join!(Box::pin(control), async move { Box::new(actor.await) });
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    let old_closed = exit.service.persistent_subagent(old_child).is_none();
    let new_present = exercise.as_ref().is_ok_and(|id| {
        id.as_ref()
            .is_some_and(|id| exit.service.persistent_subagent(id).is_some())
    });
    let refusal = exit
        .service
        .provider_failure_cause_for_tests(&turn.turn_id)
        .cloned();
    let final_panes = pane_count(&exit.service);
    let panes = exit.service.terminate_all_pane_processes();
    drop((exit, custody, handle, dispatch, store));
    panes.unwrap();
    joined.unwrap().unwrap();
    shutdown.unwrap();
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
    if lose_canonical {
        assert!(!old_closed);
        assert_eq!(
            final_panes, initial_panes,
            "refusal must precede spawn allocation"
        );
        assert!(
            refusal.as_ref().is_some_and(|cause| cause
                .to_string()
                .contains("settlement canonical execution is unavailable")),
            "unexpected continuation refusal: {refusal:?}"
        );
        return;
    }
    assert!(
        refusal.is_none(),
        "unexpected continuation refusal: {refusal:?}"
    );
    assert!(
        old_closed && new_present,
        "only the original target may close"
    );
}

async fn qualify_mixed_prefix(fork: bool, fault: bool) {
    let Prepared {
        mut service,
        dispatch,
        store,
        mut root,
        ..
    } = prepared_case(BudgetLimits::default()).await;
    let path = root.0.as_ref().unwrap().clone();
    service.set_config_root(path.clone());
    service.permission_policy_mut().set_approval_bypass(true);
    let mut layers = service.config_layers().to_vec();
    layers[0].scope = crate::config::ConfigScope::Primary;
    layers[0].path = Some(path.join("config.toml"));
    let primary_text = layers[0].text.clone();
    service.replace_config_layers_async(layers).await.unwrap();
    let child = service
        .execute_spawn_action_for_turn(
            &dispatch.turn,
            &mez_agent::AgentAction {
                id: "fixture-owned-child".into(),
                payload: mez_agent::AgentActionPayload::SpawnAgent {
                    role: "default".into(),
                    placement: "new-window".into(),
                    cooperation_mode: "explore-only".into(),
                    read_scopes: None,
                    write_scopes: None,
                    session_mode: None,
                    size: None,
                    reasoning_effort: None,
                    lifetime: mez_agent::SubagentLifetime::Persistent,
                    objective: Some("idle budget transport fixture".into()),
                    task_prompt: String::new(),
                },
            },
        )
        .unwrap();
    let spawned: serde_json::Value =
        serde_json::from_str(child.structured_content_json.as_deref().unwrap()).unwrap();
    let child_id = spawned["spawn"]["agent"]["id"].as_str().unwrap().to_owned();
    assert!(service.persistent_subagent(&child_id).is_some());
    // Startup can refresh either existing pane before the connected fork.
    let selector = fault.then(|| {
        use std::sync::mpsc::sync_channel;
        let (claimed, claim) = sync_channel(1);
        let (release, gate) = sync_channel(1);
        let (completed, completion) = sync_channel(1);
        let (shutdown, shutdown_started) = sync_channel(1);
        let existing_panes = vec![
            dispatch.turn.pane_id.clone(),
            child_id.strip_prefix("agent-").unwrap().to_owned(),
        ];
        let pool = service.agent_prompt_selector_refresh_pool();
        pool.observe_next_refresh_excluding_panes_for_tests(
            existing_panes,
            claimed,
            gate,
            completed,
        );
        pool.observe_shutdown_for_tests(shutdown);
        (claim, release, shutdown_started, completion)
    });
    let mut actions =
        vec![serde_json::json!({"type":"list_agents","agent_type":"all","scope":"project"})];
    if fork {
        actions.push(
            serde_json::json!({"type":"spawn_agent","role":"default","session":"fork",
            "lifetime":"persistent","objective":"forked fixture","task_prompt":""}),
        );
    }
    let close_index = actions.len();
    if !fault {
        actions.push(serde_json::json!({"type":"close_agent","agent_id":child_id}));
    }
    let config_index = actions.len();
    actions.extend([
        serde_json::json!({"type":"config_change","setting_path":"theme.aliases.primary","operation":"set","value":"#112233"}),
        serde_json::json!({"type":"config_change","setting_path":"theme.aliases.secondary","operation":"set","value":"#445566"}),
    ]);
    let response = parsed_config_execution(&dispatch, serde_json::Value::Array(actions)).await;
    assert!(
        response
            .action_results
            .iter()
            .all(|result| result.status == mez_agent::ActionStatus::Running)
    );
    let original_request = response.request.clone();
    let original_raw = response.response.raw_text.clone();
    if fault {
        service.inject_config_phase_fault_for_tests(&dispatch.turn.turn_id, "spawn_publication");
    }
    let config_events = |service: &RuntimeSessionService| {
        service
            .event_log()
            .unwrap()
            .replay_for(&crate::protocol::event::EventAudience::AllPrimaries)
            .into_iter()
            .filter(|event| event.kind == crate::protocol::event::EventKind::ConfigChanged)
            .count()
    };
    let before_reload = config_events(&service);
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let exercise = std::panic::AssertUnwindSafe(async {
            settle_startup_retention(&handle).await;
            let mut events = RuntimeEventBatch::new();
            events.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap(),
                turn_id: dispatch.turn.turn_id.clone(),
                claim_generation: dispatch.claim_generation,
                execution: Box::new(response),
            }));
            assert_eq!(
                handle.submit_runtime_events(events).await.unwrap().applied,
                1
            );
            let effects = drain_after_metadata(&handle).await;
            let (mut offered, mut retained): (Vec<_>, Vec<_>) =
                effects.into_iter().partition(|effect| {
                    matches!(effect, RuntimeSideEffect::SettleAgentProviderPersistence { work }
                    if work.turn.turn_id == dispatch.turn.turn_id)
                });
            assert_eq!(offered.len(), 1, "mixed prefix must first reach discovery");
            let RuntimeSideEffect::SettleAgentProviderPersistence { work: metadata } =
                offered.remove(0)
            else {
                unreachable!()
            };
            assert!(metadata.is_metadata_phase());
            assert_eq!(metadata.execution.request, original_request);
            assert_eq!(metadata.execution.response.raw_text, original_raw);
            assert!(
                metadata
                    .settled_action_results_before_persistence
                    .is_empty()
            );
            assert!(
                metadata
                    .execution
                    .action_results
                    .iter()
                    .all(|result| { result.status == mez_agent::ActionStatus::Running })
            );
            let phase = ProviderPhaseCustody::default();
            assert_eq!(
                phase
                    .execute(&handle, metadata.clone())
                    .await
                    .unwrap()
                    .failed,
                0
            );
            assert_eq!(phase.execute(&handle, metadata).await.unwrap().failed, 0);
            let effects = drain_after_metadata(&handle).await;
            let (mut offered, other): (Vec<_>, Vec<_>) = effects.into_iter().partition(|effect| {
                matches!(effect, RuntimeSideEffect::SettleAgentProviderPersistence { work }
                    if work.turn.turn_id == dispatch.turn.turn_id)
            });
            retained.extend(other);
            if fork {
                assert_eq!(offered.len(), 1, "discovery must yield to the fork read");
                let RuntimeSideEffect::SettleAgentProviderPersistence { work } = offered.remove(0)
                else {
                    unreachable!()
                };
                assert!(work.fork_read.is_some() && !work.is_actor_phase());
                assert_eq!(
                    work.execution.action_results[0].status,
                    mez_agent::ActionStatus::Succeeded
                );
                assert_eq!(
                    work.execution.action_results[1].status,
                    mez_agent::ActionStatus::Running
                );
                let duplicate = work.clone();
                assert_eq!(phase.execute(&handle, work).await.unwrap().failed, 0);
                assert_eq!(phase.execute(&handle, duplicate).await.unwrap().failed, 0);
                let effects = drain_after_metadata(&handle).await;
                let (next, other): (Vec<_>, Vec<_>) = effects.into_iter().partition(|effect| {
                    matches!(effect, RuntimeSideEffect::SettleAgentProviderPersistence { work }
                        if work.turn.turn_id == dispatch.turn.turn_id)
                });
                offered = next;
                retained.extend(other);
                assert_eq!(offered.len(), 1, "a checked fork read grants no spawn");
                let RuntimeSideEffect::SettleAgentProviderPersistence { work: spawn } =
                    offered.remove(0)
                else {
                    unreachable!()
                };
                assert!(spawn.is_metadata_phase() && spawn.fork_read.is_none());
                assert_eq!(
                    spawn.execution.action_results[1].status,
                    mez_agent::ActionStatus::Running
                );
                // The fault, when armed, occurs only after the writer grants
                // this spawn and the real child result has been assigned.
                let _outcome = phase.execute(&handle, spawn.clone()).await;
                assert_eq!(phase.execute(&handle, spawn).await.unwrap().failed, 0);
                let (next, other): (Vec<_>, Vec<_>) = drain_after_metadata(&handle)
                    .await
                    .into_iter()
                    .partition(|effect| {
                        matches!(effect,
                            RuntimeSideEffect::SettleAgentProviderPersistence { work }
                            if work.turn.turn_id == dispatch.turn.turn_id
                        )
                    });
                offered = next;
                retained.extend(other);
            }
            if fault {
                assert!(offered.is_empty(), "failed suffix must not offer config");
                assert!(
                    !retained
                        .iter()
                        .any(|effect| matches!(effect, RuntimeSideEffect::PersistConfig { .. }))
                );
                assert!(!path.join("config.toml").exists());
                handle.queue_runtime_side_effects(retained).await.unwrap();
                return;
            }
            {
                use crate::runtime::RuntimeBudgetNativeClaimPreparation;
                use mez_agent::token_budget::TokenLimit;
                assert_eq!(offered.len(), 1, "one original close claim");
                let RuntimeSideEffect::SettleAgentProviderPersistence { work: close } =
                    offered.remove(0)
                else {
                    unreachable!()
                };
                assert!(close.is_metadata_phase());
                assert!(
                    close.execution.action_results[..close_index]
                        .iter()
                        .all(|result| result.status == mez_agent::ActionStatus::Succeeded)
                );
                assert_eq!(
                    close.execution.action_results[close_index].action_type,
                    "close_agent"
                );
                assert_eq!(
                    close.execution.action_results[close_index].status,
                    mez_agent::ActionStatus::Running
                );
                super::super::remember_retirement::publish_policy(
                    &store,
                    "close-hold",
                    'e',
                    BudgetLimits {
                        input: TokenLimit::Limited(0),
                        output: TokenLimit::Unlimited,
                    },
                )
                .await;
                let RuntimeBudgetNativeClaimPreparation::Work(query) = handle
                    .prepare_budget_persistence_work(close.clone())
                    .await
                    .unwrap()
                else {
                    panic!("original close writer query");
                };
                let denied = tokio::task::spawn_blocking(move || query.execute())
                    .await
                    .unwrap();
                assert!(denied.writer_numerically_denied_for_tests());
                assert!(
                    handle
                        .finish_budget_persistence_work(denied)
                        .await
                        .unwrap()
                        .is_none()
                );
                let effects = handle.drain_persistence_side_effects(128).await.unwrap();
                assert!(!effects.iter().any(|effect| matches!(effect,
                    RuntimeSideEffect::SettleAgentProviderPersistence { work }
                    if work.turn.turn_id == dispatch.turn.turn_id && work.is_config_phase())));
                retained.extend(effects);
                super::super::remember_retirement::publish_policy(
                    &store,
                    "close-release",
                    'f',
                    BudgetLimits::default(),
                )
                .await;
                assert_eq!(
                    phase.execute(&handle, close.clone()).await.unwrap().failed,
                    0
                );
                assert_eq!(phase.execute(&handle, close).await.unwrap().failed, 0);
                let effects = drain_after_metadata(&handle).await;
                let (next, other): (Vec<_>, Vec<_>) = effects.into_iter().partition(|effect| {
                    matches!(effect, RuntimeSideEffect::SettleAgentProviderPersistence { work }
                        if work.turn.turn_id == dispatch.turn.turn_id)
                });
                offered = next;
                retained.extend(other);
            }
            assert_eq!(
                offered.len(),
                1,
                "settled prefix must reach config entry once"
            );
            let RuntimeSideEffect::SettleAgentProviderPersistence { work } = offered.remove(0)
            else {
                unreachable!()
            };
            assert!(work.is_config_phase());
            assert_eq!(work.execution.request, original_request);
            assert_eq!(work.execution.response.raw_text, original_raw);
            assert_eq!(work.execution.action_results[0].action_type, "list_agents");
            assert_eq!(
                work.execution.action_results[0].status,
                mez_agent::ActionStatus::Succeeded
            );
            assert_eq!(
                work.settled_action_results_before_persistence,
                work.execution.action_results[..config_index]
            );
            assert_eq!(
                work.execution.action_results[close_index].action_type,
                "close_agent"
            );
            assert_eq!(
                work.execution.action_results[close_index].status,
                mez_agent::ActionStatus::Succeeded
            );
            assert!(
                work.execution.action_results[config_index..]
                    .iter()
                    .all(|result| result.status == mez_agent::ActionStatus::Running)
            );
            assert!(!path.join("config.toml").exists());
            std::fs::write(path.join("config.toml"), primary_text).unwrap();
            let duplicate = work.clone();
            assert_eq!(phase.execute(&handle, work).await.unwrap().failed, 0);
            let mut completed = drain_after_metadata(&handle).await;
            assert!(!completed.iter().any(|effect|
                matches!(effect, RuntimeSideEffect::SettleAgentProviderPersistence { work }
                    if work.turn.turn_id == dispatch.turn.turn_id && work.is_config_phase())),
                "original atomic group must not become two scalar phases");
            assert_eq!(
                completed
                    .iter()
                    .filter(|effect| matches!(effect, RuntimeSideEffect::PersistConfig { .. }))
                    .count(),
                1,
                "atomic batch must queue one tracked config receipt"
            );
            persist_config(&handle, &mut completed, "mixed atomic theme group").await;
            let original_bytes = std::fs::read(path.join("config.toml")).unwrap();
            let persisted: toml::Value =
                toml::from_str(&std::fs::read_to_string(path.join("config.toml")).unwrap())
                    .unwrap();
            assert_eq!(
                persisted["theme"]["aliases"]["primary"].as_str(),
                Some("#112233")
            );
            assert_eq!(
                persisted["theme"]["aliases"]["secondary"].as_str(),
                Some("#445566")
            );
            assert_eq!(phase.execute(&handle, duplicate).await.unwrap().failed, 0);
            assert!(
                !handle
                    .drain_persistence_side_effects(128)
                    .await
                    .unwrap()
                    .iter()
                    .any(|effect| matches!(
                        effect,
                        RuntimeSideEffect::Persist {
                            target: crate::runtime::PersistenceTarget::Config,
                            ..
                        } | RuntimeSideEffect::PersistConfig { .. }
                            | RuntimeSideEffect::SettleAgentProviderPersistence { .. }
                    )),
                "duplicate descriptor must not persist or issue a sibling"
            );
            assert_eq!(
                std::fs::read(path.join("config.toml")).unwrap(),
                original_bytes
            );
            retained.extend(completed);
            handle.queue_runtime_side_effects(retained).await.unwrap();
        })
        .catch_unwind()
        .await;
        handle.shutdown().await.unwrap();
        exercise
    };
    let actor = Box::pin(actor.run());
    let (exercise, mut exit) =
        tokio::join!(Box::pin(control), async move { Box::new(actor.await) });
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    let native_retirement = exit.service.terminate_all_pane_processes();
    let settled = exit
        .service
        .agent_turn_executions()
        .get(&dispatch.turn.turn_id)
        .cloned();
    let after_reload = config_events(&exit.service);
    let child_closed = exit.service.persistent_subagent(&child_id).is_none();
    let fork_child_id = settled.as_ref().and_then(|execution| {
        let payload = execution
            .action_results
            .get(1)?
            .structured_content_json
            .as_deref()?;
        let payload: serde_json::Value = serde_json::from_str(payload).ok()?;
        Some(payload["spawn"]["agent"]["id"].as_str()?.to_owned())
    });
    let fork_child_present = fork_child_id
        .as_deref()
        .map(|id| id != child_id && exit.service.persistent_subagent(id).is_some());
    let retained_failure = exit
        .service
        .provider_failure_cause_for_tests(&dispatch.turn.turn_id)
        .map(|cause| cause.message().to_owned());
    let retained_execution = exit
        .service
        .provider_failure_source_for_tests(&dispatch.turn.turn_id)
        .and_then(|(_, execution)| execution.cloned());
    if let Some((claim, release, shutdown_started, completion)) = selector {
        let claim = claim.recv_timeout(Duration::from_secs(5));
        let pending = completion.try_recv().is_err();
        let releaser = std::thread::spawn(move || {
            let observed = shutdown_started
                .recv_timeout(Duration::from_secs(5))
                .is_ok();
            // Also release on a missing shutdown so a failing test can retire safely.
            drop(release);
            observed
        });
        exit.service.clear_agent_prompt_inputs();
        let completed_before_removal = completion.try_recv().is_ok();
        let shutdown_observed = releaser.join().unwrap();
        if !shutdown_observed {
            exit.service.clear_agent_prompt_inputs();
        }
        if exercise.is_ok() {
            let ((_, pane_id), transcript_root) = claim.expect("original fork selector claimed");
            assert_eq!(
                fork_child_id
                    .as_deref()
                    .and_then(|id| id.strip_prefix("agent-")),
                Some(pane_id.as_str())
            );
            assert_eq!(transcript_root, Some(path.join("transcripts")));
            assert!(pending, "selector must still be held after the other joins");
            assert!(shutdown_observed, "fixture must start selector retirement");
            assert!(
                completed_before_removal,
                "fixture must join the claimed selector"
            );
        }
    } else {
        exit.service.clear_agent_prompt_inputs();
    }
    drop((exit, handle, dispatch, store));
    joined.unwrap().unwrap();
    native_retirement.unwrap();
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
    let settled = settled.expect("original execution must remain observable");
    assert_eq!(settled.request, original_request);
    assert_eq!(settled.response.raw_text, original_raw);
    assert_eq!(child_closed, !fault);
    assert_eq!(settled.action_results.len(), config_index + 2);
    if fork {
        assert_eq!(fork_child_present, Some(true));
    }
    if fault {
        assert_eq!(after_reload, before_reload);
        assert!(retained_failure.is_some_and(|cause| cause.contains("spawn_publication")));
        assert_eq!(retained_execution.as_ref(), Some(&settled));
        assert!(
            settled.action_results[..2]
                .iter()
                .all(|result| result.status == mez_agent::ActionStatus::Succeeded)
        );
        assert!(
            settled.action_results[2..]
                .iter()
                .all(|result| result.status == mez_agent::ActionStatus::Running)
        );
        return;
    }
    assert_eq!(after_reload, before_reload + 1, "one atomic live reload");
    assert!(
        settled
            .action_results
            .iter()
            .all(|result| result.status == mez_agent::ActionStatus::Succeeded),
        "{settled:?}"
    );
    for result in &settled.action_results[config_index..] {
        let payload: serde_json::Value =
            serde_json::from_str(result.structured_content_json.as_deref().unwrap()).unwrap();
        assert_eq!(payload["persistent_batch"]["mutation_count"], 2);
    }
}

/// Returned actor-side errors must not depend on the phase's obsolete failure
/// event to retain source. The same actor remains available for manual control.
#[tokio::test]
async fn budget_config_transport_actor_errors_retain_original_prefix() {
    for stage in ["after_result", "suffix"] {
        let Prepared {
            mut service,
            dispatch,
            store,
            mut root,
            ..
        } = prepared_case(BudgetLimits::default()).await;
        let path = root.0.as_ref().unwrap().clone();
        service.set_config_root(path.clone());
        service.permission_policy_mut().set_approval_bypass(true);
        let mut layers = service.config_layers().to_vec();
        layers[0].scope = crate::config::ConfigScope::Primary;
        layers[0].path = Some(path.join("config.toml"));
        let text = layers[0].text.clone();
        service.replace_config_layers_async(layers).await.unwrap();
        let response = config_execution(&dispatch, false).await;
        let request = response.request.clone();
        let raw = response.response.raw_text.clone();
        service.inject_config_phase_fault_for_tests(&dispatch.turn.turn_id, stage);
        let (handle, mut actor) =
            AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
        let history = actor.retain_history_workers_for_tests();
        let control = async {
            let exercise = std::panic::AssertUnwindSafe(async {
                settle_startup_retention(&handle).await;
                let mut batch = RuntimeEventBatch::new();
                batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                    agent_id: AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap(),
                    turn_id: dispatch.turn.turn_id.clone(), claim_generation: dispatch.claim_generation,
                    execution: Box::new(response),
                }));
                assert_eq!(handle.submit_runtime_events(batch).await.unwrap().applied, 1);
                std::fs::write(path.join("config.toml"), text).unwrap();
                let phase = ProviderPhaseCustody::default();
                let steps = if stage == "suffix" { 2 } else { 1 };
                for index in 0..steps {
                    let effects = drain_after_metadata(&handle).await;
                    let (mut offered, other): (Vec<_>, Vec<_>) = effects.into_iter().partition(|e| matches!(e,
                        RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == dispatch.turn.turn_id));
                    assert_eq!(offered.len(), 1);
                    let RuntimeSideEffect::SettleAgentProviderPersistence { work } = offered.remove(0) else { unreachable!() };
                    let report = phase.execute(&handle, work).await.unwrap();
                    assert_eq!(report.failed, u64::from(index + 1 == steps));
                    handle.queue_runtime_side_effects(other).await.unwrap();
                }
                assert!(!handle.agent_turn_is_running(&dispatch.turn.turn_id).await.unwrap());
                assert!(!handle.drain_persistence_side_effects(128).await.unwrap().iter().any(|e| matches!(e,
                    RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == dispatch.turn.turn_id)));
            }).catch_unwind().await;
            handle.shutdown().await.unwrap();
            exercise
        };
        let actor = Box::pin(actor.run());
        let (exercise, mut exit) =
            tokio::join!(Box::pin(control), async move { Box::new(actor.await) });
        let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
        let verification = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_eq!(
                exit.service
                    .agent_turn_ledger()
                    .turn(&dispatch.turn.turn_id)
                    .unwrap()
                    .state,
                mez_agent::AgentTurnState::Blocked
            );
            let (source, observations, cause) = exit
                .service
                .config_phase_refusal_for_tests(&dispatch.turn.turn_id)
                .expect("original refusal/source retained");
            assert!(cause.contains(stage));
            assert!(source.request == request && source.response.raw_text == raw);
            let count = if stage == "suffix" { 2 } else { 1 };
            assert_eq!(observations.len(), count);
            assert_eq!(
                source
                    .action_results
                    .iter()
                    .filter(|r| r.status == mez_agent::ActionStatus::Succeeded)
                    .count(),
                count
            );
            assert!(
                exit.service
                    .agent_turn_executions()
                    .get(&dispatch.turn.turn_id)
                    == Some(&source)
            );
        }));
        exit.service.terminate_all_pane_processes().unwrap();
        drop((exit, handle, dispatch, store));
        joined.unwrap().unwrap();
        root.cleanup();
        if let Err(panic) = exercise {
            std::panic::resume_unwind(panic);
        }
        if let Err(panic) = verification {
            std::panic::resume_unwind(panic);
        }
    }
}

/// Drive the original queued replacement, not a synthetic write. Other original
/// descriptors stay with the fixture so the next config phase cannot run here.
async fn persist_config(
    handle: &AsyncRuntimeSessionHandle,
    effects: &mut Vec<RuntimeSideEffect>,
    stage: &str,
) {
    let (receipts, retained): (Vec<_>, Vec<_>) =
        std::mem::take(effects).into_iter().partition(|effect| {
            matches!(
                effect,
                RuntimeSideEffect::Persist {
                    target: crate::runtime::PersistenceTarget::Config,
                    ..
                } | RuntimeSideEffect::PersistConfig { .. }
            )
        });
    *effects = retained;
    assert_eq!(receipts.len(), 1, "missing original receipt at {stage}");
    handle.queue_runtime_side_effects(receipts).await.unwrap();
    let report = run_async_persistence_side_effect_service(
        handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: 1,
            drain_limit: 128,
            idle_interval: Duration::from_millis(1),
        },
        |_, _| false,
    )
    .await
    .unwrap();
    assert_eq!(report.failed, 0);
    assert_eq!(report.completed, 1);
}

#[tokio::test]
async fn budget_config_transport_retains_original_between_writer_claims() {
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let path = root.0.as_ref().unwrap().clone();
    service.set_config_root(path.clone());
    service.permission_policy_mut().set_approval_bypass(true);
    let mut layers = service.config_layers().to_vec();
    layers[0].scope = crate::config::ConfigScope::Primary;
    layers[0].path = Some(path.join("config.toml"));
    let primary_text = layers[0].text.clone();
    service.replace_config_layers_async(layers).await.unwrap();
    let response = config_execution(&dispatch, false).await;
    let original_request = response.request.clone();
    let original_response = response.response.clone();
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let exercise = std::panic::AssertUnwindSafe(async {
            settle_startup_retention(&handle).await;
            let mut events = RuntimeEventBatch::new();
            events.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap(),
                turn_id: dispatch.turn.turn_id.clone(), claim_generation: dispatch.claim_generation,
                execution: Box::new(response),
            }));
            assert_eq!(handle.submit_runtime_events(events).await.unwrap().applied, 1);
            let mut effects = drain_after_metadata(&handle).await;
            let index = effects.iter().position(|e| matches!(e, RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == dispatch.turn.turn_id)).expect("config must be retained before writer admission");
            let RuntimeSideEffect::SettleAgentProviderPersistence { work: first } = effects.remove(index) else { unreachable!() };
            assert_eq!(first.execution.request, original_request);
            assert_eq!(first.execution.response.raw_text, original_response.raw_text);
            let original_response = first.execution.response.clone();
            assert!(!path.join("config.toml").exists());
            std::fs::write(path.join("config.toml"), primary_text).unwrap();
            assert!(handle.drain_timer_side_effects(128).await.unwrap().iter().any(|e| matches!(e, RuntimeSideEffect::ScheduleTimerAt { key, .. } if key.kind == crate::runtime::RuntimeTimerKind::ProviderPersistence && key.generation == first.generation)));
            let phase = ProviderPhaseCustody::default();
            assert_eq!(phase.execute(&handle, first).await.unwrap().failed, 0);
            let mut next = drain_after_metadata(&handle).await;
            let index = next.iter().position(|e| matches!(e, RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == dispatch.turn.turn_id)).unwrap();
            let RuntimeSideEffect::SettleAgentProviderPersistence { work: second } = next.remove(index) else { unreachable!() };
            assert_eq!(second.execution.action_results[0].status, mez_agent::ActionStatus::Succeeded);
            assert_eq!(second.execution.action_results[1].status, mez_agent::ActionStatus::Running);
            assert_eq!(second.execution.response, original_response);
            policy(&store, &member, TokenLimit::Limited(0), TokenLimit::Unlimited).await;
            let generation = second.generation;
            assert_eq!(phase.execute(&handle, second.clone()).await.unwrap().failed, 0);
            assert!(handle.agent_turn_is_running(&dispatch.turn.turn_id).await.unwrap());
            let RuntimeBudgetNativeClaimPreparation::Work(query) = handle.prepare_budget_persistence_work(second.clone()).await.unwrap() else { panic!("original actor retry") };
            let denied = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
            assert!(!denied.writer_claimed_for_tests());
            handle.defer_budget_persistence_reoffer_for_tests(&dispatch.turn.turn_id).await.unwrap();
            persist_config(&handle, &mut next, "first scalar").await;
            let persisted: toml::Value = toml::from_str(&std::fs::read_to_string(path.join("config.toml")).unwrap()).unwrap();
            assert_eq!(persisted.get("history").and_then(|v| v.get("lines")).and_then(toml::Value::as_integer), Some(7), "persisted={persisted:?}; result={:?}", second.execution.action_results[0]);
            policy(&store, &member, TokenLimit::Unlimited, TokenLimit::Unlimited).await;
            let notice = crate::runtime::RuntimeBudgetPolicyNotice {
                store: store.clone(), root: member.root.clone(),
                revision: crate::runtime::RuntimeBudgetPolicyRevision::RootPolicy(
                    store.budget_account(&member.root).unwrap().policy_revision),
            };
            handle.notice_budget_policy_change(notice.clone()).await.unwrap();
            handle.notice_budget_policy_change(notice).await.unwrap();
            let before_adoption = handle.drain_persistence_side_effects(128).await.unwrap();
            assert!(!before_adoption.iter().any(|e| matches!(e, RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == dispatch.turn.turn_id)), "uncollected original still owns its cell");
            next.extend(before_adoption);
            assert!(handle.finish_budget_persistence_work(denied).await.unwrap().is_none());
            let mut woken = drain_after_metadata(&handle).await;
            let index = woken.iter().position(|e| matches!(e, RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == dispatch.turn.turn_id))
                .expect("policy notice must wake original before its deferred retry");
            let RuntimeSideEffect::SettleAgentProviderPersistence { work: resumed } = woken.remove(index) else { unreachable!() };
            assert_eq!(resumed, second);
            assert!(!woken.iter().any(|e| matches!(e, RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == dispatch.turn.turn_id)));
            next.extend(woken);
            assert_eq!(phase.execute(&handle, resumed).await.unwrap().failed, 0);
            let mut completed = drain_after_metadata(&handle).await;
            persist_config(&handle, &mut completed, "resumed second scalar").await;
            next.extend(completed);
            let persisted: toml::Value = toml::from_str(&std::fs::read_to_string(path.join("config.toml")).unwrap()).unwrap();
            assert_eq!(persisted["history"]["lines"].as_integer(), Some(9));
            assert_eq!(phase.execute(&handle, second).await.unwrap().failed, 0);
            assert!(!handle.drain_persistence_side_effects(128).await.unwrap().iter().any(|e| matches!(e, RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == dispatch.turn.turn_id && work.generation == generation)));
            handle.queue_runtime_side_effects(effects).await.unwrap();
            handle.queue_runtime_side_effects(next).await.unwrap();
        }).catch_unwind().await;
        handle.shutdown().await.unwrap();
        exercise
    };
    let actor = Box::pin(actor.run());
    let (exercise, mut exit) =
        tokio::join!(Box::pin(control), async move { Box::new(actor.await) });
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    exit.service.terminate_all_pane_processes().unwrap();
    // Selector refreshes can still open the fixture's issue database.
    exit.service.clear_agent_prompt_inputs();
    drop((exit, handle, dispatch, store));
    joined.unwrap().unwrap();
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
}
