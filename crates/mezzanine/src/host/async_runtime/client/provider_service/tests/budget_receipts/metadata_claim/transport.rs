//! Actual Completed ingress must park original metadata before execution, then
//! the existing supervised persistence lane must grant one action at a time.

use super::*;
use crate::host::async_runtime::{
    AsyncRuntimeSessionActor, persistence_retirement::ProviderPhaseCustody,
};

#[tokio::test]
async fn budget_metadata_transport_holds_original_and_rechecks_sibling() {
    for mcp in [false, true] {
        let Prepared {
            mut service,
            dispatch,
            store,
            member,
            mut root,
        } = prepared_case(BudgetLimits::default()).await;
        service.use_provider_settlement_effect_adapter();
        let response = execution(&dispatch, mcp).await;
        let request = response.request.clone();
        let raw = response.response.raw_text.clone();
        policy(
            &store,
            &member,
            TokenLimit::Limited(0),
            TokenLimit::Unlimited,
        )
        .await;
        let (handle, mut actor) =
            AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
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
                let effects = handle.drain_persistence_side_effects(128).await.unwrap();
                let (mut offered, mut other): (Vec<_>, Vec<_>) = effects.into_iter().partition(|effect| matches!(effect,
                    RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == dispatch.turn.turn_id));
                assert_eq!(offered.len(), 1, "metadata must retain an original claim-only phase before effects");
                let RuntimeSideEffect::SettleAgentProviderPersistence { work } = offered.remove(0) else { unreachable!() };
                assert_eq!(work.execution.request, request);
                assert_eq!(work.execution.response.raw_text, raw);
                assert!(work.execution.action_results.iter().all(|r| r.status == mez_agent::ActionStatus::Running));
                let RuntimeBudgetNativeClaimPreparation::Work(query) = handle.prepare_budget_persistence_work(work.clone()).await.unwrap() else { panic!("original writer query") };
                let denied = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
                assert!(!denied.writer_claimed_for_tests());
                assert!(handle.finish_budget_persistence_work(denied).await.unwrap().is_none());
                policy(&store, &member, TokenLimit::Unlimited, TokenLimit::Unlimited).await;
                let phase = ProviderPhaseCustody::default();
                let duplicate = work.clone();
                assert_eq!(phase.execute(&handle, work).await.unwrap().failed, 0);
                assert_eq!(phase.execute(&handle, duplicate).await.unwrap().failed, 0);
                let effects = handle.drain_persistence_side_effects(128).await.unwrap();
                let (mut offered, rest): (Vec<_>, Vec<_>) = effects.into_iter().partition(|effect| matches!(effect,
                    RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == dispatch.turn.turn_id));
                other.extend(rest);
                assert_eq!(offered.len(), 1, "one next original sibling, never a duplicate phase");
                let RuntimeSideEffect::SettleAgentProviderPersistence { work } = offered.remove(0) else { unreachable!() };
                let first = work.execution.action_results[0].clone();
                assert_eq!(first.status, if mcp { mez_agent::ActionStatus::Failed } else { mez_agent::ActionStatus::Succeeded });
                assert_eq!(work.execution.action_results[1].status, mez_agent::ActionStatus::Running);
                policy(&store, &member, TokenLimit::Unlimited, TokenLimit::Limited(0)).await;
                let RuntimeBudgetNativeClaimPreparation::Work(query) = handle.prepare_budget_persistence_work(work.clone()).await.unwrap() else { panic!("sibling writer query") };
                let denied = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
                assert!(!denied.writer_claimed_for_tests());
                assert!(handle.finish_budget_persistence_work(denied).await.unwrap().is_none());
                policy(&store, &member, TokenLimit::Unlimited, TokenLimit::Unlimited).await;
                assert_eq!(phase.execute(&handle, work).await.unwrap().failed, 0);
                handle.queue_runtime_side_effects(other).await.unwrap();
            }).catch_unwind().await;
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
        drop((exit, handle, dispatch, store));
        joined.unwrap().unwrap();
        root.cleanup();
        if let Err(panic) = exercise {
            std::panic::resume_unwind(panic);
        }
        let settled = settled.expect("original execution remains observable");
        assert_eq!(settled.request, request);
        assert_eq!(settled.response.raw_text, raw);
        assert_eq!(
            settled.action_results[0].status,
            if mcp {
                mez_agent::ActionStatus::Failed
            } else {
                mez_agent::ActionStatus::Succeeded
            }
        );
        assert_eq!(
            settled.action_results[1].status,
            mez_agent::ActionStatus::Succeeded
        );
    }
}

/// Without a second metadata family, the last original pass still owns the
/// fallible provider suffix and must retain both genuine discovery outcomes.
#[tokio::test]
async fn budget_metadata_transport_mcp_only_retains_suffix_failure() {
    let Prepared {
        mut service,
        dispatch,
        store,
        mut root,
        ..
    } = prepared_case(BudgetLimits::default()).await;
    service.use_provider_settlement_effect_adapter();
    let exercise = std::panic::AssertUnwindSafe(async {
        let turn = &dispatch.turn.turn_id;
        let response = execution(&dispatch, true).await;
        let raw = response.response.raw_text.clone();
        service.inject_config_phase_fault_for_tests(turn, "suffix");
        service
            .apply_agent_provider_execution_async_for_tests(
                &dispatch.turn,
                &dispatch.model_profile,
                response,
            )
            .await
            .unwrap();
        for index in 0..2 {
            let work = service
                .drain_provider_settlement_transition()
                .side_effects
                .into_iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                    _ => None,
                })
                .expect("original MCP metadata phase");
            assert!(work.metadata_effect);
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_persistence_claim(&work)
            else {
                panic!("original MCP writer query");
            };
            let claim = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(claim.writer_claimed_for_tests());
            let result = service.finish_budget_inline_phase(*claim).await;
            if index == 0 {
                assert!(result.unwrap());
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .message()
                        .contains("injected config suffix failure")
                );
                assert!(matches!(
                    service.prepare_budget_persistence_claim(&work),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
            }
        }
        assert!(
            service
                .agent_provider_persistence_generation(turn)
                .is_none()
        );
        let settled = &service.agent_turn_executions()[turn];
        assert_eq!(settled.response.raw_text, raw);
        assert_eq!(
            settled.action_results[0].status,
            mez_agent::ActionStatus::Failed
        );
        assert_eq!(
            settled.action_results[1].status,
            mez_agent::ActionStatus::Succeeded
        );
        assert!(!service.agent_turn_ledger().turn_is_running(turn));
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

/// A collected denial must not leave the response parked indefinitely if its
/// canonical predecessor changes before the next offer can be prepared.
#[tokio::test]
async fn budget_metadata_transport_diverged_reoffer_retires_numeric_hold() {
    for (idle, rebound) in [(false, false), (true, false), (true, true)] {
        let Prepared {
            mut service,
            dispatch,
            store,
            member,
            mut root,
        } = prepared_case(BudgetLimits::default()).await;
        service.use_provider_settlement_effect_adapter();
        let exercise = std::panic::AssertUnwindSafe(async {
            let turn = &dispatch.turn.turn_id;
            let response = execution(&dispatch, false).await;
            service
                .apply_agent_provider_execution_async_for_tests(
                    &dispatch.turn,
                    &dispatch.model_profile,
                    response,
                )
                .await
                .unwrap();
            let work = service
                .drain_provider_settlement_transition()
                .side_effects
                .into_iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                    _ => None,
                })
                .expect("retained metadata phase");
            assert!(work.metadata_effect);
            policy(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Unlimited,
            )
            .await;
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_persistence_claim(&work)
            else {
                panic!("initial writer query");
            };
            let denied = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(!denied.writer_claimed_for_tests());
            assert!(!service.finish_budget_inline_phase(*denied).await.unwrap());
            assert!(service.budget_persistence_is_numerically_held(turn));
            let canonical = service.agent_turn_executions_mut().get_mut(turn).unwrap();
            canonical
                .response
                .raw_text
                .push_str("diverged canonical fixture");
            let divergent = canonical.clone();
            let mut stale = work.clone();
            stale
                .execution
                .response
                .raw_text
                .push_str("substituted descriptor");
            assert!(matches!(
                service.prepare_budget_persistence_claim(&stale),
                RuntimeBudgetNativeClaimPreparation::Refused
            ));
            assert!(service.budget_persistence_is_numerically_held(turn));
            let replacement = if rebound {
                let pane = &dispatch.turn.pane_id;
                let mut session = service.agent_shell_store().get(pane).unwrap().clone();
                session.session_id = String::from(mez_agent::ContextBlockOccurrenceId::allocate());
                session.running_turn_id = None;
                let conversation = session.session_id.clone();
                service
                    .agent_shell_store_mut()
                    .restore_session(pane, session)
                    .unwrap();
                assert!(service.retained_config_continuation_recovery_needed());
                Some(conversation)
            } else {
                None
            };
            if idle {
                assert_eq!(
                    service
                        .resume_retained_config_continuations()
                        .await
                        .unwrap(),
                    1
                );
            } else {
                assert!(matches!(
                    service.prepare_budget_persistence_claim(&work),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
            }
            assert!(!service.budget_persistence_is_numerically_held(turn));
            assert!(
                service
                    .agent_provider_persistence_generation(turn)
                    .is_none()
            );
            if let Some(conversation) = replacement {
                let session = service
                    .agent_shell_store()
                    .get(&dispatch.turn.pane_id)
                    .unwrap();
                assert_eq!(session.session_id, conversation);
                assert!(session.running_turn_id.is_none());
                assert!(!service.retained_config_continuation_owns_turn(turn));
                assert!(!service.agent_turn_ledger().turn_is_running(turn));
            } else {
                assert_eq!(service.agent_turn_executions().get(turn), Some(&divergent));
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
