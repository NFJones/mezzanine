//! Cross-turn peer release bookkeeping against the original archive.

use super::*;
use crate::runtime::persistence::RuntimeTranscriptNextSequence;
use crate::storage::transcript::replay_epoch::qualify_peer_controls;
use crate::storage::transcript::{AgentTranscriptStore, TranscriptAppendBatch};
use mez_agent::transcript::{TranscriptContextRecord, TranscriptPeerStateRecord};
use mez_agent::{AgentContext, ReplayConversationId, ReplayEpochContext};

const CID: &str = "cross-turn-peer";

struct Directory(std::path::PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "mez-peer-bookkeeping-{}",
            new_token_usage_event_id()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn original_peer() -> (
    ReplayEpochContext,
    mez_agent::ContextEventSequence,
    TranscriptEntry,
) {
    let mut owner = ReplayEpochContext::new(
        ReplayConversationId::new(CID).unwrap(),
        AgentContext::empty(),
    )
    .unwrap();
    let sequence = owner
        .append_pending_peer("peer", "untrusted reference")
        .unwrap();
    let occurrence = owner.context().chronology().last().unwrap();
    let block = occurrence.block();
    let row = TranscriptEntry {
        conversation_id: CID.into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::System,
        turn_id: "original-turn".into(),
        agent_id: "recipient".into(),
        pane_id: "%1".into(),
        content: TranscriptContextRecord::new(
            TranscriptContextEvent::prompt_boundary_with_event_sequence(
                block.source,
                sequence.get(),
                &block.label,
                &block.content,
            )
            .unwrap(),
            occurrence.record(),
            None,
        )
        .unwrap()
        .to_transcript_content()
        .unwrap(),
    };
    (owner, sequence, row)
}

fn state_row(owner: &ReplayEpochContext, source: &TranscriptEntry) -> TranscriptEntry {
    let mut row = source.clone();
    row.sequence += 1;
    row.content = TranscriptPeerStateRecord::new(owner.peer_states().unwrap().pop().unwrap())
        .unwrap()
        .to_transcript_content()
        .unwrap();
    row
}

#[test]
fn cross_turn_peer_bookkeeping_reuses_release_and_preserves_new_revision() {
    let directory = Directory::new();
    let store = AgentTranscriptStore::new(&directory.0);
    let (mut owner, peer, source) = original_peer();
    owner.release_peer(peer).unwrap();
    let released = state_row(&owner, &source);
    let initial =
        TranscriptAppendBatch::owned_rows(vec![source.clone(), released.clone()]).unwrap();
    store
        .commit_accounted_transcript_batch(&initial, 1)
        .unwrap();

    let occurrences = BTreeSet::from([owner.context().chronology()[0].record().occurrence_id()]);
    let read = || {
        store
            .conversation_transcript_view(
                CID,
                ConversationTranscriptRead::ForTurnAndOccurrences("loop-turn", &occurrences),
                true,
                &[],
            )
            .unwrap()
            .logical
    };
    let mut projected_source = source.clone();
    projected_source.turn_id = "loop-turn".into();
    let mut projected_release = released.clone();
    projected_release.turn_id = "loop-turn".into();
    let (delta, through) = RuntimeSessionService::new_completion_transcript_entries(
        vec![projected_source, projected_release],
        &read(),
        RuntimeTranscriptNextSequence::Next(3),
    )
    .unwrap();
    assert!(
        delta.is_empty(),
        "an old release must not consume a new row"
    );
    assert_eq!(through, released.sequence);

    // A real renewal is not a duplicate. Even when the caller only captured a
    // provisional producer, the checked original occurrence owns the revision.
    let mut body = owner.into_owned_context();
    body.retain_pending_peer_message(peer).unwrap();
    let owner =
        ReplayEpochContext::from_owned_context(ReplayConversationId::new(CID).unwrap(), body)
            .unwrap();
    let mut renewed = state_row(&owner, &source);
    renewed.turn_id = "loop-turn".into();
    let (delta, _) = RuntimeSessionService::new_completion_transcript_entries(
        vec![renewed],
        &read(),
        RuntimeTranscriptNextSequence::Next(3),
    )
    .unwrap();
    assert_eq!(delta.len(), 1);
    assert_eq!(delta[0].turn_id, source.turn_id);
    let batch = TranscriptAppendBatch::owned_rows(delta).unwrap();
    store.commit_accounted_transcript_batch(&batch, 2).unwrap();
    let rows = store.inspect(CID).unwrap();
    let controls = qualify_peer_controls(None, CID, &rows).unwrap();
    assert_eq!(controls.len(), 2);
    assert!(!controls[0].is_pending());
    assert!(controls[1].is_pending());
}

#[test]
fn peer_append_refuses_wrong_producer_and_future_source_before_writing() {
    let directory = Directory::new();
    let store = AgentTranscriptStore::new(&directory.0);
    let (mut owner, peer, source) = original_peer();
    owner.release_peer(peer).unwrap();
    let release = state_row(&owner, &source);

    let mut early = release.clone();
    early.sequence = 1;
    let mut late = source.clone();
    late.sequence = 2;
    let reversed = TranscriptAppendBatch::owned_rows(vec![early, late]).unwrap();
    assert!(
        store
            .accept_transcript_append_receipt(&reversed, 1)
            .is_err()
    );
    assert!(!store.has_unsettled_append_receipts(CID).unwrap());

    let initial = TranscriptAppendBatch::owned_rows(vec![source, release.clone()]).unwrap();
    store
        .commit_accounted_transcript_batch(&initial, 2)
        .unwrap();
    let mut wrong = release;
    wrong.sequence = 3;
    wrong.turn_id = "loop-turn".into();
    let bad = TranscriptAppendBatch::owned_rows(vec![wrong.clone()]).unwrap();
    assert!(store.accept_transcript_append_receipt(&bad, 3).is_err());
    assert!(store.append_many(std::slice::from_ref(&wrong)).is_err());
    assert!(store.append(&wrong).is_err());
    assert!(!store.has_unsettled_append_receipts(CID).unwrap());
    assert_eq!(store.inspect(CID).unwrap(), initial.entries());
}
