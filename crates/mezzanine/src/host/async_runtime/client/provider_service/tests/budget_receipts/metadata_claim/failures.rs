//! A real settled result survives fallible publication; uncertainty closes only
//! its original pass, retaining the first cause and independent publication error.

use super::*;

#[tokio::test]
async fn budget_metadata_claim_close_publication_failure_preserves_actual_close() {
    Box::pin(qualify_close_publication_failure()).await;
}

async fn qualify_close_publication_failure() {
    let Prepared {
        mut service,
        dispatch,
        store,
        mut root,
        ..
    } = prepared_case(BudgetLimits::default()).await;
    let exercise = std::panic::AssertUnwindSafe(async {
        service.permission_policy_mut().set_approval_bypass(true);
        let turn = &dispatch.turn;
        let mut children = Vec::new();
        for ordinal in 0..2 {
            let spawned = service
                .execute_spawn_action_for_turn(
                    turn,
                    &mez_agent::AgentAction {
                        id: format!("publication-child-{ordinal}"),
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
                            objective: Some(format!("Idle publication fixture {ordinal}")),
                            task_prompt: String::new(),
                        },
                    },
                )
                .unwrap();
            let data: serde_json::Value =
                serde_json::from_str(spawned.structured_content_json.as_deref().unwrap()).unwrap();
            children.push(data["spawn"]["agent"]["id"].as_str().unwrap().to_owned());
        }
        let original = parsed_execution(
            &dispatch,
            serde_json::json!([
                {"type":"close_agent", "agent_id":children[0]},
                {"type":"close_agent", "agent_id":children[1]}
            ]),
            None,
        )
        .await;
        service
            .agent_turn_executions_mut()
            .insert(turn.turn_id.clone(), original.clone());
        let mut source = RuntimeSessionService::begin_metadata_effect_execution(
            turn.clone(),
            original.clone(),
            RuntimeMetadataEffectFamily::CloseAgents,
        );
        source.fail_metadata_for_tests(false, true);
        let RuntimeBudgetNativeClaimPreparation::Work(query) =
            service.prepare_budget_metadata_effect_claim(&source)
        else {
            panic!("original close query")
        };
        let claim = tokio::task::spawn_blocking(move || query.execute())
            .await
            .unwrap();
        assert!(claim.writer_claimed_for_tests());
        let error = service
            .apply_budget_metadata_effect_claim(&mut source, *claim)
            .unwrap_err();
        assert!(
            error
                .message()
                .contains("injected metadata publication failure")
        );
        let (first, publication) = source.failures();
        assert_eq!(first.unwrap().message(), error.message());
        assert_eq!(publication.unwrap().message(), error.message());
        assert!(service.persistent_subagent(&children[0]).is_none());
        assert!(service.persistent_subagent(&children[1]).is_some());
        let actual = &source.execution().action_results[0];
        assert_eq!(actual.status, mez_agent::ActionStatus::Succeeded);
        let data: serde_json::Value =
            serde_json::from_str(actual.structured_content_json.as_deref().unwrap()).unwrap();
        assert_eq!(data["closed"], true);
        assert_eq!(
            source.execution().action_results[1],
            original.action_results[1]
        );
        assert_eq!(service.agent_turn_executions()[&turn.turn_id], original);
        assert!(matches!(
            service.prepare_budget_metadata_effect_claim(&source),
            RuntimeBudgetNativeClaimPreparation::Refused
        ));
        assert_eq!(
            service.execute_next_metadata_effect(&mut source).unwrap(),
            0
        );
        assert!(service.persistent_subagent(&children[1]).is_some());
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

#[tokio::test]
async fn budget_metadata_claim_retains_result_and_both_error_causes() {
    for mcp in [false, true] {
        for (after_result, publication) in [(true, false), (false, true), (true, true)] {
            let Prepared {
                mut service,
                dispatch,
                store,
                mut root,
                ..
            } = prepared_case(BudgetLimits::default()).await;
            let exercise = std::panic::AssertUnwindSafe(async {
                let original = execution(&dispatch, mcp).await;
                let turn = &dispatch.turn.turn_id;
                service
                    .agent_turn_executions_mut()
                    .insert(turn.clone(), original.clone());
                let mut source = RuntimeSessionService::begin_metadata_effect_execution(
                    dispatch.turn.clone(),
                    original.clone(),
                    family(mcp),
                );
                source.fail_metadata_for_tests(after_result, publication);
                let RuntimeBudgetNativeClaimPreparation::Work(query) =
                    service.prepare_budget_metadata_effect_claim(&source)
                else {
                    panic!("original query")
                };
                let claim = tokio::task::spawn_blocking(move || query.execute())
                    .await
                    .unwrap();
                assert!(claim.writer_claimed_for_tests());
                let error = service
                    .apply_budget_metadata_effect_claim(&mut source, *claim)
                    .unwrap_err();
                assert!(error.message().contains(if after_result {
                    "post-result"
                } else {
                    "publication"
                }));
                let (first, secondary) = source.failures();
                assert_eq!(first.unwrap().kind(), error.kind());
                assert_eq!(first.unwrap().message(), error.message());
                assert_eq!(secondary.is_some(), publication);
                if let Some(secondary) = secondary {
                    assert!(secondary.message().contains("publication"));
                }
                assert_eq!(
                    source.execution().action_results[0].status,
                    if mcp {
                        mez_agent::ActionStatus::Failed
                    } else {
                        mez_agent::ActionStatus::Succeeded
                    }
                );
                assert_eq!(
                    source.execution().action_results[1],
                    original.action_results[1]
                );
                assert_eq!(source.execution().request, original.request);
                assert_eq!(source.execution().response, original.response);
                assert_eq!(
                    service.agent_turn_executions()[turn],
                    if publication {
                        original.clone()
                    } else {
                        source.execution().clone()
                    }
                );
                let settled = source.execution().clone();
                assert_eq!(
                    service.execute_next_metadata_effect(&mut source).unwrap(),
                    0
                );
                assert!(matches!(
                    service.prepare_budget_metadata_effect_claim(&source),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
                assert_eq!(source.execution(), &settled);
                assert_eq!(source.failures().0.unwrap().message(), error.message());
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
}

#[tokio::test]
async fn budget_metadata_claim_initial_failure_and_executor_error_never_reopen() {
    for initially_failed in [false, true] {
        let Prepared {
            mut service,
            dispatch,
            store,
            mut root,
            ..
        } = prepared_case(BudgetLimits::default()).await;
        let exercise = std::panic::AssertUnwindSafe(async {
            let mut original = execution(&dispatch, false).await;
            if initially_failed {
                original.terminal_state = AgentTurnState::Failed;
            } else {
                // Preserve the real parsed mapping, then exercise the actual
                // executor's argument refusal rather than a fabricated result.
                let mez_agent::AgentActionPayload::ListAgents { scope, .. } =
                    &mut original.response.action_batch.as_mut().unwrap().actions[0].payload
                else {
                    unreachable!()
                };
                *scope = Some("invalid-fixture-scope".into());
            }
            let turn = &dispatch.turn.turn_id;
            service
                .agent_turn_executions_mut()
                .insert(turn.clone(), original.clone());
            let mut source = RuntimeSessionService::begin_metadata_effect_execution(
                dispatch.turn.clone(),
                original.clone(),
                family(false),
            );
            if initially_failed {
                assert!(matches!(
                    service.prepare_budget_metadata_effect_claim(&source),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
                assert_eq!(
                    service.execute_next_metadata_effect(&mut source).unwrap(),
                    0
                );
                assert!(source.failures().0.is_none());
                assert!(source.failures().1.is_none());
            } else {
                let RuntimeBudgetNativeClaimPreparation::Work(query) =
                    service.prepare_budget_metadata_effect_claim(&source)
                else {
                    panic!("original query")
                };
                let claim = tokio::task::spawn_blocking(move || query.execute())
                    .await
                    .unwrap();
                let error = service
                    .apply_budget_metadata_effect_claim(&mut source, *claim)
                    .unwrap_err();
                assert_eq!(error.kind(), crate::error::MezErrorKind::InvalidArgs);
                assert_eq!(source.failures().0.unwrap().kind(), error.kind());
                assert_eq!(source.failures().0.unwrap().message(), error.message());
                assert!(matches!(
                    service.prepare_budget_metadata_effect_claim(&source),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
                assert_eq!(
                    service.execute_next_metadata_effect(&mut source).unwrap(),
                    0
                );
            }
            assert_eq!(source.execution(), &original);
            assert_eq!(service.agent_turn_executions()[turn], original);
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
