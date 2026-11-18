//! Parsed config actions -> exact owned effect -> accounting writer -> actual
//! persisted/live config. This is the staged service boundary, not supervised
//! async dispatch or automatic approval/release qualification.

use super::*;
use crate::runtime::RuntimeBudgetNativeClaimPreparation;
use futures_util::FutureExt;
use mez_agent::token_budget::TokenLimit;

/// Source text/IDs cannot substitute another turn or resolve an ambiguous
/// result/action mapping. Invalid input closes a direct pass, without I/O.
#[tokio::test]
async fn budget_config_claim_refuses_ambiguous_or_foreign_source() {
    let Prepared {
        mut service,
        dispatch,
        store,
        mut root,
        ..
    } = prepared_case(BudgetLimits::default()).await;
    service.set_config_root(root.0.as_ref().unwrap().clone());
    let result = std::panic::AssertUnwindSafe(async {
        for mode in [
            "turn",
            "agent",
            "action-alias",
            "result-alias",
            "substitution",
        ] {
            let mut execution = config_execution(&dispatch, false).await;
            match mode {
                "turn" => execution.action_results[0].turn_id.push_str("-foreign"),
                "agent" => execution.action_results[0].agent_id.push_str("-foreign"),
                "action-alias" => {
                    let actions = &mut execution.response.action_batch.as_mut().unwrap().actions;
                    actions.push(actions[0].clone());
                }
                "result-alias" => execution
                    .action_results
                    .push(execution.action_results[0].clone()),
                _ => {
                    execution.response.action_batch.as_mut().unwrap().actions[0].payload =
                        mez_agent::AgentActionPayload::Say {
                            text: "not config".into(),
                            content_type: "text/plain".into(),
                            status: mez_agent::SayStatus::Final,
                        }
                }
            }
            let original = execution.clone();
            let mut source = RuntimeSessionService::begin_config_effect_execution(
                dispatch.turn.clone(),
                execution,
            );
            assert!(matches!(
                service.prepare_budget_config_effect_claim(&source),
                RuntimeBudgetNativeClaimPreparation::Refused
            ));
            assert!(service.execute_next_config_effect(&mut source).is_err());
            assert_eq!(service.execute_next_config_effect(&mut source).unwrap(), 0);
            assert_eq!(source.execution(), &original);
            assert!(!root.0.as_ref().unwrap().join("config.toml").exists());
        }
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

async fn config_execution(
    dispatch: &RuntimeAgentProviderDispatch,
    theme: bool,
) -> mez_agent::AgentTurnExecution {
    let actions = if theme {
        serde_json::json!([
            {"type":"config_change","setting_path":"theme.aliases.primary","operation":"set","value":"#112233"},
            {"type":"config_change","setting_path":"theme.aliases.secondary","operation":"set","value":"#445566"}
        ])
    } else {
        serde_json::json!([
            {"type":"config_change","setting_path":"history.lines","operation":"set","value":"7"},
            {"type":"config_change","setting_path":"history.lines","operation":"set","value":"9"}
        ])
    };
    let provider =
        OpenAiCompatibleChatCompletionsProvider::without_auth(activity_service::NativeResponse(
            serde_json::json!({"rationale":"config claim","actions":actions}).to_string(),
        ))
        .unwrap()
        .with_provider_id("local-chat")
        .unwrap();
    let request = crate::integrations::agent::context::assemble_model_request(
        &dispatch.model_profile,
        provider.api_compatibility(),
        &dispatch.turn,
        dispatch.context.durable(),
    )
    .unwrap();
    let response = provider.send_request_async(&request).await.unwrap();
    let action_results = response
        .action_batch
        .as_ref()
        .unwrap()
        .actions
        .iter()
        .map(|a| mez_agent::ActionResult::running(&dispatch.turn, a, Vec::new(), None))
        .collect();
    mez_agent::AgentTurnExecution {
        request,
        latest_response_usage: response.usage,
        response,
        action_results,
        routing_token_usage_by_model: Default::default(),
        final_turn: false,
        terminal_state: AgentTurnState::Running,
    }
}

async fn policy(
    store: &TokenUsageStore,
    member: &BudgetMembership,
    input: TokenLimit,
    output: TokenLimit,
) {
    let store = store.clone();
    let operation = crate::storage::token_usage::budget::operations::BudgetPolicyOperation {
        id: crate::storage::token_usage::new_token_usage_event_id(),
        namespace: member.namespace.clone(),
        root: member.root.clone(),
        input: Some(mez_agent::token_budget::BudgetOverride::Explicit(input)),
        output: Some(mez_agent::token_budget::BudgetOverride::Explicit(output)),
    };
    tokio::task::spawn_blocking(move || store.commit_budget_policy(&operation))
        .await
        .unwrap()
        .unwrap();
}

/// Equality in either dimension refuses before config preparation. A genuine
/// pre-crossing writer claim settles once, but cannot authorize the next scalar.
#[tokio::test]
async fn budget_config_claim_orders_scalar_and_atomic_theme_effects() {
    for theme in [false, true] {
        let Prepared {
            mut service,
            dispatch,
            store,
            member,
            mut root,
        } = prepared_case(BudgetLimits::default()).await;
        let path = root.0.as_ref().unwrap().join("config.toml");
        service.set_config_root(root.0.as_ref().unwrap().clone());
        service.permission_policy_mut().set_approval_bypass(true);
        let result = std::panic::AssertUnwindSafe(async {
            // The offline provider is configured by the existing fixture layer.
            // Persist that same valid primary, rather than adding generated
            // defaults that reference an unavailable openai provider.
            let mut layers = service.config_layers().to_vec();
            layers[0].scope = crate::config::ConfigScope::Primary;
            layers[0].path = Some(path.clone());
            let primary_text = layers[0].text.clone();
            service.replace_config_layers_async(layers).await.unwrap();
            let original = config_execution(&dispatch, theme).await;
            let mut source = RuntimeSessionService::begin_config_effect_execution(
                dispatch.turn.clone(),
                original.clone(),
            );
            assert!(!path.exists());
            for (input, output) in [
                (TokenLimit::Limited(0), TokenLimit::Unlimited),
                (TokenLimit::Unlimited, TokenLimit::Limited(0)),
            ] {
                policy(&store, &member, input, output).await;
                let RuntimeBudgetNativeClaimPreparation::Work(work) =
                    service.prepare_budget_config_effect_claim(&source)
                else {
                    panic!("original claim required");
                };
                let claim = tokio::task::spawn_blocking(move || work.execute())
                    .await
                    .unwrap();
                assert_eq!(
                    service
                        .apply_budget_config_effect_claim(&mut source, *claim)
                        .unwrap(),
                    None
                );
                assert_eq!(source.execution(), &original);
                assert!(!path.exists());
            }
            // A selected primary must exist for the persistence control API.
            // Create only this generated fixture after the nonwriting checks.
            std::fs::write(&path, primary_text).unwrap();
            policy(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            let RuntimeBudgetNativeClaimPreparation::Work(work) =
                service.prepare_budget_config_effect_claim(&source)
            else {
                panic!("original claim required");
            };
            // A second preparation cannot replace the reserved original query.
            assert!(matches!(
                service.prepare_budget_config_effect_claim(&source),
                RuntimeBudgetNativeClaimPreparation::Refused
            ));
            let claim = tokio::task::spawn_blocking(move || work.execute())
                .await
                .unwrap();
            policy(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Limited(0),
            )
            .await;
            assert_eq!(
                service
                    .apply_budget_config_effect_claim(&mut source, *claim)
                    .unwrap(),
                Some(if theme { 2 } else { 1 })
            );
            assert_eq!(source.execution().request, original.request);
            assert_eq!(source.execution().response, original.response);
            assert_eq!(
                source.execution().action_results[0].status,
                mez_agent::ActionStatus::Succeeded,
                "theme={theme}: {:?}",
                source.execution().action_results[0]
            );
            let bytes = std::fs::read(&path).unwrap();
            if theme {
                assert!(
                    source
                        .execution()
                        .action_results
                        .iter()
                        .all(|r| r.status == mez_agent::ActionStatus::Succeeded)
                );
                let text = String::from_utf8(bytes.clone()).unwrap();
                assert!(text.contains("#112233") && text.contains("#445566"));
                for result in &source.execution().action_results {
                    let payload: serde_json::Value =
                        serde_json::from_str(result.structured_content_json.as_deref().unwrap())
                            .unwrap();
                    assert_eq!(payload["persistent_batch"]["mutation_count"], 2);
                }
                assert!(matches!(
                    service.prepare_budget_config_effect_claim(&source),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
            } else {
                assert_eq!(service.terminal_history_limit(), 7);
                assert_eq!(
                    source.execution().action_results[1],
                    original.action_results[1]
                );
                let RuntimeBudgetNativeClaimPreparation::Work(work) =
                    service.prepare_budget_config_effect_claim(&source)
                else {
                    panic!("next claim required");
                };
                let claim = tokio::task::spawn_blocking(move || work.execute())
                    .await
                    .unwrap();
                assert_eq!(
                    service
                        .apply_budget_config_effect_claim(&mut source, *claim)
                        .unwrap(),
                    None
                );
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
                policy(
                    &store,
                    &member,
                    TokenLimit::Unlimited,
                    TokenLimit::Unlimited,
                )
                .await;
                let RuntimeBudgetNativeClaimPreparation::Work(work) =
                    service.prepare_budget_config_effect_claim(&source)
                else {
                    panic!("next claim required");
                };
                let claim = tokio::task::spawn_blocking(move || work.execute())
                    .await
                    .unwrap();
                assert_eq!(
                    service
                        .apply_budget_config_effect_claim(&mut source, *claim)
                        .unwrap(),
                    Some(1)
                );
                assert_eq!(service.terminal_history_limit(), 9);
            }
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
}

/// Original query and result drops are nonwriting; a reconstructed same-text
/// pass, human Pause, Stop, and binding replacement cannot adopt its grant.
#[tokio::test]
async fn budget_config_claim_preserves_unissued_source_across_refusal() {
    for gate in ["foreign", "pause", "stop", "rebind", "drop"] {
        let Prepared {
            mut service,
            dispatch,
            store,
            mut root,
            ..
        } = prepared_case(BudgetLimits::default()).await;
        let path = root.0.as_ref().unwrap().join("config.toml");
        service.set_config_root(root.0.as_ref().unwrap().clone());
        service.permission_policy_mut().set_approval_bypass(true);
        let result = std::panic::AssertUnwindSafe(async {
            let original = config_execution(&dispatch, false).await;
            let mut source = RuntimeSessionService::begin_config_effect_execution(
                dispatch.turn.clone(),
                original.clone(),
            );
            let RuntimeBudgetNativeClaimPreparation::Work(work) =
                service.prepare_budget_config_effect_claim(&source)
            else {
                panic!("original claim required");
            };
            drop(work);
            let RuntimeBudgetNativeClaimPreparation::Work(work) =
                service.prepare_budget_config_effect_claim(&source)
            else {
                panic!("dropped query must release reservation");
            };
            let claim = tokio::task::spawn_blocking(move || work.execute())
                .await
                .unwrap();
            let primary = service.session().layout_owner_client_id().unwrap().clone();
            match gate {
                "foreign" => {
                    let mut other = RuntimeSessionService::begin_config_effect_execution(
                        dispatch.turn.clone(),
                        original.clone(),
                    );
                    assert_eq!(
                        service
                            .apply_budget_config_effect_claim(&mut other, *claim)
                            .unwrap(),
                        None
                    );
                    assert_eq!(other.execution(), &original);
                }
                "pause" => {
                    let target = service
                        .capture_agent_lifecycle_target(&primary, "%1")
                        .unwrap();
                    service
                        .pause_agent_lifecycle_target(&primary, &target)
                        .unwrap();
                    assert_eq!(
                        service
                            .apply_budget_config_effect_claim(&mut source, *claim)
                            .unwrap(),
                        None
                    );
                }
                "stop" => {
                    service
                        .execute_agent_shell_command(&primary, "/stop")
                        .unwrap();
                    assert_eq!(
                        service
                            .apply_budget_config_effect_claim(&mut source, *claim)
                            .unwrap(),
                        None
                    );
                }
                "rebind" => {
                    service
                        .agent_shell_store_mut()
                        .finish_turn("%1", &dispatch.turn.turn_id)
                        .unwrap();
                    service
                        .agent_shell_store_mut()
                        .bind_conversation("%1", "replacement-config", 0)
                        .unwrap();
                    assert_eq!(
                        service
                            .apply_budget_config_effect_claim(&mut source, *claim)
                            .unwrap(),
                        None
                    );
                }
                _ => {
                    drop(claim);
                }
            }
            assert_eq!(source.execution(), &original);
            assert!(!path.exists());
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
}
