//! Human control supersedes unissued config candidates, never a real prefix.
use super::*;

/// Parsed responses and genuine accounting-writer results exercise the service
/// lifecycle boundary. This is not autonomous timer-driver or UI coverage.
#[tokio::test]
async fn budget_config_lifecycle_supersedes_only_quiescent_original() {
    for (theme, prefix) in [(false, false), (false, true), (true, false)] {
        for after_writer in [false, true] {
            for stop in [false, true] {
                Box::pin(qualify(theme, prefix, after_writer, stop)).await;
            }
        }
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

async fn qualify(theme: bool, prefix: bool, after_writer: bool, stop: bool) {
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
    let result = std::panic::AssertUnwindSafe(async {
        let mut layers = service.config_layers().to_vec();
        layers[0].scope = crate::config::ConfigScope::Primary;
        layers[0].path = Some(path.join("config.toml"));
        let text = layers[0].text.clone();
        service.replace_config_layers_async(layers).await.unwrap();
        // The direct application port omits enclosing Completed claim removal.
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
        let first = next(&mut service);
        let original = if prefix {
            std::fs::write(path.join("config.toml"), &text).unwrap();
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_config_phase(&first)
            else {
                panic!("first writer")
            };
            let claim = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(service.finish_budget_config_phase(*claim).await.unwrap());
            next(&mut service)
        } else {
            first
        };
        let bytes = std::fs::read(path.join("config.toml")).ok();
        let deadline = service
            .agent_turn_ledger()
            .turn(&dispatch.turn.turn_id)
            .unwrap()
            .deadline_at_unix_millis;
        let mut held_bracket = None;
        if !after_writer {
            policy(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Limited(0),
            )
            .await;
        }
        let RuntimeBudgetNativeClaimPreparation::Work(query) =
            service.prepare_budget_config_phase(&original)
        else {
            panic!("original writer")
        };
        let claim = tokio::task::spawn_blocking(move || query.execute())
            .await
            .unwrap();
        if !after_writer {
            let before = crate::runtime::current_unix_millis();
            assert!(!service.finish_budget_config_phase(*claim).await.unwrap());
            held_bracket = Some((before, crate::runtime::current_unix_millis()));
            assert!(service.budget_persistence_is_numerically_held(&dispatch.turn.turn_id));
            tokio::time::sleep(Duration::from_millis(25)).await;
        } else {
            // Keep the actual sealed result alive while Pause is accepted.
            assert!(claim.writer_claimed_for_tests());
            let primary = service.session().layout_owner_client_id().unwrap().clone();
            let target = service
                .capture_agent_lifecycle_target(&primary, "%1")
                .unwrap();
            let generation = service
                .pause_agent_lifecycle_target(&primary, &target)
                .unwrap();
            assert_eq!(service.agent_human_pause_status("%1"), Some("pausing"));
            assert!(
                service
                    .resume_agent_lifecycle_target(&primary, &target, generation)
                    .is_err()
            );
            assert!(!service.finish_budget_config_phase(*claim).await.unwrap());
        }
        let primary = service.session().layout_owner_client_id().unwrap().clone();
        let target = service
            .capture_agent_lifecycle_target(&primary, "%1")
            .unwrap();
        // Idempotent when the exact owner was already paused above.
        let generation = service
            .pause_agent_lifecycle_target(&primary, &target)
            .unwrap();
        assert_eq!(service.agent_human_pause_status("%1"), Some("paused"));
        assert!(original.issuance.unclaimed());
        assert_eq!(std::fs::read(path.join("config.toml")).ok(), bytes);
        if held_bracket.is_some() {
            // Pause may block the ledger. A refused preparation must not erase
            // the shared parked interval or manufacture another query/credit.
            assert!(matches!(
                service.prepare_budget_config_phase(&original),
                RuntimeBudgetNativeClaimPreparation::Refused
            ));
            service
                .resume_agent_turn_deadline(
                    &dispatch.turn.turn_id,
                    crate::runtime::current_unix_millis(),
                )
                .unwrap();
            assert_eq!(
                service
                    .agent_turn_ledger()
                    .turn(&dispatch.turn.turn_id)
                    .unwrap()
                    .deadline_at_unix_millis,
                deadline
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if stop {
            service
                .execute_agent_shell_command(&primary, "/stop")
                .unwrap();
            assert!(!service.agent_turn_is_running(&dispatch.turn.turn_id));
        } else {
            assert!(
                service
                    .resume_agent_lifecycle_target(&primary, &target, generation)
                    .unwrap()
            );
            let execution = &service.agent_turn_executions()[&dispatch.turn.turn_id];
            assert_eq!(execution.request, original.execution.request);
            assert_eq!(execution.response, original.execution.response);
            for (index, action) in execution.action_results.iter().enumerate() {
                assert_eq!(
                    action.action_id,
                    original.execution.action_results[index].action_id
                );
                assert_eq!(
                    action.status,
                    if prefix && index == 0 {
                        mez_agent::ActionStatus::Succeeded
                    } else {
                        mez_agent::ActionStatus::Cancelled
                    }
                );
            }
            let context = &service.agent_turn_contexts()[&dispatch.turn.turn_id];
            let labels: Vec<_> = context
                .chronology()
                .iter()
                .filter(|event| event.block().source == mez_agent::ContextSourceKind::ActionResult)
                .map(|event| event.block().label.clone())
                .collect();
            let expected: Vec<_> = execution
                .action_results
                .iter()
                .map(|action| format!("action result {}", action.action_id))
                .collect();
            assert_eq!(
                labels, expected,
                "real prefix must precede cancellations exactly once"
            );
            if let Some((held_before, held_after)) = held_bracket {
                let turn = &dispatch.turn.turn_id;
                // Explicit Resume supersedes this unissued config source but
                // does not grant scheduler admission under exhausted policy.
                assert_eq!(
                    service
                        .agent_turn_ledger()
                        .turn(turn)
                        .unwrap()
                        .deadline_at_unix_millis,
                    deadline
                );
                policy(
                    &store,
                    &member,
                    TokenLimit::Unlimited,
                    TokenLimit::Limited(0),
                )
                .await;
                let read = service.prepare_budget_activity_read(turn).unwrap().unwrap();
                let read = tokio::task::spawn_blocking(move || read.execute())
                    .await
                    .unwrap();
                assert!(service.apply_budget_activity_read(*read));
                service.start_ready_agent_turns().unwrap();
                service
                    .resume_agent_turn_deadline(turn, crate::runtime::current_unix_millis())
                    .unwrap();
                assert_eq!(
                    service
                        .agent_turn_ledger()
                        .turn(turn)
                        .unwrap()
                        .deadline_at_unix_millis,
                    deadline,
                    "lifting only one exhausted dimension must preserve the hold"
                );
                policy(
                    &store,
                    &member,
                    TokenLimit::Unlimited,
                    TokenLimit::Unlimited,
                )
                .await;
                let read = service.prepare_budget_activity_read(turn).unwrap().unwrap();
                let read = tokio::task::spawn_blocking(move || read.execute())
                    .await
                    .unwrap();
                assert!(service.apply_budget_activity_read(*read));
                let release_before = crate::runtime::current_unix_millis();
                service
                    .resume_agent_turn_deadline(turn, release_before)
                    .unwrap();
                assert_eq!(
                    service
                        .agent_turn_ledger()
                        .turn(turn)
                        .unwrap()
                        .deadline_at_unix_millis,
                    deadline,
                    "policy repair alone is not fair scheduler reacquisition"
                );
                service.start_ready_agent_turns().unwrap();
                let release_after = crate::runtime::current_unix_millis();
                let restored = service
                    .agent_turn_ledger()
                    .turn(turn)
                    .unwrap()
                    .deadline_at_unix_millis;
                assert!(restored >= deadline + release_before.saturating_sub(held_after));
                assert!(
                    restored <= deadline + release_after.saturating_sub(held_before),
                    "overlapping human and budget waits are not additive allowances"
                );
                service
                    .resume_agent_turn_deadline(turn, release_after + 1000)
                    .unwrap();
                assert_eq!(
                    service
                        .agent_turn_ledger()
                        .turn(turn)
                        .unwrap()
                        .deadline_at_unix_millis,
                    restored,
                    "fair release consumes the earliest parked interval exactly once"
                );
            }
        }
        assert!(
            service
                .agent_provider_persistence_generation(&dispatch.turn.turn_id)
                .is_none()
        );
        assert!(original.issuance.withdrawn());
        policy(
            &store,
            &member,
            TokenLimit::Unlimited,
            TokenLimit::Unlimited,
        )
        .await;
        assert!(matches!(
            service.prepare_budget_config_phase(&original),
            RuntimeBudgetNativeClaimPreparation::Refused
        ));
        assert_eq!(service.reoffer_budget_persistence_work(), 0);
        assert_eq!(std::fs::read(path.join("config.toml")).ok(), bytes);
    })
    .catch_unwind()
    .await;
    service.terminate_all_pane_processes().unwrap();
    drop((service, dispatch, store));
    root.cleanup();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
