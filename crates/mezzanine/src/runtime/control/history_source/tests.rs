//! Continued source provenance stays bounded to actual retained peer members.

use super::*;
use mez_agent::{
    AgentContext, ContextSourceKind, ReplayCompactionPreparation, ReplayConversationId,
    ReplayEpochContext, ReplayHeadPublication, ReplayTailPolicy, TranscriptEntry,
    transcript::{TranscriptContextEvent, TranscriptContextRecord},
};

fn checked_peer_source(
    owner: &ReplayEpochContext,
    producer: &str,
) -> Arc<RuntimeAgentHistorySource> {
    let event = owner.context().chronology().last().unwrap();
    let block = event.block();
    let row = TranscriptEntry {
        conversation_id: owner.conversation_id().as_str().into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::System,
        turn_id: producer.into(),
        agent_id: "original-agent".into(),
        pane_id: "original-pane".into(),
        content: TranscriptContextRecord::new(
            TranscriptContextEvent::prompt_boundary_with_event_sequence(
                block.source,
                event.sequence().get(),
                &block.label,
                &block.content,
            )
            .unwrap(),
            event.record(),
            None,
        )
        .unwrap()
        .to_transcript_content()
        .unwrap(),
    };
    let mut source = RuntimeAgentHistorySource::absent();
    Arc::make_mut(&mut source).rows = Arc::from([row]);
    source
}

#[test]
fn continued_peer_sources_prune_compacted_occurrences_and_refuse_changed_producer() {
    let mut owner = ReplayEpochContext::new(
        ReplayConversationId::new("continued-provenance").unwrap(),
        AgentContext::empty(),
    )
    .unwrap();
    let mut retained = RuntimeAgentHistorySource::absent();
    for iteration in 0..4 {
        let peer = owner
            .append_pending_peer("peer", "original reference")
            .unwrap();
        let id = owner
            .context()
            .chronology()
            .last()
            .unwrap()
            .record()
            .occurrence_id();
        let producer = format!("original-{iteration}");
        let fresh = checked_peer_source(&owner, &producer);
        retained = RuntimeAgentHistorySource::with_continued_peer_sources(
            Some(retained),
            Some(&fresh),
            owner.context(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(retained.peer_origins.len(), 1);
        assert_eq!(
            retained.peer_control_origin(id).unwrap().unwrap().0,
            producer
        );
        let foreign = checked_peer_source(&owner, "different-producer");
        assert!(
            RuntimeAgentHistorySource::with_continued_peer_sources(
                Some(retained.clone()),
                Some(&foreign),
                owner.context(),
            )
            .is_err()
        );
        owner.release_peer(peer).unwrap();
        let ReplayCompactionPreparation::Ready(plan) = owner
            .prepare_compaction(ReplayTailPolicy::new(500_000, 0).unwrap())
            .unwrap()
        else {
            panic!("released original must be selectable")
        };
        owner
            .publish_compaction(plan, ReplayHeadPublication::Summary("retired peer".into()))
            .unwrap();
        retained = RuntimeAgentHistorySource::with_continued_peer_sources(
            Some(retained),
            None,
            owner.context(),
        )
        .unwrap()
        .unwrap();
        assert!(
            retained.peer_origins.is_empty(),
            "covered producer must not accumulate"
        );
        assert!(retained.peer_control_origin(id).unwrap().is_none());
        assert!(
            owner
                .context()
                .chronology()
                .iter()
                .all(|event| event.block().source != ContextSourceKind::PeerMessage)
        );
    }
}
