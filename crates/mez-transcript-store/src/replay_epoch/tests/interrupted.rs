//! Interruption references retain semantic and producer custody without rights.

use super::*;
use mez_agent::transcript::{
    TranscriptContextEvent, TranscriptContextRecord, interrupted_turn_context_block,
};
use mez_agent::{TranscriptEntry, TranscriptRole};

/// The same readable hint cannot borrow another producer's identity, and its
/// original record cannot authorize changed prompt/reason/observations. This
/// checks the shared source matcher used by later publication and saved copies.
#[test]
fn interrupted_reference_requires_original_producer_and_semantics() {
    let block =
        interrupted_turn_context_block("prompt 雪", "cancelled", &["settled result".into()]);
    let owner = ReplayEpochContext::new(
        ReplayConversationId::new("interrupted-source").unwrap(),
        AgentContext::new(vec![block.clone()]).unwrap(),
    )
    .unwrap();
    let record = owner.context().chronology()[0].record();
    let event = TranscriptContextEvent::InterruptedTurn {
        event_sequence: None,
        prompt: "prompt 雪".into(),
        reason: "cancelled".into(),
        evidence: vec!["settled result".into()],
    };
    let authored = TranscriptContextRecord::new(event, record, None).unwrap();
    let row = TranscriptEntry {
        conversation_id: "interrupted-source".into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::System,
        turn_id: "hint-turn".into(),
        agent_id: "hint-agent".into(),
        pane_id: "hint-pane".into(),
        content: authored.to_transcript_content().unwrap(),
    };
    let producer = ReplaySourceOrigin::new(&row.turn_id, &row.agent_id, &row.pane_id).unwrap();
    let items = escrow::extend(&[], &owner, &producer, std::slice::from_ref(&row)).unwrap();
    assert_eq!(items.len(), 1);
    assert!(items[0].matches(&row, &authored, &block.content));
    for field in ["turn", "agent", "pane", "role"] {
        let mut changed = row.clone();
        match field {
            "turn" => changed.turn_id = "another-turn".into(),
            "agent" => changed.agent_id = "another-agent".into(),
            "pane" => changed.pane_id = "another-pane".into(),
            _ => changed.role = TranscriptRole::Assistant,
        }
        assert!(
            !items[0].matches(&changed, &authored, &block.content),
            "{field}"
        );
    }
    for field in ["prompt", "reason", "evidence"] {
        let event = TranscriptContextEvent::InterruptedTurn {
            event_sequence: None,
            prompt: if field == "prompt" {
                "changed"
            } else {
                "prompt 雪"
            }
            .into(),
            reason: if field == "reason" {
                "changed"
            } else {
                "cancelled"
            }
            .into(),
            evidence: vec![
                if field == "evidence" {
                    "changed"
                } else {
                    "settled result"
                }
                .into(),
            ],
        };
        let altered = TranscriptContextRecord::new(event, record, None).unwrap();
        let changed = TranscriptEntry {
            content: altered.to_transcript_content().unwrap(),
            ..row.clone()
        };
        assert!(
            !items[0].matches(&changed, &altered, &block.content),
            "{field}"
        );
    }
}

/// The logical view can include an exact pending row, but only a matching row
/// in the physical window qualifies. A reused slot is not a row identity.
#[test]
fn legacy_interruption_qualification_requires_exact_committed_arrival() {
    const CID: &str = "conversation-a";
    for accounted in [false, true] {
        let fixture = Fixture::new();
        let owner = source();
        fixture
            .store
            .publish_replay_epoch(&proposal(&fixture, &owner, None, "summary"))
            .unwrap();

        let block = interrupted_turn_context_block("original prompt", "stopped", &[]);
        let make_row = |sequence, event_sequence| TranscriptEntry {
            conversation_id: CID.into(),
            sequence,
            created_at_unix_seconds: 1,
            role: TranscriptRole::System,
            turn_id: "hint-turn".into(),
            agent_id: "hint-agent".into(),
            pane_id: "hint-pane".into(),
            content: TranscriptContextRecord::new(
                TranscriptContextEvent::InterruptedTurn {
                    event_sequence,
                    prompt: "original prompt".into(),
                    reason: "stopped".into(),
                    evidence: Vec::new(),
                },
                mez_agent::ContextBlockRecord::allocate(&block).unwrap(),
                None,
            )
            .unwrap()
            .to_transcript_content()
            .unwrap(),
        };
        let legacy = make_row(1, None);
        let sequenced = make_row(2, Some(8192));
        let rows = [legacy.clone(), sequenced.clone()];
        let read = |pending: &[TranscriptEntry]| {
            fixture
                .store
                .conversation_replay_snapshot(CID, pending, |_| None)
        };
        let pending = read(&rows).unwrap();
        assert!(pending.view.committed.is_empty());
        let pending = pending.replay.unwrap();
        assert!(pending.row_is_authored_arrival(legacy.sequence));
        assert!(!pending.is_committed_legacy_interruption(&legacy));

        if accounted {
            let batch = crate::TranscriptAppendBatch::owned_rows(rows.to_vec()).unwrap();
            fixture
                .store
                .commit_accounted_transcript_batch(&batch, 1)
                .unwrap();
        } else {
            fixture.store.append_many(&rows).unwrap();
        }
        let committed = read(&rows).unwrap();
        assert_eq!(committed.view.committed, rows);
        let committed = committed.replay.unwrap();
        assert!(committed.row_is_authored_arrival(legacy.sequence));
        assert!(committed.is_committed_legacy_interruption(&legacy));
        assert!(committed.row_is_authored_arrival(sequenced.sequence));
        assert!(!committed.is_committed_legacy_interruption(&sequenced));

        let altered = TranscriptEntry {
            created_at_unix_seconds: 2,
            ..legacy
        };
        assert!(!committed.is_committed_legacy_interruption(&altered));
        assert!(read(&[altered]).is_err());
    }
}

/// The exact committed follow-up is required, even when a numbered prelude
/// rather than the prompt itself owns the first reservation at the frontier.
#[test]
fn legacy_frontier_pair_requires_both_original_committed_rows() {
    const CID: &str = "conversation-a";
    for (accounted, offset, prelude, wrong_start, stopped_prompt) in [
        (false, 0, false, false, false),
        (true, 0, false, false, false),
        (false, 2048, false, false, false),
        (false, 0, true, false, false),
        (true, 0, true, false, false),
        (true, 0, true, true, false),
        (false, 0, false, false, true),
        (true, 0, true, false, true),
    ] {
        let fixture = Fixture::new();
        fixture
            .store
            .publish_replay_epoch(&proposal(&fixture, &source(), None, "summary"))
            .unwrap();
        let read = |pending: &[TranscriptEntry]| {
            fixture
                .store
                .conversation_replay_snapshot(CID, pending, |_| None)
                .unwrap()
                .replay
                .unwrap()
        };
        let frontier = read(&[]).checkpoint().next_event_sequence();
        let marker = interrupted_turn_context_block("first prompt", "stopped", &[]);
        let prompt = ContextBlock::user_event("user prompt", "follow-up");
        let marker_record = mez_agent::ContextBlockRecord::allocate(&marker).unwrap();
        let prompt_record = mez_agent::ContextBlockRecord::allocate(&prompt).unwrap();
        let make_row = |sequence, turn_id: &str, event, record| TranscriptEntry {
            conversation_id: CID.into(),
            sequence,
            created_at_unix_seconds: 1,
            role: TranscriptRole::System,
            turn_id: turn_id.into(),
            agent_id: "original-agent".into(),
            pane_id: "original-pane".into(),
            content: TranscriptContextRecord::new(event, record, None)
                .unwrap()
                .to_transcript_content()
                .unwrap(),
        };
        let stop_row = stopped_prompt.then(|| {
            let block = ContextBlock::user_event("user prompt", "first prompt");
            let record = mez_agent::ContextBlockRecord::allocate(&block).unwrap();
            make_row(
                1,
                "first-turn",
                TranscriptContextEvent::task_admission(
                    frontier,
                    record.occurrence_id(),
                    block.label,
                    block.content,
                )
                .unwrap(),
                record,
            )
        });
        let shift = u64::from(stopped_prompt);
        let reserved = frontier + offset + shift * 1024;
        let marker = make_row(
            1 + shift,
            "first-turn",
            TranscriptContextEvent::InterruptedTurn {
                event_sequence: None,
                prompt: "first prompt".into(),
                reason: "stopped".into(),
                evidence: Vec::new(),
            },
            marker_record,
        );
        let prelude_row = prelude.then(|| {
            let block = ContextBlock::reference_event(
                mez_agent::ContextSourceKind::Configuration,
                "fixture prelude",
                "follow-up settings",
            );
            let record = mez_agent::ContextBlockRecord::allocate(&block).unwrap();
            (
                make_row(
                    2 + shift,
                    "follow-up-turn",
                    TranscriptContextEvent::prompt_boundary_with_event_sequence(
                        block.source,
                        reserved,
                        block.label,
                        block.content,
                    )
                    .unwrap(),
                    record,
                ),
                record.occurrence_id(),
            )
        });
        let task_start = prelude_row
            .as_ref()
            .filter(|_| !wrong_start)
            .map_or(prompt_record.occurrence_id(), |(_, id)| *id);
        let followup = make_row(
            2 + shift + u64::from(prelude),
            "follow-up-turn",
            TranscriptContextEvent::task_admission(
                reserved + if prelude { 1024 } else { 0 },
                task_start,
                prompt.label,
                prompt.content,
            )
            .unwrap(),
            prompt_record,
        );
        let first = prelude_row.as_ref().map_or(&followup, |(row, _)| row);
        let mut rows = stop_row.iter().cloned().collect::<Vec<_>>();
        rows.push(marker.clone());
        rows.extend(prelude_row.as_ref().map(|(row, _)| row.clone()));
        rows.push(followup.clone());
        let append = |row: &TranscriptEntry| {
            if accounted {
                let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
                fixture
                    .store
                    .commit_accounted_transcript_batch(&batch, 1)
                    .unwrap();
            } else {
                fixture
                    .store
                    .append_many(std::slice::from_ref(row))
                    .unwrap();
            }
        };
        assert!(
            read(&rows)
                .legacy_interruption_followup_pairs()
                .next()
                .is_none()
        );
        if let Some(row) = &stop_row {
            append(row);
        }
        append(&marker);
        if let Some((row, _)) = &prelude_row {
            append(row);
            assert!(
                read(&[])
                    .legacy_interruption_followup_pairs()
                    .next()
                    .is_none()
            );
        }
        let mixed = read(std::slice::from_ref(&followup));
        assert!(mixed.is_committed_legacy_interruption(&marker));
        assert!(mixed.row_is_authored_arrival(followup.sequence));
        assert!(mixed.legacy_interruption_followup_pairs().next().is_none());
        let slot = mez_agent::ContextEventSequence::new(reserved).unwrap();
        let first_record = TranscriptContextRecord::from_transcript_content(&first.content)
            .unwrap()
            .unwrap()
            .record();
        let rewind = mez_agent::ImportedArrivalRewind {
            arrival: first_record.occurrence_id(),
            previous: Some(marker_record.occurrence_id()),
            previous_sequence: Some(slot),
            reserved: slot,
            next: reserved + 1024,
        };
        assert!(
            mixed
                .legacy_interruption_for_rewind(rewind)
                .unwrap()
                .is_none()
        );
        append(&followup);
        let committed = read(&[]);
        assert_eq!(
            committed
                .legacy_interruption_followup_pairs()
                .collect::<Vec<_>>(),
            (offset == 0 && !wrong_start)
                .then_some((&marker, first))
                .into_iter()
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            committed.legacy_interruption_for_rewind(rewind).unwrap(),
            (offset == 0 && !wrong_start).then_some(&marker),
        );
        if let Some(witnessed) = committed.legacy_interruption_for_rewind(rewind).unwrap() {
            use super::super::legacy_interruption::{LegacyInterruption, validate};

            let receipt = LegacyInterruption::capture(witnessed, first, rewind).unwrap();
            let receipt: LegacyInterruption =
                serde_json::from_slice(&serde_json::to_vec(&receipt).unwrap()).unwrap();
            assert_eq!(receipt.marker(), &marker);
            validate(std::slice::from_ref(&receipt)).unwrap();
            assert!(validate(&[receipt.clone(), receipt.clone()]).is_err());
            receipt.verify_archive_tail(CID, &rows, 0).unwrap();
            let marker_index = usize::try_from(marker.sequence - 1).unwrap();
            let followup_index = marker_index + 1;
            receipt
                .verify_archive_tail(CID, &rows[followup_index..], marker.sequence)
                .unwrap();
            assert!(
                receipt
                    .verify_archive_tail(CID, &rows[..followup_index], 0)
                    .is_err()
            );
            assert!(
                receipt
                    .verify_archive_tail(CID, &rows[followup_index..], 0)
                    .is_err()
            );
            for index in [marker_index, followup_index] {
                let mut changed = rows.clone();
                changed[index].created_at_unix_seconds += 1;
                assert!(receipt.verify_archive_tail(CID, &changed, 0).is_err());
            }
        }
        for wrong in [
            mez_agent::ImportedArrivalRewind {
                previous: None,
                ..rewind
            },
            mez_agent::ImportedArrivalRewind {
                previous_sequence: None,
                ..rewind
            },
            mez_agent::ImportedArrivalRewind {
                arrival: marker_record.occurrence_id(),
                ..rewind
            },
            mez_agent::ImportedArrivalRewind {
                next: reserved,
                ..rewind
            },
            mez_agent::ImportedArrivalRewind {
                reserved: mez_agent::ContextEventSequence::new(reserved + 1).unwrap(),
                previous_sequence: Some(
                    mez_agent::ContextEventSequence::new(reserved + 1).unwrap(),
                ),
                ..rewind
            },
        ] {
            assert!(
                committed
                    .legacy_interruption_for_rewind(wrong)
                    .unwrap()
                    .is_none()
            );
        }
    }
}

/// A committed direct write has no row-image index to rescue a missing row.
/// A successor must reject its disappearance before and after preparation.
#[test]
fn replay_publication_requires_captured_committed_interruption() {
    const CID: &str = "conversation-a";
    let fixture = Fixture::new();
    let first = proposal(&fixture, &source(), None, "original head");
    let parent = fixture.store.publish_replay_epoch(&first).unwrap();
    let block = interrupted_turn_context_block("original prompt", "stopped", &[]);
    let record = mez_agent::ContextBlockRecord::allocate(&block).unwrap();
    let row = TranscriptEntry {
        conversation_id: CID.into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::System,
        turn_id: "stopped-turn".into(),
        agent_id: "original-agent".into(),
        pane_id: "original-pane".into(),
        content: TranscriptContextRecord::new(
            TranscriptContextEvent::InterruptedTurn {
                event_sequence: None,
                prompt: "original prompt".into(),
                reason: "stopped".into(),
                evidence: Vec::new(),
            },
            record,
            None,
        )
        .unwrap()
        .to_transcript_content()
        .unwrap(),
    };
    fixture
        .store
        .append_many(std::slice::from_ref(&row))
        .unwrap();
    let snapshot = fixture
        .store
        .conversation_replay_snapshot(CID, &[], |_| None)
        .unwrap()
        .replay
        .unwrap();
    assert!(snapshot.is_committed_legacy_interruption(&row));
    let (_, owner) = fixture.load();
    let mut context = owner.into_owned_context();
    context
        .append_imported_replay_arrivals(vec![block], &[(0, record)], &[], &[])
        .unwrap();
    let mut owner =
        ReplayEpochContext::from_owned_context(ReplayConversationId::new(CID).unwrap(), context)
            .unwrap();
    owner
        .append_fact("later evidence", "eligible successor source")
        .unwrap();
    let prepare = || {
        fixture.store.prepare_replay_epoch(
            origin().capture(Some(&snapshot)),
            CID,
            Some(parent.identity().clone()),
            &owner,
            plan(&owner),
            ReplayHeadPublication::Summary("successor".into()),
        )
    };

    // Mutate only this generated fixture's archive. Restore the same bytes
    // before retry so the success control uses the exact original proposal.
    let path = fixture.store.transcript_path(CID).unwrap();
    let original = fs::read(&path).unwrap();
    fs::write(&path, []).unwrap();
    let preparation = prepare();
    fs::write(&path, &original).unwrap();
    assert!(
        preparation
            .unwrap_err()
            .message()
            .contains("captured committed interruption row is missing")
    );

    let successor = prepare().unwrap();
    fs::write(&path, []).unwrap();
    let publication = fixture.store.publish_replay_epoch(&successor);
    assert_eq!(&fixture.load().0, parent.identity());
    fs::write(&path, &original).unwrap();
    assert!(
        publication
            .unwrap_err()
            .message()
            .contains("captured committed interruption row is missing")
    );

    let committed = fixture.store.publish_replay_epoch(&successor).unwrap();
    assert_eq!(&fixture.load().0, committed.identity());
    assert_eq!(fs::read(&path).unwrap(), original);
}
