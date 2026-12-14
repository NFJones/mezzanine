//! Numeric inactivity belongs only to a collected denial of the retained pass.
use super::*;
use crate::host::async_runtime::{
    AsyncRuntimeSessionActor, persistence_retirement::ProviderPhaseCustody,
};

/// Exact timer-adapter callbacks on the running actor, not a wall-clock driver
/// test. A held original survives its old token; the successor spends only the
/// original remaining active allowance, without another config execution.
#[tokio::test]
async fn budget_config_timing_actor_hold_and_active_expiry() {
    for held in [true, false] {
        Box::pin(actor_hold_and_active_expiry(held)).await;
    }
}

async fn actor_hold_and_active_expiry(held: bool) {
    let Prepared {
        mut service,
        mut dispatch,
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
    let text = layers[0].text.clone();
    service.replace_config_layers_async(layers).await.unwrap();
    // Capture a genuine finite ledger deadline in the original response. Only
    // the collected-denial branch may survive its wall-clock timestamp.
    let deadline = crate::runtime::current_unix_millis() + 2000;
    service
        .agent_turn_ledger_mut()
        .set_turn_deadline(&dispatch.turn.turn_id, deadline)
        .unwrap();
    dispatch.turn.deadline_at_unix_millis = deadline;
    let response = config_execution(&dispatch, false).await;
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let mut clock_paused = false;
        let exercise = std::panic::AssertUnwindSafe(async {
            use crate::host::async_runtime::tests::actor_fixture::{
                drain_after_metadata, settle_startup_retention,
            };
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
            let mut effects = drain_after_metadata(&handle).await;
            let index = effects
                .iter()
                .position(|effect| {
                    matches!(effect,
                RuntimeSideEffect::SettleAgentProviderPersistence { work }
                    if work.turn.turn_id == dispatch.turn.turn_id)
                })
                .unwrap();
            let RuntimeSideEffect::SettleAgentProviderPersistence { work: first } =
                effects.remove(index)
            else {
                unreachable!()
            };
            let clock = |timers: Vec<RuntimeSideEffect>| {
                timers
                    .into_iter()
                    .find_map(|effect| match effect {
                        RuntimeSideEffect::ScheduleTimerAt { key, deadline }
                            if key.kind
                                == crate::runtime::RuntimeTimerKind::ProviderPersistence =>
                        {
                            Some((key, deadline))
                        }
                        _ => None,
                    })
                    .expect("original persistence allowance")
            };
            let timers = handle.drain_timer_side_effects(128).await.unwrap();
            let idle = timers
                .iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::ScheduleTimer { key, .. }
                        if key.kind == crate::runtime::RuntimeTimerKind::IdleCleanup =>
                    {
                        Some(key.clone())
                    }
                    _ => None,
                })
                .expect("original idle reconciliation token");
            let original = clock(timers);
            policy(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Unlimited,
            )
            .await;
            let phase = ProviderPhaseCustody::default();
            // Spend active time before holding, so crediting a fresh complete
            // allowance cannot satisfy the successor deadline upper bound.
            tokio::time::sleep(Duration::from_millis(200)).await;
            let before_denial = tokio::time::Instant::now();
            if held {
                assert_eq!(
                    phase.execute(&handle, first.clone()).await.unwrap().failed,
                    0
                );
            }
            assert!(!path.join("config.toml").exists());
            tokio::time::sleep(Duration::from_millis(2300)).await;
            assert!(crate::runtime::current_unix_millis() > deadline);
            let mut cleanup = RuntimeEventBatch::new();
            cleanup.push(RuntimeEvent::Timer(crate::runtime::TimerEvent {
                key: idle,
                now_ms: crate::runtime::current_unix_millis(),
            }));
            handle.submit_runtime_events(cleanup).await.unwrap();
            assert_eq!(
                handle
                    .agent_turn_is_running(&dispatch.turn.turn_id)
                    .await
                    .unwrap(),
                held,
                "only a collected numeric hold excludes elapsed wall time at reconciliation"
            );
            if !held {
                assert!(!path.join("config.toml").exists());
                return;
            }
            tokio::time::pause();
            clock_paused = true;
            tokio::time::advance(Duration::from_secs(121)).await;
            let mut timer = RuntimeEventBatch::new();
            timer.push(RuntimeEvent::Timer(crate::runtime::TimerEvent {
                key: original.0.clone(),
                now_ms: 0,
            }));
            assert_eq!(
                handle.submit_runtime_events(timer).await.unwrap().applied,
                0
            );
            assert!(
                handle
                    .agent_turn_is_running(&dispatch.turn.turn_id)
                    .await
                    .unwrap()
            );
            assert!(first.issuance.unclaimed());
            std::fs::write(path.join("config.toml"), &text).unwrap();
            policy(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            let first_generation = first.generation;
            assert_eq!(phase.execute(&handle, first).await.unwrap().failed, 0);
            let after_release = tokio::time::Instant::now();
            let mut following = drain_after_metadata(&handle).await;
            let index = following
                .iter()
                .position(|effect| {
                    matches!(effect,
                RuntimeSideEffect::SettleAgentProviderPersistence { work }
                    if work.turn.turn_id == dispatch.turn.turn_id && work.generation != first_generation)
                })
                .unwrap();
            let RuntimeSideEffect::SettleAgentProviderPersistence { work: second } =
                following.remove(index)
            else {
                unreachable!()
            };
            assert_eq!(
                second.execution.action_results[0].status,
                mez_agent::ActionStatus::Succeeded
            );
            assert_eq!(
                second.execution.action_results[1].status,
                mez_agent::ActionStatus::Running
            );
            let successor = clock(handle.drain_timer_side_effects(128).await.unwrap());
            assert_eq!(successor.0.generation, second.generation);
            assert!(successor.1 >= original.1 + Duration::from_secs(121));
            assert!(successor.1 <= original.1 + after_release.duration_since(before_denial),
                "release may credit only the held interval, not renew time spent active");
            tokio::time::advance(Duration::from_secs(121)).await;
            let mut timer = RuntimeEventBatch::new();
            timer.push(RuntimeEvent::Timer(crate::runtime::TimerEvent {
                key: successor.0,
                now_ms: 0,
            }));
            handle.submit_runtime_events(timer).await.unwrap();
            assert!(
                !handle
                    .agent_turn_is_running(&dispatch.turn.turn_id)
                    .await
                    .unwrap()
            );
            assert!(second.issuance.withdrawn());
            assert_eq!(phase.execute(&handle, second).await.unwrap().failed, 0);
            effects.extend(following);
            handle.queue_runtime_side_effects(effects).await.unwrap();
        })
        .catch_unwind()
        .await;
        if clock_paused {
            tokio::time::resume();
        }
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

fn next(
    service: &mut RuntimeSessionService,
) -> Box<crate::runtime::RuntimeAgentProviderPersistenceWork> {
    service
        .drain_provider_settlement_transition()
        .side_effects
        .into_iter()
        .find_map(|effect| match effect {
            RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
            _ => None,
        })
        .expect("original config descriptor")
}

#[tokio::test]
async fn budget_config_timing_numeric_hold_restores_original_allowances() {
    for theme in [false, true] {
        let Prepared {
            mut service,
            dispatch,
            store,
            member,
            mut root,
        } = prepared_case(BudgetLimits::default()).await;
        let path = root.0.as_ref().unwrap().clone();
        service.set_config_root(path.clone());
        service.use_provider_settlement_effect_adapter();
        service.permission_policy_mut().set_approval_bypass(true);
        let exercise = std::panic::AssertUnwindSafe(async {
            let mut layers = service.config_layers().to_vec();
            layers[0].scope = crate::config::ConfigScope::Primary;
            layers[0].path = Some(path.join("config.toml"));
            let text = layers[0].text.clone();
            service.replace_config_layers_async(layers).await.unwrap();
            let response = config_execution(&dispatch, theme).await;
            service
                .apply_agent_provider_execution_async_for_tests(
                    &dispatch.turn,
                    &dispatch.model_profile,
                    response,
                )
                .await
                .unwrap();
            let first = next(&mut service);
            let turn = &dispatch.turn.turn_id;
            let original = service
                .agent_turn_ledger()
                .turn(turn)
                .unwrap()
                .deadline_at_unix_millis;
            assert_ne!(original, 0);
            policy(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Unlimited,
            )
            .await;
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_persistence_claim(&first)
            else {
                panic!("original query");
            };
            assert!(!service.budget_persistence_is_numerically_held(turn));
            let denied = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(
                !service.budget_persistence_is_numerically_held(turn),
                "uncollected result is active"
            );
            assert!(!service.finish_budget_config_phase(*denied).await.unwrap());
            assert!(
                service.budget_persistence_is_numerically_held(turn),
                "collected original numeric denial must park config time"
            );
            let started = crate::runtime::current_unix_millis();
            tokio::time::sleep(Duration::from_millis(30)).await;
            service
                .resume_agent_turn_deadline(turn, crate::runtime::current_unix_millis())
                .unwrap();
            assert_eq!(
                service
                    .agent_turn_ledger()
                    .turn(turn)
                    .unwrap()
                    .deadline_at_unix_millis,
                original
            );
            let earliest_query = crate::runtime::current_unix_millis();
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_persistence_claim(&first)
            else {
                panic!("same original retry");
            };
            let extended = service
                .agent_turn_ledger()
                .turn(turn)
                .unwrap()
                .deadline_at_unix_millis;
            assert!(extended >= original + earliest_query.saturating_sub(started));
            assert!(
                !service.budget_persistence_is_numerically_held(turn),
                "fresh query consumes active time"
            );
            drop(query);
            service
                .resume_agent_turn_deadline(turn, crate::runtime::current_unix_millis() + 1000)
                .unwrap();
            assert_eq!(
                service
                    .agent_turn_ledger()
                    .turn(turn)
                    .unwrap()
                    .deadline_at_unix_millis,
                extended,
                "lost query cannot earn inactive time"
            );
            assert!(!path.join("config.toml").exists());
            std::fs::write(path.join("config.toml"), text).unwrap();
            policy(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_persistence_claim(&first)
            else {
                panic!("qualified retry");
            };
            let granted = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(granted.writer_claimed_for_tests());
            // Crossing after a genuine claim cannot be mistaken for a denial.
            policy(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Unlimited,
            )
            .await;
            assert!(service.finish_budget_config_phase(*granted).await.unwrap());
            assert!(!service.budget_persistence_is_numerically_held(turn));
            if !theme {
                let second = next(&mut service);
                assert_eq!(
                    second.turn.deadline_at_unix_millis, extended,
                    "successor inherits qualified allowance"
                );
                assert_eq!(
                    second.execution.action_results[0].status,
                    mez_agent::ActionStatus::Succeeded
                );
                assert_eq!(
                    second.execution.action_results[1].status,
                    mez_agent::ActionStatus::Running
                );
                let expired = crate::runtime::current_unix_millis() - 1;
                service
                    .agent_turn_ledger_mut()
                    .set_turn_deadline(turn, expired)
                    .unwrap();
                assert!(matches!(
                    service.prepare_budget_persistence_claim(&second),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
                assert!(!service.budget_persistence_is_numerically_held(turn));
                assert_eq!(
                    service
                        .agent_turn_ledger()
                        .turn(turn)
                        .unwrap()
                        .deadline_at_unix_millis,
                    expired
                );
            }
        })
        .catch_unwind()
        .await;
        service.terminate_all_pane_processes().unwrap();
        drop((service, dispatch, store));
        root.cleanup();
        if let Err(panic) = exercise {
            std::panic::resume_unwind(panic);
        }
    }
}
