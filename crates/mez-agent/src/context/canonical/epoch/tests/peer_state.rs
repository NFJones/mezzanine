//! Qualified peer state is descriptive retention, not transport or task rights.

use super::*;

#[test]
fn peer_state_typed_suffix_keeps_unknown_ancestry_until_qualified_control() {
    let mut base = owner();
    base.append_fact("old", "covered original").unwrap();
    let frozen = plan(&base);
    base.publish_compaction(frozen, ReplayHeadPublication::Summary("prior head".into()))
        .unwrap();
    let mut producer = base.clone();
    let peer = producer
        .append_pending_peer("peer", "actual later peer")
        .unwrap();
    producer.release_peer(peer).unwrap();
    let state = producer.peer_states().unwrap().pop().unwrap();
    let event = producer.context().chronology().last().unwrap();
    let mut body = base.into_owned_context();
    body.append_imported_replay_arrivals(
        vec![event.block().clone()],
        &[(0, event.record())],
        &[],
        &[(0, peer)],
    )
    .unwrap();
    let mut imported = ReplayEpochContext::from_owned_context(
        ReplayConversationId::new("conversation-a").unwrap(),
        body,
    )
    .unwrap();
    assert!(imported.context().peer_message_is_pending(peer));
    assert!(
        imported.peer_states().unwrap().is_empty(),
        "passive import cannot invent producer intervals"
    );
    imported.restore_peer_state(&state).unwrap();
    assert!(!imported.context().peer_message_is_pending(peer));
}

#[test]
fn peer_state_reprotection_rejects_old_release_and_cold_export_has_no_claim() {
    let mut source = owner();
    let peer = source
        .append_pending_peer("peer", "untrusted original")
        .unwrap();
    source.release_peer(peer).unwrap();
    let released = source.peer_states().unwrap().pop().unwrap();
    let cold = ReplayEpochContext::from_checkpoint(
        source.conversation_id().clone(),
        source.checkpoint().unwrap(),
        AgentContext::empty(),
    )
    .unwrap();
    assert!(cold.peer_states().unwrap().is_empty());
    let earlier = source.clone();
    let mut body = source.into_owned_context();
    body.retain_pending_peer_message(peer).unwrap();
    let mut renewed = ReplayEpochContext::from_owned_context(
        ReplayConversationId::new("conversation-a").unwrap(),
        body,
    )
    .unwrap();
    assert!(!renewed.restore_peer_state(&released).unwrap());
    assert!(renewed.context().peer_message_is_pending(peer));
    assert!(earlier.validate_source_extension(&renewed).is_err());
    renewed.release_peer(peer).unwrap();
    let latest = renewed.peer_states().unwrap().pop().unwrap();
    assert_ne!(latest, released);
    let wire = crate::transcript::TranscriptPeerStateRecord::new(latest.clone())
        .unwrap()
        .to_transcript_content()
        .unwrap();
    assert_eq!(
        crate::transcript::TranscriptPeerStateRecord::from_transcript_content(&wire)
            .unwrap()
            .unwrap()
            .state(),
        &latest
    );
    assert!(
        crate::transcript::TranscriptContextRecord::from_transcript_content(&wire)
            .unwrap()
            .is_none()
    );
    assert!(!crate::transcript::TranscriptContextRecord::has_stable_snapshot(&wire).unwrap());
    assert!(
        crate::transcript::TranscriptPeerStateRecord::from_transcript_content(
            &wire.replace("\"pending\":false", "\"pending\":false,\"foreign\":1")
        )
        .is_err()
    );
}
