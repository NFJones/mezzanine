//! Original parsed response through actor ingress and the supervised phase.
use super::*;
use crate::host::async_runtime::{
    AsyncRuntimeSessionActor, AsyncRuntimeSessionHandle, AsyncRuntimeSideEffectServiceConfig,
    persistence_retirement::ProviderPhaseCustody, run_async_persistence_side_effect_service,
};

/// Real Completed ingress parks the discovery prefix at its own claim boundary.
/// After it settles, the frozen theme group crosses the original accounting
/// reader and actor effect boundary once.
/// This does not manufacture a completion group or qualify stored-message
/// receipt ownership; that mixed-source seam has separate coverage requirements.
#[tokio::test]
async fn budget_config_transport_mixed_prefix_keeps_atomic_theme_group() {
    qualify_mixed_prefix(false, false).await;
}

#[tokio::test]
async fn budget_config_transport_metadata_survives_fork_read() {
    qualify_mixed_prefix(true, false).await;
}

/// A returned publication fault must preserve the real spawn result and stop
/// the unissued config suffix, including when the fork descriptor is redelivered.
#[tokio::test]
async fn budget_config_transport_retains_spawn_result_after_publication_fault() {
    qualify_mixed_prefix(true, true).await;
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
    let middle = if fork {
        serde_json::json!({"type":"spawn_agent","role":"default","session":"fork",
            "lifetime":"persistent","objective":"forked fixture","task_prompt":""})
    } else {
        serde_json::json!({"type":"close_agent","agent_id":child_id})
    };
    let response = parsed_config_execution(&dispatch, serde_json::json!([
        {"type":"list_agents","agent_type":"all","scope":"project"},
        middle,
        {"type":"config_change","setting_path":"theme.aliases.primary","operation":"set","value":"#112233"},
        {"type":"config_change","setting_path":"theme.aliases.secondary","operation":"set","value":"#445566"}
    ])).await;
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
            let effects = handle.drain_persistence_side_effects(128).await.unwrap();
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
            assert!(metadata.metadata_effect && !metadata.config_effect);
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
            let effects = handle.drain_persistence_side_effects(128).await.unwrap();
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
                assert!(work.fork_read.is_some() && !work.metadata_effect && !work.config_effect);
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
                let effects = handle.drain_persistence_side_effects(128).await.unwrap();
                let (next, other): (Vec<_>, Vec<_>) = effects.into_iter().partition(|effect| {
                    matches!(effect, RuntimeSideEffect::SettleAgentProviderPersistence { work }
                        if work.turn.turn_id == dispatch.turn.turn_id)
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
            assert_eq!(
                offered.len(),
                1,
                "settled discovery must reach config entry once"
            );
            let RuntimeSideEffect::SettleAgentProviderPersistence { work } = offered.remove(0)
            else {
                unreachable!()
            };
            assert!(work.config_effect && !work.metadata_effect);
            assert_eq!(work.execution.request, original_request);
            assert_eq!(work.execution.response.raw_text, original_raw);
            assert_eq!(work.execution.action_results[0].action_type, "list_agents");
            assert_eq!(
                work.execution.action_results[0].status,
                mez_agent::ActionStatus::Succeeded
            );
            assert_eq!(
                work.settled_action_results_before_persistence,
                work.execution.action_results[..2]
            );
            assert_eq!(
                work.execution.action_results[1].action_type,
                if fork { "spawn_agent" } else { "close_agent" }
            );
            assert_eq!(
                work.execution.action_results[1].status,
                mez_agent::ActionStatus::Succeeded
            );
            assert!(
                work.execution.action_results[2..]
                    .iter()
                    .all(|result| result.status == mez_agent::ActionStatus::Running)
            );
            assert!(!path.join("config.toml").exists());
            std::fs::write(path.join("config.toml"), primary_text).unwrap();
            let duplicate = work.clone();
            assert_eq!(phase.execute(&handle, work).await.unwrap().failed, 0);
            let mut completed = handle.drain_persistence_side_effects(128).await.unwrap();
            assert!(!completed.iter().any(|effect|
                matches!(effect, RuntimeSideEffect::SettleAgentProviderPersistence { work }
                    if work.turn.turn_id == dispatch.turn.turn_id && work.config_effect)),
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
    let (exercise, mut exit) = tokio::join!(control, actor.run());
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    exit.service.terminate_all_pane_processes().unwrap();
    let settled = exit
        .service
        .agent_turn_executions()
        .get(&dispatch.turn.turn_id)
        .cloned();
    let after_reload = config_events(&exit.service);
    let child_closed = exit.service.persistent_subagent(&child_id).is_none();
    let fork_child_present = settled.as_ref().and_then(|execution| {
        let payload = execution
            .action_results
            .get(1)?
            .structured_content_json
            .as_deref()?;
        let payload: serde_json::Value = serde_json::from_str(payload).ok()?;
        let id = payload["spawn"]["agent"]["id"].as_str()?;
        Some(id != child_id && exit.service.persistent_subagent(id).is_some())
    });
    let retained_failure = exit
        .service
        .provider_failure_cause_for_tests(&dispatch.turn.turn_id)
        .map(|cause| cause.message().to_owned());
    let retained_execution = exit
        .service
        .provider_failure_source_for_tests(&dispatch.turn.turn_id)
        .and_then(|(_, execution)| execution.cloned());
    drop((exit, handle, dispatch, store));
    joined.unwrap().unwrap();
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
    let settled = settled.expect("original execution must remain observable");
    assert_eq!(settled.request, original_request);
    assert_eq!(settled.response.raw_text, original_raw);
    assert_eq!(child_closed, !fork);
    assert_eq!(settled.action_results.len(), 4);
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
    for result in &settled.action_results[2..] {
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
                    let effects = handle.drain_persistence_side_effects(128).await.unwrap();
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
        let (exercise, mut exit) = tokio::join!(control, actor.run());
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
            let mut events = RuntimeEventBatch::new();
            events.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap(),
                turn_id: dispatch.turn.turn_id.clone(), claim_generation: dispatch.claim_generation,
                execution: Box::new(response),
            }));
            assert_eq!(handle.submit_runtime_events(events).await.unwrap().applied, 1);
            let mut effects = handle.drain_persistence_side_effects(128).await.unwrap();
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
            let mut next = handle.drain_persistence_side_effects(128).await.unwrap();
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
            let mut woken = handle.drain_persistence_side_effects(128).await.unwrap();
            let index = woken.iter().position(|e| matches!(e, RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == dispatch.turn.turn_id))
                .expect("policy notice must wake original before its deferred retry");
            let RuntimeSideEffect::SettleAgentProviderPersistence { work: resumed } = woken.remove(index) else { unreachable!() };
            assert_eq!(resumed, second);
            assert!(!woken.iter().any(|e| matches!(e, RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == dispatch.turn.turn_id)));
            next.extend(woken);
            assert_eq!(phase.execute(&handle, resumed).await.unwrap().failed, 0);
            let mut completed = handle.drain_persistence_side_effects(128).await.unwrap();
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
    let (exercise, mut exit) = tokio::join!(control, actor.run());
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    exit.service.terminate_all_pane_processes().unwrap();
    drop((exit, handle, dispatch, store));
    joined.unwrap().unwrap();
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
}
