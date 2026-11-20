//! Parsed original metadata pass -> native accounting writer -> actual safe
//! registry/presence result. This qualifies the direct service port, not actor
//! response transport, automatic suspension/release or production activation.

use super::*;
use crate::runtime::RuntimeBudgetNativeClaimPreparation;
use crate::runtime::RuntimeMetadataEffectFamily;
use futures_util::FutureExt;
use mez_agent::token_budget::{BudgetOverride, TokenLimit};

mod failures;
mod inline_messages;
mod spawn;
mod stored_messages;
mod transport;

async fn execution(
    dispatch: &RuntimeAgentProviderDispatch,
    mcp: bool,
) -> mez_agent::AgentTurnExecution {
    let actions = if mcp {
        // A returned failed first result must preserve original family
        // eligibility without rewriting the aggregate execution to Running.
        serde_json::json!([
            {"type":"mcp_server_get","server":"metadata-fixture-absent"},
            {"type":"mcp_server_search","query":"metadata fixture","limit":5}
        ])
    } else {
        serde_json::json!([
            {"type":"list_agents","agent_type":"all","scope":"project"},
            {"type":"list_agents","agent_type":"primary","scope":"project"}
        ])
    };
    parsed_execution(dispatch, actions, None).await
}

async fn parsed_execution(
    dispatch: &RuntimeAgentProviderDispatch,
    actions: serde_json::Value,
    allowed_actions: Option<mez_agent::AllowedActionSet>,
) -> mez_agent::AgentTurnExecution {
    let provider =
        OpenAiCompatibleChatCompletionsProvider::without_auth(activity_service::NativeResponse(
            serde_json::json!({"rationale":"metadata claim fixture","actions":actions}).to_string(),
        ))
        .unwrap()
        .with_provider_id("local-chat")
        .unwrap();
    let mut request = crate::integrations::agent::context::assemble_model_request(
        &dispatch.model_profile,
        provider.api_compatibility(),
        &dispatch.turn,
        dispatch.context.durable(),
    )
    .unwrap();
    if let Some(allowed_actions) = allowed_actions {
        request.allowed_actions = allowed_actions;
    }
    let response = provider.send_request_async(&request).await.unwrap();
    let action_results = response
        .action_batch
        .as_ref()
        .unwrap()
        .actions
        .iter()
        .map(|action| mez_agent::ActionResult::running(&dispatch.turn, action, Vec::new(), None))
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

fn family(mcp: bool) -> RuntimeMetadataEffectFamily {
    if mcp {
        RuntimeMetadataEffectFamily::McpDiscovery
    } else {
        RuntimeMetadataEffectFamily::AgentDiscovery
    }
}

async fn policy(
    store: &TokenUsageStore,
    member: &BudgetMembership,
    input: TokenLimit,
    output: TokenLimit,
) {
    let operation = crate::storage::token_usage::budget::operations::BudgetPolicyOperation {
        id: crate::storage::token_usage::new_token_usage_event_id(),
        namespace: member.namespace.clone(),
        root: member.root.clone(),
        input: Some(BudgetOverride::Explicit(input)),
        output: Some(BudgetOverride::Explicit(output)),
    };
    let store = store.clone();
    tokio::task::spawn_blocking(move || store.commit_budget_policy(&operation))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn budget_metadata_claim_rechecks_each_original_effect() {
    for mcp in [false, true] {
        let Prepared {
            mut service,
            dispatch,
            store,
            member,
            mut root,
        } = prepared_case(BudgetLimits::default()).await;
        let exercise = std::panic::AssertUnwindSafe(async {
            let execution = execution(&dispatch, mcp).await;
            let original = execution.clone();
            let turn = &dispatch.turn.turn_id;
            service
                .agent_turn_executions_mut()
                .insert(turn.clone(), execution.clone());
            let mut source = RuntimeSessionService::begin_metadata_effect_execution(
                dispatch.turn.clone(),
                execution,
                family(mcp),
            );
            assert!(service.execute_next_metadata_effect(&mut source).is_err());
            assert_eq!(
                source.execution(),
                &original,
                "missing permission cannot consume the pass"
            );
            policy(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Unlimited,
            )
            .await;
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_metadata_effect_claim(&source)
            else {
                panic!("original query")
            };
            assert!(matches!(
                service.prepare_budget_metadata_effect_claim(&source),
                RuntimeBudgetNativeClaimPreparation::Refused
            ));
            let denied = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(!denied.writer_claimed_for_tests());
            assert_eq!(
                service
                    .apply_budget_metadata_effect_claim(&mut source, *denied)
                    .unwrap(),
                None
            );
            assert_eq!(source.execution(), &original);
            policy(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_metadata_effect_claim(&source)
            else {
                panic!("original retry")
            };
            let granted = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(granted.writer_claimed_for_tests());
            // The writer grant predates this independent output crossing.
            policy(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Limited(0),
            )
            .await;
            assert_eq!(
                service
                    .apply_budget_metadata_effect_claim(&mut source, *granted)
                    .unwrap(),
                Some(1)
            );
            let first = source.execution().action_results[0].clone();
            assert_eq!(
                first.status,
                if mcp {
                    mez_agent::ActionStatus::Failed
                } else {
                    mez_agent::ActionStatus::Succeeded
                }
            );
            assert_eq!(
                source.execution().action_results[1].status,
                mez_agent::ActionStatus::Running
            );
            assert_eq!(service.agent_turn_executions()[turn], *source.execution());
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_metadata_effect_claim(&source)
            else {
                panic!("next original action")
            };
            let denied = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert_eq!(
                service
                    .apply_budget_metadata_effect_claim(&mut source, *denied)
                    .unwrap(),
                None
            );
            assert_eq!(source.execution().action_results[0], first);
            assert_eq!(
                source.execution().action_results[1].status,
                mez_agent::ActionStatus::Running
            );
            policy(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_metadata_effect_claim(&source)
            else {
                panic!("qualified sibling")
            };
            let granted = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert_eq!(
                service
                    .apply_budget_metadata_effect_claim(&mut source, *granted)
                    .unwrap(),
                Some(1)
            );
            assert_eq!(source.execution().action_results[0], first);
            assert_eq!(
                source.execution().action_results[1].status,
                mez_agent::ActionStatus::Succeeded
            );
            assert_eq!(
                source.execution().terminal_state,
                if mcp {
                    AgentTurnState::Failed
                } else {
                    AgentTurnState::Running
                }
            );
            assert!(matches!(
                service.prepare_budget_metadata_effect_claim(&source),
                RuntimeBudgetNativeClaimPreparation::Refused
            ));
            assert_eq!(
                service.execute_next_metadata_effect(&mut source).unwrap(),
                0
            );
            let settled = source.into_execution();
            assert_eq!(settled.request, original.request);
            assert_eq!(settled.response, original.response);
            assert_eq!(service.agent_turn_executions()[turn], settled);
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

#[tokio::test]
async fn budget_metadata_claim_refuses_rebuilt_and_superseded_sources() {
    for mcp in [false, true] {
        for mode in [
            "rebuilt",
            "drop-query",
            "pause",
            "stop",
            "rebind",
            "canonical",
            "controller",
            "deadline",
        ] {
            let Prepared {
                mut service,
                dispatch,
                store,
                mut root,
                ..
            } = prepared_case(BudgetLimits::default()).await;
            let exercise = std::panic::AssertUnwindSafe(async {
                let execution = execution(&dispatch, mcp).await;
                let original = execution.clone();
                let turn = &dispatch.turn.turn_id;
                service
                    .agent_turn_executions_mut()
                    .insert(turn.clone(), execution.clone());
                let mut source = RuntimeSessionService::begin_metadata_effect_execution(
                    dispatch.turn.clone(),
                    execution.clone(),
                    family(mcp),
                );
                let RuntimeBudgetNativeClaimPreparation::Work(query) =
                    service.prepare_budget_metadata_effect_claim(&source)
                else {
                    panic!("original query")
                };
                if mode == "drop-query" {
                    drop(query);
                    let RuntimeBudgetNativeClaimPreparation::Work(query) =
                        service.prepare_budget_metadata_effect_claim(&source)
                    else {
                        panic!("dropped reservation releases only original")
                    };
                    let claim = tokio::task::spawn_blocking(move || query.execute())
                        .await
                        .unwrap();
                    assert_eq!(
                        service
                            .apply_budget_metadata_effect_claim(&mut source, *claim)
                            .unwrap(),
                        Some(1)
                    );
                    return;
                }
                let claim = tokio::task::spawn_blocking(move || query.execute())
                    .await
                    .unwrap();
                assert!(claim.writer_claimed_for_tests());
                if mode == "rebuilt" {
                    let mut rebuilt = RuntimeSessionService::begin_metadata_effect_execution(
                        dispatch.turn.clone(),
                        execution,
                        family(mcp),
                    );
                    assert_eq!(
                        service
                            .apply_budget_metadata_effect_claim(&mut rebuilt, *claim)
                            .unwrap(),
                        None
                    );
                    assert_eq!(rebuilt.execution(), &original);
                    assert_eq!(source.execution(), &original);
                    let RuntimeBudgetNativeClaimPreparation::Work(query) =
                        service.prepare_budget_metadata_effect_claim(&source)
                    else {
                        panic!("original custody survives refused substitution")
                    };
                    let claim = tokio::task::spawn_blocking(move || query.execute())
                        .await
                        .unwrap();
                    assert_eq!(
                        service
                            .apply_budget_metadata_effect_claim(&mut source, *claim)
                            .unwrap(),
                        Some(1)
                    );
                    return;
                }
                let primary = service.session().layout_owner_client_id().unwrap().clone();
                if mode == "pause" {
                    let target = service
                        .capture_agent_lifecycle_target(&primary, "%1")
                        .unwrap();
                    service
                        .pause_agent_lifecycle_target(&primary, &target)
                        .unwrap();
                } else if matches!(mode, "stop" | "rebind") {
                    service
                        .execute_agent_shell_command(&primary, "/stop")
                        .unwrap();
                    if mode == "rebind" {
                        service
                            .execute_agent_shell_command(&primary, "/new")
                            .unwrap();
                    }
                } else if mode == "controller" {
                    service
                        .detach_primary(&primary, mez_mux::layout::Size::new(80, 24).unwrap())
                        .unwrap();
                    // Unlike configuration mutation, legacy metadata discovery
                    // does not require an attached layout owner. A numeric
                    // grant must not invent that independent human hold.
                    assert_eq!(
                        service
                            .apply_budget_metadata_effect_claim(&mut source, *claim)
                            .unwrap(),
                        Some(1)
                    );
                    assert_eq!(
                        source.execution().action_results[1],
                        original.action_results[1]
                    );
                    return;
                } else if mode == "deadline" {
                    service
                        .agent_turn_ledger_mut()
                        .set_turn_deadline(turn, crate::runtime::current_unix_millis() - 1)
                        .unwrap();
                } else {
                    service
                        .agent_turn_executions_mut()
                        .get_mut(turn)
                        .unwrap()
                        .response
                        .raw_text
                        .push_str("foreign canonical");
                }
                let canonical = service.agent_turn_executions().get(turn).cloned();
                assert_eq!(
                    service
                        .apply_budget_metadata_effect_claim(&mut source, *claim)
                        .unwrap(),
                    None,
                    "{mode}"
                );
                assert_eq!(source.execution(), &original);
                assert_eq!(
                    service.agent_turn_executions().get(turn).cloned(),
                    canonical
                );
                assert!(matches!(
                    service.prepare_budget_metadata_effect_claim(&source),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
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
async fn budget_metadata_claim_refuses_ambiguous_family_before_effect() {
    for mcp in [false, true] {
        let Prepared {
            mut service,
            dispatch,
            store,
            mut root,
            ..
        } = prepared_case(BudgetLimits::default()).await;
        let exercise = std::panic::AssertUnwindSafe(async {
            for mode in [
                "turn",
                "agent",
                "result-alias",
                "action-alias",
                "payload",
                "missing-result",
                "result-type",
                "request-turn",
                "request-agent",
                "settled-orphan-success",
                "settled-orphan-failed",
                "settled-nonmetadata",
            ] {
                let mut execution = execution(&dispatch, mcp).await;
                match mode {
                    "turn" => execution.action_results[1].turn_id.push_str("-foreign"),
                    "agent" => execution.action_results[1].agent_id.push_str("-foreign"),
                    "request-turn" => execution.request.turn_id.push_str("-foreign"),
                    "request-agent" => execution.request.agent_id.push_str("-foreign"),
                    "missing-result" => {
                        execution.action_results.pop();
                    }
                    "result-type" => execution.action_results[1].action_type = "wait",
                    "settled-orphan-success" | "settled-orphan-failed" | "settled-nonmetadata" => {
                        let mut orphan = execution.action_results[1].clone();
                        orphan.action_id.push_str("-orphan");
                        orphan.status = if mode == "settled-orphan-failed" {
                            mez_agent::ActionStatus::Failed
                        } else {
                            mez_agent::ActionStatus::Succeeded
                        };
                        if mode == "settled-nonmetadata" {
                            execution
                                .response
                                .action_batch
                                .as_mut()
                                .unwrap()
                                .actions
                                .push(mez_agent::AgentAction {
                                    id: orphan.action_id.clone(),
                                    payload: mez_agent::AgentActionPayload::Wait {
                                        for_message: None,
                                        from_agent: None,
                                    },
                                });
                        }
                        execution.action_results.push(orphan);
                    }
                    "result-alias" => execution
                        .action_results
                        .push(execution.action_results[1].clone()),
                    "action-alias" => {
                        let actions =
                            &mut execution.response.action_batch.as_mut().unwrap().actions;
                        actions.push(actions[1].clone());
                    }
                    _ => {
                        execution.response.action_batch.as_mut().unwrap().actions[1].payload =
                            mez_agent::AgentActionPayload::Wait {
                                for_message: None,
                                from_agent: None,
                            }
                    }
                }
                let original = execution.clone();
                let mut source = RuntimeSessionService::begin_metadata_effect_execution(
                    dispatch.turn.clone(),
                    execution,
                    family(mcp),
                );
                assert!(matches!(
                    service.prepare_budget_metadata_effect_claim(&source),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
                assert!(service.execute_next_metadata_effect(&mut source).is_err());
                assert_eq!(
                    service.execute_next_metadata_effect(&mut source).unwrap(),
                    0
                );
                assert_eq!(source.execution(), &original);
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
