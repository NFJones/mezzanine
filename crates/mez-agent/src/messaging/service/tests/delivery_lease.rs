//! A socket incarnation is not a second delivery target. Only the original
//! recipient's slot survives between attachments, not its transport authority.
use super::*;

#[test]
fn delivery_lease_preserves_fanout_expiry_and_cold_retirement() {
    let mut service = MessageService::default();
    let sender = service.register_agent(None, None, "sender", vec![]);
    let sibling = service.register_agent(None, None, "receiver", vec![]);
    service.subscribe(&sibling.agent_id).unwrap();
    let socket = service.register_agent(None, None, "receiver", vec![]);
    service.subscribe(&socket.agent_id).unwrap();
    let (lease, _) = service
        .attach_delivery_transport(&socket.agent_id, None, 10)
        .unwrap();
    let target = lease.agent_id();
    let mail = |id: &str, ttl_ms| Envelope {
        protocol: MMP_PROTOCOL,
        id: id.into(),
        message_type: "send".into(),
        time: "runtime:10".into(),
        sender: sender.clone(),
        recipient: Recipient::Role("receiver".into()),
        correlation_id: None,
        ttl_ms,
        content_type: "text/plain; charset=utf-8".into(),
        payload: "same".into(),
        extension_fields: vec![],
    };
    for (id, ttl) in [("short", Some(10)), ("long", None)] {
        let accepted = service
            .accept_at_with_scope(&sender.agent_id, mail(id, ttl), MessageScope::Session, 10)
            .unwrap();
        assert_eq!(accepted.queued_recipients, 2);
    }
    assert!(service.subscription(&socket.agent_id).is_none());
    let batch = service.fanout_ready_for(target, 11, 1).unwrap().unwrap();
    assert_eq!(batch.batch.messages[0].envelope.id, "short");
    service
        .update_presence(target, AgentPresenceStatus::Offline, 12)
        .unwrap();
    service
        .retire_fresh_observational_identity(&socket.agent_id)
        .unwrap();
    assert!(service.fanout_ready_for(target, 13, 2).unwrap().is_none());
    let siblings = service.fanout_ready(13, 2);
    assert_eq!(siblings.len(), 1);
    assert_eq!(siblings[0].recipient, sibling.agent_id);
    service.acknowledge_fanout_batch(&siblings[0]).unwrap();
    assert_eq!(service.subscription(target).unwrap().last_sequence, 0);
    assert_eq!(service.settle_delivery_outcomes_at(15).unwrap(), 0);
    let snapshot = service.snapshot_state().unwrap();
    let mut cold = MessageService::from_snapshot_state(&snapshot).unwrap();
    assert!(cold.registered_identity(target).is_none());
    assert!(!cold.sender_registration_is_current(&lease));
    assert_eq!(cold.settle_delivery_outcomes_at(15).unwrap(), 2);
    assert_eq!(
        cold.subscription(&sibling.agent_id).unwrap().last_sequence,
        2
    );
    let next = service.register_agent(None, None, "receiver", vec![]);
    service.subscribe(&next.agent_id).unwrap();
    let (resumed, cursor) = service
        .attach_delivery_transport(&next.agent_id, Some(&lease), 21)
        .unwrap();
    assert_eq!(resumed.agent_id(), target);
    assert_eq!(cursor.last_sequence, 0);
    // Do not extend the replacement's cumulative ACK over an old, expired
    // offer before the original sender's terminal outcome is recorded.
    assert!(service.fanout_ready_for(target, 21, 2).unwrap().is_none());
    assert_eq!(service.settle_delivery_outcomes_at(21).unwrap(), 1);
    let batch = service.fanout_ready_for(target, 21, 2).unwrap().unwrap();
    assert_eq!(batch.batch.messages.len(), 1);
    assert_eq!(batch.batch.messages[0].envelope.id, "long");
    service.acknowledge_fanout_batch(&batch).unwrap();
    let outcomes = service.delivery_outcomes_for(&sender.agent_id, 10).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].reason, DeliveryTerminalReason::Expired);
    assert_eq!(outcomes[0].recipient.recipient, target.as_str());
}
