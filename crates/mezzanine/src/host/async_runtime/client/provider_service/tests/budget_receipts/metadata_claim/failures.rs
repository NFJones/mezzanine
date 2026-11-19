//! A real settled result survives fallible publication; uncertainty closes only
//! its original pass, retaining the first cause and independent publication error.

use super::*;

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
