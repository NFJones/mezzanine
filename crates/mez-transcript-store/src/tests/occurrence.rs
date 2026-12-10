//! Occurrence evidence survives durable reconstruction without clock guesses.

use super::*;
use mez_core::presentation::{
    PresentationEntry, PresentationOccurrence, PresentationOccurrenceBasis,
};

/// Version-five steering receipts truly omitted occurrence. Their identity,
/// acceptance order, status and exact display must survive while missing time
/// remains unknown, not inherited from metadata/checkpoint or decode time.
#[test]
fn presentation_occurrence_legacy_v5_missing_steering_stamp_stays_unknown() {
    use mez_agent::transcript::{SteeringRecoveryReceipt, SteeringRecoveryStatus};
    let mut metadata = agent_session_metadata("$legacy", "legacy-steering");
    metadata.steering_recovery.push(SteeringRecoveryReceipt {
        id: "original".into(),
        acceptance_order: 1,
        occurrence: PresentationOccurrence::new(
            Some(1234),
            PresentationOccurrenceBasis::LocalAcceptance,
        ),
        turn_id: Some("turn".into()),
        event_sequence: Some(9),
        display: "exact\t雪\r\n\\source".into(),
        status: SteeringRecoveryStatus::Admitted(7),
    });
    let encoded = encode_agent_session_metadata(&metadata).unwrap();
    let encoded = pre_native_epoch_metadata(&encoded);
    let (pre_ownership, ownership) = encoded.rsplit_once('\t').unwrap();
    assert_eq!(ownership, "false");
    let (prefix, _) = pre_ownership.rsplit_once('\t').unwrap();
    let mut rows = serde_json::to_value(&metadata.steering_recovery).unwrap();
    rows[0].as_object_mut().unwrap().remove("occurrence");
    let json = serde_json::to_string(&rows)
        .unwrap()
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    let legacy = format!(
        "{}\t{json}",
        prefix.replacen(
            "mez-agent-session-metadata/7",
            "mez-agent-session-metadata/5",
            1
        )
    );
    metadata.steering_recovery[0].occurrence = PresentationOccurrence::default();
    assert_eq!(decode_agent_session_metadata(&legacy).unwrap(), metadata);
}

/// The fork source uses exactly the established 64-entry/2-MiB transcript tail.
/// Oversized last rows must not turn partial bytes into a fabricated entry, and
/// record-count clipping retains original order/bytes and full catalog count.
#[test]
fn presentation_occurrence_fork_tail_matches_existing_bounded_reader() {
    use crate::fallback::{Content, RECORD_BYTES, RECORD_LIMIT, Source};
    for large_last in [false, true] {
        let root = temp_root("occurrence-fork-tail");
        let store = AgentTranscriptStore::new(root.clone());
        for sequence in 1..=70 {
            let mut row = entry("original", sequence, TranscriptRole::User);
            if large_last && sequence == 70 {
                row.content = "x".repeat(RECORD_BYTES + 1);
            }
            store.append(&row).unwrap();
        }
        let expected = store
            .inspect_recent("original", RECORD_LIMIT, RECORD_BYTES as u64)
            .unwrap();
        assert_eq!(expected.len(), if large_last { 0 } else { RECORD_LIMIT });
        let forked = store.fork("original", "forked", 99).unwrap();
        assert_eq!(forked.entries, 70);
        let presentation = store.inspect_presentation("forked").unwrap();
        let source = Source::decode(presentation[0].source_text.as_deref().unwrap()).unwrap();
        let Content::Records {
            records,
            transcript_entries,
        } = source.content
        else {
            panic!("expected original records");
        };
        assert_eq!(transcript_entries, 70);
        assert_eq!(Source::entries(&records).unwrap(), expected);
        fs::remove_dir_all(root).unwrap();
    }
}

/// Fallback presentation source uses the existing reversible transcript codec,
/// including NUL/control escaping, and never admits changed record chronology,
/// unknown fields or a future envelope version as raw canonical display text.
#[test]
fn presentation_occurrence_fallback_source_preserves_codec_and_rejects_corruption() {
    use crate::fallback::{Content, Source};
    let mut original = entry("original", 1, TranscriptRole::Tool);
    original.content = "exact\0\t\r\n雪\\ source".into();
    let source = Source::from_records(&[original.clone()]).unwrap();
    let encoded = source.encode().unwrap();
    let decoded = Source::decode(&encoded).unwrap();
    let Content::Records { records, .. } = decoded.content else {
        panic!("expected original records");
    };
    assert_eq!(Source::entries(&records).unwrap(), vec![original]);
    let mut corrupt: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    corrupt["version"] = 2.into();
    assert!(Source::decode(&corrupt.to_string()).is_err());
    corrupt["version"] = 1.into();
    corrupt["extra"] = true.into();
    assert!(Source::decode(&corrupt.to_string()).is_err());
    let mut corrupt: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    corrupt["content"]["records"] = serde_json::json!([records[0], records[0]]);
    corrupt["content"]["transcript_entries"] = 2.into();
    assert!(Source::decode(&corrupt.to_string()).is_err());
}

/// Presentation v3 retains exact millisecond evidence independently of record
/// creation. Older source-backed v2 carries only coarse legacy record evidence;
/// opaque rows have no proven entry, and conversion overflow stays unknown.
#[test]
fn presentation_occurrence_encoding_preserves_known_unknown_and_legacy_basis() {
    let mut row = presentation("conversation", 1);
    row.source_text = Some("exact\r\n雪\t".into());
    row.source_content_type = Some("text/plain; charset=utf-8".into());
    row.presentation = Some(PresentationEntry {
        id: "occurrence".into(),
        occurrence: PresentationOccurrence::new(
            Some(-1234),
            PresentationOccurrenceBasis::LocalObservation,
        ),
        first_row: true,
    });
    let encoded = row.encode().unwrap();
    assert!(encoded.starts_with("mez-agent-presentation/3\t"));
    assert_eq!(AgentPresentationEntry::decode(&encoded).unwrap(), row);
    let v2 = encoded.rsplit_once('\t').unwrap().0.replacen(
        "mez-agent-presentation/3",
        "mez-agent-presentation/2",
        1,
    );
    let decoded = AgentPresentationEntry::decode(&v2).unwrap();
    assert_eq!(decoded.source_text, row.source_text);
    assert_eq!(
        decoded.presentation.as_ref().unwrap().occurrence,
        PresentationOccurrence::legacy_record(21)
    );
    row.created_at_unix_seconds = u64::MAX;
    let encoded = row.encode().unwrap();
    let v2 = encoded.rsplit_once('\t').unwrap().0.replacen(
        "mez-agent-presentation/3",
        "mez-agent-presentation/2",
        1,
    );
    assert_eq!(
        AgentPresentationEntry::decode(&v2)
            .unwrap()
            .presentation
            .unwrap()
            .occurrence,
        PresentationOccurrence::default()
    );
    row.source_text = None;
    row.source_content_type = None;
    let encoded = row.encode().unwrap();
    let v2 = encoded.rsplit_once('\t').unwrap().0.replacen(
        "mez-agent-presentation/3",
        "mez-agent-presentation/2",
        1,
    );
    assert!(
        AgentPresentationEntry::decode(&v2)
            .unwrap()
            .presentation
            .is_none()
    );
}

/// Fork keeps its historical creation/catalog semantics while retaining the
/// original occurrence. Steering envelope ownership is rebound only at the
/// explicit fork boundary; receipt identity/status/display and copy stay exact.
#[test]
fn presentation_occurrence_fork_preserves_stamp_and_steering_owner() {
    let root = temp_root("occurrence-fork");
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("source", 1, TranscriptRole::User))
        .unwrap();
    let occurrence =
        PresentationOccurrence::new(Some(1234), PresentationOccurrenceBasis::LocalAcceptance);
    let source = crate::steering::Source {
        version: 1,
        conversation_id: "source".into(),
        receipt: mez_agent::transcript::SteeringRecoveryReceipt {
            id: "steering-occurrence".into(),
            acceptance_order: 1,
            occurrence,
            turn_id: Some("turn-1".into()),
            event_sequence: Some(1),
            display: "exact\r\n雪".into(),
            status: mez_agent::transcript::SteeringRecoveryStatus::NotSent,
        },
    };
    let mut row = presentation("source", 1);
    row.presentation = Some(PresentationEntry {
        id: source.receipt.id.clone(),
        occurrence,
        first_row: true,
    });
    row.source_text = Some(source.encode().unwrap());
    row.source_content_type = Some(crate::steering::CONTENT_TYPE.into());
    store.append_presentation(&row).unwrap();
    let mut conflict = row.clone();
    conflict
        .presentation
        .as_mut()
        .unwrap()
        .occurrence
        .unix_millis = Some(9000);
    assert!(
        store.append_presentation_many(&[conflict]).is_err(),
        "outer stamp cannot contradict the receipt"
    );
    let mut conflict = row.clone();
    conflict.presentation.as_mut().unwrap().id = "changed-occurrence".into();
    assert!(
        store.append_presentation_many(&[conflict]).is_err(),
        "durable retry cannot replace immutable entry metadata"
    );
    store.fork("source", "forked", 99).unwrap();
    let forked = store.inspect_presentation("forked").unwrap();
    assert_eq!(forked.len(), 1);
    assert_eq!(forked[0].created_at_unix_seconds, 99);
    assert_eq!(forked[0].presentation, row.presentation);
    assert_eq!(forked[0].copy_lines, row.copy_lines);
    let decoded =
        crate::steering::Source::decode(forked[0].source_text.as_deref().unwrap()).unwrap();
    assert_eq!(decoded.conversation_id, "forked");
    assert_eq!(decoded.receipt, source.receipt);
    fs::remove_dir_all(root).unwrap();
}

/// Exact durable retry must add no second row, including duplicates within one
/// batch. Equal display source with a different occurrence ID remains distinct,
/// while conflicting reuse leaves previously committed rows intact.
#[test]
fn presentation_occurrence_steering_source_replay_is_occurrence_fenced() {
    use mez_agent::transcript::{SteeringRecoveryReceipt, SteeringRecoveryStatus};
    let root = temp_root("occurrence-steering-replay");
    let store = AgentTranscriptStore::new(root.clone());
    let source = crate::steering::Source {
        version: 1,
        conversation_id: "conversation".into(),
        receipt: SteeringRecoveryReceipt {
            occurrence: Default::default(),
            id: "first".into(),
            acceptance_order: 1,
            turn_id: Some("turn".into()),
            event_sequence: Some(1),
            display: "same display".into(),
            status: SteeringRecoveryStatus::Admitted(7),
        },
    };
    let entry = AgentPresentationEntry {
        presentation: None,
        conversation_id: source.conversation_id.clone(),
        sequence: 1,
        created_at_unix_seconds: 1,
        pane_id: "%1".into(),
        turn_id: Some("turn".into()),
        terminal_width: 80,
        style_names: vec!["user-prompt".into()],
        display_lines: vec!["user> same display".into()],
        copy_lines: Vec::new(),
        ansi_text: None,
        source_text: Some(source.encode().unwrap()),
        source_content_type: Some(crate::steering::CONTENT_TYPE.into()),
    };
    assert!(
        store
            .append_presentation_many(&[entry.clone(), entry.clone()])
            .unwrap()
            > 0
    );
    assert_eq!(
        store
            .append_presentation_many(std::slice::from_ref(&entry))
            .unwrap(),
        0
    );
    let mut second = source.clone();
    second.receipt.id = "second".into();
    second.receipt.acceptance_order = 2;
    let mut second_entry = entry.clone();
    second_entry.source_text = Some(second.encode().unwrap());
    store.append_presentation_many(&[second_entry]).unwrap();
    let before = store.inspect_presentation("conversation").unwrap();
    assert_eq!(before.len(), 2);
    let mut conflicting = source;
    conflicting.receipt.display = "changed".into();
    let mut conflict_entry = entry;
    conflict_entry.source_text = Some(conflicting.encode().unwrap());
    assert!(store.append_presentation_many(&[conflict_entry]).is_err());
    assert_eq!(store.inspect_presentation("conversation").unwrap(), before);
    fs::remove_dir_all(root).unwrap();
}

/// Hundreds of independently accepted equal/backward-clock entries survive
/// concatenated zstd archive growth in sequence order. Storage never rewrites
/// occurrence evidence, grouped source/copy rows or identity while compacting.
#[test]
fn presentation_occurrence_compressed_growth_keeps_sequence_and_bytes() {
    let root = temp_root("occurrence-growth");
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1024)
        .unwrap();
    let mut expected = Vec::new();
    for sequence in 1..=205 {
        let mut row = compacting_presentation("history", sequence);
        row.presentation = Some(PresentationEntry {
            id: format!("entry-{sequence}"),
            occurrence: PresentationOccurrence::new(
                Some(if sequence % 2 == 0 { 1000 } else { -500 }),
                PresentationOccurrenceBasis::LocalAcceptance,
            ),
            first_row: true,
        });
        store.append_presentation(&row).unwrap();
        expected.push(row.normalized_for_agent_log_wrap());
    }
    assert!(
        store
            .presentation_compressed_path("history")
            .unwrap()
            .exists()
    );
    assert_eq!(store.inspect_presentation("history").unwrap(), expected);
    assert_eq!(store.next_presentation_sequence("history").unwrap(), 206);
    fs::remove_dir_all(root).unwrap();
}

/// An open failure cannot write a row; an index failure after the append can.
#[test]
fn presentation_batch_classifies_failure_at_first_row_write() {
    use crate::store::PresentationAppendFailure;

    let root = temp_root("presentation-batch-write-stage");
    let store = AgentTranscriptStore::new(root.clone());
    let row = compacting_presentation("history", 1);
    let batch = std::slice::from_ref(&row);
    let path = store.presentation_path("history").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    // A dangling alias is not an absent tail and cannot allocate a sequence.
    std::os::unix::fs::symlink(root.join("missing/tail"), &path).unwrap();
    let index = path.with_file_name("presentation-index.tsv");
    assert!(store.next_presentation_sequence("history").is_err());
    let unissued = store.append_presentation_many_observed(batch);
    assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
    fs::remove_file(&path).unwrap();

    // Obstruct the sibling staging path, not the index used for allocation.
    fs::create_dir(index.with_extension("tsv.pending")).unwrap();
    let uncertain = store.append_presentation_many_observed(batch);
    let written = store.inspect_presentation("history").unwrap();
    fs::remove_dir_all(root).unwrap();

    assert!(matches!(
        unissued,
        Err(PresentationAppendFailure::NotIssued(_))
    ));
    assert!(matches!(
        uncertain,
        Err(PresentationAppendFailure::Uncertain { assigned: Some(range), .. }) if range == (1..=1)
    ));
    assert_eq!(written, vec![row.normalized_for_agent_log_wrap()]);
}

/// A well-formed row in a linked tail is not an owned append destination.
/// Both ordinary writer entry points must leave its original bytes alone.
#[test]
fn presentation_appends_refuse_linked_cleartext_destinations() {
    use crate::store::PresentationAppendFailure;

    for symlink in [false, true] {
        let root = temp_root("presentation-linked-tail");
        let store = AgentTranscriptStore::new(root.clone());
        let first = presentation("history", 1);
        let next = presentation("history", 2);
        store.append_presentation(&first).unwrap();
        let path = store.presentation_path("history").unwrap();
        let original = root.join("original-tail.tsv");
        fs::rename(&path, &original).unwrap();
        let before = fs::read(&original).unwrap();
        if symlink {
            std::os::unix::fs::symlink(&original, &path).unwrap();
        } else {
            fs::hard_link(&original, &path).unwrap();
        }
        let batch = store.append_presentation_many_observed(std::slice::from_ref(&next));
        let single = store.append_presentation(&next);
        let after = fs::read(&original).unwrap();
        fs::remove_file(&path).unwrap();
        fs::rename(&original, &path).unwrap();
        let restored = store.inspect_presentation("history");
        let resumed = store.append_presentation(&next);
        let final_rows = store.inspect_presentation("history");
        fs::remove_dir_all(root).unwrap();

        assert!(
            matches!(batch, Err(PresentationAppendFailure::NotIssued(_))),
            "symlink={symlink}: {batch:?}"
        );
        assert!(single.is_err(), "symlink={symlink}: {single:?}");
        assert_eq!(after, before);
        assert_eq!(restored.unwrap(), vec![first.clone()]);
        resumed.unwrap();
        assert_eq!(final_rows.unwrap(), vec![first, next]);
    }
}

/// Bounded replay must not substitute linked content or treat a dangling
/// alias as the absence of history.
#[test]
fn presentation_recent_replay_refuses_cleartext_aliases() {
    let root = temp_root("presentation-recent-linked-tail");
    let store = AgentTranscriptStore::new(root.clone());
    let path = store.presentation_path("history").unwrap();
    let read = || store.inspect_recent_presentation("history", 1, 4096);
    let absent = read();
    let first = presentation("history", 1);
    store.append_presentation(&first).unwrap();
    let regular = read();
    let original = root.join("original-tail.tsv");
    fs::rename(&path, &original).unwrap();
    fs::hard_link(&original, &path).unwrap();
    let hard_link = read();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&original, &path).unwrap();
    let symlink = read();
    fs::remove_file(&original).unwrap();
    let dangling = read();
    fs::remove_file(&path).unwrap();
    fs::File::create(&path).unwrap();
    let empty = read();
    fs::remove_dir_all(root).unwrap();

    assert!(absent.unwrap().is_empty());
    assert_eq!(regular.unwrap(), vec![first]);
    assert!(empty.unwrap().is_empty());
    assert!(hard_link.is_err(), "{hard_link:?}");
    assert!(symlink.is_err(), "{symlink:?}");
    assert!(dangling.is_err(), "{dangling:?}");
}

/// A replacement installed after the original append sync must not become the
/// frame source or be truncated by the original write's compaction.
#[test]
fn presentation_compaction_refuses_replaced_append_tail() {
    use crate::store::{BEFORE_PRESENTATION_COMPACTION, PresentationAppendFailure};

    for batch in [false, true] {
        let root = temp_root("presentation-replaced-compaction-tail");
        let store = AgentTranscriptStore::new(root.clone())
            .with_presentation_compaction_threshold(1)
            .unwrap();
        let row = presentation("history", 1);
        let original = root.join("original-tail.tsv");
        let moved = original.clone();
        let replacement = b"replacement bytes\n";
        BEFORE_PRESENTATION_COMPACTION.with(|probe| {
            assert!(
                probe
                    .replace(Some(Box::new(move |path| {
                        fs::rename(path, moved).unwrap();
                        fs::write(path, replacement).unwrap();
                    })))
                    .is_none()
            );
        });
        let result = if batch {
            store
                .append_presentation_many_observed(std::slice::from_ref(&row))
                .map_err(|failure| match failure {
                    PresentationAppendFailure::Uncertain {
                        assigned: Some(range),
                        error,
                        ..
                    } if range == (1..=1) => error,
                    other => panic!("expected uncertain batch with assigned sequence: {other:?}"),
                })
        } else {
            store.append_presentation(&row).map(|()| 0)
        };
        let path = store.presentation_path("history").unwrap();
        let replacement_after = fs::read(&path).unwrap();
        let frame_published = store
            .presentation_compressed_path("history")
            .unwrap()
            .exists();
        fs::rename(original, path).unwrap();
        let restored = store.inspect_presentation("history");
        fs::remove_dir_all(root).unwrap();

        assert!(
            matches!(&result, Err(error) if error.kind() == crate::TranscriptStoreErrorKind::Conflict),
            "batch={batch}: {result:?}"
        );
        assert_eq!(replacement_after, replacement);
        assert!(!frame_published);
        assert_eq!(restored.unwrap(), vec![row]);
    }
}

/// Once the frame is durable, even a late name change cannot redirect
/// retirement. The witness survives and the restored source replays once.
#[test]
fn presentation_compaction_late_conflict_retains_frame_and_witness() {
    use crate::store::{BEFORE_PRESENTATION_TAIL_RETIREMENT, PresentationAppendFailure};

    let root = temp_root("presentation-late-compaction-conflict");
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1)
        .unwrap();
    let row = presentation("history", 1);
    let next = presentation("history", 2);
    let original = root.join("original-tail.tsv");
    let moved = original.clone();
    let replacement = b"replacement bytes\n";
    BEFORE_PRESENTATION_TAIL_RETIREMENT.with(|probe| {
        assert!(
            probe
                .replace(Some(Box::new(move |path| {
                    fs::rename(path, moved).unwrap();
                    fs::write(path, replacement).unwrap();
                })))
                .is_none()
        );
    });
    let result = store.append_presentation_many_observed(std::slice::from_ref(&row));
    let path = store.presentation_path("history").unwrap();
    let replacement_after = fs::read(&path).unwrap();
    let original_after = fs::read(&original).unwrap();
    let witness = path.with_file_name("presentation-compaction.witness");
    let had_witness = witness.is_file();
    fs::rename(original, path).unwrap();
    let restored = store.inspect_presentation("history");
    let resumed = store.append_presentation(&next);
    let final_rows = store.inspect_presentation("history");
    let witness_remains = witness.exists();
    fs::remove_dir_all(root).unwrap();

    assert!(
        matches!(&result, Err(PresentationAppendFailure::Uncertain { assigned: Some(range), error, .. })
        if *range == (1..=1) && error.kind() == crate::TranscriptStoreErrorKind::Conflict),
        "{result:?}"
    );
    assert_eq!(replacement_after, replacement);
    assert!(original_after.is_empty());
    assert!(had_witness);
    assert_eq!(restored.unwrap(), vec![row.clone()]);
    resumed.unwrap();
    assert_eq!(final_rows.unwrap(), vec![row, next]);
    assert!(!witness_remains);
}

/// Steering checks for existing receipts before choosing a sequence. Its
/// pre-read must refuse an alias, rather than decoding the aliased bytes.
#[test]
fn presentation_steering_append_refuses_link_before_decoding() {
    use crate::store::PresentationAppendFailure;

    let root = temp_root("steering-linked-tail");
    let store = AgentTranscriptStore::new(root.clone());
    let path = store.presentation_path("history").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = root.join("original-tail.tsv");
    let bytes = b"not a valid presentation record\n";
    fs::write(&original, bytes).unwrap();
    fs::hard_link(&original, &path).unwrap();
    let mut row = presentation("history", 1);
    row.source_content_type = Some(crate::steering::CONTENT_TYPE.into());
    let result = store.append_presentation_many_observed(&[row]);
    let unchanged = fs::read(&original).unwrap();
    fs::remove_dir_all(root).unwrap();

    assert!(
        matches!(&result, Err(PresentationAppendFailure::NotIssued(error))
        if error.kind() == crate::TranscriptStoreErrorKind::Conflict),
        "{result:?}"
    );
    assert_eq!(unchanged, bytes);
}

/// A failed write can leave both a readable prefix and an undecodable row.
#[test]
fn presentation_torn_batch_is_uncertain_without_erasing_the_written_prefix() {
    use crate::store::PresentationAppendFailure;
    use std::sync::atomic::Ordering;

    let root = temp_root("presentation-torn-batch");
    let store = AgentTranscriptStore::new(root.clone());
    let first = compacting_presentation("history", 1);
    let second = compacting_presentation("history", 2);
    let path = store.presentation_path("history").unwrap();
    store
        .tear_next_presentation_batch
        .store(true, Ordering::SeqCst);
    let outcome = store.append_presentation_many_observed(&[first.clone(), second.clone()]);
    let actual = fs::read(&path).unwrap();
    let replay = store.inspect_presentation("history");
    assert!(!path.with_file_name("presentation-index.tsv").exists());
    fs::remove_dir_all(root).unwrap();

    assert!(matches!(
        outcome,
        Err(PresentationAppendFailure::Uncertain { assigned: Some(range), .. }) if range == (1..=2)
    ));
    let mut expected = first
        .normalized_for_agent_log_wrap()
        .encode()
        .unwrap()
        .into_bytes();
    expected.push(b'\n');
    expected.push(
        second
            .normalized_for_agent_log_wrap()
            .encode()
            .unwrap()
            .as_bytes()[0],
    );
    assert_eq!(actual, expected);
    assert!(replay.is_err(), "a torn row is not an acknowledged batch");
}

/// Framing establishes a row boundary, not that an entire batch committed.
#[test]
fn presentation_framed_partial_batch_reopens_without_settlement_evidence() {
    use crate::store::PresentationAppendFailure;
    use std::sync::atomic::Ordering;

    let root = temp_root("presentation-framed-partial-batch");
    let store = AgentTranscriptStore::new(root.clone());
    let first = presentation("history", 1);
    let batch = [presentation("history", 2), presentation("history", 3)];
    store.append_presentation(&first).unwrap();
    let tail = store.presentation_path("history").unwrap();
    let index = tail.with_file_name("presentation-index.tsv");
    let stale = fs::read(&index).unwrap();
    let mut expected = fs::read(&tail).unwrap();
    store
        .stop_presentation_batch_after_first_row
        .store(true, Ordering::SeqCst);
    let failure = store.append_presentation_many_observed(&batch).unwrap_err();
    let PresentationAppendFailure::Uncertain {
        assigned: Some(assigned),
        placement: Some(placement),
        pending_index: None,
        ..
    } = failure
    else {
        panic!("expected uncertainty without index settlement evidence: {failure:?}");
    };
    assert_eq!(assigned, 2..=3);
    expected.extend(batch[0].encode().unwrap().bytes());
    expected.push(b'\n');
    assert_eq!(fs::read(&tail).unwrap(), expected);
    drop(store);

    let reopened = AgentTranscriptStore::new(root.clone());
    assert!(
        !reopened
            .startup_has_unterminated_presentation_tail("history")
            .unwrap()
    );
    let (lease, rows, sequence) = reopened.lock_presentation_snapshot("history").unwrap();
    assert_eq!(rows, [first, batch[0].clone()]);
    assert_eq!(sequence, 2);
    drop(lease);
    assert!(
        !reopened
            .observes_presentation_append_suffix("history", &placement)
            .unwrap()
    );
    assert_eq!(fs::read(&tail).unwrap(), expected);
    assert_eq!(fs::read(&index).unwrap(), stale);

    // Supply every intended byte at the same path, but on another inode.
    // Preserve the original so this control doesn't depend on inode reuse.
    let displaced = root.join("original-partial-tail");
    fs::rename(&tail, &displaced).unwrap();
    let mut complete = expected.clone();
    complete.extend(batch[1].encode().unwrap().bytes());
    complete.push(b'\n');
    assert_eq!(
        complete.len(),
        usize::try_from(placement.tail_offset).unwrap() + placement.encoded_bytes
    );
    fs::write(&tail, &complete).unwrap();
    assert!(
        !reopened
            .observes_presentation_append_suffix("history", &placement)
            .unwrap()
    );
    assert_eq!(fs::read(&displaced).unwrap(), expected);
    assert_eq!(fs::read(&tail).unwrap(), complete);
    assert_eq!(fs::read(&index).unwrap(), stale);
    fs::remove_dir_all(root).unwrap();
}

/// A later write can legitimately take the missing row's sequence. A current
/// index and compacted replay are not evidence that the original batch settled.
#[test]
fn presentation_later_compaction_does_not_prove_partial_batch_settlement() {
    use crate::store::PresentationAppendFailure;
    use std::sync::atomic::Ordering;

    let root = temp_root("presentation-framed-partial-compaction");
    let store = AgentTranscriptStore::new(root.clone());
    let first = presentation("history", 1);
    let batch = [presentation("history", 2), presentation("history", 3)];
    store.append_presentation(&first).unwrap();
    store
        .stop_presentation_batch_after_first_row
        .store(true, Ordering::SeqCst);
    let failure = store.append_presentation_many_observed(&batch).unwrap_err();
    let PresentationAppendFailure::Uncertain {
        assigned: Some(assigned),
        placement: Some(placement),
        pending_index: None,
        ..
    } = failure
    else {
        panic!("expected uncertainty without index settlement evidence: {failure:?}");
    };
    assert_eq!(assigned, 2..=3);
    drop(store);

    let reopened = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1)
        .unwrap();
    let tail = reopened.presentation_path("history").unwrap();
    let archive = reopened.presentation_compressed_path("history").unwrap();
    assert!(!archive.exists());
    let mut later = batch[1].clone();
    later.source_text = Some("independent later presentation".into());
    later.source_content_type = Some("text/plain; charset=utf-8".into());
    assert_ne!(later, batch[1]);
    reopened
        .append_presentation_many(std::slice::from_ref(&later))
        .unwrap();
    assert!(archive.exists());
    assert!(fs::read(tail).unwrap().is_empty());
    assert_eq!(reopened.next_presentation_sequence("history").unwrap(), 4);
    assert!(
        !reopened
            .observes_presentation_append_suffix("history", &placement)
            .unwrap()
    );
    let (lease, rows, sequence) = reopened.lock_presentation_snapshot("history").unwrap();
    assert_eq!(sequence, 3);
    assert_eq!(rows, [first, batch[0].clone(), later]);
    drop(lease);
    fs::remove_dir_all(root).unwrap();
}

/// Lifecycle copies preserve a readable prefix, not the missing batch member.
#[test]
fn presentation_framed_partial_batch_survives_fork_and_archive_restore() {
    use crate::store::PresentationAppendFailure;
    use std::sync::atomic::Ordering;

    let root = temp_root("presentation-framed-partial-lifecycle");
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("history", 1, TranscriptRole::User))
        .unwrap();
    let first = presentation("history", 1);
    let batch = [presentation("history", 2), presentation("history", 3)];
    store.append_presentation(&first).unwrap();
    store
        .stop_presentation_batch_after_first_row
        .store(true, Ordering::SeqCst);
    let failure = store.append_presentation_many_observed(&batch).unwrap_err();
    let PresentationAppendFailure::Uncertain {
        assigned: Some(assigned),
        pending_index: None,
        ..
    } = failure
    else {
        panic!("expected framed partial batch without settlement evidence: {failure:?}");
    };
    assert_eq!(assigned, 2..=3);
    let tail = store.presentation_path("history").unwrap();
    let index = tail.with_file_name("presentation-index.tsv");
    let partial_tail = fs::read(&tail).unwrap();
    let stale_index = fs::read(&index).unwrap();
    drop(store);

    let reopened = AgentTranscriptStore::new(root.clone());
    reopened.fork("history", "forked", 90).unwrap();
    let expected = [first, batch[0].clone()];
    let forked = expected.clone().map(|mut row| {
        row.conversation_id = "forked".into();
        row.created_at_unix_seconds = 90;
        row
    });
    assert_eq!(reopened.inspect_presentation("forked").unwrap(), forked);
    assert_eq!(fs::read(&tail).unwrap(), partial_tail);
    assert_eq!(fs::read(&index).unwrap(), stale_index);

    reopened.archive_session("history", 100).unwrap();
    assert!(!tail.exists());
    reopened.restore_archived_session("history").unwrap();
    assert_eq!(fs::read(&tail).unwrap(), partial_tail);
    assert_eq!(fs::read(&index).unwrap(), stale_index);
    let (lease, restored, sequence) = reopened.lock_presentation_snapshot("history").unwrap();
    assert_eq!(restored, expected);
    assert_eq!(sequence, 2);
    drop(lease);
    fs::remove_dir_all(root).unwrap();
}

/// A readable but stale index cannot authorize extending a torn tail.
#[test]
fn presentation_appends_preserve_a_torn_tail_with_an_index() {
    use crate::store::PresentationAppendFailure;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::Ordering;

    let root = temp_root("presentation-torn-indexed-tail");
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append_presentation(&presentation("history", 1))
        .unwrap();
    let path = store.presentation_path("history").unwrap();
    let before = fs::metadata(&path).unwrap();
    store
        .tear_next_presentation_batch
        .store(true, Ordering::SeqCst);
    let inputs = [presentation("history", 200), presentation("history", 300)];
    let failed = store.append_presentation_many_observed(&inputs);
    assert!(
        failed
            .as_ref()
            .unwrap_err()
            .pending_index_publication()
            .is_none()
    );
    let Err(PresentationAppendFailure::Uncertain {
        assigned: Some(range),
        placement: Some(placement),
        ..
    }) = failed
    else {
        panic!("expected the original placement on a torn write: {failed:?}");
    };
    let encoded = inputs
        .into_iter()
        .zip(2..=3)
        .map(|(input, sequence)| {
            let mut row = input.normalized_for_agent_log_wrap();
            row.sequence = sequence;
            row.encode().unwrap() + "\n"
        })
        .collect::<String>();
    assert_eq!(range, 2..=3);
    assert_eq!(placement.device, before.dev());
    assert_eq!(placement.inode, before.ino());
    assert_eq!(placement.tail_offset, before.len());
    assert_eq!(placement.encoded_bytes, encoded.len());
    assert_eq!(
        placement.encoded_sha256,
        <[u8; 32]>::from(Sha256::digest(encoded.as_bytes()))
    );
    let index = path.with_file_name("presentation-index.tsv");
    let tail_before = fs::read(&path).unwrap();
    let written = &tail_before[usize::try_from(placement.tail_offset).unwrap()..];
    assert!(written.len() < encoded.len() && encoded.as_bytes().starts_with(written));
    let index_before = fs::read(&index).unwrap();
    assert!(!tail_before.ends_with(b"\n"));
    assert_eq!(index_before, b"mez-presentation-frontier/1\t1\n");
    assert!(
        !store
            .observes_presentation_append_suffix("history", &placement)
            .unwrap()
    );

    let later = presentation("history", 4);
    let batch_result = store.append_presentation_many_observed(std::slice::from_ref(&later));
    let tail_after_batch = fs::read(&path).unwrap();
    let single_result = store.append_presentation(&later);
    let tail_after_single = fs::read(&path).unwrap();
    let index_after = fs::read(&index).unwrap();
    fs::remove_dir_all(root).unwrap();

    assert!(
        matches!(batch_result, Err(PresentationAppendFailure::NotIssued(_))),
        "{batch_result:?}"
    );
    assert!(single_result.is_err(), "{single_result:?}");
    assert_eq!(tail_after_batch, tail_before);
    assert_eq!(tail_after_single, tail_before);
    assert_eq!(index_after, index_before);
}

/// A complete encoded row body is not a complete record without its delimiter.
#[test]
fn presentation_replay_refuses_decodable_unterminated_row() {
    use crate::store::PresentationAppendFailure;
    use std::sync::atomic::Ordering;

    let root = temp_root("presentation-replay-unterminated-row");
    let store = AgentTranscriptStore::new(root.clone());
    let first = presentation("history", 1);
    let second = presentation("history", 2);
    store.append_presentation(&first).unwrap();
    let complete = store.inspect_presentation("history").unwrap();
    let recent_complete = store.inspect_recent_presentation("history", 10, 4096);
    store
        .tear_next_presentation_batch
        .store(true, Ordering::SeqCst);
    let failure = store.append_presentation_many_observed(std::slice::from_ref(&second));
    let path = store.presentation_path("history").unwrap();
    let torn = fs::read(&path).unwrap();
    let reopened = AgentTranscriptStore::new(root.clone());
    let replay = reopened.inspect_presentation("history");
    let snapshot_refused = reopened.lock_presentation_snapshot("history").is_err();
    let recent = reopened.inspect_recent_presentation("history", 10, 4096);
    let recent_clipped = reopened.inspect_recent_presentation("history", 10, 1);
    let after = fs::read(&path).unwrap();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(complete, vec![first]);
    assert_eq!(recent_complete.unwrap(), complete);
    assert!(matches!(
        failure,
        Err(PresentationAppendFailure::Uncertain { assigned: Some(range), .. }) if range == (2..=2)
    ));
    assert!(!torn.ends_with(b"\n"));
    let body_start = torn.iter().rposition(|byte| *byte == b'\n').unwrap() + 1;
    let body = &torn[body_start..];
    assert_eq!(
        AgentPresentationEntry::decode(std::str::from_utf8(body).unwrap()).unwrap(),
        second
    );
    assert_eq!(after, torn);
    assert!(replay.is_err(), "replay accepted a torn row: {replay:?}");
    assert!(snapshot_refused);
    for result in [recent, recent_clipped] {
        assert_eq!(
            result.unwrap_err().kind(),
            crate::TranscriptStoreErrorKind::InvalidState
        );
    }
}

/// A post-sync index failure leaves complete rows, not an unused sequence.
#[test]
fn presentation_sequence_accounts_for_complete_rows_beyond_stale_index() {
    use crate::store::PresentationAppendFailure;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;

    let root = temp_root("presentation-stale-index");
    let store = AgentTranscriptStore::new(root.clone());
    let first = presentation("history", 1);
    let second = presentation("history", 2);
    let third = presentation("history", 3);
    store.append_presentation(&first).unwrap();
    let tail = store.presentation_path("history").unwrap();
    let before = fs::metadata(&tail).unwrap();
    let index = tail.with_file_name("presentation-index.tsv");
    let stale = fs::read(&index).unwrap();
    let staging = index.with_extension("tsv.pending");
    fs::create_dir(&staging).unwrap();
    let failed = store.append_presentation_many_observed(std::slice::from_ref(&second));
    let Err(PresentationAppendFailure::Uncertain {
        assigned: Some(range),
        placement: Some(placement),
        ..
    }) = failed
    else {
        panic!("expected original placement after the index write failed: {failed:?}");
    };
    let bytes = fs::read(&tail).unwrap();
    let appended = &bytes[usize::try_from(before.len()).unwrap()..];
    let expected = second.normalized_for_agent_log_wrap().encode().unwrap() + "\n";
    assert_eq!(range, 2..=2);
    assert_eq!(placement.device, before.dev());
    assert_eq!(placement.inode, before.ino());
    assert_eq!(placement.tail_offset, before.len());
    assert_eq!(appended, expected.as_bytes());
    assert_eq!(placement.encoded_bytes, appended.len());
    assert_eq!(
        placement.encoded_sha256,
        <[u8; 32]>::from(Sha256::digest(appended))
    );
    assert!(
        store
            .observes_presentation_append_suffix("history", &placement)
            .unwrap()
    );
    let mut wrong_digest = *placement;
    wrong_digest.encoded_sha256[0] ^= 1;
    assert!(
        !store
            .observes_presentation_append_suffix("history", &wrong_digest)
            .unwrap()
    );
    let original = root.join("original-presentation-tail");
    fs::rename(&tail, &original).unwrap();
    assert!(
        !store
            .observes_presentation_append_suffix("history", &placement)
            .unwrap()
    );
    fs::write(&tail, &bytes).unwrap();
    assert!(
        !store
            .observes_presentation_append_suffix("history", &placement)
            .unwrap()
    );
    fs::rename(&original, &tail).unwrap();
    assert!(
        store
            .observes_presentation_append_suffix("history", &placement)
            .unwrap()
    );
    assert_eq!(fs::read(&tail).unwrap(), bytes);
    assert_eq!(
        store.inspect_presentation("history").unwrap(),
        vec![first.clone(), second.clone()]
    );
    assert_eq!(fs::read(&index).unwrap(), stale);
    fs::remove_dir(staging).unwrap();
    let next = store.next_presentation_sequence("history").unwrap();
    let (guard, snapshot, sequence) = store.lock_presentation_snapshot("history").unwrap();
    drop(guard);
    store
        .append_presentation_many(std::slice::from_ref(&third))
        .unwrap();
    assert!(
        !store
            .observes_presentation_append_suffix("history", &placement)
            .unwrap()
    );
    let rows = store.inspect_presentation("history").unwrap();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(next, 3);
    assert_eq!(snapshot, vec![first.clone(), second.clone()]);
    assert_eq!(sequence, 2);
    assert_eq!(rows, vec![first, second, third]);
}

/// Settle the original synced rows by publishing metadata, not by appending.
#[test]
fn presentation_settles_pending_index_without_reappending() {
    let root = temp_root("presentation-settle-index");
    let store = AgentTranscriptStore::new(root.clone());
    let first = presentation("history", 1);
    let mut batch = [presentation("history", 2), presentation("history", 3)];
    batch[1].pane_id = "pane-settled".into();
    store.append_presentation(&first).unwrap();
    let tail = store.presentation_path("history").unwrap();
    let index = tail.with_file_name("presentation-index.tsv");
    let staging = index.with_extension("tsv.pending");
    let stale = fs::read(&index).unwrap();
    fs::create_dir(&staging).unwrap();
    let failure = store.append_presentation_many_observed(&batch).unwrap_err();
    let pending = failure.pending_index_publication().unwrap();
    let bytes = fs::read(&tail).unwrap();

    assert!(store.settle_presentation_index(pending, &batch).is_err());
    assert_eq!(fs::read(&index).unwrap(), stale);
    assert_eq!(fs::read(&tail).unwrap(), bytes);
    fs::remove_dir(&staging).unwrap();

    let other_payload = root.join("other-payload");
    fs::write(&other_payload, b"unchanged payload").unwrap();
    fs::hard_link(&other_payload, &staging).unwrap();
    let refused = store.settle_presentation_index(pending, &batch);
    assert_eq!(fs::read(&other_payload).unwrap(), b"unchanged payload");
    assert_eq!(fs::read(&staging).unwrap(), b"unchanged payload");
    assert_eq!(fs::read(&index).unwrap(), stale);
    assert!(refused.is_err());
    fs::remove_file(&staging).unwrap();

    let moved = root.join("moved-tail");
    fs::rename(&tail, &moved).unwrap();
    assert!(!store.settle_presentation_index(pending, &batch).unwrap());
    fs::write(&tail, &bytes).unwrap();
    assert!(!store.settle_presentation_index(pending, &batch).unwrap());
    fs::rename(&moved, &tail).unwrap();
    assert!(
        !store
            .settle_presentation_index(pending, &batch[..1])
            .unwrap()
    );
    let mut reversed = batch.clone();
    reversed.reverse();
    assert!(!store.settle_presentation_index(pending, &reversed).unwrap());

    for modified in [
        bytes[..bytes.len() - 1].to_vec(),
        [bytes.as_slice(), b"\n"].concat(),
        [bytes[..bytes.len() - 2].as_ref(), b"!\n"].concat(),
    ] {
        fs::write(&tail, &modified).unwrap();
        assert!(!store.settle_presentation_index(pending, &batch).unwrap());
        assert_eq!(fs::read(&tail).unwrap(), modified);
    }
    fs::write(&tail, &bytes).unwrap();
    let advanced = b"mez-presentation-frontier/1\t4\n";
    fs::write(&index, advanced).unwrap();
    assert!(!store.settle_presentation_index(pending, &batch).unwrap());
    assert_eq!(fs::read(&index).unwrap(), advanced);
    fs::write(&index, &stale).unwrap();

    // The original batch is intact, but the frontier must be read from
    // a private regular file, not another name for unrelated backing.
    let displaced_index = root.join("original-presentation-index");
    fs::rename(&index, &displaced_index).unwrap();
    for symbolic in [false, true] {
        if symbolic {
            std::os::unix::fs::symlink(&displaced_index, &index).unwrap();
        } else {
            fs::hard_link(&displaced_index, &index).unwrap();
        }
        assert!(store.settle_presentation_index(pending, &batch).is_err());
        assert_eq!(fs::read(&index).unwrap(), stale);
        assert_eq!(fs::read(&displaced_index).unwrap(), stale);
        assert_eq!(fs::read(&tail).unwrap(), bytes);
        fs::remove_file(&index).unwrap();
    }
    fs::rename(&displaced_index, &index).unwrap();

    // A same-length edit on the original inode preserves the frontier and
    // exact batch suffix but changes the history preceding that batch.
    let mut changed_first = first.clone();
    changed_first.created_at_unix_seconds += 1;
    let prefix = first.normalized_for_agent_log_wrap().encode().unwrap() + "\n";
    let changed_prefix = changed_first
        .normalized_for_agent_log_wrap()
        .encode()
        .unwrap()
        + "\n";
    assert_eq!(prefix.len(), changed_prefix.len());
    let suffix = bytes.strip_prefix(prefix.as_bytes()).unwrap();
    let changed = [changed_prefix.as_bytes(), suffix].concat();
    fs::write(&tail, &changed).unwrap();
    assert!(!store.settle_presentation_index(pending, &batch).unwrap());
    assert_eq!(fs::read(&tail).unwrap(), changed);
    assert_eq!(fs::read(&index).unwrap(), stale);
    fs::write(&tail, &bytes).unwrap();

    let compressed = store.presentation_compressed_path("history").unwrap();
    fs::write(&compressed, b"retained compressed history").unwrap();
    assert!(!store.settle_presentation_index(pending, &batch).unwrap());
    assert_eq!(
        fs::read(&compressed).unwrap(),
        b"retained compressed history"
    );
    fs::remove_file(compressed).unwrap();

    store.begin_fork_publication("history").unwrap();
    assert!(!store.settle_presentation_index(pending, &batch).unwrap());
    assert!(store.active_delete_pending("history").unwrap());
    store.complete_fork_publication("history").unwrap();
    assert_eq!(fs::read(&index).unwrap(), stale);
    assert!(!staging.exists());
    assert_eq!(
        store
            .saved_session("history")
            .unwrap()
            .unwrap()
            .summary
            .pane_id,
        first.pane_id
    );

    assert!(store.settle_presentation_index(pending, &batch).unwrap());
    assert!(store.settle_presentation_index(pending, &batch).unwrap());
    assert_eq!(fs::read(&tail).unwrap(), bytes);
    assert_eq!(
        fs::read(&index).unwrap(),
        b"mez-presentation-frontier/1\t3\n"
    );
    let reopened = AgentTranscriptStore::new(root.clone());
    assert_eq!(
        reopened
            .saved_session("history")
            .unwrap()
            .unwrap()
            .summary
            .pane_id,
        batch[1].pane_id
    );
    assert_eq!(
        reopened.inspect_presentation("history").unwrap(),
        [first.clone(), batch[0].clone(), batch[1].clone()]
    );

    // Recreate the same conversation and byte image without republishing its
    // index. The old evidence must not settle this new generation.
    assert!(reopened.delete("history").unwrap());
    reopened.append_presentation(&first).unwrap();
    fs::create_dir(&staging).unwrap();
    let replacement = reopened
        .append_presentation_many_observed(&batch)
        .unwrap_err();
    let replacement_pending = replacement.pending_index_publication().unwrap();
    fs::remove_dir(&staging).unwrap();
    assert_eq!(fs::read(&tail).unwrap(), bytes);
    assert!(!reopened.settle_presentation_index(pending, &batch).unwrap());
    assert_eq!(fs::read(&index).unwrap(), stale);
    assert!(
        reopened
            .settle_presentation_index(replacement_pending, &batch)
            .unwrap()
    );
    assert_eq!(fs::read(&tail).unwrap(), bytes);
    fs::remove_dir_all(root).unwrap();
}

/// Old explicit writers could put a smaller sequence at the end of the tail.
#[test]
fn presentation_allocator_counts_earlier_high_sequence_in_legacy_tail() {
    let root = temp_root("presentation-disordered-sequence");
    let store = AgentTranscriptStore::new(root.clone());
    let earlier = presentation("history", 3);
    let last = presentation("history", 2);
    store.append_presentation(&earlier).unwrap();
    assert!(store.append_presentation(&last).is_err());
    assert_eq!(
        store.inspect_presentation("history").unwrap(),
        std::slice::from_ref(&earlier)
    );
    // Reproduce the old writer's accepted layout, including its lower index.
    let path = store.presentation_path("history").unwrap();
    fs::write(
        &path,
        format!(
            "{}\n{}\n",
            earlier.encode().unwrap(),
            last.encode().unwrap()
        ),
    )
    .unwrap();
    fs::write(path.with_file_name("presentation-index.tsv"), b"2\n").unwrap();
    let next = store.next_presentation_sequence("history").unwrap();
    let (guard, _, snapshot_sequence) = store.lock_presentation_snapshot("history").unwrap();
    drop(guard);
    let appended = presentation("history", 4);
    store
        .append_presentation_many(std::slice::from_ref(&appended))
        .unwrap();
    let rows = store.inspect_presentation("history").unwrap();
    fs::remove_dir_all(root).unwrap();
    assert_eq!(next, 4);
    assert_eq!(snapshot_sequence, 3);
    assert_eq!(rows, [earlier, last, appended]);
}

/// The old index described the final row, not the maximum across compacted rows.
#[test]
fn presentation_allocator_checks_compacted_legacy_index() {
    let root = temp_root("presentation-compacted-legacy-index");
    let store = AgentTranscriptStore::new(root.clone());
    let earlier = presentation("history", 3);
    let last = presentation("history", 2);
    let appended = presentation("history", 4);
    let path = store.presentation_path("history").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let historical = format!(
        "{}\n{}\n",
        earlier.encode().unwrap(),
        last.encode().unwrap()
    );
    let compressed = zstd::stream::encode_all(historical.as_bytes(), 0).unwrap();
    let archive = store.presentation_compressed_path("history").unwrap();
    fs::write(&archive, &compressed).unwrap();
    fs::write(&path, b"").unwrap();
    fs::write(path.with_file_name("presentation-index.tsv"), b"2\n").unwrap();

    let next = store.next_presentation_sequence("history").unwrap();
    store
        .append_presentation_many(std::slice::from_ref(&appended))
        .unwrap();
    let rows = store.inspect_presentation("history").unwrap();
    assert_eq!(fs::read(archive).unwrap(), compressed);
    fs::remove_dir_all(root).unwrap();
    assert_eq!(next, 4);
    assert_eq!(rows, [earlier, last, appended]);
}

/// An oversized complete row outside the lookup window still occupies its
/// sequence, even if the old index is readable.
#[test]
fn presentation_sequence_accounts_for_oversized_last_row() {
    let root = temp_root("presentation-oversized-sequence");
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(8 * 1024 * 1024)
        .unwrap();
    let first = presentation("history", 1);
    let mut second = presentation("history", 2);
    second.source_text = Some("x".repeat(2 * 1024 * 1024 + 1));
    second.source_content_type = Some("text/plain; charset=utf-8".into());
    store.append_presentation(&first).unwrap();
    store.append_presentation(&second).unwrap();
    let path = store.presentation_path("history").unwrap();
    fs::write(
        path.with_file_name("presentation-index.tsv"),
        b"mez-presentation-frontier/1\t1\n",
    )
    .unwrap();
    // With a qualified index, allocation must not decompress unrelated history
    // just because the cleartext row is large.
    let archive = store.presentation_compressed_path("history").unwrap();
    fs::write(&archive, b"not zstd").unwrap();
    assert_eq!(store.next_presentation_sequence("history").unwrap(), 3);
    store
        .append_presentation_many(&[presentation("history", 3)])
        .unwrap();
    fs::remove_file(archive).unwrap();
    assert_eq!(
        store.inspect_presentation("history").unwrap(),
        [first, second, presentation("history", 3)]
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn presentation_sequence_exhaustion_refuses_entire_batch() {
    use crate::store::PresentationAppendFailure;

    let root = temp_root("presentation-exhausted-sequence");
    let store = AgentTranscriptStore::new(root.clone());
    let mut first = presentation("history", 1);
    first.sequence = u64::MAX - 1;
    let mut last = presentation("history", 2);
    last.sequence = u64::MAX;
    store.append_presentation(&first).unwrap();
    let path = store.presentation_path("history").unwrap();
    let before = fs::read(&path).unwrap();
    let result = store.append_presentation_many_observed(&[last.clone(), last.clone()]);
    assert!(matches!(
        result,
        Err(PresentationAppendFailure::NotIssued(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), before);
    store
        .append_presentation_many(std::slice::from_ref(&last))
        .unwrap();
    assert!(store.next_presentation_sequence("history").is_err());
    assert_eq!(
        store.inspect_presentation("history").unwrap(),
        [first, last]
    );
    fs::remove_dir_all(root).unwrap();
}
