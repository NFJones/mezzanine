//! Returned errors must retain original config authority and real settled prefix.
use super::*;

/// The genuine writer grant cannot bypass canonical settlement ownership.
#[tokio::test]
async fn budget_config_transport_canonical_divergence_never_executes() {
    for after_writer in [false, true] {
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
        service.use_provider_settlement_effect_adapter();
        let exercise = std::panic::AssertUnwindSafe(async {
            let mut layers = service.config_layers().to_vec();
            layers[0].scope = crate::config::ConfigScope::Primary;
            layers[0].path = Some(path.join("config.toml"));
            let text = layers[0].text.clone();
            service.replace_config_layers_async(layers).await.unwrap();
            std::fs::write(path.join("config.toml"), &text).unwrap();
            let response = config_execution(&dispatch, false).await;
            service
                .apply_agent_provider_execution_async_for_tests(
                    &dispatch.turn,
                    &dispatch.model_profile,
                    response,
                )
                .await
                .unwrap();
            let descriptor = next(&mut service);
            let claim = if after_writer {
                let RuntimeBudgetNativeClaimPreparation::Work(work) =
                    service.prepare_budget_persistence_claim(&descriptor)
                else {
                    panic!("original claim unavailable")
                };
                Some(
                    tokio::task::spawn_blocking(move || work.execute())
                        .await
                        .unwrap(),
                )
            } else {
                None
            };
            service
                .agent_turn_executions_mut()
                .get_mut(&dispatch.turn.turn_id)
                .unwrap()
                .response
                .raw_text
                .push_str("canonical divergence");
            let canonical = service.agent_turn_executions()[&dispatch.turn.turn_id].clone();
            if let Some(claim) = claim {
                assert!(service.finish_budget_config_phase(*claim).await.is_err());
            } else {
                assert!(matches!(
                    service.prepare_budget_persistence_claim(&descriptor),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
            }
            assert!(
                service.agent_turn_executions().get(&dispatch.turn.turn_id) == Some(&canonical)
            );
            assert_eq!(
                std::fs::read_to_string(path.join("config.toml")).unwrap(),
                text
            );
            assert!(
                service
                    .drain_config_persistence_transition()
                    .side_effects
                    .is_empty()
            );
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
async fn budget_config_transport_errors_preserve_original_source_and_cause() {
    for stage in [
        "after_result",
        "suffix",
        "persistence",
        "requeue",
        "capacity",
        "issue_parse",
    ] {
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
        if stage != "issue_parse" {
            service.use_provider_settlement_effect_adapter();
        }
        let exercise = std::panic::AssertUnwindSafe(async {
            let mut layers = service.config_layers().to_vec();
            layers[0].scope = crate::config::ConfigScope::Primary;
            layers[0].path = Some(path.join("config.toml"));
            let text = layers[0].text.clone();
            service.replace_config_layers_async(layers).await.unwrap();
            std::fs::write(path.join("config.toml"), text).unwrap();
            let mut response = config_execution(&dispatch, false).await;
            let mut predecessor = None;
            if stage == "capacity" {
                // Model an earlier physically completed but unadopted phase.
                // Its genuine issuance survives generation retirement and fills
                // the real count limit; never evict it for the config suffix.
                let action = mez_agent::AgentAction {
                    id: "issued-predecessor".into(),
                    payload: mez_agent::AgentActionPayload::IssueAdd {
                        kind: "task".into(),
                        state: None,
                        priority: None,
                        title: "Generated capacity predecessor".into(),
                        body: None,
                        notes: None,
                        depends_on: Vec::new(),
                    },
                };
                let mut earlier = response.clone();
                earlier.response.action_batch.as_mut().unwrap().actions = vec![action.clone()];
                earlier.action_results = vec![mez_agent::ActionResult::running(
                    &dispatch.turn,
                    &action,
                    Vec::new(),
                    None,
                )];
                service
                    .apply_agent_provider_execution_async_for_tests(
                        &dispatch.turn,
                        &dispatch.model_profile,
                        earlier,
                    )
                    .await
                    .unwrap();
                let descriptor = next(&mut service);
                let RuntimeBudgetNativeClaimPreparation::Work(query) =
                    service.prepare_budget_persistence_claim(&descriptor)
                else {
                    panic!("original predecessor query unavailable");
                };
                let claim = tokio::task::spawn_blocking(move || query.execute())
                    .await
                    .unwrap();
                let work = service.finish_budget_persistence_claim(*claim).unwrap();
                let outcome = tokio::task::spawn_blocking(move || {
                    crate::runtime::execute_agent_provider_persistence_work(*work)
                })
                .await
                .unwrap()
                .unwrap();
                assert_eq!(outcome.issue_results.len(), 1);
                assert_eq!(
                    outcome.issue_results[0].1.status,
                    mez_agent::ActionStatus::Succeeded
                );
                predecessor = Some(outcome);
                service.clear_agent_provider_persistence_pending(&dispatch.turn.turn_id);
                service.set_persistence_custody_limit_for_tests(1);
            }
            if matches!(stage, "persistence" | "capacity") {
                let issue = mez_agent::AgentAction {
                    id: "original-issue".into(),
                    payload: mez_agent::AgentActionPayload::IssueAdd {
                        kind: "task".into(),
                        state: None,
                        priority: None,
                        title: "never issued".into(),
                        body: None,
                        notes: None,
                        depends_on: Vec::new(),
                    },
                };
                response
                    .action_results
                    .push(mez_agent::ActionResult::running(
                        &dispatch.turn,
                        &issue,
                        Vec::new(),
                        None,
                    ));
                response
                    .response
                    .action_batch
                    .as_mut()
                    .unwrap()
                    .actions
                    .push(issue);
            }
            if stage == "issue_parse" {
                // The existing inline suffix really commits one issue before
                // a later invalid kind returns Err. No failure injection.
                for (id, kind) in [
                    ("committed-issue", "task"),
                    ("invalid-issue", "invalid-kind"),
                ] {
                    let action = mez_agent::AgentAction {
                        id: id.into(),
                        payload: mez_agent::AgentActionPayload::IssueAdd {
                            kind: kind.into(),
                            state: None,
                            priority: None,
                            title: "Generated suffix evidence".into(),
                            body: None,
                            notes: None,
                            depends_on: Vec::new(),
                        },
                    };
                    response
                        .action_results
                        .push(mez_agent::ActionResult::running(
                            &dispatch.turn,
                            &action,
                            Vec::new(),
                            None,
                        ));
                    response
                        .response
                        .action_batch
                        .as_mut()
                        .unwrap()
                        .actions
                        .push(action);
                }
            }
            let request = response.request.clone();
            let raw = response.response.raw_text.clone();
            service
                .apply_agent_provider_execution_async_for_tests(
                    &dispatch.turn,
                    &dispatch.model_profile,
                    response,
                )
                .await
                .unwrap();
            if !matches!(stage, "capacity" | "issue_parse") {
                service.inject_config_phase_fault_for_tests(&dispatch.turn.turn_id, stage);
            }
            let expected_cause = if stage == "capacity" {
                "custody full"
            } else if stage == "issue_parse" {
                "issue kind must be defect or task"
            } else {
                stage
            };
            let steps = if matches!(stage, "after_result" | "requeue") {
                1
            } else {
                2
            };
            let mut last = None;
            for index in 0..steps {
                let descriptor = next(&mut service);
                let RuntimeBudgetNativeClaimPreparation::Work(work) =
                    service.prepare_budget_persistence_claim(&descriptor)
                else {
                    panic!("original claim unavailable")
                };
                let claim = tokio::task::spawn_blocking(move || work.execute())
                    .await
                    .unwrap();
                let result = service.finish_budget_config_phase(*claim).await;
                if index + 1 == steps {
                    let error = result.unwrap_err();
                    assert!(
                        error.message().contains(expected_cause),
                        "{stage}: {error:?}"
                    );
                    last = Some(descriptor);
                } else {
                    assert!(result.unwrap());
                }
            }
            let (source, observations, cause) = service
                .config_phase_refusal_for_tests(&dispatch.turn.turn_id)
                .expect("exact config refusal/source must survive");
            assert_eq!(source.request, request);
            assert_eq!(source.response.raw_text, raw);
            assert!(cause.contains(expected_cause));
            assert_eq!(
                source
                    .action_results
                    .iter()
                    .filter(|r| r.status == mez_agent::ActionStatus::Succeeded)
                    .count(),
                steps + usize::from(stage == "issue_parse")
            );
            assert_eq!(
                observations
                    .iter()
                    .filter(|r| r.status == mez_agent::ActionStatus::Succeeded)
                    .count(),
                steps + usize::from(stage == "issue_parse")
            );
            if stage == "issue_parse" {
                assert_eq!(
                    source.action_results[2].status,
                    mez_agent::ActionStatus::Succeeded
                );
                assert_eq!(
                    source.action_results[3].status,
                    mez_agent::ActionStatus::Running
                );
                let database = crate::storage::issues::default_issue_database_path(&path);
                let db = rusqlite::Connection::open(database).unwrap();
                let count: i64 = db
                    .query_row("SELECT COUNT(*) FROM issues", [], |row| row.get(0))
                    .unwrap();
                assert_eq!(
                    count, 1,
                    "real suffix mutation must be retained, never replayed"
                );
            }
            assert!(
                service.agent_turn_executions().get(&dispatch.turn.turn_id) == Some(&source),
                "canonical execution must preserve the actual {stage} prefix"
            );
            assert!(matches!(
                service.prepare_budget_persistence_claim(&last.unwrap()),
                RuntimeBudgetNativeClaimPreparation::Refused
            ));
            assert!(
                !service
                    .drain_provider_settlement_transition()
                    .side_effects
                    .iter()
                    .any(|e| matches!(e, RuntimeSideEffect::SettleAgentProviderPersistence { .. }))
            );
            assert_eq!(
                service
                    .resume_retained_config_continuations()
                    .await
                    .unwrap(),
                0
            );
            if let Some(outcome) = predecessor {
                assert!(
                    !service
                        .apply_agent_provider_persistence_settled_transition(outcome.clone())
                        .await
                        .unwrap()
                        .applied
                );
                assert!(service.retained_persistence_outcome_matches_for_tests(&outcome));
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
