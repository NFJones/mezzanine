//! Multi-slice regressions using the live native wait graph and message owner.

use super::*;

/// A stable ring finishes even when unselected tracked requests, replies,
/// useful output and settlement notices arrive before every slice. Election
/// work must fit the same visit budget.
#[test]
fn request_bound_cycle_scan_finishes_under_unrelated_ingress() {
    qualify_interleaved_ring(false);
}

/// A reply published after its edge has been validated still preempts the
/// election, without waiting for the transport or context commit.
#[test]
fn request_bound_cycle_scan_defers_to_reply_after_validation() {
    qualify_interleaved_ring(true);
}

fn qualify_interleaved_ring(preempt: bool) {
    // Root selection, traversal, closure and member validation use exactly
    // four slices. Even the first election lookup belongs in the fifth.
    const MEMBERS: usize = 511;
    let (mut service, first, noise_sender, primary) = fixture_with_primary();
    service
        .configure_agent_scheduler_limit(MEMBERS + 2)
        .unwrap();
    let mut turns = vec![first];
    for index in 2..=MEMBERS {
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
            .start_agent_prompt_turn(&pane, "coordinate a ring")
            .unwrap();
        turns.push(
            service
                .agent_turn_ledger()
                .turn(&started.turn_id)
                .unwrap()
                .clone(),
        );
    }
    let mut requests = Vec::new();
    for i in 0..MEMBERS {
        let turn = &turns[i];
        let target = &turns[(i + 1) % MEMBERS];
        let id = send(&mut service, turn, &target.agent_id, true);
        requests.push(id);
    }
    service
        .deliver_pending_runtime_agent_messages(current_unix_millis())
        .unwrap();
    for (turn, id) in turns.iter().zip(&requests) {
        wait(&mut service, turn, id, None);
    }
    for turn in &turns {
        assert!(
            service
                .agent_scheduler()
                .waiting_turn(&turn.turn_id)
                .is_some(),
            "{} did not stay parked: {:?}",
            turn.pane_id,
            service
                .agent_turn_executions()
                .get(&turn.turn_id)
                .map(|execution| &execution.action_results)
        );
    }
    let mut unrelated = Vec::new();
    for index in MEMBERS + 1..=MEMBERS + 2 {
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
            .start_agent_prompt_turn(&pane, "coordinate independently")
            .unwrap();
        unrelated.push(
            service
                .agent_turn_ledger()
                .turn(&started.turn_id)
                .unwrap()
                .clone(),
        );
    }
    let [unrelated_sender, unrelated_recipient] = unrelated.as_slice() else {
        unreachable!("fixture created two independent turns");
    };
    let noise_target = service
        .ensure_runtime_message_identity(
            "agent-cycle-noise-target",
            None,
            "worker",
            &[],
            current_unix_millis(),
        )
        .unwrap();
    let winner = turns.iter().min_by_key(|turn| &turn.agent_id).unwrap();
    let nonwinner = turns
        .iter()
        .position(|turn| turn.turn_id != winner.turn_id)
        .unwrap();

    for slice in 0..5 {
        let independent = send(
            &mut service,
            unrelated_sender,
            &unrelated_recipient.agent_id,
            true,
        );
        service
            .deliver_pending_runtime_agent_messages(current_unix_millis())
            .unwrap();
        // A real assistant execution owns the subsequently committed result.
        send(
            &mut service,
            unrelated_recipient,
            noise_target.agent_id.as_str(),
            false,
        );
        commit_independent_output(&mut service, unrelated_recipient, slice);
        let peer_id = AgentId::opaque(unrelated_recipient.agent_id.clone()).unwrap();
        let peer = service
            .message_service()
            .registered_identity(&peer_id)
            .unwrap()
            .clone();
        reply(
            &mut service,
            unrelated_sender,
            &peer,
            &format!("independent-reply-{slice}"),
            Some(&independent),
        );
        assert!(unrelated.iter().all(|turn| {
            service
                .agent_scheduler()
                .waiting_turn(&turn.turn_id)
                .is_none()
        }));

        let now = current_unix_millis();
        service
            .message_service_mut()
            .accept_at_with_scope(
                &noise_sender.agent_id,
                Envelope {
                    protocol: "mmp/1",
                    id: format!("cycle-noise-{slice}"),
                    message_type: "send".into(),
                    time: "fixture:noise".into(),
                    sender: noise_sender.clone(),
                    recipient: mez_agent::messaging::Recipient::Agent(
                        noise_target.agent_id.clone(),
                    ),
                    correlation_id: None,
                    ttl_ms: None,
                    content_type: "text/plain; charset=utf-8".into(),
                    payload: "unrelated work".into(),
                    extension_fields: vec![],
                },
                MessageScope::Session,
                now,
            )
            .unwrap();
        service.note_request_stall_settlement();
        if preempt && slice == 4 {
            let peer = AgentId::opaque(turns[(nonwinner + 1) % MEMBERS].agent_id.clone()).unwrap();
            let peer = service
                .message_service()
                .registered_identity(&peer)
                .unwrap()
                .clone();
            accept_reply(
                &mut service,
                &turns[nonwinner],
                &peer,
                "cycle-boundary-reply",
                Some(&requests[nonwinner]),
            );
        }
        assert_eq!(
            service.advance_request_cycle_scan(now).unwrap(),
            slice == 4 && !preempt,
            "slice {slice}"
        );
        let checks = service.request_cycle_successor_checks_for_test();
        assert!(checks <= 256, "slice {slice} checked {checks} edges");
        if slice == 3 {
            assert_eq!(
                checks, 256,
                "last validation slice must use the full budget"
            );
        }
    }
    assert_eq!(
        turns
            .iter()
            .filter(|turn| service.agent_provider_task_is_pending(&turn.turn_id))
            .count(),
        usize::from(!preempt)
    );
    assert_eq!(
        service.agent_provider_task_is_pending(&winner.turn_id),
        !preempt
    );
}

/// Commit distinct typed output through the real chronology boundary. The
/// synthetic shell result avoids spawning hundreds of additional processes.
fn commit_independent_output(
    service: &mut RuntimeSessionService,
    turn: &AgentTurnRecord,
    slice: usize,
) {
    let result = mez_agent::ActionResult::succeeded(
        turn,
        &AgentAction {
            id: format!("independent-output-{slice}"),
            payload: AgentActionPayload::ShellCommand {
                summary: "Read independent evidence".into(),
                command: "printf evidence".into(),
                interactive: false,
                stateful: false,
                timeout_ms: None,
            },
        },
        vec![],
        Some(
            serde_json::json!({
                "terminal_observation": {"combined_output_preview": format!("new evidence {slice}")}
            })
            .to_string(),
        ),
    );
    assert_eq!(
        service
            .commit_settled_action_results_context(&turn.turn_id, &[result])
            .unwrap(),
        1
    );
}
