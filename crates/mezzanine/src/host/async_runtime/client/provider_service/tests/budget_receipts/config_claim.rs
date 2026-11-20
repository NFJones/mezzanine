//! Parsed config actions -> exact owned effect -> accounting writer -> actual
//! persisted/live config. This is the staged service boundary, not supervised
//! async dispatch or automatic approval/release qualification.

use super::*;
use crate::runtime::RuntimeBudgetNativeClaimPreparation;
use futures_util::FutureExt;
use mez_agent::token_budget::TokenLimit;

mod approved;
mod entry;
mod failures;
mod lifecycle;
mod policy_notice;
mod query_failures;
mod revision_observation;
mod timing;
mod transport;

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
    parsed_config_execution(dispatch, actions).await
}

/// The connected mixed-family fixtures use the same real parser and request
/// assembly as the scalar service controls; no result status is pre-settled.
async fn parsed_config_execution(
    dispatch: &RuntimeAgentProviderDispatch,
    actions: serde_json::Value,
) -> mez_agent::AgentTurnExecution {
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
/// pass, human Pause, Stop, binding replacement, controller loss and live-ledger
/// expiry cannot adopt its grant. Check both scalar and frozen theme owners.
#[tokio::test]
async fn budget_config_claim_preserves_unissued_source_across_refusal() {
    for (gate, theme) in [
        "foreign",
        "pause",
        "stop",
        "rebind",
        "drop",
        "controller",
        "deadline",
    ]
    .into_iter()
    .flat_map(|gate| [false, true].map(|theme| (gate, theme)))
    {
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
            let original = config_execution(&dispatch, theme).await;
            let history = service.terminal_history_limit();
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
            assert!(
                claim.writer_claimed_for_tests(),
                "gate={gate}, theme={theme}"
            );
            let primary = service.session().layout_owner_client_id().unwrap().clone();
            match gate {
                "controller" | "deadline" => {
                    // Change the actual live lifecycle only after the writer
                    // has granted. Captured source/request identity stays exact;
                    // neither numeric admission nor matching IDs bypass this gate.
                    if gate == "controller" {
                        service
                            .detach_primary(&primary, mez_mux::layout::Size::new(80, 24).unwrap())
                            .unwrap();
                        assert!(service.session().layout_owner_client_id().is_none());
                    } else {
                        service
                            .agent_turn_ledger_mut()
                            .set_turn_deadline(
                                &dispatch.turn.turn_id,
                                crate::runtime::current_unix_millis() - 1,
                            )
                            .unwrap();
                    }
                    assert_eq!(
                        service
                            .apply_budget_config_effect_claim(&mut source, *claim)
                            .unwrap(),
                        None,
                        "gate={gate}, theme={theme}"
                    );
                    assert!(matches!(
                        service.prepare_budget_config_effect_claim(&source),
                        RuntimeBudgetNativeClaimPreparation::Refused
                    ));
                }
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
                    let RuntimeBudgetNativeClaimPreparation::Work(work) =
                        service.prepare_budget_config_effect_claim(&source)
                    else {
                        panic!("dropped result must release the original reservation");
                    };
                    let claim = tokio::task::spawn_blocking(move || work.execute())
                        .await
                        .unwrap();
                    assert!(claim.writer_claimed_for_tests());
                    drop(claim);
                }
            }
            assert_eq!(source.execution(), &original);
            assert_eq!(service.terminal_history_limit(), history);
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

/// Hold the original blocking reader before its writer transaction. Changes
/// after preparation must be seen at the actual writer boundary, and source
/// loss must withdraw authority even though the original reader still joins.
#[tokio::test]
async fn budget_config_claim_rechecks_crossing_and_source_loss_at_writer() {
    for gate in ["input", "output", "source-loss"] {
        let Prepared {
            mut service,
            dispatch,
            store,
            member,
            mut root,
        } = prepared_case(BudgetLimits::default()).await;
        service.set_config_root(root.0.as_ref().unwrap().clone());
        let path = root.0.as_ref().unwrap().join("config.toml");
        let result = std::panic::AssertUnwindSafe(async {
            let original = config_execution(&dispatch, false).await;
            let history = service.terminal_history_limit();
            let mut source = Some(RuntimeSessionService::begin_config_effect_execution(
                dispatch.turn.clone(),
                original.clone(),
            ));
            let RuntimeBudgetNativeClaimPreparation::Work(mut work) =
                service.prepare_budget_config_effect_claim(source.as_ref().unwrap())
            else {
                panic!("original query required");
            };
            let (entered, release) = work.gate_native_writer_for_tests();
            let worker = tokio::task::spawn_blocking(move || work.execute());
            // Always release and observe this original worker even if a
            // barrier/policy assertion fails. No live worker owns a deleted root.
            let exercise = std::panic::AssertUnwindSafe(async {
                tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
                    .await
                    .unwrap();
                if gate == "source-loss" {
                    drop(source.take());
                } else {
                    let (input, output) = if gate == "input" {
                        (TokenLimit::Limited(0), TokenLimit::Unlimited)
                    } else {
                        (TokenLimit::Unlimited, TokenLimit::Limited(0))
                    };
                    policy(&store, &member, input, output).await;
                }
            })
            .catch_unwind()
            .await;
            let released = release.send(());
            let joined = worker.await;
            if let Err(panic) = exercise {
                std::panic::resume_unwind(panic);
            }
            released.unwrap();
            let claim = joined.unwrap();
            assert!(!claim.writer_claimed_for_tests(), "gate={gate}");
            // A same-text replacement cannot adopt the dead original offer.
            let mut source = source.unwrap_or_else(|| {
                RuntimeSessionService::begin_config_effect_execution(
                    dispatch.turn.clone(),
                    original.clone(),
                )
            });
            assert_eq!(
                service
                    .apply_budget_config_effect_claim(&mut source, *claim)
                    .unwrap(),
                None
            );
            assert_eq!(source.execution(), &original);
            assert_eq!(service.terminal_history_limit(), history);
            assert!(!path.exists());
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
                panic!("unissued source must remain preparable");
            };
            let claim = tokio::task::spawn_blocking(move || work.execute())
                .await
                .unwrap();
            assert!(claim.writer_claimed_for_tests());
            drop(claim);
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
