//! Tests the bounded request-stall sweep with real accepted and parked waits.

use super::*;

/// The first slice spends its 32 checks even when context refuses one. The
/// next slice must reach the last requester and wrap to the restored owner,
/// without a duplicate offer for any requester or a second send.
#[test]
fn request_bound_stall_sweep_rotates_past_refusal_and_wraps() {
    let (mut service, first, peer, primary) = fixture_with_primary();
    let mut turns = vec![first];
    let first_request = send(&mut service, &turns[0], peer.agent_id.as_str(), true);
    wait(&mut service, &turns[0], &first_request, None);
    for index in 2..=33 {
        let pane = format!("%{index}");
        service.session.new_window(&primary, &pane, true).unwrap();
        service.session.set_pane_live_state(&pane, false).unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume(&pane)
            .unwrap();
        service
            .set_pane_approval_policy_override(&pane, Some(mez_agent::ApprovalPolicy::AutoAllow));
        let started = service
            .start_agent_prompt_turn(&pane, "request an answer")
            .unwrap();
        let turn = service
            .agent_turn_ledger()
            .turn(&started.turn_id)
            .unwrap()
            .clone();
        let id = send(&mut service, &turn, peer.agent_id.as_str(), true);
        wait(&mut service, &turn, &id, None);
        turns.push(turn);
    }
    turns.sort_unstable_by(|a, b| a.turn_id.cmp(&b.turn_id));
    let due = turns
        .iter()
        .map(|turn| {
            assert_eq!(
                service
                    .agent_turn_ledger()
                    .turn(&turn.turn_id)
                    .unwrap()
                    .state,
                AgentTurnState::Blocked
            );
            service
                .request_stall_park_time_for_test(&turn.turn_id)
                .unwrap()
        })
        .max()
        .unwrap()
        + 120_000;
    let usage = service.tracked_message_request_usage();
    assert_eq!((usage.0.0, usage.1), (33, 33));
    let sequence = service.message_service().next_message_sequence();
    let first = &turns[0].turn_id;
    let last = &turns[32].turn_id;
    let context = service.agent_turn_contexts_mut().remove(first).unwrap();
    service.configure_agent_scheduler_limit(33).unwrap();

    service.apply_peer_message_delivery_timer(due, 1).unwrap();
    assert!(!service.agent_provider_task_is_pending(first));
    assert!(!service.agent_provider_task_is_pending(last));
    assert!(
        turns[1..32]
            .iter()
            .all(|turn| service.agent_provider_task_is_pending(&turn.turn_id))
    );
    assert_eq!(service.pending_agent_provider_tasks().len(), 31);

    assert!(
        service
            .agent_turn_contexts_mut()
            .insert(first.clone(), context)
            .is_none()
    );
    service
        .apply_peer_message_delivery_timer(due + 1_000, 2)
        .unwrap();
    service
        .apply_peer_message_delivery_timer(due + 2_000, 3)
        .unwrap();
    assert_eq!(service.pending_agent_provider_tasks().len(), 33);
    for turn in turns {
        assert_eq!(
            service
                .pending_agent_provider_tasks()
                .iter()
                .filter(|offer| offer.turn_id == turn.turn_id)
                .count(),
            1
        );
        let result = &service.agent_turn_executions()[&turn.turn_id].action_results[0];
        assert_eq!(result.status, ActionStatus::Succeeded);
        let data: serde_json::Value =
            serde_json::from_str(result.structured_content_json.as_deref().unwrap()).unwrap();
        assert_eq!(data["state"], "answer_delayed");
        assert_eq!(data["dependency_satisfied"], false);
        assert_eq!(data["progress_witness"], false);
    }
    assert_eq!(service.tracked_message_request_usage(), usage);
    assert_eq!(service.message_service().next_message_sequence(), sequence);
}
