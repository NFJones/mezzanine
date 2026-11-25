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

fn bound_history(conversation: &str) -> Arc<RuntimeAgentHistorySource> {
    let mut source = RuntimeAgentHistorySource::absent();
    Arc::make_mut(&mut source).work = Some(RuntimeAgentHistoryEpochWork {
        pending_capture_error: None,
        store: crate::storage::transcript::AgentTranscriptStore::new("continued-source-test"),
        inputs: super::super::RuntimeAgentHistoryEpochInputs {
            pane_id: "%1".into(),
            conversation_id: conversation.into(),
            ephemeral_source_entries: None,
            active_entries: Some(0),
            pending_entries: Default::default(),
        },
    });
    source
}

#[test]
fn continued_rows_keep_exact_images_and_defer_budget_failure_to_publication() {
    let mut owner = ReplayEpochContext::new(
        ReplayConversationId::new("continued-source-test").unwrap(),
        AgentContext::empty(),
    )
    .unwrap();
    owner
        .append_pending_peer("peer", "checked reference")
        .unwrap();
    let mut original = bound_history(owner.conversation_id().as_str());
    let mut fresh = checked_peer_source(&owner, "stopped-turn");
    Arc::make_mut(&mut fresh).work = original.work.clone();
    RuntimeAgentHistorySource::retain_continued_rows(
        &mut original,
        Some(&fresh),
        owner.context(),
        usize::MAX,
    )
    .unwrap();
    assert_eq!(
        original.continued_rows_for_publication().unwrap(),
        fresh.rows.as_ref()
    );

    for change_slot in [false, true] {
        let mut conflict = fresh.clone();
        let row = &mut Arc::make_mut(&mut Arc::make_mut(&mut conflict).rows)[0];
        if change_slot {
            row.sequence += 1;
        } else {
            row.created_at_unix_seconds += 1;
        }
        assert!(
            RuntimeAgentHistorySource::retain_continued_rows(
                &mut original,
                Some(&conflict),
                owner.context(),
                usize::MAX,
            )
            .is_err()
        );
        let continued = RuntimeAgentHistorySource::with_continued_sources(
            Some(original.clone()),
            Some(&conflict),
            owner.context(),
        )
        .unwrap()
        .unwrap();
        assert!(continued.continued_rows_for_publication().is_err());
    }
    let mut over_budget = bound_history(owner.conversation_id().as_str());
    RuntimeAgentHistorySource::retain_continued_rows(
        &mut over_budget,
        Some(&fresh),
        owner.context(),
        1,
    )
    .unwrap();
    assert!(over_budget.continued_rows.is_empty());
    assert!(over_budget.continued_rows_for_publication().is_err());

    RuntimeAgentHistorySource::retain_continued_rows(
        &mut original,
        None,
        &AgentContext::empty(),
        usize::MAX,
    )
    .unwrap();
    assert!(
        original
            .continued_rows_for_publication()
            .unwrap()
            .is_empty()
    );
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
        retained = RuntimeAgentHistorySource::with_continued_sources(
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
            RuntimeAgentHistorySource::with_continued_sources(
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
        retained = RuntimeAgentHistorySource::with_continued_sources(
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
