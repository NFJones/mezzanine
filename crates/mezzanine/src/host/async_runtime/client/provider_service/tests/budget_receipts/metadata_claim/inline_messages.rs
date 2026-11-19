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
    let effects = handle.drain_persistence_side_effects(128).await.unwrap();
    let mut phases = Vec::new();
    let mut other = Vec::new();
    for effect in effects {
        match effect {
            RuntimeSideEffect::SettleAgentProviderPersistence { work }
                if work.turn.turn_id == turn && work.metadata_effect =>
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
        let result = service
            .execute_spawn_action_for_turn(
                &dispatch.turn,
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
            &dispatch.turn.turn_id,
            &dispatch.turn.agent_id,
            "budget-fixture",
        );
        id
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
