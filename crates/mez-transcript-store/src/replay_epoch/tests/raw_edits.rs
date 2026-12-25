//! Real user-facing content CAS, physical row accounting and cold recovery.
//! Saved-fork setup supplies original archived raw occurrences through the
//! actual fork/append owners rather than manufacturing an index or append ACK.

use super::*;
use crate::CompareAndSwapTranscriptEntryResult as Cas;
use mez_agent::transcript::{TranscriptContextEvent as Event, TranscriptContextRecord as Record};

pub(super) const CID: &str = "editable-child";

pub(super) fn saved_raw() -> (Fixture, mez_agent::TranscriptEntry) {
    let fixture = Fixture::new();
    let mut owner = source();
    let frozen = plan(&owner);
    owner
        .append_fact(
            "cut prefix",
            "original prefix to summarize before the editable tail",
        )
        .unwrap();
    owner
        .append_fact("tail", "original editable raw bytes")
        .unwrap();
    owner
        .append_fact("other", "original unrelated raw bytes")
        .unwrap();
    archive_retained_source(&fixture, &owner, frozen);
    let rows = fixture.store.inspect(CID).unwrap();
    assert_eq!(
        rows.len(),
        3,
        "actual initial append must archive the old prefix and both retained rows"
    );
    // Initial append settlement preserves its root's empty cut. Advance it
    // through a real model publication covering only the oldest raw fact,
    // leaving both editable facts INSIDE a committed physical cut.
    let (identity, owner) = load(&fixture);
    let frozen = match owner
        .prepare_compaction(ReplayTailPolicy::new(100_000, 100).unwrap())
        .unwrap()
    {
        ReplayCompactionPreparation::Ready(plan) => plan,
        other => panic!("expected oldest-unit progress, got {other:?}"),
    };
    assert_eq!(frozen.summary_input().len(), 2); // Prior head and one raw fact.
    assert_eq!(frozen.retained_tail().len(), 2);
    let snapshot = {
        let _lease = fixture.store.acquire_conversation_lock(CID).unwrap();
        fixture
            .store
            .replay_epoch_snapshot_locked(CID)
            .unwrap()
            .unwrap()
    };
    let proposal = fixture
        .store
        .prepare_replay_epoch(
            origin().capture(Some(&snapshot)),
            CID,
            Some(identity),
            &owner,
            frozen,
            ReplayHeadPublication::Summary("head with an actual archived cut".into()),
        )
        .unwrap();
    let commit = fixture.store.publish_replay_epoch(&proposal).unwrap();
    assert_eq!(
        commit
            .snapshot(&fixture.store, &proposal)
            .unwrap()
            .covered_archive_frontier(),
        3
    );
    assert_eq!(load(&fixture).1.members().len(), 2);
    (fixture, rows[1].clone())
}

/// Bind the fixture's actual saved checkpoint and return its refusal digest.
fn bind_refused_checkpoint(fixture: &Fixture, frontier: u64) -> String {
    let mut record = crate::tests::agent_session_metadata("$1", CID);
    record.transcript_entries = frontier;
    let records = [record];
    fixture
        .store
        .save_agent_session_metadata("$1", &records)
        .unwrap();
    let backup = fixture
        .store
        .preserve_refused_startup_metadata("$1", &records, &[CID].into_iter().collect())
        .unwrap();
    backup
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .rsplit('-')
        .next()
        .unwrap()
        .to_owned()
}

/// Verify the exact saved checkpoint and its original source.
fn revalidate(fixture: &Fixture, frontier: u64) {
    let digest = bind_refused_checkpoint(fixture, frontier);
    assert_eq!(
        fixture
            .store
            .revalidate_refused_conversation("$1", CID, &digest)
            .unwrap(),
        frontier
    );
}

/// A verified refusal does not make ordinary typed history decode already
/// covered RAW. Cold cross-session adoption still audits the bound originals.
#[test]
fn revalidated_typed_history_keeps_no_receipt_reads_bounded() {
    use crate::store::REVALIDATION_ROW_DECODES;

    let (fixture, _) = saved_raw();
    revalidate(&fixture, 3);
    let store = AgentTranscriptStore::new(&fixture.root);
    assert!(!store.has_unsettled_append_receipts(CID).unwrap());
    for _ in 0..2 {
        let strict_before = REVALIDATION_ROW_DECODES.with(|count| count.get());
        let tail_before = cursor::TAIL_ROW_DECODES.with(|count| count.get());
        let replay = store
            .conversation_replay_snapshot(CID, &[], |_| None)
            .unwrap();
        assert_eq!(replay.replay.unwrap().covered_archive_frontier(), 3);
        assert!(replay.view.committed.is_empty());
        assert_eq!(
            REVALIDATION_ROW_DECODES.with(|count| count.get()),
            strict_before
        );
        assert_eq!(
            cursor::TAIL_ROW_DECODES.with(|count| count.get()),
            tail_before
        );
    }
    let strict_before = REVALIDATION_ROW_DECODES.with(|count| count.get());
    AgentTranscriptStore::new(&fixture.root)
        .lock_direct_resume_replay_snapshot(CID)
        .unwrap();
    assert_eq!(
        REVALIDATION_ROW_DECODES.with(|count| count.get()) - strict_before,
        3
    );
}

/// A settled row can retain its original ordinary receipt. A checked typed
/// read needs its exact indexed image, not a lifetime audit or a synthetic ACK.
#[test]
fn revalidated_typed_history_keeps_complete_receipt_reads_bounded() {
    use crate::store::REVALIDATION_ROW_DECODES;

    let (fixture, _) = saved_raw();
    revalidate(&fixture, 3);
    let batch =
        crate::TranscriptAppendBatch::owned_rows(fixture.store.inspect(CID).unwrap()).unwrap();
    fixture
        .store
        .accept_transcript_append_receipt(&batch, 7)
        .unwrap();
    let store = AgentTranscriptStore::new(&fixture.root);
    let before = REVALIDATION_ROW_DECODES.with(|count| count.get());
    for _ in 0..2 {
        let replay = store
            .conversation_replay_snapshot(CID, &[], |_| None)
            .unwrap();
        assert_eq!(replay.replay.unwrap().covered_archive_frontier(), 3);
        assert!(replay.view.committed.is_empty());
        assert!(store.has_unsettled_append_receipts(CID).unwrap());
    }
    assert_eq!(REVALIDATION_ROW_DECODES.with(|count| count.get()), before);
}

/// Retain an exact row-only receipt for a new fact outside the typed cut.
fn saved_raw_with_row_only_receipt() -> (Fixture, mez_agent::TranscriptEntry) {
    let (fixture, mut row) = saved_raw();
    row.sequence = 4;
    let (_, mut owner) = load(&fixture);
    owner
        .append_fact("arrival", "original receipt tail")
        .unwrap();
    let event = owner.context().chronology().last().unwrap();
    let semantic = Event::prompt_boundary_with_event_sequence(
        event.block().source,
        event.sequence().get(),
        &event.block().label,
        &event.block().content,
    )
    .unwrap();
    row.content = Record::new(semantic, event.record(), None)
        .unwrap()
        .to_transcript_content()
        .unwrap();
    fixture
        .store
        .accept_append_receipt(std::slice::from_ref(&row), 7)
        .unwrap();
    (fixture, row)
}

/// Row-only repair must preserve original images for the part of the verified
/// prefix a model read still consumes. Neither an exact warm cache hit nor a
/// valid rewrite of the tail may substitute different verified bytes.
#[test]
fn revalidated_typed_history_verifies_consumed_row_only_tail() {
    use crate::store::REVALIDATION_ROW_DECODES;

    let (fixture, mut row) = saved_raw_with_row_only_receipt();
    revalidate(&fixture, 4);
    let store = AgentTranscriptStore::new(&fixture.root);
    assert!(!store.has_unsettled_append_receipts(CID).unwrap());
    let before = REVALIDATION_ROW_DECODES.with(|count| count.get());
    for _ in 0..2 {
        let replay = store
            .conversation_replay_snapshot(CID, &[], |_| None)
            .unwrap();
        assert_eq!(replay.replay.unwrap().covered_archive_frontier(), 3);
        assert_eq!(replay.view.committed, [row.clone()]);
    }
    let raw = store.transcript_path(CID).unwrap();
    let mut bytes = fs::read(&raw).unwrap();
    let old = crate::encoding::encode_transcript_entry(&row).unwrap();
    assert!(bytes.ends_with(format!("{old}\n").as_bytes()));
    bytes.truncate(bytes.len() - old.len() - 1);
    row.created_at_unix_seconds += 1;
    bytes.extend_from_slice(
        crate::encoding::encode_transcript_entry(&row)
            .unwrap()
            .as_bytes(),
    );
    bytes.push(b'\n');
    fs::write(raw, bytes).unwrap();
    let error = store
        .conversation_replay_snapshot(CID, &[], |_| None)
        .err()
        .expect("changed verified row must refuse replay");
    assert!(
        error.to_string().contains("selected row image changed"),
        "{error}"
    );
    assert_eq!(REVALIDATION_ROW_DECODES.with(|count| count.get()), before);
}

/// If verification became visible but retirement did not run, a cold startup
/// retry must still check the verified post-cut image before dropping the only
/// retained receipt. Healthy evidence settles exactly once; a missing image
/// refuses locally without changing RAW or discarding the original receipt.
#[test]
fn verified_typed_startup_retry_requires_tail_images_before_receipt_retirement() {
    for lose_image in [false, true] {
        let (fixture, row) = saved_raw_with_row_only_receipt();
        let digest = bind_refused_checkpoint(&fixture, 4);
        fixture.store.fail_active_metadata_phase_for_tests(9);
        assert!(
            fixture
                .store
                .revalidate_refused_conversation("$1", CID, &digest)
                .is_err()
        );
        let store = AgentTranscriptStore::new(&fixture.root);
        assert_eq!(store.revalidated_startup_frontier(CID).unwrap(), Some(4));
        let receipts = store.pending_append_receipts().unwrap();
        assert_eq!(receipts, vec![vec![row.clone()]]);
        let raw = store.transcript_path(CID).unwrap();
        let original = fs::read(&raw).unwrap();
        if lose_image {
            let db = rusqlite::Connection::open(fixture.root.join(CID).join("row-origins.sqlite3"))
                .unwrap();
            assert_eq!(
                db.execute("DELETE FROM row_digests WHERE sequence = '4'", [])
                    .unwrap(),
                1
            );
        }
        let failures = store
            .recover_scoped_append_receipts_for_startup(
                "$1",
                &[(CID, 4)].into_iter().collect(),
                Default::default(),
            )
            .unwrap();
        if lose_image {
            assert!(
                failures[CID]
                    .to_string()
                    .contains("required verified startup tail image is missing"),
                "{failures:?}"
            );
            assert_eq!(store.pending_append_receipts().unwrap(), receipts);
        } else {
            assert!(failures.is_empty(), "{failures:?}");
            assert!(!store.has_unsettled_append_receipts(CID).unwrap());
            let replay = store
                .conversation_replay_snapshot(CID, &[], |_| None)
                .unwrap();
            assert_eq!(replay.view.committed, [row]);
        }
        assert_eq!(fs::read(raw).unwrap(), original);
    }
}

/// A new exact receipt is not authority to replace an older missing image.
/// Neither row-only nor accounted recovery may mutate RAW or retire evidence
/// before validating the original post-cut images of the verified prefix.
#[test]
fn verified_typed_startup_checks_old_tail_before_later_receipt_writes() {
    for accounted in [false, true] {
        let (fixture, mut row) = saved_raw_with_row_only_receipt();
        revalidate(&fixture, 4);
        row.sequence = 5;
        row.content = "ordinary non-model audit metadata".into();
        if accounted {
            let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
            fixture
                .store
                .accept_transcript_append_receipt(&batch, 8)
                .unwrap();
        } else {
            fixture
                .store
                .accept_append_receipt(std::slice::from_ref(&row), 8)
                .unwrap();
        }
        let store = AgentTranscriptStore::new(&fixture.root);
        let raw = store.transcript_path(CID).unwrap();
        let original = fs::read(&raw).unwrap();
        let receipts = store.pending_append_receipts().unwrap();
        assert_eq!(receipts, vec![vec![row]]);
        let db_path = fixture.root.join(CID).join("row-origins.sqlite3");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        assert_eq!(
            db.execute("DELETE FROM row_digests WHERE sequence = '4'", [])
                .unwrap(),
            1
        );
        drop(db);

        let failures = store
            .recover_scoped_append_receipts_for_startup(
                "$1",
                &[(CID, 5)].into_iter().collect(),
                Default::default(),
            )
            .unwrap();
        assert!(
            failures.get(CID).is_some_and(|error| error
                .to_string()
                .contains("required verified startup tail image is missing")),
            "accounted={accounted}: {failures:?}"
        );
        assert_eq!(store.revalidated_startup_frontier(CID).unwrap(), Some(4));
        assert_eq!(store.pending_append_receipts().unwrap(), receipts);
        assert_eq!(fs::read(raw).unwrap(), original);
        let db = rusqlite::Connection::open(db_path).unwrap();
        let present: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM row_digests WHERE sequence IN ('4', '5'))",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!present, "accounted={accounted}");
    }
}

/// A committed typed epoch remains authoritative during settlement of an
/// interrupted sealed suffix. Its manifest and covered cut stay unchanged.
#[test]
fn startup_recovers_interrupted_sealed_append_after_typed_epoch() {
    let (fixture, mut row) = saved_raw();
    let manifest = fixture.root.join(CID).join(MANIFEST_NAME);
    let original_epoch = fs::read(&manifest).unwrap();
    let expected_identity = load(&fixture).0;
    row.role = mez_agent::TranscriptRole::Assistant;
    let append = |first: u64, last| {
        crate::TranscriptAppendBatch::owned_rows(
            (first..=last)
                .map(|sequence| {
                    let mut row = row.clone();
                    row.sequence = sequence;
                    row.content = format!("ordinary tail {sequence}");
                    row
                })
                .collect(),
        )
        .unwrap()
    };
    let prefix = append(4, 128);
    fixture
        .store
        .commit_accounted_transcript_batch(&prefix, 2)
        .unwrap();
    revalidate(&fixture, 128);
    let suffix = append(129, 129);
    fixture.store.fail_transcript_append_before_sync();
    assert!(
        fixture
            .store
            .commit_accounted_transcript_batch(&suffix, 3)
            .is_err()
    );
    let reopened = AgentTranscriptStore::new(&fixture.root);
    assert_eq!(
        reopened.inspect(CID).unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    for _ in 0..2 {
        let reopened = AgentTranscriptStore::new(&fixture.root);
        let failures = reopened
            .recover_scoped_append_receipts_for_startup(
                "$1",
                &[(CID, 129)].into_iter().collect(),
                Default::default(),
            )
            .unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        let rows = reopened.inspect(CID).unwrap();
        assert_eq!(rows.len(), 129);
        assert_eq!(rows.last(), suffix.entries().last());
        assert!(!reopened.has_unsettled_append_receipts(CID).unwrap());
        assert_eq!(fs::read(&manifest).unwrap(), original_epoch);
        assert_eq!(
            reopened
                .load_replay_epoch(CID, super::prefix())
                .unwrap()
                .unwrap()
                .0,
            expected_identity
        );
    }
}

/// Replay can reuse decoded durable rows only after reading their exact bytes.
/// Pending overlap, epoch ownership and physical corruption stay independent.
#[test]
fn indexed_replay_reuses_only_byte_matched_tail_rows() {
    let (fixture, mut first) = saved_raw();
    first.sequence = 4;
    first.content = "ordinary durable tail".into();
    fixture.store.append(&first).unwrap();
    let read = |pending: &[mez_agent::TranscriptEntry]| {
        let before = cursor::TAIL_ROW_DECODES.with(|count| count.get());
        let result = fixture
            .store
            .conversation_replay_snapshot(CID, pending, |_| None);
        let decodes = cursor::TAIL_ROW_DECODES.with(|count| count.get()) - before;
        (result, decodes)
    };

    let (cold, decodes) = read(&[]);
    assert_eq!(cold.unwrap().view.committed, [first.clone()]);
    assert_eq!(decodes, 1);
    let (warm, decodes) = read(std::slice::from_ref(&first));
    assert_eq!(warm.unwrap().view.logical, [first.clone()]);
    assert_eq!(decodes, 0);
    let mut conflicting = first.clone();
    conflicting.created_at_unix_seconds += 1;
    let (conflict, decodes) = read(&[conflicting]);
    assert!(matches!(conflict, Err(error) if error.to_string().contains("conflicts")));
    assert_eq!(decodes, 0);

    let mut second = first.clone();
    second.sequence = 5;
    second.content = "second durable tail".into();
    fixture.store.append(&second).unwrap();
    let (extended, decodes) = read(&[]);
    assert_eq!(
        extended.unwrap().view.logical,
        [first.clone(), second.clone()]
    );
    assert_eq!(decodes, 1);

    let archive = fixture.store.transcript_path(CID).unwrap();
    let mut bytes = fs::read(&archive).unwrap();
    let original = b"second durable tail";
    let changed = b"second changed tail";
    let offset = bytes
        .windows(original.len())
        .rposition(|part| part == original)
        .unwrap();
    bytes[offset..offset + original.len()].copy_from_slice(changed);
    fs::write(&archive, &bytes).unwrap();
    second.content = String::from_utf8(changed.to_vec()).unwrap();
    let (rewritten, decodes) = read(&[]);
    assert_eq!(
        rewritten.unwrap().view.logical,
        [first.clone(), second.clone()]
    );
    assert_eq!(decodes, 2);

    let last = bytes.len() - 1;
    assert_eq!(bytes[last], b'\n');
    bytes[last] = b'!';
    fs::write(&archive, &bytes).unwrap();
    assert!(matches!(read(&[]).0, Err(error) if error.to_string().contains("unterminated")));

    bytes[last] = b'\n';
    fs::write(archive, bytes).unwrap();
    let mut large = first.clone();
    large.sequence = 6;
    large.content = "x".repeat(270 * 1024);
    fixture.store.append(&large).unwrap();
    let expected = [first, second, large];
    for _ in 0..2 {
        let (full, decodes) = read(&[]);
        assert_eq!(full.unwrap().view.committed, expected);
        assert_eq!(decodes, 3, "oversized tail must be streamed and checked");
    }
}

/// A second conversation evicts a warm indexed tail even when both use the
/// same archive frontier. Neither can reuse the other's decoded rows.
#[test]
fn indexed_replay_tail_cache_evicts_the_previous_conversation() {
    let (fixture, template) = saved_raw();
    let sibling = "indexed-tail-sibling";
    fixture.store.fork(CID, sibling, 123).unwrap();
    let mut first = template;
    first.sequence = 4;
    first.content = "original tail".into();
    let second = mez_agent::TranscriptEntry {
        conversation_id: sibling.into(),
        content: "sibling tail".into(),
        ..first.clone()
    };
    fixture.store.append(&first).unwrap();
    fixture.store.append(&second).unwrap();

    for (expected, expected_decodes) in [
        (&first, 1),
        (&first, 0),
        (&second, 1),
        (&second, 0),
        (&first, 1),
    ] {
        let before = cursor::TAIL_ROW_DECODES.with(|count| count.get());
        let snapshot = fixture
            .store
            .conversation_replay_snapshot(&expected.conversation_id, &[], |_| None)
            .unwrap();
        assert_eq!(
            snapshot.view.committed.as_slice(),
            std::slice::from_ref(expected)
        );
        assert_eq!(
            cursor::TAIL_ROW_DECODES.with(|count| count.get()) - before,
            expected_decodes
        );
    }
}

/// A verified, quiescent fixture image. Keep the generating fixture private
/// and read-only after construction; each row opens a new store in a new root.
pub(super) struct SavedRawPreimage {
    source: Fixture,
    row: mez_agent::TranscriptEntry,
    identity: ReplayEpochIdentity,
}

impl SavedRawPreimage {
    pub(super) fn new() -> Self {
        let (source, row) = saved_raw();
        let (identity, _) = load(&source);
        Self {
            source,
            row,
            identity,
        }
    }

    pub(super) fn reopen(&self) -> (Fixture, mez_agent::TranscriptEntry) {
        fn copy_closed_tree(source: &std::path::Path, destination: &std::path::Path) {
            fs::create_dir(destination).unwrap();
            crate::permissions::set_private_dir_permissions(destination).unwrap();
            for entry in fs::read_dir(source).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name();
                assert!(!name.to_string_lossy().ends_with("-wal"));
                assert!(!name.to_string_lossy().ends_with("-shm"));
                assert!(!name.to_string_lossy().ends_with("-journal"));
                let target = destination.join(name);
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    copy_closed_tree(&entry.path(), &target);
                } else {
                    assert!(kind.is_file(), "fixture must contain regular files only");
                    fs::copy(entry.path(), target).unwrap();
                }
            }
        }

        let fixture = Fixture::new();
        copy_closed_tree(&self.source.root, &fixture.root);
        assert_eq!(load(&fixture).0, self.identity);
        assert_eq!(fixture.store.inspect(CID).unwrap()[1], self.row);
        (fixture, self.row.clone())
    }
}

/// The initial fork owner actually appends its independent raw rows and
/// accounting. A saved copy of a memory-backed parent alone is not that ACK.
pub(super) fn archive_retained_source(
    fixture: &Fixture,
    owner: &ReplayEpochContext,
    frozen: ReplayCompactionPlan,
) {
    let proposal = fixture
        .store
        .prepare_replay_epoch(
            origin().capture(None),
            "conversation-a",
            None,
            owner,
            frozen,
            ReplayHeadPublication::Summary("original model head".into()),
        )
        .unwrap();
    let commit = fixture.store.publish_replay_epoch(&proposal).unwrap();
    let snapshot = commit.snapshot(&fixture.store, &proposal).unwrap();
    let (_, loaded) = fixture.load();
    let source = snapshot.fork_source(&loaded, &[]).unwrap();
    let batch = source.initial_batch(CID, 100).unwrap();
    fixture
        .store
        .accept_transcript_append_receipt(&batch, 1)
        .unwrap();
    fixture
        .store
        .settle_transcript_append_receipt(&batch, 1)
        .unwrap();
}

fn proposed(row: &mez_agent::TranscriptEntry, content: &str) -> String {
    let record = Record::from_transcript_content(&row.content)
        .unwrap()
        .unwrap();
    let Event::PromptBoundary {
        source,
        event_sequence: Some(sequence),
        label,
        ..
    } = record.event()
    else {
        panic!("expected original fact");
    };
    let event =
        Event::prompt_boundary_with_event_sequence(*source, *sequence, label, content).unwrap();
    // An editor need not calculate cached costs. CAS must normalize them from
    // the exact new semantic bytes without changing the original occurrence.
    Record::new(
        event,
        record.record(),
        record.stable_records().map(<[_]>::to_vec),
    )
    .unwrap()
    .to_transcript_content()
    .unwrap()
}

pub(super) fn load(fixture: &Fixture) -> (ReplayEpochIdentity, ReplayEpochContext) {
    fixture
        .store
        .load_replay_epoch(CID, prefix())
        .unwrap()
        .unwrap()
}

pub(super) fn save(
    fixture: &Fixture,
    row: &mez_agent::TranscriptEntry,
    content: &str,
) -> crate::Result<Cas> {
    fixture.store.compare_and_swap_entry_content(
        CID,
        row.sequence,
        &row.pane_id,
        &fixture.store.transcript_entry_revision(row).unwrap(),
        proposed(row, content),
    )
}

/// Actual later arrivals retain their original IDs/accounting beyond the old
/// physical cut. The source receipt must settle before any edit, and the normal
/// bounded replay reader must still observe each edited arrival exactly once.
#[test]
fn raw_edit_keeps_later_arrivals_visible_and_preserves_pending_receipt_fence() {
    let (fixture, row) = saved_raw();
    let (before, mut owner) = load(&fixture);
    owner
        .append_fact("arrival", "original later raw source")
        .unwrap();
    let event = owner.context().chronology().last().unwrap();
    let semantic = Event::prompt_boundary_with_event_sequence(
        event.block().source,
        event.sequence().get(),
        event.block().label.clone(),
        event.block().content.clone(),
    )
    .unwrap();
    let mut arrival = row.clone();
    arrival.sequence = 4;
    arrival.content = Record::new(semantic, event.record(), None)
        .unwrap()
        .to_transcript_content()
        .unwrap();
    let mut audit = row.clone();
    audit.sequence = 5;
    audit.content = "ordinary non-model audit metadata".into();
    let batch =
        crate::TranscriptAppendBatch::owned_rows(vec![arrival.clone(), audit.clone()]).unwrap();
    fixture
        .store
        .accept_transcript_append_receipt(&batch, 1)
        .unwrap();
    assert!(
        save(&fixture, &row, "cannot race the original append")
            .unwrap_err()
            .to_string()
            .contains("requires append receipts to settle")
    );
    assert_eq!(load(&fixture).0, before);
    assert_eq!(fixture.store.inspect(CID).unwrap().len(), 3);
    fixture
        .store
        .commit_accounted_transcript_batch(&batch, 1)
        .unwrap();
    let Cas::Updated(updated) = save(&fixture, &arrival, "revised later raw source 界").unwrap()
    else {
        panic!("expected arrival save");
    };
    assert!(matches!(
        fixture
            .store
            .compare_and_swap_entry_content(
                CID,
                audit.sequence,
                &audit.pane_id,
                &fixture.store.transcript_entry_revision(&audit).unwrap(),
                String::new()
            )
            .unwrap(),
        Cas::Updated(_)
    ));
    let snapshot = fixture
        .store
        .conversation_replay_snapshot(CID, &[], |_| {
            Some((crate::ConversationTranscriptRead::All, true))
        })
        .unwrap();
    let replay = snapshot.replay.as_ref().unwrap();
    assert_eq!(replay.covered_archive_frontier(), 3);
    assert!(replay.row_is_authored_arrival(arrival.sequence));
    assert_eq!(
        snapshot
            .view
            .logical
            .iter()
            .filter(|entry| entry.sequence == arrival.sequence)
            .count(),
        1
    );
    assert_eq!(
        snapshot
            .view
            .logical
            .iter()
            .find(|entry| entry.sequence == arrival.sequence),
        Some(&updated)
    );
    assert_eq!(
        snapshot.row_origins.get(&arrival.sequence),
        Some(&event.record().occurrence_id())
    );
    let record = Record::from_transcript_content(&updated.content)
        .unwrap()
        .unwrap()
        .record();
    assert_eq!(snapshot.row_records.get(&arrival.sequence), Some(&record));
    assert_eq!(load(&fixture).0.epoch_revision, before.epoch_revision);
    assert_eq!(load(&fixture).0.revision, before.revision + 2);
}

/// Identical saves leave the storage parent untouched; validly encoded framing
/// and identity substitutions refuse before modifying raw source or authority.
#[test]
fn raw_edit_noop_and_invalid_semantic_changes_leave_source_unchanged() {
    let (fixture, row) = saved_raw();
    let identity = load(&fixture).0;
    assert!(matches!(
        fixture
            .store
            .compare_and_swap_entry_content(
                CID,
                row.sequence,
                &row.pane_id,
                &fixture.store.transcript_entry_revision(&row).unwrap(),
                row.content.clone()
            )
            .unwrap(),
        Cas::Updated(_)
    ));
    assert_eq!(load(&fixture).0, identity);
    let original = Record::from_transcript_content(&row.content)
        .unwrap()
        .unwrap();
    let mut incorrect = load(&fixture).1.context().chronology()[1].block().clone();
    incorrect.content = "different bytes used only for a stale cost".repeat(20);
    let stale = Record::new(
        original.event().clone(),
        original.record().revised(&incorrect).unwrap(),
        original.stable_records().map(<[_]>::to_vec),
    )
    .unwrap()
    .to_transcript_content()
    .unwrap();
    let outcome = fixture
        .store
        .compare_and_swap_entry_content(
            CID,
            row.sequence,
            &row.pane_id,
            &fixture.store.transcript_entry_revision(&row).unwrap(),
            stale,
        )
        .unwrap();
    assert!(matches!(outcome, Cas::Updated(updated) if updated == row));
    assert_eq!(load(&fixture).0, identity);
    assert!(
        !fixture
            .root
            .join(CID)
            .join(".raw-content-edit.tsv")
            .exists()
    );
    let Event::PromptBoundary {
        source,
        event_sequence: Some(sequence),
        content,
        ..
    } = original.event()
    else {
        panic!("expected fact");
    };
    let changed = Event::prompt_boundary_with_event_sequence(
        *source,
        *sequence,
        "different framing",
        content,
    )
    .unwrap();
    let framing = Record::new(changed, original.record(), None)
        .unwrap()
        .to_transcript_content()
        .unwrap();
    let other = fixture.store.inspect(CID).unwrap().last().unwrap().clone();
    let other_record = Record::from_transcript_content(&other.content)
        .unwrap()
        .unwrap()
        .record();
    let identity_change = Record::new(original.event().clone(), other_record, None)
        .unwrap()
        .to_transcript_content()
        .unwrap();
    let manifest = fs::read(fixture.root.join(CID).join(MANIFEST_NAME)).unwrap();
    let raw_path = fixture.store.existing_transcript_path_for(CID).unwrap();
    let raw = fs::read(&raw_path).unwrap();
    for content in [framing, identity_change] {
        assert!(
            fixture
                .store
                .compare_and_swap_entry_content(
                    CID,
                    row.sequence,
                    &row.pane_id,
                    &fixture.store.transcript_entry_revision(&row).unwrap(),
                    content
                )
                .is_err()
        );
        assert_eq!(
            fs::read(fixture.root.join(CID).join(MANIFEST_NAME)).unwrap(),
            manifest
        );
        assert_eq!(fs::read(&raw_path).unwrap(), raw);
        assert_eq!(load(&fixture).0, identity);
    }
}

/// A retained row INSIDE the physical cut remains editable. The same head,
/// epoch, occurrence and other event survive; only selected content/cost, full
/// row fingerprint, cut and storage revision change. Repeat saves keep one base.
#[test]
fn raw_edit_updates_archive_accounting_and_cold_head_without_new_epoch() {
    let (fixture, original) = saved_raw();
    let (old_identity, old) = load(&fixture);
    let mut expected_rows = fixture.store.inspect(CID).unwrap();
    let Cas::Updated(updated) = save(
        &fixture,
        &original,
        "longer revised UTF-8 界 source".repeat(20).as_str(),
    )
    .unwrap() else {
        panic!("expected save");
    };
    let (identity, current) = load(&fixture);
    assert_eq!(identity.epoch_revision, old_identity.epoch_revision);
    assert_eq!(identity.revision, old_identity.revision + 1);
    assert_eq!(current.head(), old.head());
    assert_eq!(current.members(), old.members());
    assert_eq!(
        current.context().chronology()[0],
        old.context().chronology()[0]
    );
    assert_eq!(
        current.context().chronology()[2],
        old.context().chronology()[2]
    );
    expected_rows[original.sequence as usize - 1] = updated.clone();
    assert_eq!(fixture.store.inspect(CID).unwrap(), expected_rows);
    let record = Record::from_transcript_content(&updated.content)
        .unwrap()
        .unwrap()
        .record();
    assert_eq!(record, current.context().chronology()[1].record());
    let origin = record.occurrence_id();
    {
        let _lease = fixture.store.acquire_conversation_lock(CID).unwrap();
        let image = fixture
            .store
            .indexed_row_reference_locked(CID, original.sequence)
            .unwrap()
            .unwrap();
        assert_eq!(image.origin, origin);
        assert_eq!(
            image.digest,
            fixture.store.transcript_entry_revision(&updated).unwrap()
        );
        let costs = fixture
            .store
            .transcript_row_records_locked(CID, &BTreeMap::from([(original.sequence, origin)]))
            .unwrap();
        assert_eq!(costs.get(&original.sequence), Some(&record));
    }
    let first = fs::read(fixture.root.join(CID).join(MANIFEST_NAME)).unwrap();
    let first: Envelope = serde_json::from_slice(&first).unwrap();
    let Cas::Updated(_) = save(&fixture, &updated, "second exact save").unwrap() else {
        panic!("expected second save");
    };
    let second: Envelope =
        serde_json::from_slice(&fs::read(fixture.root.join(CID).join(MANIFEST_NAME)).unwrap())
            .unwrap();
    assert_eq!(
        second.manifest.raw_revision_origin,
        first.manifest.raw_revision_origin
    );
    assert_eq!(load(&fixture).0.revision, old_identity.revision + 2);
    assert_eq!(
        load(&fixture).1.context().chronology()[1].block().content,
        "second exact save"
    );
}

/// Every real durability seam preserves the old state before intent, or
/// recovers the exact new result after intent. Retry with an obsolete row CAS
/// never allocates another head/publication or overwrites a newer edit.
#[test]
fn raw_edit_recovers_exact_result_at_each_durability_boundary() {
    let preimage = SavedRawPreimage::new();
    for phase in [
        Phase::BeforePayloadSync,
        Phase::BeforeSourceReceiptSync,
        Phase::BeforeRawEditIntent,
        Phase::AfterRawEditIntent,
        Phase::AfterRawEditArchive,
        Phase::AfterRawEditIndex,
        Phase::AfterRawEditManifest,
        Phase::BeforeRawEditAcknowledgment,
    ] {
        let (fixture, row) = preimage.reopen();
        let (old_identity, old) = load(&fixture);
        fixture.store.inject_replay_epoch_fault(phase, 1, false);
        assert!(
            save(&fixture, &row, "recovered exact edited source").is_err(),
            "{phase:?}"
        );
        if phase == Phase::AfterRawEditIntent {
            fixture.store.fork(CID, "fork-recovered-edit", 123).unwrap();
            let (_, copied) = fixture
                .store
                .load_replay_epoch("fork-recovered-edit", prefix())
                .unwrap()
                .unwrap();
            assert_eq!(
                copied.context().chronology()[1].block().content,
                "recovered exact edited source"
            );
        }
        let (identity, current) = load(&fixture);
        let before_intent = matches!(
            phase,
            Phase::BeforePayloadSync | Phase::BeforeSourceReceiptSync | Phase::BeforeRawEditIntent
        );
        if before_intent {
            assert_eq!(identity, old_identity);
            assert_eq!(current.context().chronology(), old.context().chronology());
            assert!(matches!(
                save(&fixture, &row, "recovered exact edited source").unwrap(),
                Cas::Updated(_)
            ));
        } else {
            assert_eq!(identity.revision, old_identity.revision + 1);
            assert_eq!(
                current.context().chronology()[1].block().content,
                "recovered exact edited source"
            );
            assert!(matches!(
                save(&fixture, &row, "recovered exact edited source").unwrap(),
                Cas::Stale { .. }
            ));
            assert_eq!(load(&fixture).0, identity);
        }
        let (identity, current) = load(&fixture);
        assert_eq!(identity.epoch_revision, old_identity.epoch_revision);
        assert_eq!(current.head(), old.head());
        assert_eq!(
            current.context().chronology()[0],
            old.context().chronology()[0]
        );
        assert_eq!(
            current.context().chronology()[2],
            old.context().chronology()[2]
        );
        assert!(
            !fixture
                .root
                .join(CID)
                .join(".raw-content-edit.json")
                .exists()
        );
    }
}

/// An overlap refusal does not mean receipt admission performed no writes:
/// the ordinary lease first recovers a previously accepted edit intent.
#[test]
fn accounted_receipt_overlap_refusal_can_follow_raw_edit_recovery() {
    let (fixture, row) = saved_raw();
    let directory = fixture.root.join(CID);
    let raw_path = fixture.store.existing_transcript_path_for(CID).unwrap();
    let before = fs::read(&raw_path).unwrap();
    let (old_identity, _) = load(&fixture);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();

    fixture
        .store
        .inject_replay_epoch_fault(Phase::AfterRawEditIntent, 1, false);
    let edited = "original edit recovered before receipt refusal";
    assert!(save(&fixture, &row, edited).is_err());
    let intent = directory.join(".raw-content-edit.json");
    assert!(intent.is_file());
    assert_eq!(fs::read(&raw_path).unwrap(), before);
    let staged = fs::read(directory.join(".raw-content-edit.tsv")).unwrap();
    assert_ne!(staged, before);

    let error = fixture
        .store
        .accept_transcript_append_receipt(&batch, 1)
        .unwrap_err();
    assert!(error.is_verified_receipt_overlap_mismatch());
    assert!(error.recovered_prior_history());
    assert!(!intent.exists());
    assert_eq!(fs::read(&raw_path).unwrap(), staged);
    assert!(fixture.store.pending_append_receipts().unwrap().is_empty());
    let later = fixture
        .store
        .commit_accounted_transcript_batch(&batch, 1)
        .unwrap_err();
    assert!(later.is_verified_receipt_overlap_mismatch());
    assert!(!later.recovered_prior_history());
    let (identity, current) = load(&fixture);
    assert_eq!(identity.revision, old_identity.revision + 1);
    assert_eq!(current.context().chronology()[1].block().content, edited);
}

/// A fault after installing a prior edit's RAW image cannot be reported as
/// append preparation that never entered history mutation.
#[test]
fn accounted_append_distinguishes_interrupted_raw_recovery_from_preparation() {
    let (fixture, row) = saved_raw();
    let directory = fixture.root.join(CID);
    let raw_path = fixture.store.existing_transcript_path_for(CID).unwrap();
    let before = fs::read(&raw_path).unwrap();
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();

    fixture
        .store
        .inject_replay_epoch_fault(Phase::AfterRawEditIntent, 1, false);
    let edited = "recovery interrupted after installing the accepted edit";
    assert!(save(&fixture, &row, edited).is_err());
    let intent = directory.join(".raw-content-edit.json");
    let staged = fs::read(directory.join(".raw-content-edit.tsv")).unwrap();
    assert_ne!(staged, before);
    assert_eq!(fs::read(&raw_path).unwrap(), before);

    fixture
        .store
        .inject_replay_epoch_fault(Phase::AfterRawEditArchive, 1, false);
    let error = fixture
        .store
        .commit_accounted_transcript_batch(&batch, 1)
        .unwrap_err();
    assert_eq!(fs::read(&raw_path).unwrap(), staged);
    assert!(intent.is_file());
    assert_eq!(
        fs::read_dir(fixture.root.join(".append-receipts"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(
        error.ordinary_append_stage(),
        Some(crate::OrdinaryAppendFailureStage::PreAdmissionRecovery)
    );
    assert!(!error.recovered_prior_history());

    let later = fixture
        .store
        .commit_accounted_transcript_batch(&batch, 1)
        .unwrap_err();
    assert_eq!(
        later.ordinary_append_stage(),
        Some(crate::OrdinaryAppendFailureStage::ReceiptAdmission)
    );
    assert!(later.is_verified_receipt_overlap_mismatch());
    assert!(later.recovered_prior_history());
    let (_, current) = load(&fixture);
    assert_eq!(current.context().chronology()[1].block().content, edited);
    assert!(!intent.exists());
}

/// A damaged staged or active archive cannot be recertified from the manifest.
/// Keep the exact intent and recover only after the original image is restored.
#[test]
fn raw_edit_recovery_retains_intent_for_unknown_archive_images() {
    for staged in [false, true] {
        let (fixture, row) = saved_raw();
        fixture
            .store
            .inject_replay_epoch_fault(Phase::AfterRawEditIntent, 1, false);
        assert!(save(&fixture, &row, "recover only original staged bytes").is_err());
        let directory = fixture.root.join(CID);
        let path = if staged {
            directory.join(".raw-content-edit.tsv")
        } else {
            fixture.store.existing_transcript_path_for(CID).unwrap()
        };
        let bytes = fs::read(&path).unwrap();
        let intent = fs::read(directory.join(".raw-content-edit.json")).unwrap();
        fs::write(&path, b"substituted unrelated archive\n").unwrap();
        assert!(fixture.store.load_replay_epoch(CID, prefix()).is_err());
        assert_eq!(
            fs::read(directory.join(".raw-content-edit.json")).unwrap(),
            intent
        );
        fs::write(path, bytes).unwrap();
        assert_eq!(
            load(&fixture).1.context().chronology()[1].block().content,
            "recover only original staged bytes"
        );
    }
}

/// Covered protection and sequence deletion use the typed owner, while valid
/// pane/revision failures leave editable source unchanged. A genuine subsequent
/// compaction reads the revised row/index/cut without a legacy decoder fallback.
#[test]
fn raw_edit_preserves_cas_and_protects_source_after_next_compaction() {
    let (fixture, row) = saved_raw();
    let before = load(&fixture).0;
    let revision = fixture.store.transcript_entry_revision(&row).unwrap();
    assert!(matches!(
        fixture
            .store
            .compare_and_swap_entry_content(
                CID,
                row.sequence,
                "wrong-pane",
                &revision,
                proposed(&row, "unused")
            )
            .unwrap(),
        Cas::WrongPane
    ));
    assert!(matches!(
        fixture
            .store
            .compare_and_swap_entry_content(
                CID,
                row.sequence,
                &row.pane_id,
                &"0".repeat(64),
                proposed(&row, "unused")
            )
            .unwrap(),
        Cas::Stale { .. }
    ));
    assert_eq!(load(&fixture).0, before);
    let Cas::Updated(row) = save(&fixture, &row, "edited before next model rewrite").unwrap()
    else {
        panic!("expected edit");
    };
    let (identity, owner) = load(&fixture);
    let snapshot = {
        let _lease = fixture.store.acquire_conversation_lock(CID).unwrap();
        fixture
            .store
            .replay_epoch_snapshot_locked(CID)
            .unwrap()
            .unwrap()
    };
    let next = fixture
        .store
        .prepare_replay_epoch(
            origin().capture(Some(&snapshot)),
            CID,
            Some(identity),
            &owner,
            plan(&owner),
            ReplayHeadPublication::Summary("next model-authored head".into()),
        )
        .unwrap();
    fixture.store.publish_replay_epoch(&next).unwrap();
    let path = fixture.root.join(CID).join(MANIFEST_NAME);
    let manifest = fs::read(&path).unwrap();
    let raw = fs::read(fixture.store.existing_transcript_path_for(CID).unwrap()).unwrap();
    let error = save(&fixture, &row, "covered source cannot change").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("already represented by a compaction epoch"),
        "{error}"
    );
    assert!(
        fixture
            .store
            .delete_entry(CID, 1)
            .unwrap_err()
            .to_string()
            .contains("cannot renumber")
    );
    assert_eq!(fs::read(path).unwrap(), manifest);
    assert_eq!(
        fs::read(fixture.store.existing_transcript_path_for(CID).unwrap()).unwrap(),
        raw
    );
}
