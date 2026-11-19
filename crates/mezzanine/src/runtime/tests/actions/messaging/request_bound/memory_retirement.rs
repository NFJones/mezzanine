//! Memory receives release only their original protection after cursor and
//! scheduler handoff; transport acceptance or presentation alone is not enough.

use super::*;

fn enable_replay(service: &mut RuntimeSessionService, turn: &AgentTurnRecord) {
    let context = service.agent_turn_contexts()[&turn.turn_id].clone();
    if !context.has_replay_owner() {
        let owner = mez_agent::ReplayEpochContext::new(
            mez_agent::ReplayConversationId::new(&turn.conversation_id).unwrap(),
            context,
        )
        .unwrap();
        service
            .agent_turn_contexts_mut()
            .insert(turn.turn_id.clone(), owner.into_owned_context());
    }
    assert!(!service.native_input_storage_required());
}

fn peer_sequence(
    service: &RuntimeSessionService,
    turn: &AgentTurnRecord,
    name: &str,
) -> mez_agent::ContextEventSequence {
    service.agent_turn_contexts()[&turn.turn_id]
        .chronology()
        .iter()
        .find(|event| {
            event.block().source == mez_agent::ContextSourceKind::PeerMessage
                && event.block().label.contains(name)
        })
        .unwrap()
        .sequence()
}

/// A real full scheduler queue may settle the cursor and display but must keep
/// the exact source pinned until the original parked wait is actually resumed.
#[test]
fn memory_peer_retirement_waits_for_scheduler_capacity() {
    let (mut service, parent, peer) = fixture();
    enable_replay(&mut service, &parent);
    execute(
        &mut service,
        &parent,
        AgentAction {
            id: "ordinary-wait".into(),
            payload: AgentActionPayload::Wait {
                for_message: None,
                from_agent: None,
            },
        },
    );
    service
        .configure_agent_scheduler_queue_limits(1, usize::MAX)
        .unwrap();
    service
        .agent_scheduler_mut()
        .enqueue(ScheduledWork {
            turn_id: "memory-capacity-holder".into(),
            conversation_id: "memory-capacity-holder".into(),
            agent_id: "agent-memory-capacity-holder".into(),
            pane_id: None,
            kind: mez_agent::ScheduledWorkKind::BackgroundTask,
        })
        .unwrap();
    let delivered = reply(&mut service, &parent, &peer, "memory-backpressure", None);
    let sequence = peer_sequence(&service, &parent, "memory-backpressure");
    assert_eq!(
        service
            .message_service()
            .subscription(&AgentId::opaque(&parent.agent_id).unwrap())
            .unwrap()
            .last_sequence,
        delivered
    );
    for _ in 0..2 {
        service
            .deliver_pending_runtime_agent_messages(current_unix_millis())
            .unwrap();
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&parent.turn_id)
                .unwrap()
                .state,
            AgentTurnState::Blocked
        );
        assert!(service.agent_turn_contexts()[&parent.turn_id].peer_message_is_pending(sequence));
    }
    service
        .agent_scheduler_mut()
        .cancel("memory-capacity-holder")
        .unwrap();
    service
        .deliver_pending_runtime_agent_messages(current_unix_millis())
        .unwrap();
    assert_eq!(
        service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Running
    );
    assert!(!service.agent_turn_contexts()[&parent.turn_id].peer_message_is_pending(sequence));
    assert_eq!(
        service.agent_turn_contexts()[&parent.turn_id]
            .chronology()
            .iter()
            .filter(|event| event.sequence() == sequence)
            .count(),
        1
    );
    finish(&mut service, &parent);
}

/// A fault after canonical storage cannot retire before the genuine cursor
/// advance. Retry must release that same occurrence without appending a copy.
#[test]
fn memory_peer_retirement_survives_partial_receive_once() {
    let (mut service, parent, peer) = fixture();
    enable_replay(&mut service, &parent);
    finish(&mut service, &parent);
    let delivered = accept_reply(&mut service, &parent, &peer, "memory-partial", None);
    service.fail_next_peer_message_receive_after_context_storage_for_tests();
    assert!(
        service
            .deliver_pending_runtime_agent_messages(current_unix_millis())
            .is_err()
    );
    let parent = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.agent_id == parent.agent_id && turn.turn_id != parent.turn_id)
        .unwrap()
        .clone();
    assert!(service.agent_turn_contexts()[&parent.turn_id].has_replay_owner());
    let sequence = peer_sequence(&service, &parent, "memory-partial");
    assert!(service.agent_turn_contexts()[&parent.turn_id].peer_message_is_pending(sequence));
    let recipient = AgentId::opaque(&parent.agent_id).unwrap();
    assert_ne!(
        service
            .message_service()
            .subscription(&recipient)
            .unwrap()
            .last_sequence,
        delivered
    );
    service
        .deliver_pending_runtime_agent_messages(current_unix_millis())
        .unwrap();
    assert_eq!(
        service
            .message_service()
            .subscription(&recipient)
            .unwrap()
            .last_sequence,
        delivered
    );
    assert!(!service.agent_turn_contexts()[&parent.turn_id].peer_message_is_pending(sequence));
    assert_eq!(
        service.agent_turn_contexts()[&parent.turn_id]
            .chronology()
            .iter()
            .filter(|event| event.block().label.contains("memory-partial"))
            .count(),
        1
    );
    finish(&mut service, &parent);
}
