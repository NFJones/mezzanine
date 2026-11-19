//! Failed or uncollected observations cannot extend an earlier numeric hold.
use super::*;

#[tokio::test]
async fn budget_config_query_failure_after_hold_consumes_active_time() {
    for theme in [false, true] {
        for mode in [
            "capture",
            "panic",
            "read-error",
            "drop-work",
            "drop-denial",
            "expired-denial",
        ] {
            Box::pin(qualify(theme, mode)).await;
        }
    }
}

async fn qualify(theme: bool, mode: &str) {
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
        let descriptor = service
            .drain_provider_settlement_transition()
            .side_effects
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                _ => None,
            })
            .expect("original config descriptor");
        let original = descriptor.execution.clone();
        let turn = &dispatch.turn.turn_id;
        let deadline = service
            .agent_turn_ledger()
            .turn(turn)
            .unwrap()
            .deadline_at_unix_millis;
        assert_ne!(deadline, 0);
        policy(
            &store,
            &member,
            TokenLimit::Limited(0),
            TokenLimit::Unlimited,
        )
        .await;
        let RuntimeBudgetNativeClaimPreparation::Work(query) =
            service.prepare_budget_persistence_claim(&descriptor)
        else {
            panic!("original denial query");
        };
        let denied = tokio::task::spawn_blocking(move || query.execute())
            .await
            .unwrap();
        assert!(!denied.writer_claimed_for_tests());
        let held_before = crate::runtime::current_unix_millis();
        assert!(!service.finish_budget_config_phase(*denied).await.unwrap());
        assert!(service.budget_persistence_is_numerically_held(turn));
        let held_after = crate::runtime::current_unix_millis();
        tokio::time::sleep(Duration::from_millis(25)).await;
        if matches!(mode, "capture" | "panic") {
            service.inject_budget_activity_fault(turn.clone(), mode == "panic");
        }
        let release_before = crate::runtime::current_unix_millis();
        let prepared = service.prepare_budget_persistence_claim(&descriptor);
        let release_after = crate::runtime::current_unix_millis();
        let restored = service
            .agent_turn_ledger()
            .turn(turn)
            .unwrap()
            .deadline_at_unix_millis;
        assert!(
            restored >= deadline + release_before.saturating_sub(held_after),
            "{mode}: the genuine earlier hold is credited"
        );
        assert!(
            restored <= deadline + release_after.saturating_sub(held_before),
            "{mode}: no fresh complete allowance"
        );
        assert!(!service.budget_persistence_is_numerically_held(turn));
        if mode == "capture" {
            assert!(matches!(
                prepared,
                RuntimeBudgetNativeClaimPreparation::Refused
            ));
            assert!(!service.budget_activity_fault_pending_for_tests());
        } else {
            let RuntimeBudgetNativeClaimPreparation::Work(query) = prepared else {
                panic!("{mode}: same original query");
            };
            if mode == "drop-work" {
                drop(query);
            } else {
                let failure = query.failure_capture();
                // Fail the real writer-ordered observation at BEGIN IMMEDIATE,
                // not capture/preparation. The existing store timeout is 250ms;
                // retain the original lock until the original worker returns.
                let lock = (mode == "read-error").then(|| {
                    let connection = rusqlite::Connection::open(store.path()).unwrap();
                    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
                    connection
                });
                let joined = tokio::task::spawn_blocking(move || query.execute()).await;
                if let Some(connection) = lock {
                    connection.execute_batch("ROLLBACK").unwrap();
                }
                if mode == "panic" {
                    assert!(joined.unwrap_err().is_panic());
                    assert!(service.fail_budget_activity_read(failure));
                } else if mode == "read-error" {
                    let failed = joined.unwrap();
                    assert!(
                        failed
                            .read_error_for_tests()
                            .unwrap()
                            .message()
                            .contains("locked")
                    );
                    assert!(!failed.writer_claimed_for_tests());
                    assert!(!service.finish_budget_config_phase(*failed).await.unwrap());
                } else {
                    let denied = joined.unwrap();
                    assert!(!denied.writer_claimed_for_tests());
                    assert!(
                        !service.budget_persistence_is_numerically_held(turn),
                        "uncollected denial is active"
                    );
                    if mode == "drop-denial" {
                        drop(denied);
                    } else {
                        // The observation was captured while live, but adoption
                        // after authoritative expiry must never revive it.
                        let expired = crate::runtime::current_unix_millis() - 1;
                        service
                            .agent_turn_ledger_mut()
                            .set_turn_deadline(turn, expired)
                            .unwrap();
                        assert!(!service.finish_budget_config_phase(*denied).await.unwrap());
                    }
                }
            }
        }
        assert!(!service.budget_persistence_is_numerically_held(turn));
        let active = service
            .agent_turn_ledger()
            .turn(turn)
            .unwrap()
            .deadline_at_unix_millis;
        if mode != "expired-denial" {
            assert_eq!(active, restored);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        service
            .resume_agent_turn_deadline(turn, crate::runtime::current_unix_millis() + 1000)
            .unwrap();
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(turn)
                .unwrap()
                .deadline_at_unix_millis,
            active,
            "{mode}: failed/lost observations earn no inactive credit"
        );
        assert_eq!(service.agent_turn_executions().get(turn), Some(&original));
        assert!(descriptor.issuance.unclaimed());
        assert!(!path.join("config.toml").exists());
        assert!(
            service
                .drain_config_persistence_transition()
                .side_effects
                .is_empty()
        );
        policy(
            &store,
            &member,
            TokenLimit::Unlimited,
            TokenLimit::Unlimited,
        )
        .await;
        if mode == "expired-denial" {
            assert!(matches!(
                service.prepare_budget_persistence_claim(&descriptor),
                RuntimeBudgetNativeClaimPreparation::Refused
            ));
            assert_eq!(
                service
                    .agent_turn_ledger()
                    .turn(turn)
                    .unwrap()
                    .deadline_at_unix_millis,
                active
            );
        } else {
            // A genuine fresh observation can recover operational inhibition.
            // It still uses the original pass and cannot replay an effect.
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_persistence_claim(&descriptor)
            else {
                panic!("{mode}: original recovery query");
            };
            let granted = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(granted.writer_claimed_for_tests());
            std::fs::write(path.join("config.toml"), text).unwrap();
            assert!(service.finish_budget_config_phase(*granted).await.unwrap());
            assert_eq!(
                service
                    .agent_turn_ledger()
                    .turn(turn)
                    .unwrap()
                    .deadline_at_unix_millis,
                restored
            );
            assert!(!service.budget_persistence_is_numerically_held(turn));
            let settled = &service.agent_turn_executions()[turn];
            assert_eq!(settled.request, original.request);
            assert_eq!(settled.response.raw_text, original.response.raw_text);
            assert_eq!(
                settled.action_results[0].status,
                mez_agent::ActionStatus::Succeeded
            );
            assert_eq!(
                settled.action_results[1].status,
                if theme {
                    mez_agent::ActionStatus::Succeeded
                } else {
                    mez_agent::ActionStatus::Running
                }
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
