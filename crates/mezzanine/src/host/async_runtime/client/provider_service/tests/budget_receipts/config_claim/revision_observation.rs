//! Accepted root observations wake original numeric holds, never grant effects.
use super::*;

pub(super) async fn observe(service: &mut RuntimeSessionService, turn: &str) {
    let work = service.prepare_budget_activity_read(turn).unwrap().unwrap();
    let read = tokio::task::spawn_blocking(move || work.execute())
        .await
        .unwrap();
    assert!(service.apply_budget_activity_read(*read));
}

pub(super) fn offers(
    service: &mut RuntimeSessionService,
) -> Vec<crate::runtime::RuntimeAgentProviderPersistenceWork> {
    service
        .drain_provider_settlement_transition()
        .side_effects
        .into_iter()
        .map(|effect| {
            let RuntimeSideEffect::SettleAgentProviderPersistence { work } = effect else {
                panic!("unexpected provider settlement effect");
            };
            *work
        })
        .collect()
}

/// Crosses parsed config entry, actual writer denial, accepted native activity
/// and the original descriptor queue. It deliberately does not claim durable
/// policy publication itself notifies this runtime or selects fair root work.
#[tokio::test]
async fn budget_config_revision_observation_coalesces_original_wake() {
    for theme in [false, true] {
        for mode in ["normal", "paused", "stopped", "rebound"] {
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
    service.permission_policy_mut().set_approval_bypass(true);
    let exercise = std::panic::AssertUnwindSafe(async {
        let mut layers = service.config_layers().to_vec();
        layers[0].scope = crate::config::ConfigScope::Primary;
        layers[0].path = Some(path.join("config.toml"));
        let text = layers[0].text.clone();
        service.replace_config_layers_async(layers).await.unwrap();
        std::fs::write(path.join("config.toml"), &text).unwrap();
        service.remove_claimed_agent_provider_task(&dispatch.turn.turn_id);
        let response = config_execution(&dispatch, theme).await;
        service
            .apply_agent_provider_execution_async_for_tests(
                &dispatch.turn,
                &dispatch.model_profile,
                response,
            )
            .await
            .unwrap();
        let mut initial = offers(&mut service);
        assert_eq!(initial.len(), 1);
        let original = initial.remove(0);
        policy(
            &store,
            &member,
            TokenLimit::Limited(0),
            TokenLimit::Limited(0),
        )
        .await;
        let RuntimeBudgetNativeClaimPreparation::Work(query) =
            service.prepare_budget_config_phase(&original)
        else {
            panic!("original writer");
        };
        let claim = tokio::task::spawn_blocking(move || query.execute())
            .await
            .unwrap();
        assert!(!service.finish_budget_config_phase(*claim).await.unwrap());
        let turn = &dispatch.turn.turn_id;
        assert!(service.budget_persistence_is_numerically_held(turn));
        service.defer_budget_persistence_reoffer_for_tests(turn);
        assert_eq!(service.reoffer_budget_persistence_work(), 0);
        policy(
            &store,
            &member,
            TokenLimit::Unlimited,
            TokenLimit::Limited(0),
        )
        .await;
        observe(&mut service, turn).await;
        assert!(
            offers(&mut service).is_empty(),
            "one exhausted dimension still holds"
        );
        policy(
            &store,
            &member,
            TokenLimit::Unlimited,
            TokenLimit::Unlimited,
        )
        .await;
        if mode != "normal" {
            // Keep the actual sufficient read across independent human
            // control. Departure must reject it; Pause/Stop may only
            // update descriptive activity, never restore old effects.
            let work = service.prepare_budget_activity_read(turn).unwrap().unwrap();
            let read = tokio::task::spawn_blocking(move || work.execute())
                .await
                .unwrap();
            let primary = service.session().layout_owner_client_id().unwrap().clone();
            if mode == "paused" {
                let target = service
                    .capture_agent_lifecycle_target(&primary, "%1")
                    .unwrap();
                service
                    .pause_agent_lifecycle_target(&primary, &target)
                    .unwrap();
            } else {
                service
                    .execute_agent_shell_command(&primary, "/stop")
                    .unwrap();
                if mode == "rebound" {
                    service
                        .execute_agent_shell_command(&primary, "/new")
                        .unwrap();
                }
            }
            let adopted = service.apply_budget_activity_read(*read);
            if mode == "rebound" {
                assert!(!adopted, "departed membership cannot release old work");
            }
            assert!(offers(&mut service).is_empty());
            assert!(matches!(
                service.prepare_budget_config_phase(&original),
                RuntimeBudgetNativeClaimPreparation::Refused
            ));
            assert_eq!(
                std::fs::read_to_string(path.join("config.toml")).unwrap(),
                text
            );
            if mode == "paused" {
                assert_eq!(service.agent_human_pause_status("%1"), Some("paused"));
                assert_eq!(service.agent_turn_executions()[turn], original.execution);
            } else {
                assert!(original.issuance.withdrawn());
                assert!(
                    service
                        .agent_provider_persistence_generation(turn)
                        .is_none()
                );
            }
            return;
        }
        observe(&mut service, turn).await;
        observe(&mut service, turn).await;
        assert_eq!(
            service.reoffer_budget_persistence_work(),
            0,
            "wake already queued"
        );
        let mut released = offers(&mut service);
        assert_eq!(
            released.len(),
            1,
            "sufficient observed revision must wake without backoff polling"
        );
        let released = released.remove(0);
        assert_eq!(released.generation, original.generation);
        assert_eq!(released.issuance, original.issuance);
        assert_eq!(released.execution, original.execution);
        assert!(released.issuance.unclaimed());
        assert_eq!(
            std::fs::read_to_string(path.join("config.toml")).unwrap(),
            text
        );
        // The wake is not a permit: a subsequent real crossing wins at
        // native writer entry, even after the descriptor became drainable.
        let RuntimeBudgetNativeClaimPreparation::Work(query) =
            service.prepare_budget_config_phase(&released)
        else {
            panic!("reoffered writer");
        };
        policy(
            &store,
            &member,
            TokenLimit::Limited(0),
            TokenLimit::Unlimited,
        )
        .await;
        let claim = tokio::task::spawn_blocking(move || query.execute())
            .await
            .unwrap();
        assert!(!claim.writer_claimed_for_tests());
        assert!(!service.finish_budget_config_phase(*claim).await.unwrap());
        assert!(released.issuance.unclaimed());
        assert_eq!(
            std::fs::read_to_string(path.join("config.toml")).unwrap(),
            text
        );
        service.defer_budget_persistence_reoffer_for_tests(turn);
        policy(
            &store,
            &member,
            TokenLimit::Unlimited,
            TokenLimit::Unlimited,
        )
        .await;
        observe(&mut service, turn).await;
        let mut recovery = offers(&mut service);
        assert_eq!(recovery.len(), 1);
        let recovery = recovery.remove(0);
        let RuntimeBudgetNativeClaimPreparation::Work(query) =
            service.prepare_budget_config_phase(&recovery)
        else {
            panic!("recovery writer");
        };
        let claim = tokio::task::spawn_blocking(move || query.execute())
            .await
            .unwrap();
        assert!(claim.writer_claimed_for_tests());
        assert!(service.finish_budget_config_phase(*claim).await.unwrap());
        let settled = &service.agent_turn_executions()[turn];
        assert_eq!(
            settled.action_results[0].status,
            mez_agent::ActionStatus::Succeeded
        );
        if theme {
            assert_eq!(
                settled.action_results[1].status,
                mez_agent::ActionStatus::Succeeded
            );
        } else {
            assert_eq!(
                settled.action_results[1].status,
                mez_agent::ActionStatus::Running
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
