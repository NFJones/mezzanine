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
    fs::create_dir_all(&path).unwrap();
    // Seed the index so sequence discovery does not try to read the directory
    // as a tail file. The failure must come from opening it for append.
    let index = path.with_file_name("presentation-index.tsv");
    fs::write(&index, b"0\n").unwrap();
    assert_eq!(store.next_presentation_sequence("history").unwrap(), 1);
    let unissued = store.append_presentation_many_observed(batch);
    assert!(path.is_dir());
    fs::remove_dir(&path).unwrap();
    fs::remove_file(&index).unwrap();

    // Fail the index publication without making sequence discovery fail:
    // a missing index is readable as absent, but its symlink target's parent
    // does not exist when the writer tries to create it.
    std::os::unix::fs::symlink(root.join("missing/index"), &index).unwrap();
    let uncertain = store.append_presentation_many_observed(batch);
    let written = store.inspect_presentation("history").unwrap();
    fs::remove_dir_all(root).unwrap();

    assert!(matches!(
        unissued,
        Err(PresentationAppendFailure::NotIssued(_))
    ));
    assert!(matches!(
        uncertain,
        Err(PresentationAppendFailure::Uncertain(_))
    ));
    assert_eq!(written, vec![row.normalized_for_agent_log_wrap()]);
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
        Err(PresentationAppendFailure::Uncertain(_))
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

/// A readable but stale index cannot authorize extending a torn tail.
#[test]
fn presentation_appends_preserve_a_torn_tail_with_an_index() {
    use crate::store::PresentationAppendFailure;
    use std::sync::atomic::Ordering;

    let root = temp_root("presentation-torn-indexed-tail");
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append_presentation(&presentation("history", 1))
        .unwrap();
    store
        .tear_next_presentation_batch
        .store(true, Ordering::SeqCst);
    let failed = store.append_presentation_many_observed(&[
        presentation("history", 2),
        presentation("history", 3),
    ]);
    assert!(matches!(
        failed,
        Err(PresentationAppendFailure::Uncertain(_))
    ));
    let path = store.presentation_path("history").unwrap();
    let index = path.with_file_name("presentation-index.tsv");
    let tail_before = fs::read(&path).unwrap();
    let index_before = fs::read(&index).unwrap();
    assert!(!tail_before.ends_with(b"\n"));
    assert_eq!(index_before, b"1\n");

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
