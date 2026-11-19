//! Peer retirement crosses the actual ordinary pending/disk/cold history reader.

use super::*;
use mez_agent::transcript::TranscriptPeerStateRecord;

#[test]
fn peer_late_renewal_refuses_frozen_publication_without_covering_source() {
    let directory = Directory::new();
    let store = AgentTranscriptStore::new(&directory.0);
    let (producer, batch, peer) = source();
    store
        .commit_accounted_transcript_batch(&batch, 183)
        .unwrap();
    let history = execute_runtime_agent_history_epoch_work(work(store.clone())).unwrap();
    let owner = history.replay_owner().unwrap().unwrap();
    let mez_agent::ReplayCompactionPreparation::Ready(plan) = owner
        .prepare_compaction(mez_agent::ReplayTailPolicy::new(500_000, 0).unwrap())
        .unwrap()
    else {
        panic!("peer should be eligible")
    };
    let originals = history.source.unwrap().raw_replay_rows(&owner).unwrap();
    let origin = crate::storage::transcript::replay_epoch::ReplaySourceOrigin::new(
        "original-turn",
        "original-agent",
        "original-pane",
    )
    .unwrap();
    let proposal = store
        .prepare_replay_epoch(
            origin.capture_raw(&originals),
            CID,
            None,
            &owner,
            plan,
            mez_agent::ReplayHeadPublication::Summary("must not cover renewed peer".into()),
        )
        .unwrap();
    let mut body = producer.into_owned_context();
    body.retain_pending_peer_message(peer).unwrap();
    let renewed =
        ReplayEpochContext::from_owned_context(ReplayConversationId::new(CID).unwrap(), body)
            .unwrap();
    let mut control = batch.entries().last().unwrap().clone();
    control.sequence += 1;
    control.content = TranscriptPeerStateRecord::new(renewed.peer_states().unwrap().pop().unwrap())
        .unwrap()
        .to_transcript_content()
        .unwrap();
    store
        .commit_accounted_transcript_batch(
            &crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![control]).unwrap(),
            184,
        )
        .unwrap();
    assert!(store.publish_replay_epoch(&proposal).is_err());
    assert!(
        store
            .load_replay_epoch(CID, AgentContext::empty())
            .unwrap()
            .is_none()
    );
    let replay = execute_runtime_agent_history_epoch_work(work(store)).unwrap();
    assert!(
        replay
            .replay_owner()
            .unwrap()
            .unwrap()
            .context()
            .peer_message_is_pending(peer)
    );
}

fn source() -> (
    ReplayEpochContext,
    crate::storage::transcript::TranscriptAppendBatch,
    mez_agent::ContextEventSequence,
) {
    let mut owner = ReplayEpochContext::new(
        ReplayConversationId::new(CID).unwrap(),
        AgentContext::empty(),
    )
    .unwrap();
    owner
        .admit_instruction_task(
            vec![ContextBlock::user_event("user prompt", "original task")],
            &[],
            &[],
            0,
        )
        .unwrap();
    let peer = owner
        .append_pending_peer("peer", "original untrusted reference")
        .unwrap();
    owner.release_peer(peer).unwrap();
    let rows = owner
        .context()
        .chronology()
        .iter()
        .enumerate()
        .map(|(index, event)| {
            let block = event.block();
            let semantic =
                if let Some(start) = owner.task_admission_start(event.record().occurrence_id()) {
                    TranscriptContextEvent::task_admission(
                        event.sequence().get(),
                        start,
                        &block.label,
                        &block.content,
                    )
                    .unwrap()
                } else {
                    TranscriptContextEvent::prompt_boundary_with_event_sequence(
                        block.source,
                        event.sequence().get(),
                        &block.label,
                        &block.content,
                    )
                    .unwrap()
                };
            TranscriptEntry {
                conversation_id: CID.into(),
                sequence: index as u64 + 1,
                created_at_unix_seconds: 1,
                role: TranscriptRole::System,
                turn_id: "original-turn".into(),
                agent_id: "original-agent".into(),
                pane_id: "original-pane".into(),
                content: TranscriptContextRecord::new(semantic, event.record(), None)
                    .unwrap()
                    .to_transcript_content()
                    .unwrap(),
            }
        })
        .collect::<Vec<_>>();
    let mut rows = rows;
    let mut control = rows.last().unwrap().clone();
    control.sequence += 1;
    control.content = TranscriptPeerStateRecord::new(owner.peer_states().unwrap().pop().unwrap())
        .unwrap()
        .to_transcript_content()
        .unwrap();
    rows.push(control);
    (
        owner,
        crate::storage::transcript::TranscriptAppendBatch::owned_rows(rows).unwrap(),
        peer,
    )
}

#[test]
fn raw_peer_retirement_survives_pending_durable_and_cold_reconstruction() {
    let directory = Directory::new();
    let store = AgentTranscriptStore::new(&directory.0);
    let (expected, batch, peer) = source();
    let mut captured = work(store.clone());
    captured.inputs.active_entries = Some(batch.entries().len());
    captured.inputs.pending_entries =
        crate::runtime::persistence::RuntimePendingTranscriptContext::from_batch(&batch).unwrap();
    for stage in 0..3 {
        if stage == 1 {
            store
                .commit_accounted_transcript_batch(&batch, 181)
                .unwrap();
        }
        if stage == 2 {
            captured = work(AgentTranscriptStore::new(&directory.0));
        }
        let history = execute_runtime_agent_history_epoch_work(captured.clone()).unwrap();
        let body = history.records.import_context(history.blocks).unwrap();
        assert_eq!(body.chronology(), expected.context().chronology());
        assert!(!body.peer_message_is_pending(peer), "stage {stage}");
        let owner =
            ReplayEpochContext::from_owned_context(ReplayConversationId::new(CID).unwrap(), body)
                .unwrap();
        let mez_agent::ReplayCompactionPreparation::Ready(plan) = owner
            .prepare_compaction(mez_agent::ReplayTailPolicy::new(500_000, 0).unwrap())
            .unwrap()
        else {
            panic!("delivered peer must be selectable")
        };
        assert!(
            plan.summary_input()
                .iter()
                .any(|event| event.sequence() == peer)
        );
    }
}

#[test]
fn raw_peer_controls_reject_foreign_producer_future_source_and_ordinary_edit() {
    for mutation in 0..3 {
        let directory = Directory::new();
        let store = AgentTranscriptStore::new(&directory.0);
        let (_, original, _) = source();
        let mut rows = original.entries().to_vec();
        match mutation {
            0 => rows.last_mut().unwrap().turn_id = "forged-producer".into(),
            1 => {
                let peer = rows.remove(1);
                rows.push(peer);
                for (i, row) in rows.iter_mut().enumerate() {
                    row.sequence = i as u64 + 1;
                }
            }
            _ => rows[1].content = rows[0].content.clone(),
        }
        let batch = match crate::storage::transcript::TranscriptAppendBatch::owned_rows(rows) {
            Ok(batch) => batch,
            Err(_) => {
                assert_eq!(mutation, 2, "only duplicated source fails accounting first");
                continue;
            }
        };
        let mut captured = work(store);
        captured.inputs.pending_entries =
            crate::runtime::persistence::RuntimePendingTranscriptContext::from_batch(&batch)
                .unwrap();
        assert!(
            execute_runtime_agent_history_epoch_work(captured).is_err(),
            "mutation {mutation}"
        );
    }
    let directory = Directory::new();
    let store = AgentTranscriptStore::new(&directory.0);
    let (_, batch, _) = source();
    store
        .commit_accounted_transcript_batch(&batch, 182)
        .unwrap();
    let row = batch.entries().last().unwrap();
    let revision = store.transcript_entry_revision(row).unwrap();
    assert!(
        store
            .compare_and_swap_entry_content(
                CID,
                row.sequence,
                "original-pane",
                &revision,
                "ordinary edit".into()
            )
            .is_err()
    );
}
