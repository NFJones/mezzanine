//! Original inline sends consume independent actor-adopted writer grants.

use super::*;
use crate::host::async_runtime::{
    AsyncRuntimeSessionActor, AsyncRuntimeSessionHandle,
    persistence_retirement::ProviderPhaseCustody,
};

async fn next_phase(
    handle: &AsyncRuntimeSessionHandle,
    turn: &str,
) -> Box<crate::runtime::RuntimeAgentProviderPersistenceWork> {
    let effects =
        crate::host::async_runtime::tests::actor_fixture::drain_after_metadata(handle).await;
    let mut phases = Vec::new();
    let mut other = Vec::new();
    for effect in effects {
        match effect {
            RuntimeSideEffect::SettleAgentProviderPersistence { work }
                if work.turn.turn_id == turn && work.is_metadata_phase() =>
            {
                phases.push(work)
            }
            effect => other.push(effect),
        }
    }
    handle.queue_runtime_side_effects(other).await.unwrap();
    assert_eq!(phases.len(), 1, "one original inline claim phase");
    phases.pop().unwrap()
}

#[tokio::test]
async fn budget_metadata_transport_inline_sends_claim_each_original_occurrence() {
    Box::pin(qualify_inline_sends(false)).await;
}

#[tokio::test]
async fn budget_metadata_transport_inline_sends_advance_past_live_macro_child() {
    Box::pin(qualify_inline_sends(true)).await;
}

#[tokio::test]
async fn budget_approved_macro_send_releases_single_slot_to_child() {
    Box::pin(qualify_approved_macro_send(false, false)).await;
}

#[tokio::test]
async fn budget_approved_macro_send_retains_child_start_failure() {
    Box::pin(qualify_approved_macro_send(true, false)).await;
}

#[tokio::test]
async fn budget_approved_macro_send_preserves_pending_config_after_child_completion() {
    Box::pin(qualify_approved_macro_send(false, true)).await;
}

async fn qualify_approved_macro_send(fail_start: bool, pending_config: bool) {
    let Prepared {
        mut service,
        dispatch,
        store,
        mut root,
        ..
    } = prepared_case(BudgetLimits::default()).await;
    let exercise = std::panic::AssertUnwindSafe(async {
        let parent = &dispatch.turn;
        service.configure_agent_scheduler_limit(1).unwrap();
        let policy = service.permission_policy().clone();
        service.permission_policy_mut().set_approval_bypass(true);
        let child_agent = spawn_macro_fixture(&mut service, parent);
        *service.permission_policy_mut() = policy;
        service.remove_claimed_agent_provider_task(&parent.turn_id);
        let config_path = root.0.as_ref().unwrap().join("config.toml");
        let original_config = if pending_config {
            service.set_config_root(root.0.as_ref().unwrap().clone());
            let mut layers = service.config_layers().to_vec();
            layers[0].scope = crate::config::ConfigScope::Primary;
            layers[0].path = Some(config_path.clone());
            let original = layers[0].text.clone();
            std::fs::write(&config_path, &original).unwrap();
            service.replace_config_layers_async(layers).await.unwrap();
            Some(original)
        } else {
            None
        };
        let mut actions = vec![serde_json::json!({
            "type":"send_message", "recipient":format!("agent:{child_agent}"),
            "scope":"session", "content_type":"text/plain; charset=utf-8", "payload":"original macro step"
        })];
        if pending_config {
            actions.push(serde_json::json!({
                "type":"config_change", "setting_path":"history.lines", "operation":"set", "value":"17"
            }));
        }
        let mut execution = parsed_execution(&dispatch, serde_json::json!(actions), Some(mez_agent::AllowedActionSet::from_actions([
            mez_agent::AllowedAction::SendMessage, mez_agent::AllowedAction::ConfigChange,
        ]))).await;
        let action = &execution.response.action_batch.as_ref().unwrap().actions[0];
        execution.action_results[0] = mez_agent::plan_action_result(parent, action, mez_agent::ActionPlanningInput {
            approval_policy: mez_agent::ApprovalPolicy::Ask,
            message_rule_decision: Some(mez_agent::permissions::RuleDecision::Prompt),
            ..Default::default()
        }).unwrap();
        if pending_config {
            execution.action_results[1].status = mez_agent::ActionStatus::Blocked;
        }
        execution.terminal_state = AgentTurnState::Blocked;
        Box::pin(service.apply_agent_provider_execution_async_for_tests(parent, &dispatch.model_profile, execution)).await.unwrap();
        service.use_provider_settlement_effect_adapter();
        let pending = service.blocked_approvals().pending();
        let approval = pending.iter().find(|request| request.action_kind == "send_message").unwrap().id.clone();
        let config_approval = pending.iter().find(|request| request.action_kind == "config_change").map(|request| request.id.clone());
        let primary = service.session().layout_owner_client_id().unwrap().clone();
        let mut connection = crate::control::ControlConnectionState::trusted_existing_client(primary);
        let body = serde_json::json!({"jsonrpc":"2.0","id":"macro-approval","method":"approval/decide",
            "params":{"approval_id":approval,"decision":"approve","idempotency_key":"macro-approval"}}).to_string();
        let (output, _) = service.handle_control_input_for_connection(
            &crate::control::encode_control_body(&body), 4096, &mut connection).unwrap();
        let (reply, _) = crate::control::decode_control_frame(&output, 4096).unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(&reply).unwrap().get("error").is_none(), "{reply}");
        assert!(!service.agent_turn_ledger().turns().iter().any(|turn| turn.agent_id == child_agent));
        let mut effects = service.drain_provider_settlement_transition().side_effects.into_iter();
        let Some(RuntimeSideEffect::SettleAgentProviderPersistence { work }) = effects.next() else {
            panic!("one approved macro writer offer");
        };
        assert!(effects.next().is_none());
        let RuntimeBudgetNativeClaimPreparation::Work(query) = service.prepare_budget_persistence_claim(&work) else {
            panic!("approved macro writer query");
        };
        let claim = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
        assert!(claim.writer_claimed_for_tests());
        if fail_start {
            service.fail_next_scheduler_start_post_admission_for_tests();
        }
        let finished = Box::pin(service.finish_budget_inline_phase(*claim)).await;
        assert!(matches!(service.prepare_budget_persistence_claim(&work), RuntimeBudgetNativeClaimPreparation::Refused));
        let mut children = service.agent_turn_ledger().turns().iter().filter(|turn| turn.agent_id == child_agent);
        let child = children.next().unwrap().clone();
        assert!(children.next().is_none());
        if fail_start {
            let error = finished.unwrap_err();
            assert!(error.message().contains("injected scheduler-start post-admission failure"), "{error}");
            assert_eq!(child.state, AgentTurnState::Failed);
            assert!(!service.has_joined_subagent_dependency(&child.turn_id));
            // The send was accepted; the work it delivered failed. The parent
            // may continue only with that original child's settled result.
            let result = &service.agent_turn_executions()[&parent.turn_id].action_results[0];
            assert_eq!(result.action_id, work.execution.action_results[0].action_id);
            assert_eq!(result.status, mez_agent::ActionStatus::Succeeded);
            let data: serde_json::Value = serde_json::from_str(
                result.structured_content_json.as_deref().unwrap(),
            ).unwrap();
            assert_eq!(data["child_turn_id"], child.turn_id);
            assert_eq!(data["task_result"]["success"], false);
            let context = &service.agent_turn_contexts()[&parent.turn_id];
            assert_eq!(context.blocks().iter().filter(|block| {
                block.source == mez_agent::ContextSourceKind::ActionResult
                    && block.content.contains(&child.turn_id)
                    && block.content.contains("failed without provider output")
            }).count(), 1);
            assert_eq!(service.pending_agent_provider_tasks().iter().filter(|task| {
                task.turn_id == parent.turn_id
            }).count(), 1);
            return;
        }
        assert!(finished.unwrap());
        assert_eq!(service.agent_scheduler().waiting_turns().any(|work| work.turn_id == parent.turn_id), !pending_config);
        assert_eq!(child.state, AgentTurnState::Running);
        assert!(service.agent_provider_task_is_pending(&child.turn_id));
        assert!(!service.agent_provider_task_is_pending(&parent.turn_id));
        let mut child_dispatch = dispatch.clone();
        child_dispatch.turn = child.clone();
        let mut finished = parsed_execution(&child_dispatch, serde_json::json!([
            {"type":"say","status":"final","content_type":"text/plain; charset=utf-8","text":"original macro result"}
        ]), None).await;
        let say = &finished.response.action_batch.as_ref().unwrap().actions[0];
        finished.action_results[0] = mez_agent::ActionResult::succeeded(
            &child, say, vec!["original macro result".into()], None,
        );
        finished.final_turn = true;
        finished.terminal_state = AgentTurnState::Completed;
        assert!(service.remove_pending_agent_provider_task(&child.turn_id));
        Box::pin(service.apply_agent_provider_execution_async_for_tests(&child, &dispatch.model_profile, finished)).await.unwrap();
        let mut effects = service.drain_provider_settlement_transition().side_effects.into_iter();
        let Some(RuntimeSideEffect::SettleAgentProviderPersistence { work }) = effects.next() else {
            panic!("child completion must retain its original bookkeeping work");
        };
        assert_eq!(work.turn.turn_id, child.turn_id);
        assert!(work.bookkeeping_read.is_some());
        assert!(effects.next().is_none());
        let outcome = tokio::task::spawn_blocking(move || {
            crate::runtime::execute_agent_provider_persistence_work(*work)
        }).await.unwrap().unwrap();
        Box::pin(service.apply_agent_provider_persistence_settled_transition(outcome)).await.unwrap();
        assert!(!service.has_joined_subagent_dependency(&child.turn_id));
        let macro_result = service.agent_turn_executions()[&parent.turn_id].action_results[0].clone();
        assert_eq!(macro_result.status, mez_agent::ActionStatus::Succeeded);
        if let Some(approval_id) = config_approval {
            assert_eq!(service.agent_turn_ledger().turn(&parent.turn_id).unwrap().state, AgentTurnState::Blocked);
            assert!(!service.agent_provider_task_is_pending(&parent.turn_id));
            assert_eq!(service.blocked_approvals().pending()[0].id, approval_id);
            let body = serde_json::json!({"jsonrpc":"2.0","id":"config-after-macro","method":"approval/decide",
                "params":{"approval_id":approval_id,"decision":"approve","idempotency_key":"config-after-macro"}}).to_string();
            let (output, _) = service.handle_control_input_for_connection(
                &crate::control::encode_control_body(&body), 4096, &mut connection).unwrap();
            let (reply, _) = crate::control::decode_control_frame(&output, 4096).unwrap();
            assert!(serde_json::from_str::<serde_json::Value>(&reply).unwrap().get("error").is_none(), "{reply}");
            assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original_config.unwrap());
            let mut effects = service.drain_provider_settlement_transition().side_effects.into_iter();
            let Some(RuntimeSideEffect::SettleAgentProviderPersistence { work }) = effects.next() else {
                panic!("separate config writer offer after the child settles");
            };
            assert!(effects.next().is_none());
            assert!(work.is_config_phase());
            assert_eq!(work.execution.action_results[0], macro_result);
            let RuntimeBudgetNativeClaimPreparation::Work(query) = service.prepare_budget_persistence_claim(&work) else {
                panic!("original config writer query");
            };
            let claim = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
            assert!(claim.writer_claimed_for_tests());
            assert!(Box::pin(service.finish_budget_inline_phase(*claim)).await.unwrap());
            assert!(matches!(service.prepare_budget_persistence_claim(&work), RuntimeBudgetNativeClaimPreparation::Refused));
            let written = std::fs::read_to_string(&config_path).unwrap().parse::<toml::Table>().unwrap();
            assert_eq!(written["history"]["lines"].as_integer(), Some(17));
            assert_eq!(service.agent_turn_ledger().turns().iter().filter(|turn| turn.agent_id == child_agent).count(), 1);
        }
        assert_eq!(service.pending_agent_provider_tasks().iter().filter(|task| task.turn_id == parent.turn_id).count(), 1);
    }).catch_unwind().await;
    service.terminate_all_pane_processes().unwrap();
    drop((service, dispatch, store));
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn budget_metadata_transport_inline_sends_skip_wait_on_blocked_entry() {
    let Prepared {
        mut service,
        dispatch,
        store,
        mut root,
        ..
    } = prepared_case(BudgetLimits::default()).await;
    service.use_provider_settlement_effect_adapter();
    let surface = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::SendMessage,
        mez_agent::AllowedAction::Wait,
    ]);
    let mut execution = parsed_execution(
        &dispatch,
        serde_json::json!([
            {"type":"send_message", "recipient":"pane:not-a-pane", "scope":"session",
             "content_type":"text/plain; charset=utf-8", "payload":"unissued"},
            {"type":"wait", "for_message":"unavailable-original-request"}
        ]),
        Some(surface),
    )
    .await;
    execution.terminal_state = AgentTurnState::Blocked;
    let original_wait = execution.action_results[1].clone();
    let initial_sequence = service.message_service().next_message_sequence();
    let result = Box::pin(service.apply_agent_provider_execution_async_for_tests(
        &dispatch.turn,
        &dispatch.model_profile,
        execution,
    ))
    .await;
    let sequence = service.message_service().next_message_sequence();
    let panes = service.terminate_all_pane_processes();
    drop((service, dispatch, store));
    panes.unwrap();
    root.cleanup();
    let wait = &result.unwrap().action_results[1];
    assert_eq!(wait.action_type, "wait");
    assert_eq!(wait.status, original_wait.status);
    assert_eq!(
        wait.structured_content_json,
        original_wait.structured_content_json
    );
    assert_eq!(
        sequence, initial_sequence,
        "blocked entry cannot issue a send"
    );
}

fn spawn_macro_fixture(
    service: &mut RuntimeSessionService,
    parent: &mez_agent::AgentTurnRecord,
) -> String {
    let result = service
        .execute_spawn_action_for_turn(
            parent,
            &mez_agent::AgentAction {
                id: "fixture-macro-child".into(),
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
                    objective: Some("offline macro budget fixture".into()),
                    task_prompt: String::new(),
                },
            },
        )
        .unwrap();
    let spawned: serde_json::Value =
        serde_json::from_str(result.structured_content_json.as_deref().unwrap()).unwrap();
    let id = spawned["spawn"]["agent"]["id"].as_str().unwrap().to_owned();
    service.register_macro_managed_subagent(
        &id,
        &parent.turn_id,
        &parent.agent_id,
        "budget-fixture",
    );
    id
}

async fn qualify_inline_sends(macro_child: bool) {
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    service.use_provider_settlement_effect_adapter();
    let child = macro_child.then(|| {
        service.permission_policy_mut().set_approval_bypass(true);
        spawn_macro_fixture(&mut service, &dispatch.turn)
    });
    let peer = service
        .ensure_runtime_message_identity(
            "agent-budget-peer",
            None,
            "worker",
            &[],
            crate::runtime::current_unix_millis(),
        )
        .unwrap();
    let sequence = service.message_service().next_message_sequence();
    let surface = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::SendMessage,
    ]);
    let recipient = format!("agent:{}", peer.agent_id);
    let first_recipient = child
        .as_ref()
        .map_or_else(|| recipient.clone(), |id| format!("agent:{id}"));
    let actions = [
        (first_recipient, "first original"),
        (recipient, "second original"),
    ]
    .map(|(recipient, payload)| {
        serde_json::json!({
            "type":"send_message", "recipient":recipient, "scope":"session",
            "content_type":"text/plain; charset=utf-8", "payload":payload,
        })
    });
    let execution = parsed_execution(&dispatch, serde_json::json!(actions), Some(surface)).await;
    let turn = dispatch.turn.turn_id.clone();
    let sender = AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap();
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let exercise = std::panic::AssertUnwindSafe(async {
            crate::host::async_runtime::tests::actor_fixture::settle_startup_retention(&handle)
                .await;
            let mut events = RuntimeEventBatch::new();
            events.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: sender.clone(),
                turn_id: turn.clone(),
                claim_generation: dispatch.claim_generation,
                execution: Box::new(execution),
            }));
            assert_eq!(
                handle.submit_runtime_events(events).await.unwrap().applied,
                1
            );
            let first = next_phase(&handle, &turn).await;
            assert!(
                first
                    .execution
                    .action_results
                    .iter()
                    .all(|r| r.status == mez_agent::ActionStatus::Running)
            );
            let RuntimeBudgetNativeClaimPreparation::Work(query) = handle
                .prepare_budget_persistence_work(first.clone())
                .await
                .unwrap()
            else {
                panic!("first original query")
            };
            let granted = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(granted.writer_claimed_for_tests());
            policy(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Unlimited,
            )
            .await;
            assert!(
                handle
                    .finish_budget_persistence_work(granted)
                    .await
                    .unwrap()
                    .is_none()
            );
            let second = next_phase(&handle, &turn).await;
            let results = &second.execution.action_results;
            let live_join = child.as_ref().map(|child| {
                assert_eq!(results[0].status, mez_agent::ActionStatus::Running);
                let result: serde_json::Value =
                    serde_json::from_str(results[0].structured_content_json.as_deref().unwrap())
                        .unwrap();
                assert_eq!(result["join_policy"], "macro_step");
                assert_eq!(result["child_agent_id"].as_str(), Some(child.as_str()));
                assert_ne!(result["idempotent"], true);
                result["child_turn_id"].as_str().unwrap().to_owned()
            });
            if !macro_child {
                assert_eq!(results[0].status, mez_agent::ActionStatus::Succeeded);
            }
            assert_eq!(results[1].status, mez_agent::ActionStatus::Running);
            let original_ids = results
                .iter()
                .map(|result| format!("{turn}:{}", result.action_id))
                .collect::<Vec<_>>();
            let RuntimeBudgetNativeClaimPreparation::Work(query) = handle
                .prepare_budget_persistence_work(second.clone())
                .await
                .unwrap()
            else {
                panic!("second original query")
            };
            let denied = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(!denied.writer_claimed_for_tests());
            assert!(
                handle
                    .finish_budget_persistence_work(denied)
                    .await
                    .unwrap()
                    .is_none()
            );
            policy(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            let phase = ProviderPhaseCustody::default();
            assert_eq!(phase.execute(&handle, first).await.unwrap().failed, 0);
            assert_eq!(
                phase.execute(&handle, second.clone()).await.unwrap().failed,
                0
            );
            assert_eq!(phase.execute(&handle, second).await.unwrap().failed, 0);
            (original_ids, live_join)
        })
        .catch_unwind()
        .await;
        handle.shutdown().await.unwrap();
        exercise
    };
    let (exercise, mut exit) = tokio::join!(control, actor.run());
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    let refusal = exit
        .service
        .provider_failure_cause_for_tests(&turn)
        .cloned();
    let messages = exit.service.message_service();
    let next = messages.next_message_sequence();
    let observed = (sequence..next)
        .filter_map(|seq| {
            let id = messages.owned_pending_delivery_id(&sender, seq)?;
            Some((
                id.to_owned(),
                messages.owned_pending_delivery_targets(&sender, seq, &peer.agent_id),
            ))
        })
        .collect::<Vec<_>>();
    let join_count = exit.service.joined_subagent_dependency_count();
    let settled = exit.service.agent_turn_executions().get(&turn).cloned();
    let panes = exit.service.terminate_all_pane_processes();
    drop((exit, handle, dispatch, store));
    panes.unwrap();
    joined.unwrap().unwrap();
    root.cleanup();
    let (original_ids, live_join) =
        exercise.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    assert!(refusal.is_none(), "original batch must settle: {refusal:?}");
    if let Some(child_turn) = live_join {
        let settled = settled.expect("parent still owns the joined execution");
        assert_eq!(join_count, 1);
        assert_eq!(
            settled.action_results[0].status,
            mez_agent::ActionStatus::Running
        );
        let result: serde_json::Value = serde_json::from_str(
            settled.action_results[0]
                .structured_content_json
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(result["child_turn_id"].as_str(), Some(child_turn.as_str()));
        assert_ne!(
            result["idempotent"], true,
            "do not redispatch the macro occurrence"
        );
        assert_eq!(
            settled.action_results[1].status,
            mez_agent::ActionStatus::Succeeded
        );
        // The child may emit lifecycle mail; only count the original send IDs.
        let originals = observed
            .into_iter()
            .filter(|(id, _)| original_ids.contains(id))
            .collect::<Vec<_>>();
        assert_eq!(originals, vec![(original_ids[1].clone(), true)]);
        return;
    }
    assert_eq!(
        next,
        sequence + 2,
        "only the two original sends may be accepted"
    );
    assert_eq!(
        observed,
        original_ids
            .into_iter()
            .map(|id| (id, true))
            .collect::<Vec<_>>()
    );
}
