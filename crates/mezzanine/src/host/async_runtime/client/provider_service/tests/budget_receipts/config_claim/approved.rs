//! Approval and scheduler reacquisition cannot substitute for a config grant.

use super::*;

#[tokio::test]
async fn budget_approved_config_reacquisition_offers_original_writer() {
    Box::pin(qualify(Scenario::Lift)).await;
}

#[tokio::test]
async fn budget_approved_config_publication_fault_preserves_written_result() {
    Box::pin(qualify(Scenario::PublicationFault)).await;
}

#[tokio::test]
async fn budget_approved_config_replacement_target_refuses_original() {
    Box::pin(qualify(Scenario::ReplaceTarget)).await;
}

#[tokio::test]
async fn budget_approved_config_sibling_stays_pending_until_original_settles() {
    Box::pin(qualify(Scenario::Sibling)).await;
}

#[tokio::test]
async fn budget_approved_config_detached_decider_cannot_transfer_writer_grant() {
    Box::pin(qualify(Scenario::DetachDecider)).await;
}

#[tokio::test]
async fn budget_approved_config_withdrawn_policy_cannot_reacquire_write() {
    Box::pin(qualify(Scenario::WithdrawPolicy)).await;
}

#[tokio::test]
async fn budget_approved_config_same_id_substitution_cannot_reacquire() {
    Box::pin(qualify(Scenario::SubstituteAction)).await;
}

#[tokio::test]
async fn budget_approved_config_after_approved_send_keeps_original_approval() {
    Box::pin(qualify(Scenario::SendFirst)).await;
}

#[tokio::test]
async fn budget_approved_config_fallback_target_cannot_change_after_claim() {
    Box::pin(qualify(Scenario::FallbackSwap)).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Lift,
    PublicationFault,
    ReplaceTarget,
    Sibling,
    DetachDecider,
    WithdrawPolicy,
    SubstituteAction,
    SendFirst,
    FallbackSwap,
}

async fn qualify(scenario: Scenario) {
    let sibling = scenario == Scenario::Sibling;
    let fail_publication = scenario == Scenario::PublicationFault;
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let path = root.0.as_ref().unwrap().clone();
    service.set_config_root(path.clone());
    let exercise = std::panic::AssertUnwindSafe(async {
        let config_path = path.join("config.toml");
        let mut layers = service.config_layers().to_vec();
        layers[0].scope = crate::config::ConfigScope::Primary;
        layers[0].path = (scenario != Scenario::FallbackSwap).then(|| config_path.clone());
        let original = layers[0].text.clone();
        std::fs::write(&config_path, &original).unwrap();
        service.replace_config_layers_async(layers).await.unwrap();

        let turn = &dispatch.turn;
        service.remove_claimed_agent_provider_task(&turn.turn_id);
        let mut actions = vec![serde_json::json!(
            {"type":"config_change","setting_path":"history.lines","operation":"set","value":"17"}
        )];
        if sibling {
            actions.push(serde_json::json!(
                {"type":"config_change","setting_path":"history.lines","operation":"set","value":"19"}
            ));
        }
        let target = (scenario == Scenario::SendFirst).then(|| {
            let peer = "agent-config-sibling-peer";
            service.ensure_runtime_message_identity(peer, None, "worker", &[], crate::runtime::current_unix_millis()).unwrap();
            actions.push(serde_json::json!({"type":"send_message","recipient":format!("agent:{peer}"),"scope":"session","content_type":"text/plain; charset=utf-8","payload":"approved config sibling"}));
            mez_core::ids::AgentId::opaque(peer).unwrap()
        });
        let mut response = parsed_config_execution(&dispatch, serde_json::Value::Array(actions)).await;
        // Supply the planner's blocked disposition; the runtime creates and
        // consumes the actual approval and scheduler records below.
        for result in &mut response.action_results {
            result.status = mez_agent::ActionStatus::Blocked;
        }
        if target.is_some() {
            let action = &response.response.action_batch.as_ref().unwrap().actions[1];
            response.action_results[1] = mez_agent::plan_action_result(turn, action, mez_agent::ActionPlanningInput {
                approval_policy: mez_agent::ApprovalPolicy::Ask,
                message_rule_decision: Some(mez_agent::permissions::RuleDecision::Prompt),
                ..Default::default()
            }).unwrap();
            assert_eq!(response.action_results[1].status, mez_agent::ActionStatus::Blocked);
        }
        response.terminal_state = AgentTurnState::Blocked;
        Box::pin(service.apply_agent_provider_execution_async_for_tests(
            turn,
            &dispatch.model_profile,
            response,
        ))
        .await
        .unwrap();
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .unwrap()
                .state,
            AgentTurnState::Blocked
        );
        service.use_provider_settlement_effect_adapter();
        let approval = service
            .blocked_approvals()
            .pending()
            .into_iter()
            .find(|request| request.action_kind == "config_change")
            .unwrap()
            .id
            .clone();
        let layout_owner = service.session().layout_owner_client_id().unwrap().clone();
        if matches!(scenario, Scenario::WithdrawPolicy | Scenario::SubstituteAction) {
            // Inhibit scheduler selection without changing the approval or
            // the runtime's human lifecycle state. The real policy decision
            // must survive this yield with the authority that produced it.
            let id = &turn.turn_id;
            assert!(service.agent_scheduler_mut().set_budget_exhausted(id, true));
            let previous = service.permission_policy().clone();
            service.permission_policy_mut().set_approval_bypass(true);
            assert_eq!(service.reconcile_pending_agent_approvals_after_permission_change(
                Some(&layout_owner), &previous, "fixture-policy-change",
            ).unwrap(), 1);
            assert_eq!(service.blocked_approvals().get(&approval).unwrap().decision,
                Some(mez_agent::permissions::ApprovalDecision::Approve));
            assert!(service.agent_scheduler().reacquiring_turns().any(|work| work.turn_id == *id));
            assert!(revision_observation::offers(&mut service).is_empty());
            let expected = if scenario == Scenario::SubstituteAction {
                // Keep the decided config approval and ID, but substitute
                // another action domain in its live execution.
                let execution = service.agent_turn_executions_mut().get_mut(id).unwrap();
                execution.response.action_batch.as_mut().unwrap().actions[0].payload =
                    mez_agent::AgentActionPayload::Say {
                        text: "unapproved substitute".into(),
                        content_type: "text/plain".into(),
                        status: mez_agent::SayStatus::Final,
                    };
                execution.action_results[0].action_type = "say";
                "original action and result"
            } else {
                *service.permission_policy_mut() = previous;
                "original authority"
            };
            assert!(service.agent_scheduler_mut().set_budget_exhausted(id, false));
            let error = service.start_ready_agent_turns().unwrap_err();
            assert!(error.message().contains(expected), "{error}");
            assert!(revision_observation::offers(&mut service).is_empty());
            assert!(service.pending_agent_provider_tasks().is_empty());
            assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
            return;
        }
        let primary = service.session_mut_for_tests().attach_primary("config approver", true).unwrap();
        assert_ne!(primary, layout_owner);
        assert_eq!(service.session().layout_owner_client_id(), Some(&layout_owner));
        let body = serde_json::json!({"jsonrpc":"2.0", "id":"budget-approved-config",
            "method":"approval/decide", "params":{"approval_id":approval,
            "decision":"approve", "idempotency_key":"budget-approved-config"}})
        .to_string();
        let mut connection =
            crate::control::ControlConnectionState::trusted_existing_client(primary.clone());
        if let Some(target) = &target {
            let send = service.blocked_approvals().pending().into_iter()
                .find(|request| request.action_kind == "send_message").unwrap();
            let send_body = serde_json::json!({"jsonrpc":"2.0","id":"send-first","method":"approval/decide",
                "params":{"approval_id":send.id,"decision":"approve","idempotency_key":"send-first"}}).to_string();
            let (output, _) = service.handle_control_input_for_connection(
                &crate::control::encode_control_body(&send_body), 4096, &mut connection,
            ).unwrap();
            let (reply, _) = crate::control::decode_control_frame(&output, 4096).unwrap();
            assert!(serde_json::from_str::<serde_json::Value>(&reply).unwrap().get("error").is_none(), "{reply}");
            assert_eq!(service.message_service().receive_for(target, u64::MAX).len(), 1);
            assert_eq!(service.agent_turn_ledger().turn(&turn.turn_id).unwrap().state, AgentTurnState::Blocked);
            assert!(revision_observation::offers(&mut service).is_empty());
            assert!(service.pending_agent_provider_tasks().is_empty());
        }
        let (output, _) = service
            .handle_control_input_for_connection(
                &crate::control::encode_control_body(&body),
                4096,
                &mut connection,
            )
            .unwrap();
        let (reply, _) = crate::control::decode_control_frame(&output, 4096).unwrap();
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
        let mut offers = revision_observation::offers(&mut service);
        assert_eq!(
            offers.len(),
            1,
            "approved config must offer a writer claim: {reply}"
        );
        let offered = offers.remove(0);
        let id = &turn.turn_id;
        let action_id = offered.execution.action_results[0].action_id.clone();
        assert_eq!(
            offered.execution.action_results[0].status,
            mez_agent::ActionStatus::Blocked
        );
        let RuntimeBudgetNativeClaimPreparation::Work(query) =
            service.prepare_budget_config_phase(&offered)
        else {
            panic!("original approved writer claim");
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
        assert!(service.budget_persistence_is_numerically_held(id));
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
        assert_eq!(service.agent_turn_executions()[id], offered.execution);
        assert!(service.pending_agent_provider_tasks().is_empty());

        let second = sibling.then(|| {
            let id = service.blocked_approvals().pending()[0].id.clone();
            let body = serde_json::json!({"jsonrpc":"2.0", "id":"second-config",
                "method":"approval/decide", "params":{"approval_id":id,
                "decision":"approve", "idempotency_key":"second-config"}}).to_string();
            let (output, _) = service.handle_control_input_for_connection(
                &crate::control::encode_control_body(&body), 4096, &mut connection,
            ).unwrap();
            let (reply, _) = crate::control::decode_control_frame(&output, 4096).unwrap();
            assert!(reply.contains("waiting for the current action"), "{reply}");
            assert_eq!(service.blocked_approvals().pending()[0].id, id);
            body
        });
        let replacement = (scenario == Scenario::ReplaceTarget).then(|| path.join("replacement.toml"));
        if let Some(replacement) = &replacement {
            let mut layers = service.config_layers().to_vec();
            layers[0].path = Some(replacement.clone());
            std::fs::write(replacement, &original).unwrap();
            service.replace_config_layers_async(layers).await.unwrap();
        }
        service.defer_budget_persistence_reoffer_for_tests(id);
        policy(
            &store,
            &member,
            TokenLimit::Unlimited,
            TokenLimit::Unlimited,
        )
        .await;
        revision_observation::observe(&mut service, id).await;
        let mut reoffers = revision_observation::offers(&mut service);
        assert_eq!(reoffers.len(), 1);
        assert_eq!(reoffers.remove(0), offered);
        if let Some(replacement) = replacement {
            assert!(matches!(service.prepare_budget_config_phase(&offered), RuntimeBudgetNativeClaimPreparation::Refused));
            let (_, _, cause) = service.config_phase_refusal_for_tests(id).unwrap();
            assert!(cause.contains("original authority"), "{cause}");
            assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
            assert_eq!(std::fs::read_to_string(replacement).unwrap(), original);
            assert!(service.pending_agent_provider_tasks().is_empty());
            return;
        }
        let RuntimeBudgetNativeClaimPreparation::Work(query) =
            service.prepare_budget_config_phase(&offered)
        else {
            panic!("reoffered approved writer claim");
        };
        let claim = tokio::task::spawn_blocking(move || query.execute())
            .await
            .unwrap();
        assert!(claim.writer_claimed_for_tests());
        if scenario == Scenario::FallbackSwap {
            let retired = path.join("retired.toml");
            let replacement = path.join("config.json");
            std::fs::rename(&config_path, &retired).unwrap();
            std::fs::write(&replacement, "{}").unwrap();
            let error = service.finish_budget_config_phase(*claim).await.unwrap_err();
            assert!(error.message().contains("original authority"), "{error}");
            assert!(!config_path.exists());
            assert_eq!(std::fs::read_to_string(retired).unwrap(), original);
            assert_eq!(std::fs::read_to_string(replacement).unwrap(), "{}");
            assert!(service.pending_agent_provider_tasks().is_empty());
            return;
        }
        if scenario == Scenario::DetachDecider {
            service.session_mut_for_tests().detach_client_self(&primary).unwrap();
            assert_eq!(service.session().layout_owner_client_id(), Some(&layout_owner));
            let error = service.finish_budget_config_phase(*claim).await.unwrap_err();
            assert!(error.message().contains("original authority"));
            assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
            assert!(service.pending_agent_provider_tasks().is_empty());
            return;
        }
        if fail_publication {
            service.inject_config_phase_fault_for_tests(id, "after_result");
        }
        let finished = service.finish_budget_config_phase(*claim).await;
        if fail_publication {
            assert!(
                finished
                    .unwrap_err()
                    .message()
                    .contains("injected config after_result")
            );
            let (retained, observed, cause) = service.config_phase_refusal_for_tests(id).unwrap();
            assert!(cause.contains("injected config after_result"));
            assert_eq!(
                retained.action_results[0].status,
                mez_agent::ActionStatus::Succeeded
            );
            assert!(observed.contains(&retained.action_results[0]));
        } else {
            assert!(finished.unwrap());
        }
        let written = std::fs::read_to_string(&config_path).unwrap();
        assert_eq!(
            written.parse::<toml::Table>().unwrap()["history"]["lines"].as_integer(),
            Some(17)
        );
        let settled = &service.agent_turn_executions()[id].action_results[0];
        assert_eq!(settled.action_id, action_id);
        assert_eq!(settled.status, mez_agent::ActionStatus::Succeeded);
        if let Some(second) = second {
            assert_eq!(service.agent_turn_ledger().turn(id).unwrap().state, AgentTurnState::Blocked);
            assert!(service.pending_agent_provider_tasks().is_empty());
            let (output, _) = service.handle_control_input_for_connection(
                &crate::control::encode_control_body(&second), 4096, &mut connection,
            ).unwrap();
            let (reply, _) = crate::control::decode_control_frame(&output, 4096).unwrap();
            let mut offers = revision_observation::offers(&mut service);
            assert_eq!(offers.len(), 1, "{reply}");
            let next = offers.remove(0);
            assert_ne!(next.issuance, offered.issuance);
            let RuntimeBudgetNativeClaimPreparation::Work(query) = service.prepare_budget_config_phase(&next) else {
                panic!("original second approval must have a separate writer");
            };
            let claim = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
            assert!(claim.writer_claimed_for_tests());
            assert!(service.finish_budget_config_phase(*claim).await.unwrap());
            assert_eq!(std::fs::read_to_string(&config_path).unwrap().parse::<toml::Table>().unwrap()["history"]["lines"].as_integer(), Some(19));
            assert_eq!(service.pending_agent_provider_tasks().len(), 1);
            return;
        }
        assert_eq!(
            service.pending_agent_provider_tasks().len(),
            usize::from(!fail_publication)
        );
        assert!(matches!(
            service.prepare_budget_config_phase(&offered),
            RuntimeBudgetNativeClaimPreparation::Refused
        ));
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), written);
        if let Some(target) = target {
            let messages = service.message_service().receive_for(&target, u64::MAX);
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].payload, "approved config sibling");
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
