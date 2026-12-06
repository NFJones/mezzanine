//! Terminal custody through real acceptance, offers, ACKs and restoration.
//!
//! Tiny budgets prove outcomes remain reserved until exact-owner consumption
//! or finite expiration. No fixture treats lifecycle loss as delivery success.

use super::*;
use crate::messaging::DeliveryTerminalReason;

/// Builds a two-recipient occurrence with independently bounded custody.
fn fixture(
    ttl_ms: Option<u64>,
) -> (
    MessageService,
    SenderIdentity,
    Vec<SenderIdentity>,
    Envelope,
) {
    let mut service = MessageService::with_pending_limits(
        1,
        128,
        PendingDeliveryLimits {
            messages: 1,
            ..PendingDeliveryLimits::default()
        },
    )
    .unwrap();
    let sender = service.register_agent(None, None, "sender", vec![]);
    let recipients = (0..2)
        .map(|_| service.register_agent(None, None, "target", vec![]))
        .collect::<Vec<_>>();
    for recipient in &recipients {
        service.subscribe(&recipient.agent_id).unwrap();
    }
    let envelope = Envelope {
        protocol: MMP_PROTOCOL,
        id: "original".into(),
        message_type: "send".into(),
        time: "fixture".into(),
        sender: sender.clone(),
        recipient: Recipient::Role("target".into()),
        correlation_id: None,
        ttl_ms,
        content_type: "text/plain".into(),
        payload: "private original payload".into(),
        extension_fields: vec![],
    };
    service
        .accept_at_with_scope(
            &sender.agent_id,
            envelope.clone(),
            MessageScope::Session,
            10,
        )
        .unwrap();
    (service, sender, recipients, envelope)
}

/// Partial fanout ACK and exact retirement generate one typed disposition,
/// never two or a fabricated commit. Both live and restored owners conserve
/// the full reservation until that exact sender consumes it, then admit one.
#[test]
fn terminal_retirement_is_exact_reserved_and_consumable_after_restore() {
    let (mut source, sender, recipients, original) = fixture(None);
    let offered = source
        .receive_subscribed(&recipients[0].agent_id, 11, 10)
        .unwrap();
    source
        .advance_subscription(&recipients[0].agent_id, offered.messages[0].sequence)
        .unwrap();
    source.retire_agent_identity(&recipients[1].agent_id);
    for restore in [false, true] {
        let mut service = if restore {
            MessageService::from_snapshot_state_with_pending_limits(
                &source.snapshot_state().unwrap(),
                source.pending_limits,
            )
            .unwrap()
        } else {
            fixture(None).0
        };
        if !restore {
            service
                .receive_subscribed(&recipients[0].agent_id, 11, 10)
                .unwrap();
            service
                .advance_subscription(&recipients[0].agent_id, 1)
                .unwrap();
            service.retire_agent_identity(&recipients[1].agent_id);
        }
        assert_eq!(service.settle_delivery_outcomes_at(12).unwrap(), 1);
        assert_eq!(service.settle_delivery_outcomes_at(13).unwrap(), 0);
        let outcomes = service.delivery_outcomes_for(&sender.agent_id, 10).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].reason, DeliveryTerminalReason::RecipientRetired);
        assert_eq!(
            outcomes[0].recipient.recipient,
            recipients[1].agent_id.as_str()
        );
        assert_eq!(outcomes[0].observed_at_ms, 12);
        assert!(
            !serde_json::to_string(&outcomes[0])
                .unwrap()
                .contains(&original.payload)
        );
        assert!(
            service
                .delivery_outcomes_for(&recipients[0].agent_id, 10)
                .unwrap()
                .is_empty()
        );
        let before = service.snapshot_state().unwrap();
        let mut next = original.clone();
        next.id = "next".into();
        assert_eq!(
            service
                .accept_at_with_scope(&sender.agent_id, next.clone(), MessageScope::Session, 13)
                .unwrap_err()
                .kind(),
            MessageErrorKind::Capacity
        );
        assert_eq!(service.snapshot_state().unwrap(), before);
        assert_eq!(
            MessageService::from_snapshot_state_with_pending_limits(
                &before,
                service.pending_limits
            )
            .unwrap()
            .snapshot_state()
            .unwrap(),
            before
        );
        assert!(
            service
                .acknowledge_delivery_outcome(&recipients[0].agent_id, &outcomes[0])
                .is_err()
        );
        assert_eq!(service.snapshot_state().unwrap(), before);
        assert!(
            service
                .acknowledge_delivery_outcome(&sender.agent_id, &outcomes[0])
                .unwrap()
        );
        assert!(
            !service
                .acknowledge_delivery_outcome(&sender.agent_id, &outcomes[0])
                .unwrap()
        );
        assert!(
            service
                .delivery_outcomes_for(&sender.agent_id, 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            service
                .accept_at_with_scope(&sender.agent_id, next, MessageScope::Session, 13)
                .unwrap()
                .sequence,
            2
        );
    }
}

/// Expiry of the last written occurrence does not settle an earlier live one.
#[test]
fn written_prefix_waits_for_earlier_live_occurrence_after_endpoint_expiry() {
    let mut expanded = MessageService::with_limits(8, 4096);
    let source = expanded.register_agent(None, None, "sender", vec![]);
    let recipient = expanded
        .register_agent(None, None, "target", vec![])
        .agent_id;
    expanded.subscribe(&recipient).unwrap();
    let first = Envelope {
        protocol: MMP_PROTOCOL,
        id: "first".into(),
        message_type: "send".into(),
        time: "fixture".into(),
        sender: source.clone(),
        recipient: Recipient::Agent(recipient.clone()),
        correlation_id: None,
        ttl_ms: None,
        content_type: "text/plain".into(),
        payload: "original payload".into(),
        extension_fields: vec![],
    };
    let mut last = first.clone();
    last.id = "short-lived-endpoint".into();
    last.ttl_ms = Some(5);
    for mail in [first, last] {
        expanded
            .accept_at_with_scope(&source.agent_id, mail, MessageScope::Session, 10)
            .unwrap();
    }
    let written = expanded.receive_subscribed(&recipient, 11, 2).unwrap();
    assert_eq!(written.messages.len(), 2);
    let first = written.messages[0].sequence;
    let last = written.messages[1].sequence;
    assert_eq!(expanded.settle_delivery_outcomes_at(16).unwrap(), 1);
    assert!(
        expanded
            .recipient_has_unsettled_written_prefix(&recipient, last)
            .unwrap()
    );
    assert_eq!(
        expanded.subscription(&recipient).unwrap().last_sequence,
        written.cursor.last_sequence
    );
    expanded.advance_subscription(&recipient, first).unwrap();
    assert!(
        !expanded
            .recipient_has_unsettled_written_prefix(&recipient, last)
            .unwrap()
    );
    let outcomes = expanded.delivery_outcomes_for(&source.agent_id, 2).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].sequence, last);
    assert_eq!(outcomes[0].reason, DeliveryTerminalReason::Expired);
}

/// Expiry uses the established strict TTL boundary, pre-reserved slots and a
/// ten-minute first-observation horizon. Presence changes are not retirement;
/// rollback cannot revive mail or renew the horizon. Fully offered but not
/// acknowledged mail becomes an outcome, and subsequent ACK cannot erase it.
#[test]
fn terminal_expiry_is_bounded_without_fabricating_ack() {
    let (mut service, sender, recipients, _) = fixture(Some(5));
    service
        .update_presence(&recipients[0].agent_id, AgentPresenceStatus::Offline, 11)
        .unwrap();
    assert_eq!(service.settle_delivery_outcomes_at(15).unwrap(), 0);
    service
        .update_presence(&recipients[0].agent_id, AgentPresenceStatus::Available, 15)
        .unwrap();
    service
        .receive_subscribed(&recipients[0].agent_id, 15, 10)
        .unwrap();
    assert_eq!(service.settle_delivery_outcomes_at(16).unwrap(), 2);
    assert!(
        service
            .advance_subscription(&recipients[0].agent_id, 1)
            .is_err()
    );
    assert!(
        service
            .receive_subscribed(&recipients[0].agent_id, 14, 10)
            .unwrap()
            .messages
            .is_empty()
    );
    assert_eq!(service.settle_delivery_outcomes_at(14).unwrap(), 0);
    let outcomes = service.delivery_outcomes_for(&sender.agent_id, 1).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].reason, DeliveryTerminalReason::Expired);
    assert!(
        service.snapshot_state().unwrap().retained_messages[0]
            .acknowledged_recipients
            .as_ref()
            .unwrap()
            .is_empty()
    );
    service.settle_delivery_outcomes_at(600_015).unwrap();
    assert_eq!(service.pending.len(), 1);
    assert_eq!(
        service
            .delivery_outcomes_for(&sender.agent_id, 10)
            .unwrap()
            .len(),
        2
    );
    service.settle_delivery_outcomes_at(600_016).unwrap();
    assert!(service.pending.is_empty());
    assert!(
        service
            .delivery_outcomes_for(&sender.agent_id, 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        MessageService::from_snapshot_state(&service.snapshot_state().unwrap())
            .unwrap()
            .snapshot_state()
            .unwrap(),
        service.snapshot_state().unwrap()
    );
}

/// Reusing either opaque ID cannot acquire a former interval's mailbox or
/// terminal receipts. Invalid/forged consumption is fully non-mutating.
#[test]
fn terminal_outcomes_reject_reused_sender_and_recipient() {
    let (mut service, sender, recipients, _) = fixture(None);
    service.retire_agent_identity(&recipients[0].agent_id);
    service
        .ensure_agent_identity(recipients[0].clone(), 11)
        .unwrap();
    service
        .subscribe_from_retained_start(&recipients[0].agent_id)
        .unwrap();
    service.settle_delivery_outcomes_at(12).unwrap();
    let outcome = service
        .delivery_outcomes_for(&sender.agent_id, 10)
        .unwrap()
        .remove(0);
    assert!(
        service
            .receive_subscribed(&recipients[0].agent_id, 12, 10)
            .unwrap()
            .messages
            .is_empty()
    );
    let mut forged = outcome.clone();
    forged.observed_at_ms += 1;
    let before = service.snapshot_state().unwrap();
    assert!(
        service
            .acknowledge_delivery_outcome(&sender.agent_id, &forged)
            .is_err()
    );
    assert_eq!(service.snapshot_state().unwrap(), before);
    service.retire_agent_identity(&sender.agent_id);
    service.ensure_agent_identity(sender.clone(), 13).unwrap();
    service
        .subscribe_from_retained_start(&sender.agent_id)
        .unwrap();
    assert!(
        service
            .delivery_outcomes_for(&sender.agent_id, 10)
            .unwrap()
            .is_empty()
    );
    let before = service.snapshot_state().unwrap();
    assert!(
        service
            .acknowledge_delivery_outcome(&sender.agent_id, &outcome)
            .is_err()
    );
    assert_eq!(service.snapshot_state().unwrap(), before);
    assert_eq!(
        MessageService::from_snapshot_state(&before)
            .unwrap()
            .snapshot_state()
            .unwrap(),
        before
    );
}

/// Every restored terminal slot must have a genuine binding, exclusive ACK
/// state and reason-consistent TTL/retirement evidence. Sender intervals cannot
/// be replaced by the current floor of a later registration. A version downgrade
/// cannot hide newer authority, and no rejection mutates the live source owner.
#[test]
fn terminal_snapshot_rejects_contradictions_and_preserves_legacy_unknown_owner() {
    let (mut service, sender, recipients, _) = fixture(Some(5));
    service
        .receive_subscribed(&recipients[0].agent_id, 11, 10)
        .unwrap();
    service.settle_delivery_outcomes_at(16).unwrap();
    let before = service.snapshot_state().unwrap();
    let mut corruptions = Vec::new();
    let mut bad = before.clone();
    bad.retained_messages[0].terminal_recipients = None;
    corruptions.push(bad);
    let mut bad = before.clone();
    bad.retained_messages[0]
        .terminal_recipients
        .as_mut()
        .unwrap()
        .pop();
    corruptions.push(bad);
    let mut bad = before.clone();
    bad.retained_messages[0]
        .terminal_recipients
        .as_mut()
        .unwrap()[0]
        .as_mut()
        .unwrap()
        .observed_at_ms = 15;
    corruptions.push(bad);
    let mut bad = before.clone();
    bad.retained_messages[0]
        .terminal_recipients
        .as_mut()
        .unwrap()[0]
        .as_mut()
        .unwrap()
        .reason = DeliveryTerminalReason::RecipientRetired;
    corruptions.push(bad);
    let mut bad = before.clone();
    bad.retained_messages[0]
        .acknowledged_recipients
        .as_mut()
        .unwrap()
        .push(recipients[0].agent_id.to_string());
    corruptions.push(bad);
    let mut bad = before.clone();
    bad.retained_messages[0].sender_registered_after_sequence = Some(1);
    corruptions.push(bad);
    let mut bad = before.clone();
    bad.schema_version = 7;
    bad.sender_provenance = None;
    corruptions.push(bad);
    for bad in corruptions {
        let decoded: MessageServiceSnapshot =
            serde_json::from_slice(&serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(MessageService::from_snapshot_state(&decoded).is_err());
        assert_eq!(service.snapshot_state().unwrap(), before);
    }
    let (mut legacy_source, _, _, _) = fixture(None);
    legacy_source.retire_agent_identity(&sender.agent_id);
    let mut legacy = legacy_source.snapshot_state().unwrap();
    legacy.schema_version = 7;
    legacy.sender_provenance = None;
    for row in &mut legacy.retained_messages {
        row.terminal_recipients = None;
        row.sender_registered_after_sequence = None;
    }
    let mut upgraded = MessageService::from_snapshot_state(&legacy).unwrap();
    upgraded.ensure_agent_identity(sender.clone(), 11).unwrap();
    upgraded
        .subscribe_from_retained_start(&sender.agent_id)
        .unwrap();
    upgraded.retire_agent_identity(&recipients[0].agent_id);
    upgraded.settle_delivery_outcomes_at(12).unwrap();
    assert!(
        upgraded
            .delivery_outcomes_for(&sender.agent_id, 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        upgraded.snapshot_state().unwrap().retained_messages[0].sender_registered_after_sequence,
        None
    );
    assert_eq!(
        MessageService::from_snapshot_state(&upgraded.snapshot_state().unwrap())
            .unwrap()
            .snapshot_state()
            .unwrap(),
        upgraded.snapshot_state().unwrap()
    );
}

/// A terminal prefix may be crossed by a later genuinely offered ACK even if
/// the clock rolled back or the endpoint was offered earlier. The original
/// outcome remains reserved/visible and no ACK is invented for that prefix.
#[test]
fn terminal_prefix_does_not_block_later_real_commit() {
    let mut service = MessageService::with_pending_limits(
        1,
        128,
        PendingDeliveryLimits {
            messages: 2,
            ..PendingDeliveryLimits::default()
        },
    )
    .unwrap();
    let sender = service.register_agent(None, None, "sender", vec![]);
    let target = service.register_agent(None, None, "target", vec![]);
    service.subscribe(&target.agent_id).unwrap();
    let mut message = fixture(Some(5)).3;
    message.sender = sender.clone();
    service
        .accept_at_with_scope(&sender.agent_id, message.clone(), MessageScope::Session, 10)
        .unwrap();
    message.id = "later".into();
    message.ttl_ms = None;
    service
        .accept_at_with_scope(&sender.agent_id, message, MessageScope::Session, 11)
        .unwrap();
    service
        .receive_subscribed(&target.agent_id, 15, 10)
        .unwrap();
    assert_eq!(service.settle_delivery_outcomes_at(16).unwrap(), 1);
    service.advance_subscription(&target.agent_id, 2).unwrap();
    let snapshot = service.snapshot_state().unwrap();
    assert_eq!(snapshot.custody_messages.as_ref().unwrap().len(), 1);
    assert!(
        snapshot.custody_messages.as_ref().unwrap()[0]
            .acknowledged_recipients
            .as_ref()
            .unwrap()
            .is_empty()
    );
    let mut restored = MessageService::from_snapshot_state(&snapshot).unwrap();
    assert_eq!(restored.snapshot_state().unwrap(), snapshot);
    let outcome = restored
        .delivery_outcomes_for(&sender.agent_id, 10)
        .unwrap()
        .remove(0);
    restored
        .acknowledge_delivery_outcome(&sender.agent_id, &outcome)
        .unwrap();
    assert!(restored.pending.is_empty());
    assert!(
        restored
            .snapshot_state()
            .unwrap()
            .custody_messages
            .as_ref()
            .unwrap()
            .is_empty()
    );
}

/// Timer eligibility follows finite terminal work rather than ordinary pending
/// mail. A released partial-fanout receipt cannot keep an unrelated TTL-free
/// live obligation ticking; future TTL and its unconsumed horizon remain live
/// until maintenance releases them. Eligibility checks never mutate snapshots.
#[test]
fn terminal_maintenance_eligibility_is_finite_and_read_only() {
    let (mut service, sender, recipients, _) = fixture(None);
    assert_eq!(
        service.owned_pending_delivery_id(&sender.agent_id, 1),
        Some("original")
    );
    assert!(
        service
            .owned_pending_delivery_id(&recipients[0].agent_id, 1)
            .is_none()
    );
    let before = service.snapshot_state().unwrap();
    assert!(!service.needs_delivery_outcome_maintenance().unwrap());
    assert_eq!(before, service.snapshot_state().unwrap());
    service.retire_agent_identity(&recipients[0].agent_id);
    assert!(service.needs_delivery_outcome_maintenance().unwrap());
    service.settle_delivery_outcomes_at(12).unwrap();
    assert!(service.needs_delivery_outcome_maintenance().unwrap());
    let outcome = service
        .delivery_outcomes_for(&sender.agent_id, 100)
        .unwrap()
        .remove(0);
    service
        .acknowledge_delivery_outcome(&sender.agent_id, &outcome)
        .unwrap();
    assert!(!service.needs_delivery_outcome_maintenance().unwrap());

    let (mut expiring, _, _, _) = fixture(Some(10));
    assert!(expiring.needs_delivery_outcome_maintenance().unwrap());
    assert_eq!(expiring.settle_delivery_outcomes_at(20).unwrap(), 0);
    assert_eq!(expiring.settle_delivery_outcomes_at(21).unwrap(), 2);
    assert!(expiring.needs_delivery_outcome_maintenance().unwrap());
    expiring.settle_delivery_outcomes_at(600_021).unwrap();
    assert!(!expiring.needs_delivery_outcome_maintenance().unwrap());
    assert!(expiring.pending.is_empty());
}

/// Exact-occurrence inspection retains the same original-sender fence and
/// per-call limit as broad outcome queries. It cannot disclose a foreign row,
/// create offers, release custody or accept an unregistered caller merely
/// because that caller guesses the accepted sequence.
#[test]
fn terminal_exact_occurrence_query_preserves_owner_limit_and_custody() {
    let (mut service, sender, _, _) = fixture(Some(10));
    service.settle_delivery_outcomes_at(21).unwrap();
    let outsider = service.register_agent(None, None, "outsider", Vec::new());
    let before = service.snapshot_state().unwrap();
    assert_eq!(
        service
            .delivery_outcomes_for_occurrence(&sender.agent_id, 1, 100)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        service
            .delivery_outcomes_for_occurrence(&sender.agent_id, 1, 1)
            .unwrap()
            .len(),
        1
    );
    assert!(
        service
            .delivery_outcomes_for_occurrence(&sender.agent_id, 1, 0)
            .unwrap()
            .is_empty()
    );
    assert!(
        service
            .delivery_outcomes_for_occurrence(&sender.agent_id, 2, 100)
            .unwrap()
            .is_empty()
    );
    assert!(
        service
            .delivery_outcomes_for_occurrence(&outsider.agent_id, 1, 100)
            .unwrap()
            .is_empty()
    );
    assert_eq!(before, service.snapshot_state().unwrap());
    service.retire_agent_identity(&sender.agent_id);
    assert_eq!(
        service
            .delivery_outcomes_for_occurrence(&sender.agent_id, 1, 100)
            .unwrap_err()
            .kind(),
        MessageErrorKind::Forbidden
    );
}

/// Native retirement must acknowledge only proven offered occurrences, even
/// when an earlier offer never reached canonical context. Validation is atomic;
/// shared other-recipient custody survives, and captured snapshots can round
/// trip positive retired-interval ACKs without inventing a cumulative cursor.
#[test]
fn terminal_native_retirement_commits_exact_offers_without_claiming_prefix() {
    let (mut service, sender, recipients, mut envelope) = fixture(None);
    service.pending_limits.messages = 2;
    envelope.id = "second".into();
    service
        .accept_at_with_scope(&sender.agent_id, envelope, MessageScope::Session, 11)
        .unwrap();
    service
        .receive_subscribed(&recipients[0].agent_id, 11, 10)
        .unwrap();
    let before = service.snapshot_state().unwrap();
    for (recipient, sequences) in [
        (&recipients[0].agent_id, vec![2, 2]),
        (&recipients[0].agent_id, vec![3]),
        (&sender.agent_id, vec![2]),
        (&recipients[1].agent_id, vec![2]),
    ] {
        assert!(
            service
                .retire_agent_identity_with_committed_occurrences(recipient, &sequences)
                .is_err()
        );
        assert_eq!(before, service.snapshot_state().unwrap());
    }
    // A valid first slot must not commit when a later slot fails validation.
    let recipient = &recipients[0].agent_id;
    let registration = service.capture_sender_registration(recipient).unwrap();
    assert!(
        service
            .roll_resident_identity_with_committed_occurrences(recipient, &[2, 3], 11, true)
            .is_err()
    );
    assert!(service.sender_registration_is_current(&registration));
    assert_eq!(before, service.snapshot_state().unwrap());
    assert!(
        service
            .retire_agent_identity_with_committed_occurrences(&recipients[0].agent_id, &[2])
            .unwrap()
    );
    let snapshot = service.snapshot_state().unwrap();
    let mut restored =
        MessageService::from_snapshot_state_with_pending_limits(&snapshot, service.pending_limits)
            .unwrap();
    for owner in [&mut service, &mut restored] {
        assert_eq!(owner.settle_delivery_outcomes_at(12).unwrap(), 1);
        let outcomes = owner.delivery_outcomes_for(&sender.agent_id, 100).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].sequence, 1);
        assert_eq!(
            outcomes[0].recipient.recipient,
            recipients[0].agent_id.as_str()
        );
        assert_eq!(outcomes[0].reason, DeliveryTerminalReason::RecipientRetired);
        let unread = owner
            .receive_subscribed(&recipients[1].agent_id, 12, 10)
            .unwrap();
        assert_eq!(unread.messages.len(), 2);
        owner
            .advance_subscription(&recipients[1].agent_id, 2)
            .unwrap();
        assert_eq!(
            owner.pending.len(),
            1,
            "only the first unsatisfied recipient receipt remains charged"
        );
        owner
            .acknowledge_delivery_outcome(&sender.agent_id, &outcomes[0])
            .unwrap();
        assert!(owner.pending.is_empty());
    }
}

/// A native canonical commit can await an earlier cursor prefix after Stop or
/// context cleanup. Maintenance must expire genuinely uncommitted recipients,
/// preserve the exact own canonical offer, and reject forged protection before
/// making any terminal change. A later honest ACK then releases only its slot.
#[test]
fn terminal_native_commit_protection_is_exact_atomic_and_ttl_independent() {
    let (mut service, sender, recipients, _) = fixture(Some(10));
    service
        .receive_subscribed(&recipients[0].agent_id, 11, 10)
        .unwrap();
    let before = service.snapshot_state().unwrap();
    for claims in [
        vec![(sender.agent_id.clone(), 1)],
        vec![(recipients[0].agent_id.clone(), 2)],
        vec![
            (recipients[0].agent_id.clone(), 1),
            (recipients[1].agent_id.clone(), 1),
        ],
    ] {
        assert!(
            service
                .settle_delivery_outcomes_with_native_commits_at(21, &claims)
                .is_err()
        );
        assert_eq!(before, service.snapshot_state().unwrap());
    }
    assert_eq!(
        service
            .settle_delivery_outcomes_with_native_commits_at(
                21,
                &[(recipients[0].agent_id.clone(), 1)]
            )
            .unwrap(),
        1
    );
    service
        .advance_subscription(&recipients[0].agent_id, 1)
        .unwrap();
    let outcomes = service
        .delivery_outcomes_for(&sender.agent_id, 100)
        .unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(
        outcomes[0].recipient.recipient,
        recipients[1].agent_id.as_str()
    );
    assert_eq!(outcomes[0].reason, DeliveryTerminalReason::Expired);
    service
        .acknowledge_delivery_outcome(&sender.agent_id, &outcomes[0])
        .unwrap();
    assert!(service.pending.is_empty());
}

/// Already canonical native input waiting on a cursor must not consume the
/// fanout's first-message budget or be replayed before later genuine mail.
/// Transient exclusions preserve raw delivery/ACK state and apply only to the
/// exact offered recipient, not another recipient's shared obligation.
#[test]
fn terminal_native_fanout_exclusion_reaches_later_unread_occurrences() {
    let (mut service, sender, recipients, mut envelope) = fixture(None);
    service.pending_limits.messages = 2;
    service
        .receive_subscribed(&recipients[0].agent_id, 11, 1)
        .unwrap();
    envelope.id = "later-unread".into();
    service
        .accept_at_with_scope(&sender.agent_id, envelope, MessageScope::Session, 11)
        .unwrap();
    let batches = service
        .fanout_ready_excluding_native_commits(12, 1, &[(recipients[0].agent_id.clone(), 1)])
        .unwrap();
    let native = batches
        .iter()
        .find(|batch| batch.recipient == recipients[0].agent_id)
        .unwrap();
    let ordinary = batches
        .iter()
        .find(|batch| batch.recipient == recipients[1].agent_id)
        .unwrap();
    assert_eq!(native.batch.messages[0].sequence, 2);
    assert_eq!(ordinary.batch.messages[0].sequence, 1);
    assert_eq!(
        service
            .subscription(&recipients[0].agent_id)
            .unwrap()
            .last_sequence,
        0
    );
    assert_eq!(service.pending.len(), 2);
}

/// A canonical native input awaiting an earlier cursor is not finite TTL work
/// itself. After the genuinely uncommitted fanout receipt settles, that stable
/// protected input cannot keep the one-second terminal timer busy forever.
#[test]
fn terminal_native_proof_does_not_keep_expiry_timer_alive() {
    let (mut service, sender, recipients, _) = fixture(Some(10));
    service
        .receive_subscribed(&recipients[0].agent_id, 11, 1)
        .unwrap();
    let proof = [(recipients[0].agent_id.clone(), 1)];
    service
        .settle_delivery_outcomes_with_native_commits_at(21, &proof)
        .unwrap();
    let outcome = service
        .delivery_outcomes_for(&sender.agent_id, 100)
        .unwrap()
        .remove(0);
    service
        .acknowledge_delivery_outcome(&sender.agent_id, &outcome)
        .unwrap();
    assert!(
        !service
            .needs_delivery_outcome_maintenance_with_native_commits(&proof)
            .unwrap()
    );
    assert!(
        service
            .fanout_ready_excluding_native_commits(21, 100, &proof)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        service.pending.len(),
        1,
        "committed native input is retained until its cursor or registration settles"
    );
}

/// Audience inspection must prove the original sender and recipient intervals
/// without recording a delivery offer or changing canonical custody. Reusing
/// either registration must revoke that proof even with identical agent labels.
#[test]
fn pending_audience_inspection_is_read_only_and_registration_bound() {
    let (mut service, sender, recipients, _) = fixture(None);
    let before = service.snapshot_state().unwrap();
    assert!(service.owned_pending_delivery_targets(&sender.agent_id, 1, &recipients[0].agent_id));
    assert!(service.owned_pending_delivery_targets(&sender.agent_id, 1, &recipients[1].agent_id));
    assert!(!service.owned_pending_delivery_targets(
        &recipients[0].agent_id,
        1,
        &recipients[1].agent_id
    ));
    assert!(!service.owned_pending_delivery_targets(&sender.agent_id, 2, &recipients[0].agent_id));
    assert!(!service.owned_pending_delivery_targets(&sender.agent_id, 1, &sender.agent_id));
    assert_eq!(service.snapshot_state().unwrap(), before);
    service.retire_agent_identity(&recipients[0].agent_id);
    service
        .ensure_agent_identity(recipients[0].clone(), 11)
        .unwrap();
    assert!(!service.owned_pending_delivery_targets(&sender.agent_id, 1, &recipients[0].agent_id));
    assert!(service.owned_pending_delivery_targets(&sender.agent_id, 1, &recipients[1].agent_id));
    service.retire_agent_identity(&sender.agent_id);
    service.ensure_agent_identity(sender.clone(), 12).unwrap();
    assert!(!service.owned_pending_delivery_targets(&sender.agent_id, 1, &recipients[1].agent_id));
}
