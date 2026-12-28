//! Explicit wait cycles through genuine one-slot provider claims and parks.

use super::*;

/// The reverse request wakes the first waiter as ordinary mail, not as a
/// reply. Only after it reparks on its original ID do both directed edges
/// exist simultaneously. The cycle must offer exactly one original turn
/// without requiring another message or the 120-second stall deadline.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_cycle_elects_one_original_turn() {
    Box::pin(qualify_two_turn_cycle()).await;
}

/// Supplies the original requests through ordinary tracked send and wait.
async fn qualify_two_turn_cycle() {
    let (mut actor, first, second, mut claims, _) = Box::pin(actor_fixture_with_lifetime(
        1,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
    ))
    .await;
    let forward = Box::pin(request(&mut actor, &first, &second.agent_id, &mut claims)).await;
    Box::pin(park(&mut actor, &first, &forward, &mut claims)).await;
    let reverse = Box::pin(request(&mut actor, &second, &first.agent_id, &mut claims)).await;
    Box::pin(park(&mut actor, &second, &reverse, &mut claims)).await;
    assert_original_wait_offers(&actor, &first, 1);
    assert_original_wait_offers(&actor, &second, 0);

    let sequence = actor.service.message_service().next_message_sequence();
    let usage = actor.service.tracked_message_request_usage();
    Box::pin(step(
        &mut actor,
        &first,
        vec![AgentAction {
            id: "cycle-repark".into(),
            payload: AgentActionPayload::Wait {
                for_message: Some(forward.clone()),
                from_agent: None,
            },
        }],
        &mut claims,
    ))
    .await;

    let elected = if first.agent_id < second.agent_id {
        &first
    } else {
        &second
    };
    let waiting = if elected.turn_id == first.turn_id {
        &second
    } else {
        &first
    };
    assert_original_wait_offers(&actor, elected, 1);
    assert_original_wait_offers(&actor, waiting, 0);
    assert_eq!(
        actor.service.message_service().next_message_sequence(),
        sequence
    );
    assert_eq!(actor.service.tracked_message_request_usage(), usage);
    let result = &actor.service.agent_turn_executions()[&elected.turn_id].action_results[0];
    assert_eq!(result.status, mez_agent::ActionStatus::Succeeded);
    let receipt: serde_json::Value =
        serde_json::from_str(result.structured_content_json.as_deref().unwrap()).unwrap();
    assert_eq!(receipt["state"], "dependency_cycle");
    assert_eq!(receipt["dependency_satisfied"], false);
    assert_eq!(receipt["progress_witness"], false);
    let (elected_request, waiting_request) = if elected.turn_id == first.turn_id {
        (forward, reverse)
    } else {
        (reverse, forward)
    };
    let (resumed, _) = Box::pin(step(
        &mut actor,
        elected,
        vec![answer(waiting, waiting_request, "CYCLE_ANSWER_ONE")],
        &mut claims,
    ))
    .await;
    assert_eq!(resumed.turn.turn_id, elected.turn_id);
    assert_eq!(
        resumed
            .context
            .durable()
            .chronology()
            .iter()
            .filter(|event| { event.block().content.contains("dependency_cycle") })
            .count(),
        1,
    );
    Box::pin(park(&mut actor, elected, &elected_request, &mut claims)).await;
    assert_original_wait_offers(&actor, elected, 0);
    let (resumed, _) = Box::pin(step(
        &mut actor,
        waiting,
        vec![answer(elected, elected_request, "CYCLE_ANSWER_TWO")],
        &mut claims,
    ))
    .await;
    assert_reply_in_claim(&resumed, "CYCLE_ANSWER_ONE");
    Box::pin(step(
        &mut actor,
        waiting,
        vec![done("done", "used first answer")],
        &mut claims,
    ))
    .await;
    let (resumed, _) = Box::pin(step(
        &mut actor,
        elected,
        vec![done("done", "used second answer")],
        &mut claims,
    ))
    .await;
    assert_reply_in_claim(&resumed, "CYCLE_ANSWER_TWO");
    for turn in [elected, waiting] {
        assert_eq!(
            actor
                .service
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .unwrap()
                .state,
            AgentTurnState::Completed
        );
        assert_original_wait_offers(&actor, turn, 0);
    }
}

/// A real waiting claim exceeds the one-byte queue limit. Once capacity is
/// restored, a missing canonical context still prevents admission; restoring
/// the original context admits only the elected owner. Its next unchanged
/// park must leave both original turns waiting, with no send or consumption.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_cycle_retains_election_and_suppresses_unchanged_repark() {
    Box::pin(qualify_retained_election(false)).await;
}

/// Replacing one tracked request through a genuine send and reparking both
/// peers on the same directed relationship cannot renew the spent allowance.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_cycle_request_id_churn_is_not_progress() {
    Box::pin(qualify_retained_election(true)).await;
}

/// Drives refusal and recovery without firing the peer-delivery timer.
async fn qualify_retained_election(churn: bool) {
    let (mut actor, first, second, mut claims, _) = Box::pin(actor_fixture_with_lifetime(
        1,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
    ))
    .await;
    let forward = Box::pin(request(&mut actor, &first, &second.agent_id, &mut claims)).await;
    Box::pin(park(&mut actor, &first, &forward, &mut claims)).await;
    let reverse = Box::pin(request(&mut actor, &second, &first.agent_id, &mut claims)).await;
    Box::pin(park(&mut actor, &second, &reverse, &mut claims)).await;

    actor
        .service
        .configure_agent_scheduler_queue_limits(1, 1)
        .unwrap();
    let rejections = actor
        .service
        .agent_scheduler()
        .snapshot()
        .admission_rejections;
    let sequence = actor.service.message_service().next_message_sequence();
    let usage = actor.service.tracked_message_request_usage();
    Box::pin(park(&mut actor, &first, &forward, &mut claims)).await;
    let (elected, waiting, outgoing, incoming) = if first.agent_id < second.agent_id {
        (&first, &second, &forward, &reverse)
    } else {
        (&second, &first, &reverse, &forward)
    };
    assert_original_wait_offers(&actor, elected, 0);
    assert_original_wait_offers(&actor, waiting, 0);
    let refused = actor
        .service
        .agent_scheduler()
        .snapshot()
        .admission_rejections;
    assert!(
        refused > rejections,
        "cycle did not reach scheduler admission"
    );

    let context = actor
        .service
        .agent_turn_contexts_mut()
        .remove(&elected.turn_id)
        .unwrap();
    actor
        .service
        .configure_agent_scheduler_queue_limits(1, usize::MAX)
        .unwrap();
    actor.publish_request_cycle_offers();
    assert_original_wait_offers(&actor, elected, 0);
    assert_original_wait_offers(&actor, waiting, 0);
    assert_eq!(
        actor.service.agent_turn_executions()[&elected.turn_id].action_results[0].status,
        mez_agent::ActionStatus::Running
    );
    assert!(
        actor
            .service
            .agent_turn_contexts_mut()
            .insert(elected.turn_id.clone(), context)
            .is_none()
    );
    actor.service.note_request_stall_settlement();
    actor.publish_request_cycle_offers();
    assert_original_wait_offers(&actor, elected, 1);
    assert_original_wait_offers(&actor, waiting, 0);
    assert_eq!(
        actor
            .service
            .agent_scheduler()
            .snapshot()
            .admission_rejections,
        refused
    );

    assert_eq!(
        actor.service.message_service().next_message_sequence(),
        sequence
    );
    assert_eq!(actor.service.tracked_message_request_usage(), usage);
    let (sequence, usage) = if churn {
        let replacement =
            Box::pin(request(&mut actor, elected, &waiting.agent_id, &mut claims)).await;
        assert_ne!(&replacement, outgoing);
        let sequence = actor.service.message_service().next_message_sequence();
        let usage = actor.service.tracked_message_request_usage();
        Box::pin(park(&mut actor, elected, &replacement, &mut claims)).await;
        Box::pin(park(&mut actor, waiting, incoming, &mut claims)).await;
        (sequence, usage)
    } else {
        Box::pin(park(&mut actor, elected, outgoing, &mut claims)).await;
        (sequence, usage)
    };
    actor.publish_request_cycle_offers();
    assert_original_wait_offers(&actor, elected, 0);
    assert_original_wait_offers(&actor, waiting, 0);
    assert_eq!(
        actor.service.message_service().next_message_sequence(),
        sequence
    );
    assert_eq!(actor.service.tracked_message_request_usage(), usage);
}

/// The refused election cannot resume a paused owner. With both members held,
/// neither wakes; Stop then retires the original edge without a cycle offer.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_cycle_respects_pause_and_stop() {
    Box::pin(qualify_paused_cycle(false)).await;
}

/// A paused elected owner loses eligibility before admission. The other
/// member can take over the retained election without bypassing the pause.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_cycle_transfers_to_eligible_owner() {
    Box::pin(qualify_paused_cycle(true)).await;
}

/// Closes a real ring under queue refusal before changing human eligibility.
async fn qualify_paused_cycle(transfer: bool) {
    let (mut actor, first, second, mut claims, primary) = Box::pin(actor_fixture_with_lifetime(
        1,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
    ))
    .await;
    let forward = Box::pin(request(&mut actor, &first, &second.agent_id, &mut claims)).await;
    Box::pin(park(&mut actor, &first, &forward, &mut claims)).await;
    let reverse = Box::pin(request(&mut actor, &second, &first.agent_id, &mut claims)).await;
    Box::pin(park(&mut actor, &second, &reverse, &mut claims)).await;
    actor
        .service
        .configure_agent_scheduler_queue_limits(1, 1)
        .unwrap();
    let rejected = actor
        .service
        .agent_scheduler()
        .snapshot()
        .admission_rejections;
    Box::pin(park(&mut actor, &first, &forward, &mut claims)).await;
    assert!(
        actor
            .service
            .agent_scheduler()
            .snapshot()
            .admission_rejections
            > rejected
    );
    let (chosen, other) = if first.agent_id < second.agent_id {
        (&first, &second)
    } else {
        (&second, &first)
    };
    let target = actor
        .service
        .capture_agent_lifecycle_target(&primary, &chosen.pane_id)
        .unwrap();
    actor
        .service
        .pause_agent_lifecycle_target(&primary, &target)
        .unwrap();
    if !transfer {
        let other_target = actor
            .service
            .capture_agent_lifecycle_target(&primary, &other.pane_id)
            .unwrap();
        actor
            .service
            .pause_agent_lifecycle_target(&primary, &other_target)
            .unwrap();
    }
    actor
        .service
        .configure_agent_scheduler_queue_limits(1, usize::MAX)
        .unwrap();
    for _ in 0..2 {
        actor.publish_request_cycle_offers();
        assert_original_wait_offers(&actor, chosen, 0);
        assert_original_wait_offers(&actor, other, usize::from(transfer));
    }
    if transfer {
        let claim = Box::pin(claim(&mut actor, other)).await;
        assert!(claims.insert(claim.claim_generation));
        assert!(
            claim
                .context
                .durable()
                .blocks()
                .iter()
                .any(|block| block.content.contains("dependency_cycle"))
        );
    } else {
        let target = actor
            .service
            .capture_agent_lifecycle_target(&primary, &chosen.pane_id)
            .unwrap();
        actor
            .service
            .interrupt_agent_lifecycle_target(&primary, &target)
            .unwrap();
        actor.publish_request_cycle_offers();
        assert!(
            actor
                .service
                .request_stall_park_time_for_test(&chosen.turn_id)
                .is_none()
        );
        assert_original_wait_offers(&actor, chosen, 0);
    }
}

/// A matching reply accepted during scheduler refusal preempts the entire ring,
/// even before its canonical mail can be committed to the waiting requester.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_cycle_yields_to_pending_reply() {
    Box::pin(qualify_pending_reply()).await;
}

/// Supplies the answer via authenticated acceptance, independently of the
/// parked provider, and observes the original wait's subsequent handoff.
async fn qualify_pending_reply() {
    use mez_agent::messaging::{Envelope, MessageScope, Recipient};

    let (mut actor, first, second, mut claims, _) = Box::pin(actor_fixture_with_lifetime(
        1,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
    ))
    .await;
    let forward = Box::pin(request(&mut actor, &first, &second.agent_id, &mut claims)).await;
    Box::pin(park(&mut actor, &first, &forward, &mut claims)).await;
    let reverse = Box::pin(request(&mut actor, &second, &first.agent_id, &mut claims)).await;
    Box::pin(park(&mut actor, &second, &reverse, &mut claims)).await;
    actor
        .service
        .configure_agent_scheduler_queue_limits(1, 1)
        .unwrap();
    let rejected = actor
        .service
        .agent_scheduler()
        .snapshot()
        .admission_rejections;
    Box::pin(park(&mut actor, &first, &forward, &mut claims)).await;
    assert!(
        actor
            .service
            .agent_scheduler()
            .snapshot()
            .admission_rejections
            > rejected
    );

    let (requester, responder, request) = if first.agent_id < second.agent_id {
        (&second, &first, reverse)
    } else {
        (&first, &second, forward)
    };
    let sender_id = AgentId::opaque(responder.agent_id.clone()).unwrap();
    let sender = actor
        .service
        .message_service()
        .registered_identity(&sender_id)
        .unwrap()
        .clone();
    let now = async_runtime_current_unix_millis();
    actor
        .service
        .message_service_mut()
        .accept_at_with_scope(
            &sender_id,
            Envelope {
                protocol: "mmp/1",
                id: "cycle-pending-authenticated-reply".into(),
                message_type: "send".into(),
                time: format!("fixture:{now}"),
                sender,
                recipient: Recipient::Agent(AgentId::opaque(requester.agent_id.clone()).unwrap()),
                correlation_id: Some(request),
                ttl_ms: None,
                content_type: "text/plain; charset=utf-8".into(),
                payload: "CYCLE_PENDING_REAL_ANSWER".into(),
                extension_fields: Vec::new(),
            },
            MessageScope::Session,
            now,
        )
        .unwrap();
    actor
        .service
        .configure_agent_scheduler_queue_limits(1, usize::MAX)
        .unwrap();
    actor.publish_request_cycle_offers();
    assert_original_wait_offers(&actor, requester, 0);
    assert_original_wait_offers(&actor, responder, 0);

    actor
        .service
        .deliver_pending_runtime_agent_messages(now)
        .unwrap();
    Box::pin(settle_provider_work(&mut actor)).await;
    let (dispatch, _) = Box::pin(step(
        &mut actor,
        requester,
        vec![done("done", "used authoritative reply")],
        &mut claims,
    ))
    .await;
    assert_reply_in_claim(&dispatch, "CYCLE_PENDING_REAL_ANSWER");
    assert!(
        !dispatch
            .context
            .durable()
            .blocks()
            .iter()
            .any(|block| { block.content.contains("dependency_cycle") })
    );
    // Completing the requester can settle the responder's independent wait
    // through the normal lifecycle path. It must not spend the old election.
    assert!(
        !actor.service.agent_turn_contexts()[&responder.turn_id]
            .blocks()
            .iter()
            .any(|block| block.content.contains("dependency_cycle"))
    );
}

/// The one-slot actor closes A → B → C → A only after A reparks on its
/// original request. One elected continuation starts a chain of authenticated
/// replies; all three provider turns finish without another recovery offer.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_cycle_completes_three_original_turns() {
    Box::pin(qualify_three_turn_cycle()).await;
}

/// Creates the third persistent peer through ordinary provider spawn policy.
async fn qualify_three_turn_cycle() {
    let (mut actor, first, second, mut claims, _) = Box::pin(actor_fixture_with_lifetime(
        1,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
    ))
    .await;
    let forward = Box::pin(request(&mut actor, &first, &second.agent_id, &mut claims)).await;
    Box::pin(park(&mut actor, &first, &forward, &mut claims)).await;
    Box::pin(step(
        &mut actor,
        &second,
        vec![AgentAction {
            id: "third-peer".into(),
            payload: AgentActionPayload::SpawnAgent {
                role: "default".into(),
                placement: "new-window".into(),
                cooperation_mode: "explore-only".into(),
                read_scopes: None,
                write_scopes: None,
                session_mode: None,
                size: None,
                reasoning_effort: None,
                lifetime: mez_agent::SubagentLifetime::Persistent,
                objective: Some("answer a tracked request".into()),
                task_prompt: "coordinate with the original peers".into(),
            },
        }],
        &mut claims,
    ))
    .await;
    let third = actor
        .service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id != first.turn_id && turn.turn_id != second.turn_id)
        .unwrap()
        .clone();
    assert!(
        actor
            .service
            .validate_native_agent_surface_startup(&third.pane_id)
            .unwrap()
    );
    actor.service.set_pane_approval_policy_override(
        &third.pane_id,
        Some(mez_agent::ApprovalPolicy::AutoAllow),
    );
    let middle = Box::pin(request(&mut actor, &second, &third.agent_id, &mut claims)).await;
    Box::pin(park(&mut actor, &second, &middle, &mut claims)).await;
    assert_original_wait_offers(&actor, &first, 0);
    let closing = Box::pin(request(&mut actor, &third, &first.agent_id, &mut claims)).await;
    Box::pin(park(&mut actor, &third, &closing, &mut claims)).await;
    assert_original_wait_offers(&actor, &first, 1);
    assert_original_wait_offers(&actor, &second, 0);
    assert_original_wait_offers(&actor, &third, 0);

    let turns = [&first, &second, &third];
    let requests = [forward, middle, closing];
    let usage = actor.service.tracked_message_request_usage();
    let sequence = actor.service.message_service().next_message_sequence();
    Box::pin(step(
        &mut actor,
        &first,
        vec![AgentAction {
            id: "cycle-repark".into(),
            payload: AgentActionPayload::Wait {
                for_message: Some(requests[0].clone()),
                from_agent: None,
            },
        }],
        &mut claims,
    ))
    .await;
    let winner = (0..3).min_by_key(|&i| &turns[i].agent_id).unwrap();
    for (i, turn) in turns.iter().enumerate() {
        assert_original_wait_offers(&actor, turn, usize::from(i == winner));
    }
    assert_eq!(actor.service.tracked_message_request_usage(), usage);
    assert_eq!(
        actor.service.message_service().next_message_sequence(),
        sequence
    );

    let mut current = winner;
    let mut expected = None;
    for text in ["RING_ANSWER_ONE", "RING_ANSWER_TWO", "RING_ANSWER_THREE"] {
        let predecessor = (current + 2) % 3;
        let (dispatch, _) = Box::pin(step(
            &mut actor,
            turns[current],
            vec![answer(
                turns[predecessor],
                requests[predecessor].clone(),
                text,
            )],
            &mut claims,
        ))
        .await;
        assert_eq!(dispatch.turn.turn_id, turns[current].turn_id);
        if let Some(reply) = expected {
            assert_reply_in_claim(&dispatch, reply);
            Box::pin(step(
                &mut actor,
                turns[current],
                vec![done("done", "used ring answer")],
                &mut claims,
            ))
            .await;
        } else {
            assert_eq!(
                dispatch
                    .context
                    .durable()
                    .chronology()
                    .iter()
                    .filter(|event| event.block().content.contains("dependency_cycle"))
                    .count(),
                1
            );
            Box::pin(park(
                &mut actor,
                turns[current],
                &requests[current],
                &mut claims,
            ))
            .await;
        }
        expected = Some(text);
        current = predecessor;
    }
    let (dispatch, _) = Box::pin(step(
        &mut actor,
        turns[winner],
        vec![done("done", "used final ring answer")],
        &mut claims,
    ))
    .await;
    assert_reply_in_claim(&dispatch, expected.unwrap());
    for turn in turns {
        assert_eq!(
            actor
                .service
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .unwrap()
                .state,
            AgentTurnState::Completed
        );
        assert_original_wait_offers(&actor, turn, 0);
    }
}

/// Sends an ordinary authenticated reply to the exact accepted request.
fn answer(turn: &mez_agent::AgentTurnRecord, request: String, text: &str) -> AgentAction {
    let mut action = send("answer", &turn.agent_id, text);
    if let AgentActionPayload::SendMessage { correlation_id, .. } = &mut action.payload {
        *correlation_id = Some(request);
    }
    action
}

/// Checks both canonical mail and the authenticated handoff on a real claim.
fn assert_reply_in_claim(dispatch: &crate::runtime::RuntimeAgentProviderDispatch, text: &str) {
    let blocks = dispatch.context.durable().blocks();
    assert!(blocks.iter().any(
        |block| block.source == mez_agent::ContextSourceKind::PeerMessage
            && block.content.contains(text)
    ));
    assert!(blocks.iter().any(
        |block| block.source == mez_agent::ContextSourceKind::PeerMessage
            && block.content.contains("state=reply")
    ));
}
