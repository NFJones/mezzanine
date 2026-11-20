//! Entry keeps the actual nonclone pass even before a writer phase exists.
use super::*;

#[tokio::test]
async fn budget_config_entry_retains_original_on_validation_and_pause() {
    for (mode, original_pass) in [
        "mapping",
        "divergent",
        "detached_divergent",
        "paused",
        "detached",
        "absent",
    ]
    .into_iter()
    .flat_map(|mode| [false, true].map(move |original_pass| (mode, original_pass)))
    {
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
        let exercise = std::panic::AssertUnwindSafe(async {
            let mut original = config_execution(&dispatch, false).await;
            if mode == "mapping" {
                original
                    .action_results
                    .push(original.action_results[0].clone());
            }
            let mut canonical = original.clone();
            if matches!(mode, "divergent" | "detached_divergent") {
                canonical
                    .response
                    .raw_text
                    .push_str("different canonical source");
            }
            if mode != "absent" {
                service
                    .agent_turn_executions_mut()
                    .insert(dispatch.turn.turn_id.clone(), canonical.clone());
            }
            let primary = service.session().layout_owner_client_id().unwrap().clone();
            if mode == "paused" {
                let target = service
                    .capture_agent_lifecycle_target(&primary, "%1")
                    .unwrap();
                service
                    .pause_agent_lifecycle_target(&primary, &target)
                    .unwrap();
            } else if matches!(mode, "detached" | "detached_divergent") {
                service
                    .detach_primary(&primary, mez_mux::layout::Size::new(80, 24).unwrap())
                    .unwrap();
            }
            let result = service
                .apply_config_entry_for_tests(
                    dispatch.turn.clone(),
                    dispatch.model_profile.clone(),
                    original.clone(),
                    original_pass,
                )
                .await;
            if matches!(mode, "mapping" | "divergent" | "detached_divergent") {
                assert!(result.is_err(), "{mode}: entry must refuse");
                let (source, _, _) = service
                    .config_phase_refusal_for_tests(&dispatch.turn.turn_id)
                    .expect("entry error must retain source and first cause");
                assert_eq!(source, original);
            } else {
                assert!(result.is_ok(), "{mode}: {result:?}");
            }
            assert!(
                service.retained_config_pass_matches_for_tests(&dispatch.turn.turn_id, &original),
                "{mode}: original pass lost at entry"
            );
            let offer = service
                .config_entry_offer_for_tests(&dispatch.turn.turn_id)
                .unwrap();
            let refusal = service.config_phase_refusal_for_tests(&dispatch.turn.turn_id);
            assert!(
                service
                    .apply_config_entry_for_tests(
                        dispatch.turn.clone(),
                        dispatch.model_profile.clone(),
                        original.clone(),
                        true,
                    )
                    .await
                    .is_err()
            );
            assert!(std::sync::Arc::ptr_eq(
                &offer,
                &service
                    .config_entry_offer_for_tests(&dispatch.turn.turn_id)
                    .unwrap()
            ));
            assert_eq!(
                service.config_phase_refusal_for_tests(&dispatch.turn.turn_id),
                refusal
            );
            if matches!(mode, "paused" | "detached") {
                // Move this very pass through Pause/detach again, then through
                // a failing canonical check. Both must preserve its allocation.
                service
                    .reenter_config_entry_for_tests(&dispatch.turn.turn_id)
                    .await
                    .unwrap();
                assert!(std::sync::Arc::ptr_eq(
                    &offer,
                    &service
                        .config_entry_offer_for_tests(&dispatch.turn.turn_id)
                        .unwrap()
                ));
                service
                    .agent_turn_executions_mut()
                    .get_mut(&dispatch.turn.turn_id)
                    .unwrap()
                    .response
                    .raw_text
                    .push_str("divergent on reentry");
                assert!(
                    service
                        .reenter_config_entry_for_tests(&dispatch.turn.turn_id)
                        .await
                        .is_err()
                );
                assert!(std::sync::Arc::ptr_eq(
                    &offer,
                    &service
                        .config_entry_offer_for_tests(&dispatch.turn.turn_id)
                        .unwrap()
                ));
                assert!(
                    service
                        .retained_config_pass_matches_for_tests(&dispatch.turn.turn_id, &original)
                );
                assert!(
                    service
                        .config_phase_refusal_for_tests(&dispatch.turn.turn_id)
                        .is_some()
                );
            }
            if matches!(mode, "divergent" | "detached_divergent") {
                assert_eq!(
                    service.agent_turn_executions()[&dispatch.turn.turn_id],
                    canonical
                );
            }
            assert!(!path.join("config.toml").exists());
            if mode != "absent" {
                assert!(
                    service
                        .drain_provider_settlement_transition()
                        .side_effects
                        .is_empty()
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

/// A Running config result does not reopen an originally Failed family or
/// create a claim-only phase that can never obtain its next effect.
#[tokio::test]
async fn budget_config_entry_does_not_reopen_initially_failed_family() {
    for original_pass in [false, true] {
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
        let exercise = std::panic::AssertUnwindSafe(async {
            let mut original = config_execution(&dispatch, false).await;
            original.terminal_state = mez_agent::AgentTurnState::Failed;
            service.agent_turn_executions_mut().insert(dispatch.turn.turn_id.clone(), original.clone());
            service.apply_config_entry_for_tests(dispatch.turn.clone(),
                dispatch.model_profile.clone(), original, original_pass).await.unwrap();
            assert!(service.config_entry_offer_for_tests(&dispatch.turn.turn_id).is_none());
            assert!(!path.join("config.toml").exists());
            assert!(!service.drain_provider_settlement_transition().side_effects.iter().any(|effect|
                matches!(effect, RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.is_config_phase())));
        }).catch_unwind().await;
        service.terminate_all_pane_processes().unwrap();
        drop((service, dispatch, store));
        root.cleanup();
        if let Err(panic) = exercise {
            std::panic::resume_unwind(panic);
        }
    }
}
