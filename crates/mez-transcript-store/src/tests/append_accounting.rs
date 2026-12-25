//! Ordinary receipt identity, single-lease commit and interrupted publication.
//!
//! These tests use real archives and original receipt payloads. Equal raw bytes
//! cannot substitute another producer's metadata, and recovery never overwrites
//! conflicting placement or mutates an unrelated archive before preflight.

use super::*;
use crate::{ConversationTranscriptRead, TranscriptAppendBatch};
use mez_agent::{ContextBlock, ContextBlockRecord, ContextSourceKind};
use std::{sync::mpsc, time::Duration};

/// Produces equal Unicode/code bodies as independent original raw occurrences.
fn batch(cid: &str) -> TranscriptAppendBatch {
    let rows = (1..=2)
        .map(|sequence| {
            let mut row = entry(cid, sequence, TranscriptRole::Assistant);
            row.content = "equal 雪 dense {\"rows\":[1,2,3]}".into();
            row
        })
        .collect();
    TranscriptAppendBatch::owned_rows(rows).unwrap()
}

/// Live ownership and persisted value equality answer different questions.
#[test]
fn ordinary_append_live_identity_survives_only_original_clones() {
    let store = AgentTranscriptStore::new("append-identity");
    let reopened = AgentTranscriptStore::new(store.root());
    assert_eq!(store, reopened);
    assert!(store.shares_handle_identity(&store.clone()));
    assert!(!store.shares_handle_identity(&reopened));

    let original = batch("append-identity");
    let raw = TranscriptAppendBatch::rows(original.entries().to_vec()).unwrap();
    let reconstructed = raw
        .clone()
        .with_row_accounting(original.row_accounting().unwrap().clone())
        .unwrap();
    assert_eq!(original, reconstructed);
    assert!(original.shares_ordinary_proposal(&original.clone()));
    assert!(!original.shares_ordinary_proposal(&reconstructed));
    assert!(!raw.shares_ordinary_proposal(&raw.clone()));
}

/// Receipt checks must validate the whole unsealed prefix without decoding it
/// twice to verify the exact overlap. Measure both short and longer archives.
#[test]
fn ordinary_receipt_admission_and_late_settlement_decode_each_row_once() {
    let root = temp_root("ordinary-receipt-decodes");
    let store = AgentTranscriptStore::new(&root);
    let mut measurements = Vec::new();
    for (cid, count) in [("short", 12u64), ("long", 120)] {
        let prefix = TranscriptAppendBatch::owned_rows(
            (1..=count)
                .map(|sequence| entry(cid, sequence, TranscriptRole::Assistant))
                .collect(),
        )
        .unwrap();
        store.commit_accounted_transcript_batch(&prefix, 1).unwrap();
        let delta = TranscriptAppendBatch::owned_rows(vec![entry(
            cid,
            count + 1,
            TranscriptRole::Assistant,
        )])
        .unwrap();

        let before = crate::transcript_decode_count();
        store.accept_transcript_append_receipt(&delta, 2).unwrap();
        let admission = crate::transcript_decode_count() - before;
        let before = crate::transcript_decode_count();
        store.commit_accounted_transcript_batch(&delta, 2).unwrap();
        let commit = crate::transcript_decode_count() - before;
        let before = crate::transcript_decode_count();
        store.settle_transcript_append_receipt(&delta, 2).unwrap();
        let late = crate::transcript_decode_count() - before;
        measurements.push((count, admission, commit, late));
    }
    fs::remove_dir_all(root).unwrap();
    eprintln!("(prefix, admission, accounted commit, late ACK) = {measurements:?}");
    for (count, admission, commit, late) in measurements {
        assert_eq!(
            admission, count,
            "receipt admission decoded prior rows twice"
        );
        assert_eq!(
            commit, count,
            "new suffix commit should decode the prior rows only at admission"
        );
        assert_eq!(late, count + 1, "late ACK decoded committed rows twice");
    }
}

/// Exercise the real admission, writer and late-acknowledgement owners. Keep
/// row width and delta fixed; cold conversion is outside the measured calls.
#[test]
fn ordinary_warm_append_work_is_independent_of_history() {
    use crate::store::raw_frontier::{LEGACY_CONTROL, WORK};
    for legacy in [true, false] {
        LEGACY_CONTROL.set(legacy);
        let root = temp_root("warm-append-work");
        let store = AgentTranscriptStore::new(&root);
        let mut samples = Vec::new();
        for (cid, count) in [("scale-a", 159), ("scale-b", 1599)] {
            let make = |seq| {
                let mut row = entry(cid, seq, TranscriptRole::Assistant);
                // Exactly 384 bytes per physical frame, including the LF.
                row.content.clear();
                row.content = "x".repeat(383 - encode_transcript_entry(&row).unwrap().len());
                row
            };
            let prefix =
                TranscriptAppendBatch::owned_rows((1..=count).map(make).collect()).unwrap();
            store.commit_accounted_transcript_batch(&prefix, 1).unwrap();
            let warm = TranscriptAppendBatch::owned_rows(vec![make(count + 1)]).unwrap();
            store.commit_accounted_transcript_batch(&warm, 2).unwrap();
            let delta = TranscriptAppendBatch::owned_rows(vec![make(count + 2)]).unwrap();
            let length = fs::metadata(store.transcript_path(cid).unwrap())
                .unwrap()
                .len();
            assert_eq!(length, (count + 1) * 384);
            eprintln!("legacy={legacy} prefix={length}");
            let mut measure = |name, call: &dyn Fn()| {
                WORK.take();
                let before = crate::transcript_decode_work();
                let start = std::time::Instant::now();
                call();
                let elapsed = start.elapsed();
                let after = crate::transcript_decode_work();
                let decoded = (after.0 - before.0, after.1 - before.1);
                let work = WORK.take();
                eprintln!("{count} {name}: {decoded:?} {work:?} {elapsed:?}");
                if !legacy && !matches!(name, "cold" | "repair") {
                    assert_eq!(work.passes, 0);
                    assert!(work.read < 8192 && work.siblings <= 62 * work.points);
                    samples.push(decoded.0);
                }
            };
            measure("admission", &|| {
                store.accept_transcript_append_receipt(&delta, 3).unwrap();
            });
            measure("commit", &|| {
                store.commit_accounted_transcript_batch(&delta, 3).unwrap();
            });
            measure("overlap", &|| {
                assert_eq!(
                    store.commit_accounted_transcript_batch(&warm, 2).unwrap(),
                    0
                );
            });
            store.accept_transcript_append_receipt(&delta, 4).unwrap();
            measure("settlement", &|| {
                store.settle_transcript_append_receipt(&delta, 4).unwrap();
            });
            measure("late", &|| {
                store.settle_transcript_append_receipt(&delta, 4).unwrap();
            });
            measure("cold", &|| {
                AgentTranscriptStore::new(&root)
                    .settle_transcript_append_receipt(&delta, 4)
                    .unwrap();
            });
            if !legacy {
                measure("repair", &|| {
                    assert!(store.rebuild_raw_frame_index(cid).unwrap())
                });
            }
            assert_eq!(store.inspect(cid).unwrap().len() as u64, count + 2);
        }
        fs::remove_dir_all(root).unwrap();
        assert!(samples.iter().all(|&rows| rows <= 12), "{samples:?}");
    }
}

/// Cross the conversion threshold, then populate the live handle's checked cut.
fn converted(store: &AgentTranscriptStore, cid: &str) -> TranscriptAppendBatch {
    let rows = (1..=128)
        .map(|seq| entry(cid, seq, TranscriptRole::Assistant))
        .collect();
    let batch = TranscriptAppendBatch::owned_rows(rows).unwrap();
    store.commit_accounted_transcript_batch(&batch, 1).unwrap();
    store.settle_transcript_append_receipt(&batch, 1).unwrap();
    batch
}

/// A later torn append may extend a verified prefix only through its exact
/// receipt. A competing sidecar must prevent mutation before settlement.
#[test]
fn revalidated_prefix_recovers_later_torn_suffix_under_startup_lease() {
    let root = temp_root("verified-torn-suffix");
    let store = AgentTranscriptStore::new(&root);
    let cid = "converted";
    converted(&store, cid);
    let owner = "$1";
    let mut record = agent_session_metadata(owner, cid);
    record.transcript_entries = 128;
    store
        .save_agent_session_metadata(owner, std::slice::from_ref(&record))
        .unwrap();
    let backup = store
        .preserve_refused_startup_metadata(owner, &[record], &[cid].into_iter().collect())
        .unwrap();
    let digest = backup
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .rsplit('-')
        .next()
        .unwrap();
    assert_eq!(
        store
            .revalidate_refused_conversation(owner, cid, digest)
            .unwrap(),
        128
    );
    store
        .install_legacy_compaction_ranges_fixture(cid, 64, "committed prefix", Vec::new())
        .unwrap();
    let sidecar = root.join(cid).join("compaction-epoch.json");
    let original_epoch = fs::read(&sidecar).unwrap();
    let suffix =
        TranscriptAppendBatch::owned_rows(vec![entry(cid, 129, TranscriptRole::Assistant)])
            .unwrap();
    store.fail_transcript_append_before_sync();
    assert!(store.commit_accounted_transcript_batch(&suffix, 2).is_err());
    let raw = store.transcript_path(cid).unwrap();
    let mut torn = fs::read(&raw).unwrap();
    assert_eq!(torn.pop(), Some(b'\n'));
    fs::write(&raw, &torn).unwrap();
    fs::write(&sidecar, br#"{"version":1,"conversation_id":"foreign"}"#).unwrap();
    let reopened = AgentTranscriptStore::new(&root);
    let original_receipts = journals(&root);
    assert!(
        reopened
            .revalidate_refused_conversation(owner, cid, digest)
            .is_err()
    );
    assert_eq!(journals(&root), original_receipts);
    assert_eq!(fs::read(&raw).unwrap(), torn);
    fs::write(&sidecar, &original_epoch).unwrap();
    // The model reader must not open the unfinished physical frame as
    // history. It may settle it through the same authenticated writer.
    let replay = reopened
        .conversation_replay_snapshot(cid, &[], |_| {
            Some((ConversationTranscriptRead::Latest(1), true))
        })
        .unwrap();
    assert_eq!(replay.view.committed, suffix.entries());
    assert!(journals(&root).is_empty());

    // Simulate the phase after RAW and summary publication, before the
    // placement transaction commits its new sealed cut.
    let next = TranscriptAppendBatch::owned_rows(vec![entry(cid, 130, TranscriptRole::Assistant)])
        .unwrap();
    reopened.fail_transcript_append_before_sync();
    assert!(
        reopened
            .commit_accounted_transcript_batch(&next, 3)
            .is_err()
    );
    fs::File::open(&raw).unwrap().sync_all().unwrap();
    let summary_path = root.join(cid).join("summary.json");
    let mut summary: serde_json::Value =
        serde_json::from_slice(&fs::read(&summary_path).unwrap()).unwrap();
    summary["entries"] = 130.into();
    fs::write(summary_path, serde_json::to_vec(&summary).unwrap()).unwrap();
    assert!(
        reopened
            .recover_scoped_append_receipts_for_startup(
                owner,
                &[(cid, 130)].into_iter().collect(),
                Default::default()
            )
            .unwrap()
            .is_empty()
    );
    assert_eq!(reopened.inspect(cid).unwrap().len(), 130);
    assert!(journals(&root).is_empty());
    assert_eq!(fs::read(sidecar).unwrap(), original_epoch);
    fs::remove_dir_all(root).unwrap();
}

/// Two individually valid fingerprints cannot assign one occurrence to two
/// positions. Revalidation must keep the hold and leave the evidence intact.
#[test]
fn revalidation_rejects_ambiguous_committed_placement() {
    let root = temp_root("ambiguous-startup-placement");
    let store = AgentTranscriptStore::new(&root);
    let cid = "source";
    let owner = "$1";
    let mut record = agent_session_metadata(owner, cid);
    record.transcript_entries = 2;
    store
        .commit_accounted_transcript_batch(&batch(cid), 1)
        .unwrap();
    store
        .save_agent_session_metadata(owner, std::slice::from_ref(&record))
        .unwrap();
    let backup = store
        .preserve_refused_startup_metadata(owner, &[record], &[cid].into_iter().collect())
        .unwrap();
    let digest = backup
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .rsplit('-')
        .next()
        .unwrap();
    let placement = root.join(cid).join("row-origins.sqlite3");
    let db = rusqlite::Connection::open(&placement).unwrap();
    db.execute_batch("BEGIN;
        UPDATE origins SET origin=(SELECT origin FROM origins WHERE sequence='1') WHERE sequence='2';
        UPDATE row_digests SET origin=(SELECT origin FROM origins WHERE sequence='1') WHERE sequence='2';
        COMMIT;").unwrap();
    drop(db);
    let raw = store.transcript_path(cid).unwrap();
    let before = [fs::read(&raw).unwrap(), fs::read(&placement).unwrap()];
    let error = store
        .revalidate_refused_conversation(owner, cid, digest)
        .unwrap_err();
    assert!(
        error.to_string().contains("multiple original placements"),
        "{error}"
    );
    assert!(store.startup_refusal_is_retained(cid).unwrap());
    assert_eq!(
        [fs::read(&raw).unwrap(), fs::read(&placement).unwrap()],
        before
    );
    fs::remove_dir_all(root).unwrap();
}

/// Native stages fence only their own conversation, even if an ordinary
/// receipt would otherwise produce the entire required suffix.
#[test]
fn revalidation_retains_same_conversation_native_stage() {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let root = temp_root("revalidation-native-stage");
    let store = AgentTranscriptStore::new(&root);
    let cid = "source";
    let owner = "$1";
    let mut record = agent_session_metadata(owner, cid);
    record.transcript_entries = 1;
    store
        .accept_append_receipt(&[entry(cid, 1, TranscriptRole::User)], 1)
        .unwrap();
    store
        .save_agent_session_metadata(owner, std::slice::from_ref(&record))
        .unwrap();
    let backup = store
        .preserve_refused_startup_metadata(owner, &[record], &[cid].into_iter().collect())
        .unwrap();
    let digest = backup
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .rsplit('-')
        .next()
        .unwrap();
    let stage = |subject: &str| {
        let path = root
            .join(".append-receipts")
            .join(format!("{subject}-native-{}.json.tmp", "0".repeat(64)));
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .unwrap()
            .write_all(b"{\"partial\":")
            .unwrap();
        path
    };
    let local = stage(cid);
    let unrelated = stage("other");
    let raw = store.transcript_path(cid).unwrap();
    let before = journals(&root);
    assert!(
        store
            .revalidate_refused_conversation(owner, cid, digest)
            .unwrap_err()
            .message()
            .contains("pending native custody staging")
    );
    assert!(!raw.exists());
    assert_eq!(journals(&root), before);
    assert!(store.startup_refusal_is_retained(cid).unwrap());
    fs::remove_file(local).unwrap();
    assert_eq!(
        store
            .revalidate_refused_conversation(owner, cid, digest)
            .unwrap(),
        1
    );
    assert_eq!(fs::read(unrelated).unwrap(), b"{\"partial\":");
    assert!(!store.startup_refusal_is_retained(cid).unwrap());
    fs::remove_dir_all(root).unwrap();
}

/// Creates a peer source and control sharing its original occurrence, producer,
/// and event sequence. The physical rows can be accepted separately.
fn peer_receipt_rows(cid: &str) -> [TranscriptEntry; 2] {
    use mez_agent::transcript::{
        TranscriptContextEvent, TranscriptContextRecord, TranscriptPeerStateRecord,
    };
    use mez_agent::{AgentContext, ReplayConversationId, ReplayEpochContext};

    let mut owner = ReplayEpochContext::new(
        ReplayConversationId::new(cid).unwrap(),
        AgentContext::empty(),
    )
    .unwrap();
    owner
        .admit_instruction_task(
            vec![ContextBlock::user_event("prompt", "task")],
            &[],
            &[],
            0,
        )
        .unwrap();
    let peer = owner
        .append_pending_peer("peer", "original reference")
        .unwrap();
    owner.release_peer(peer).unwrap();
    let event = owner.context().chronology().last().unwrap();
    let block = event.block();
    let semantic = TranscriptContextEvent::prompt_boundary_with_event_sequence(
        block.source,
        event.sequence().get(),
        &block.label,
        &block.content,
    )
    .unwrap();
    let mut source = entry(cid, 1, TranscriptRole::System);
    source.content = TranscriptContextRecord::new(semantic, event.record(), None)
        .unwrap()
        .to_transcript_content()
        .unwrap();
    let mut control = source.clone();
    control.sequence = 2;
    control.content = TranscriptPeerStateRecord::new(owner.peer_states().unwrap().pop().unwrap())
        .unwrap()
        .to_transcript_content()
        .unwrap();
    [source, control]
}

/// Neither startup nor operator recovery may read the unfinished physical
/// suffix as peer authority. The committed source and the exact receipt for
/// its control suffice, even when the last frame has been torn.
#[test]
fn interrupted_sealed_peer_control_recovers_from_committed_source() {
    let cid = "converted";
    let owner = "$1";
    for operator in [false, true] {
        let root = temp_root("interrupted-sealed-peer");
        let store = AgentTranscriptStore::new(&root);
        converted(&store, cid);
        let [mut source, mut control] = peer_receipt_rows(cid);
        source.sequence = 129;
        control.sequence = 130;
        let source = TranscriptAppendBatch::owned_rows(vec![source]).unwrap();
        store.commit_accounted_transcript_batch(&source, 2).unwrap();
        let suffix = TranscriptAppendBatch::owned_rows(vec![control.clone()]).unwrap();
        store.fail_transcript_append_before_sync();
        assert!(store.commit_accounted_transcript_batch(&suffix, 3).is_err());
        assert_eq!(journals(&root).len(), 1);
        let raw = store.transcript_path(cid).unwrap();
        let mut torn = fs::read(&raw).unwrap();
        assert_eq!(torn.pop(), Some(b'\n'));
        fs::write(&raw, torn).unwrap();
        let store = AgentTranscriptStore::new(&root);
        if operator {
            let mut record = agent_session_metadata(owner, cid);
            record.transcript_entries = 130;
            store
                .save_agent_session_metadata(owner, std::slice::from_ref(&record))
                .unwrap();
            let backup = store
                .preserve_refused_startup_metadata(owner, &[record], &[cid].into_iter().collect())
                .unwrap();
            let digest = backup
                .file_stem()
                .unwrap()
                .to_str()
                .unwrap()
                .rsplit('-')
                .next()
                .unwrap();
            for _ in 0..2 {
                assert_eq!(
                    store
                        .revalidate_refused_conversation(owner, cid, digest)
                        .unwrap(),
                    130
                );
            }
        } else {
            for _ in 0..2 {
                let failures = store
                    .recover_scoped_append_receipts_for_startup(
                        owner,
                        &[(cid, 130)].into_iter().collect(),
                        Default::default(),
                    )
                    .unwrap();
                assert!(failures.is_empty(), "{failures:?}");
            }
        }
        assert!(journals(&root).is_empty());
        let rows = store.inspect(cid).unwrap();
        assert_eq!(rows.len(), 130);
        assert_eq!(rows.last(), Some(&control));
        fs::remove_dir_all(root).unwrap();
    }
}

/// Scoped startup must qualify a control against an earlier pending receipt
/// even when no archive exists yet, then settle the exact chain only once.
#[test]
fn startup_recovers_split_peer_receipts_in_order() {
    let root = temp_root("startup-split-peer");
    let store = AgentTranscriptStore::new(&root);
    let cid = "source";
    let rows = peer_receipt_rows(cid);
    store.accept_append_receipt(&rows[..1], 1).unwrap();
    store.accept_append_receipt(&rows[1..], 2).unwrap();
    assert!(!store.transcript_path(cid).unwrap().exists());
    for _ in 0..2 {
        let errors = store
            .recover_scoped_append_receipts_for_startup(
                "$1",
                &[(cid, 2)].into_iter().collect(),
                Default::default(),
            )
            .unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(store.inspect(cid).unwrap(), rows);
        assert!(journals(&root).is_empty());
    }
    fs::remove_dir_all(root).unwrap();
}

/// Two intact receipts spanning the saved frontier do not authorize replay
/// when the second receipt's peer control belongs to a different original.
#[test]
fn revalidation_preserves_receipts_with_mismatched_peer_source() {
    let root = temp_root("revalidation-mismatched-peer");
    let store = AgentTranscriptStore::new(&root);
    let cid = "source";
    let owner = "$1";
    let rows = peer_receipt_rows(cid);
    store.accept_append_receipt(&rows[..1], 1).unwrap();
    let source_path = journals(&root).pop().unwrap().0;
    store.accept_append_receipt(&rows[1..], 2).unwrap();
    let other_root = temp_root("revalidation-other-peer");
    let other = AgentTranscriptStore::new(&other_root);
    other
        .accept_append_receipt(&peer_receipt_rows(cid)[..1], 1)
        .unwrap();
    fs::write(source_path, journals(&other_root).pop().unwrap().1).unwrap();
    let mut record = agent_session_metadata(owner, cid);
    record.transcript_entries = 2;
    store
        .save_agent_session_metadata(owner, std::slice::from_ref(&record))
        .unwrap();
    let backup = store
        .preserve_refused_startup_metadata(owner, &[record], &[cid].into_iter().collect())
        .unwrap();
    let digest = backup
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .rsplit('-')
        .next()
        .unwrap();
    let before = journals(&root);
    let error = store
        .revalidate_refused_conversation(owner, cid, digest)
        .unwrap_err();
    assert!(
        error.message().contains("no original source custody"),
        "{error}"
    );
    assert!(!store.transcript_path(cid).unwrap().exists());
    assert_eq!(journals(&root), before);
    assert!(store.startup_refusal_is_retained(cid).unwrap());
    fs::remove_dir_all(other_root).unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// An unimported legacy binding constrains replay until a scoped checkpoint
/// supersedes it, including an explicitly empty checkpoint.
#[test]
fn startup_receipts_respect_unimported_legacy_frontier() {
    let root = temp_root("startup-legacy-frontier");
    let store = AgentTranscriptStore::new(&root);
    let cid = "source";
    let owner = "$1";
    let mut record = agent_session_metadata(owner, cid);
    record.transcript_entries = 2;
    let pending =
        TranscriptAppendBatch::owned_rows(vec![entry(cid, 1, TranscriptRole::User)]).unwrap();
    store.accept_transcript_append_receipt(&pending, 1).unwrap();
    fs::write(
        store.agent_session_metadata_file(),
        format!("{}\n", encode_agent_session_metadata(&record).unwrap()),
    )
    .unwrap();
    let raw = store.transcript_path(cid).unwrap();
    let before = journals(&root);
    assert_eq!(before.len(), 1);
    let recover = || {
        store
            .recover_scoped_append_receipts_for_startup(
                owner,
                &Default::default(),
                Default::default(),
            )
            .unwrap()
    };
    assert!(recover().contains_key(cid));
    assert!(!raw.exists());
    assert_eq!(journals(&root), before);

    store.save_agent_session_metadata(owner, &[]).unwrap();
    assert!(recover().is_empty());
    assert_eq!(store.inspect(cid).unwrap().len(), 1);
    assert!(journals(&root).is_empty());
    fs::remove_dir_all(root).unwrap();
}

/// A later row-only receipt is independent proof until the verified prefix
/// covering it has been published. Retain it on either publication failure;
/// a cold retry retires it exactly once without inventing row origins.
#[test]
fn verified_startup_binds_later_legacy_receipt_before_retirement() {
    for phase in [8, 9] {
        let root = temp_root("verified-later-legacy");
        let store = AgentTranscriptStore::new(&root);
        let cid = "source";
        let owner = "$1";
        let rows = [
            entry(cid, 1, TranscriptRole::User),
            entry(cid, 2, TranscriptRole::Assistant),
        ];
        let mut record = agent_session_metadata(owner, cid);
        record.transcript_entries = 1;
        store.accept_append_receipt(&rows[..1], 1).unwrap();
        store
            .save_agent_session_metadata(owner, std::slice::from_ref(&record))
            .unwrap();
        let backup = store
            .preserve_refused_startup_metadata(
                owner,
                std::slice::from_ref(&record),
                &[cid].into_iter().collect(),
            )
            .unwrap();
        let digest = backup
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .rsplit('-')
            .next()
            .unwrap();
        assert_eq!(
            store
                .revalidate_refused_conversation(owner, cid, digest)
                .unwrap(),
            1
        );
        record.transcript_entries = 2;
        store.save_agent_session_metadata(owner, &[record]).unwrap();
        store.accept_append_receipt(&rows[1..], 2).unwrap();
        let pending = journals(&root);
        store.fail_active_metadata_phase_for_tests(phase);
        let recover = |store: &AgentTranscriptStore| {
            store
                .recover_scoped_append_receipts_for_startup(
                    owner,
                    &[(cid, 2)].into_iter().collect(),
                    Default::default(),
                )
                .unwrap()
        };
        assert!(recover(&store).contains_key(cid));
        assert_eq!(journals(&root), pending);
        drop(store);
        for _ in 0..2 {
            let reopened = AgentTranscriptStore::new(&root);
            assert!(recover(&reopened).is_empty());
            assert!(journals(&root).is_empty());
            assert_eq!(reopened.inspect(cid).unwrap(), rows);
            assert_eq!(reopened.revalidated_startup_frontier(cid).unwrap(), Some(1));
        }
        // The saved minimum is still one, but the durable proof covers row 2.
        let reopened = AgentTranscriptStore::new(&root);
        assert!(reopened.lock_resume_replay_snapshot(cid, true).is_ok());
        // Normalization legitimately writes the same implicit occurrence IDs
        // into SQLite. This must not invalidate the already published proof.
        {
            let _lease = reopened.acquire_conversation_lock(cid).unwrap();
            reopened
                .capture_legacy_prefix_images_locked(cid, &rows)
                .unwrap();
        }
        let reopened = AgentTranscriptStore::new(&root);
        assert!(reopened.lock_direct_resume_replay_snapshot(cid).is_ok());
        let raw = reopened.transcript_path(cid).unwrap();
        let mut changed = rows[1].clone();
        changed
            .content
            .push_str(" changed after receipt retirement");
        fs::write(
            raw,
            format!(
                "{}\n{}\n",
                crate::encoding::encode_transcript_entry(&rows[0]).unwrap(),
                crate::encoding::encode_transcript_entry(&changed).unwrap()
            ),
        )
        .unwrap();
        assert!(reopened.lock_resume_replay_snapshot(cid, true).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}

/// A matching RAW row does not authorize a retained receipt to replace the
/// implicit occurrence that the operator already verified.
#[test]
fn revalidation_rejects_receipt_replacing_verified_implicit_origin() {
    let root = temp_root("verified-implicit-origin");
    let store = AgentTranscriptStore::new(&root);
    let cid = "source";
    let owner = "$1";
    let row = entry(cid, 1, TranscriptRole::Assistant);
    let mut record = agent_session_metadata(owner, cid);
    record.transcript_entries = 1;
    store
        .accept_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    store
        .save_agent_session_metadata(owner, std::slice::from_ref(&record))
        .unwrap();
    let backup = store
        .preserve_refused_startup_metadata(owner, &[record], &[cid].into_iter().collect())
        .unwrap();
    let digest = backup
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .rsplit('-')
        .next()
        .unwrap();
    assert_eq!(
        store
            .revalidate_refused_conversation(owner, cid, digest)
            .unwrap(),
        1
    );
    let raw = store.transcript_path(cid).unwrap();
    let original = fs::read(&raw).unwrap();
    let proposal = TranscriptAppendBatch::owned_rows(vec![row]).unwrap();
    let earlier_root = temp_root("earlier-implicit-origin-receipt");
    let earlier = AgentTranscriptStore::new(&earlier_root);
    earlier
        .accept_transcript_append_receipt(&proposal, 2)
        .unwrap();
    let (path, _) = journals(&earlier_root).pop().unwrap();
    fs::copy(
        &path,
        root.join(".append-receipts")
            .join(path.file_name().unwrap()),
    )
    .unwrap();
    fs::remove_dir_all(earlier_root).unwrap();
    let pending = journals(&root);
    let obligation = root.join(".startup-refusal-obligations-v1").join(cid);
    let proof = fs::read(&obligation).unwrap();
    let placement = root.join(cid).join("row-origins.sqlite3");
    let original_placement = fs::read(&placement).unwrap();
    let error = store
        .conversation_replay_snapshot(cid, &[], |_| {
            Some((ConversationTranscriptRead::Latest(1), true))
        })
        .err()
        .expect("model replay must refuse the conflicting receipt");
    assert!(
        error
            .message()
            .contains("receipt changes a verified startup occurrence placement"),
        "{error}"
    );
    assert_eq!(fs::read(&raw).unwrap(), original);
    assert_eq!(fs::read(&placement).unwrap(), original_placement);
    assert_eq!(journals(&root), pending);
    let error = store
        .revalidate_refused_conversation(owner, cid, digest)
        .unwrap_err();
    assert!(
        error
            .message()
            .contains("receipt changes a verified startup occurrence placement"),
        "{error}"
    );
    assert_eq!(fs::read(raw).unwrap(), original);
    assert_eq!(fs::read(obligation).unwrap(), proof);
    assert_eq!(journals(&root), pending);
    assert_eq!(fs::read(placement).unwrap(), original_placement);
    fs::remove_dir_all(root).unwrap();
}

/// Two row-only receipt frames cannot give one authored occurrence two original
/// positions. A release must leave the exact receipt and refusal intact.
#[test]
fn revalidation_rejects_repeated_authored_origin_in_row_only_receipt() {
    let root = temp_root("revalidation-repeated-authored-origin");
    let store = AgentTranscriptStore::new(&root);
    let cid = "source";
    let owner = "$1";
    let [first, _] = peer_receipt_rows(cid);
    let mut second = first.clone();
    second.sequence = 2;
    store.accept_append_receipt(&[first, second], 1).unwrap();
    let mut record = agent_session_metadata(owner, cid);
    record.transcript_entries = 2;
    store
        .save_agent_session_metadata(owner, std::slice::from_ref(&record))
        .unwrap();
    let receipts = journals(&root);
    let failures = store
        .recover_scoped_append_receipts_for_startup(
            owner,
            &[(cid, 2)].into_iter().collect(),
            Default::default(),
        )
        .unwrap();
    assert!(
        failures[cid]
            .message()
            .contains("multiple original placements")
    );
    assert!(!store.transcript_path(cid).unwrap().exists());
    assert_eq!(journals(&root), receipts);
    let backup = store
        .preserve_refused_startup_metadata(owner, &[record], &[cid].into_iter().collect())
        .unwrap();
    let digest = backup
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .rsplit('-')
        .next()
        .unwrap();
    let receipts = journals(&root);
    let error = store
        .revalidate_refused_conversation(owner, cid, digest)
        .unwrap_err();
    assert!(
        error.message().contains("multiple original placements"),
        "{error}"
    );
    assert!(!store.transcript_path(cid).unwrap().exists());
    assert_eq!(journals(&root), receipts);
    assert!(store.startup_refusal_is_retained(cid).unwrap());
    fs::remove_dir_all(root).unwrap();
}

/// A later accounted receipt cannot move an authored occurrence from an
/// already verified row that has not yet been materialized in SQLite.
#[test]
fn model_recovery_refuses_repeated_verified_authored_origin() {
    let root = temp_root("model-recovery-repeated-origin");
    let store = AgentTranscriptStore::new(&root);
    let cid = "source";
    let owner = "$1";
    let [first, _] = peer_receipt_rows(cid);
    let mut record = agent_session_metadata(owner, cid);
    record.transcript_entries = 1;
    store
        .accept_append_receipt(std::slice::from_ref(&first), 1)
        .unwrap();
    store
        .save_agent_session_metadata(owner, std::slice::from_ref(&record))
        .unwrap();
    let backup = store
        .preserve_refused_startup_metadata(owner, &[record], &[cid].into_iter().collect())
        .unwrap();
    let digest = backup
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .rsplit('-')
        .next()
        .unwrap();
    assert_eq!(
        store
            .revalidate_refused_conversation(owner, cid, digest)
            .unwrap(),
        1
    );
    let mut duplicate = first;
    duplicate.sequence = 2;
    let proposal = TranscriptAppendBatch::owned_rows(vec![duplicate]).unwrap();
    store
        .accept_transcript_append_receipt(&proposal, 2)
        .unwrap();
    let raw = store.transcript_path(cid).unwrap();
    let placement = root.join(cid).join("row-origins.sqlite3");
    let before = [fs::read(&raw).unwrap(), fs::read(&placement).unwrap()];
    let pending = journals(&root);
    let error = store
        .conversation_replay_snapshot(cid, &[], |_| {
            Some((ConversationTranscriptRead::Latest(2), true))
        })
        .err()
        .expect("replay must refuse the duplicate placement");
    assert!(
        error.message().contains("multiple original placements"),
        "{error}"
    );
    assert_eq!(
        [fs::read(raw).unwrap(), fs::read(placement).unwrap()],
        before
    );
    assert_eq!(journals(&root), pending);
    fs::remove_dir_all(root).unwrap();
}

/// Exact overlap does not make an already-written duplicate occurrence safe.
/// Explicit resume rejects the same archive with or without its retained receipt.
#[test]
fn direct_resume_refuses_duplicate_committed_authored_origin() {
    let root = temp_root("direct-resume-duplicate-origin");
    let store = AgentTranscriptStore::new(&root);
    let cid = "source";
    let owner = "$1";
    let [first, _] = peer_receipt_rows(cid);
    let mut record = agent_session_metadata(owner, cid);
    record.transcript_entries = 1;
    store
        .accept_append_receipt(std::slice::from_ref(&first), 1)
        .unwrap();
    store
        .save_agent_session_metadata(owner, std::slice::from_ref(&record))
        .unwrap();
    let backup = store
        .preserve_refused_startup_metadata(owner, &[record], &[cid].into_iter().collect())
        .unwrap();
    let digest = backup
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .rsplit('-')
        .next()
        .unwrap();
    assert_eq!(
        store
            .revalidate_refused_conversation(owner, cid, digest)
            .unwrap(),
        1
    );
    let mut duplicate = first;
    duplicate.sequence = 2;
    store
        .accept_append_receipt(std::slice::from_ref(&duplicate), 2)
        .unwrap();
    store.append(&duplicate).unwrap();
    let raw = store.transcript_path(cid).unwrap();
    let placement = root.join(cid).join("row-origins.sqlite3");
    let evidence = [fs::read(&raw).unwrap(), fs::read(&placement).unwrap()];
    for with_receipt in [true, false] {
        if !with_receipt {
            store
                .settle_append_receipt(std::slice::from_ref(&duplicate), 2)
                .unwrap();
        }
        let pending = journals(&root);
        let cold = AgentTranscriptStore::new(&root);
        let error = cold
            .lock_direct_resume_replay_snapshot(cid)
            .err()
            .expect("duplicate must not be adopted");
        assert!(
            error.message().contains("multiple original placements"),
            "{error}"
        );
        assert_eq!(
            [fs::read(&raw).unwrap(), fs::read(&placement).unwrap()],
            evidence
        );
        assert_eq!(journals(&root), pending);
    }
    fs::remove_dir_all(root).unwrap();
}

/// A later checkpoint can own a new refusal after an earlier verified repair.
/// The earlier prefix remains protected, even from deleting a newer row,
/// which would replace the original occurrence namespace during resequencing.
#[test]
fn revalidated_history_accepts_a_later_refusal_without_lowering_its_proof() {
    let root = temp_root("verified-repeat-refusal");
    let store = AgentTranscriptStore::new(&root);
    let cid = "source";
    let mut record = agent_session_metadata("$1", cid);
    record.transcript_entries = 2;
    let initial = batch(cid);
    store
        .commit_accounted_transcript_batch(&initial, 1)
        .unwrap();
    let preserve = |record: &AgentSessionMetadata| {
        let owner = &record.mezzanine_session_id;
        store
            .save_agent_session_metadata(owner, std::slice::from_ref(record))
            .unwrap();
        let backup = store
            .preserve_refused_startup_metadata(
                owner,
                std::slice::from_ref(record),
                &[cid].into_iter().collect(),
            )
            .unwrap();
        store.save_agent_session_metadata(owner, &[]).unwrap();
        backup
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .rsplit('-')
            .next()
            .unwrap()
            .to_owned()
    };
    let first = preserve(&record);
    assert_eq!(
        store
            .revalidate_refused_conversation("$1", cid, &first)
            .unwrap(),
        2
    );
    let next =
        TranscriptAppendBatch::owned_rows(vec![entry(cid, 3, TranscriptRole::Assistant)]).unwrap();
    store.accept_transcript_append_receipt(&next, 2).unwrap();
    record.mezzanine_session_id = "$2".into();
    record.transcript_entries = 4;
    fs::write(
        store.agent_session_metadata_file(),
        format!("{}\n", encode_agent_session_metadata(&record).unwrap()),
    )
    .unwrap();
    store.save_agent_session_metadata("$3", &[]).unwrap();
    let raw = store.transcript_path(cid).unwrap();
    let before = fs::read(&raw).unwrap();
    let pending = journals(&root);
    assert!(
        store
            .recover_scoped_append_receipts_for_startup(
                "$3",
                &Default::default(),
                Default::default()
            )
            .unwrap()
            .is_empty()
    );
    assert_eq!(fs::read(&raw).unwrap(), before);
    assert_eq!(journals(&root), pending);
    assert_eq!(
        store.load_agent_session_metadata("$2").unwrap(),
        vec![record.clone()]
    );
    assert!(
        store
            .recover_scoped_append_receipts_for_startup(
                "$2",
                &Default::default(),
                Default::default()
            )
            .unwrap()
            .contains_key(cid)
    );
    assert_eq!(fs::read(&raw).unwrap(), before);
    assert_eq!(journals(&root), pending);
    let second = preserve(&record);
    assert!(
        store
            .revalidate_refused_conversation("$1", cid, &first)
            .is_err()
    );
    assert!(
        store
            .revalidate_refused_conversation("$2", cid, &second)
            .is_err()
    );
    let fourth =
        TranscriptAppendBatch::owned_rows(vec![entry(cid, 4, TranscriptRole::Assistant)]).unwrap();
    store.accept_transcript_append_receipt(&fourth, 3).unwrap();
    assert_eq!(
        store
            .revalidate_refused_conversation("$2", cid, &second)
            .unwrap(),
        4
    );
    let last =
        TranscriptAppendBatch::owned_rows(vec![entry(cid, 5, TranscriptRole::Assistant)]).unwrap();
    store.commit_accounted_transcript_batch(&last, 4).unwrap();
    assert!(store.delete_entry(cid, 5).is_err());
    let later =
        TranscriptAppendBatch::owned_rows(vec![entry(cid, 6, TranscriptRole::Assistant)]).unwrap();
    store.accept_transcript_append_receipt(&later, 5).unwrap();
    assert!(
        store
            .recover_scoped_append_receipts_for_startup(
                "$3",
                &Default::default(),
                Default::default()
            )
            .unwrap()
            .is_empty()
    );
    assert!(journals(&root).is_empty());
    assert_eq!(
        store
            .lock_resume_replay_snapshot(cid, true)
            .unwrap()
            .position
            .logical_high_water,
        6
    );
    fs::remove_dir_all(root).unwrap();
}

/// Only untouched sealed frames may defer detection past retirement. The
/// previously active frame stays protected even though a newer row landed.
#[test]
fn converted_post_sync_damage_detection_boundary() {
    for index in [0, 127, 128] {
        let root = temp_root("converted-post-sync");
        let store = AgentTranscriptStore::new(&root);
        let cid = "converted";
        let prefix = converted(&store, cid);
        let batch =
            TranscriptAppendBatch::owned_rows(vec![entry(cid, 129, TranscriptRole::Assistant)])
                .unwrap();
        let path = store.transcript_path(cid).unwrap();
        let (observed, entered) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        *store.receipt_settlement_scan_barrier.lock().unwrap() =
            Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
        let writer = std::thread::spawn({
            let store = store.clone();
            let batch = batch.clone();
            move || store.commit_accounted_transcript_batch(&batch, 2)
        });
        entered.recv_timeout(Duration::from_secs(10)).unwrap();
        let original = fs::read(&path).unwrap();
        let mut changed = original.clone();
        let row = changed.split_mut(|&b| b == b'\n').nth(index).unwrap();
        let pos = row.windows(7).position(|w| w == b"content").unwrap();
        row[pos] = b'C';
        fs::write(&path, &changed).unwrap();
        release.send(()).unwrap();
        let result = writer.join().unwrap();
        assert_eq!(result.is_ok(), index == 0, "{index}: {result:?}");
        assert_eq!(journals(&root).len(), usize::from(index != 0));
        assert!(store.inspect(cid).is_err());
        assert!(
            AgentTranscriptStore::new(&root)
                .accept_transcript_append_receipt(&batch, 3)
                .is_err()
        );
        assert!(store.settle_transcript_append_receipt(&prefix, 1).is_err());
        assert_eq!(fs::read(&path).unwrap(), changed);
        fs::write(&path, &original).unwrap();
        assert_eq!(
            store.commit_accounted_transcript_batch(&batch, 2).unwrap(),
            0
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(journals(&root).is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn converted_torn_suffix_requires_original_receipt_and_exact_bytes() {
    for fault in ["utf8", "newline", "complete", "summary", "wrong", "owner"] {
        let root = temp_root("converted-torn");
        let store = AgentTranscriptStore::new(&root);
        let cid = "converted";
        let prefix = converted(&store, cid);
        let batch = TranscriptAppendBatch::owned_rows(
            (129..=131)
                .map(|seq| {
                    let mut row = entry(cid, seq, TranscriptRole::Assistant);
                    row.content = "雪".into();
                    row
                })
                .collect(),
        )
        .unwrap();
        store.fail_transcript_append_before_sync();
        assert!(store.commit_accounted_transcript_batch(&batch, 2).is_err());
        let path = store.transcript_path(cid).unwrap();
        let complete = fs::read(&path).unwrap();
        let mut torn = complete.clone();
        let last = torn.windows(3).rposition(|w| w == "雪".as_bytes()).unwrap();
        match fault {
            "utf8" => torn.truncate(last + 1),
            "newline" => {
                torn.pop();
            }
            "wrong" => torn[last] ^= 1,
            "summary" => fs::write(root.join(cid).join("summary.json"), b"{\"version\":").unwrap(),
            "owner" => {
                fs::remove_file(&journals(&root)[0].0).unwrap();
            }
            _ => (),
        }
        fs::write(&path, &torn).unwrap();
        let reopened = AgentTranscriptStore::new(&root);
        let retained = journals(&root);
        assert!(
            reopened
                .commit_accounted_transcript_batch(&batch, 3)
                .is_err()
        );
        assert_eq!(journals(&root), retained);
        if fault == "owner" {
            assert!(
                reopened
                    .commit_accounted_transcript_batch(&batch, 2)
                    .is_err()
            );
        } else if fault == "wrong" {
            assert!(reopened.recover_append_receipts().is_err());
        } else {
            if fault == "utf8" {
                let replay = reopened
                    .conversation_replay_snapshot(cid, &[], |_| {
                        Some((ConversationTranscriptRead::Latest(3), true))
                    })
                    .unwrap();
                assert_eq!(replay.view.committed, batch.entries());
                for (seq, origin) in batch.row_accounting().unwrap().origins() {
                    assert_eq!(&replay.row_origins[seq], origin);
                }
            } else {
                reopened.recover_append_receipts().unwrap();
            }
            assert_eq!(fs::read(&path).unwrap(), complete);
            assert!(journals(&root).is_empty());
            let final_store = AgentTranscriptStore::new(&root);
            final_store
                .settle_transcript_append_receipt(&prefix, 1)
                .unwrap();
            final_store
                .settle_transcript_append_receipt(&batch, 2)
                .unwrap();
            assert_eq!(final_store.inspect(cid).unwrap().len(), 131);
            fs::remove_dir_all(root).unwrap();
            continue;
        }
        assert_eq!(journals(&root), retained);
        assert_eq!(fs::read(&path).unwrap(), torn);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn converted_waits_for_delayed_accounting_and_preserves_seals_on_noop() {
    let root = temp_root("converted-delayed");
    let store = AgentTranscriptStore::new(&root);
    let cid = "delayed";
    let first =
        TranscriptAppendBatch::owned_rows(vec![entry(cid, 1, TranscriptRole::Assistant)]).unwrap();
    store.accept_transcript_append_receipt(&first, 1).unwrap();
    store.append_many(first.entries()).unwrap();
    let rest = TranscriptAppendBatch::owned_rows(
        (2..=128)
            .map(|seq| entry(cid, seq, TranscriptRole::Assistant))
            .collect(),
    )
    .unwrap();
    store.commit_accounted_transcript_batch(&rest, 2).unwrap();
    assert!(!store.rebuild_raw_frame_index(cid).unwrap());
    store.recover_append_receipts().unwrap();
    assert!(store.rebuild_raw_frame_index(cid).unwrap());
    assert_eq!(store.append_many(first.entries()).unwrap(), 0);
    assert!(
        store
            .append_many(&[entry(cid, 130, TranscriptRole::Assistant)])
            .is_err()
    );
    assert!(
        store
            .append_many(&[entry(cid, 1, TranscriptRole::User)])
            .is_err()
    );
    assert!(store.rebuild_raw_frame_index(cid).unwrap());
    let reopened = AgentTranscriptStore::new(&root);
    reopened
        .settle_transcript_append_receipt(&first, 1)
        .unwrap();
    reopened.settle_transcript_append_receipt(&rest, 2).unwrap();
    assert!(journals(&root).is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn converted_mixed_system_sources_require_checked_scan_not_point_lookup() {
    let root = temp_root("converted-mixed-sources");
    let store = AgentTranscriptStore::new(&root);
    let cid = "mixed";
    let first = entry(cid, 1, TranscriptRole::System);
    store
        .accept_append_receipt(std::slice::from_ref(&first), 1)
        .unwrap();
    store.append(&first).unwrap();
    let rest = TranscriptAppendBatch::owned_rows(
        (2..=128)
            .map(|seq| entry(cid, seq, TranscriptRole::Assistant))
            .collect(),
    )
    .unwrap();
    store.commit_accounted_transcript_batch(&rest, 2).unwrap();
    assert!(store.rebuild_raw_frame_index(cid).unwrap());
    let ids = rest
        .row_accounting()
        .unwrap()
        .origins()
        .values()
        .take(1)
        .copied()
        .collect();
    assert!(store.sealed_occurrences(cid, &ids).unwrap().is_none());
    store.recover_append_receipts().unwrap();
    assert!(journals(&root).is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn legacy_partial_receipt_repairs_torn_summary_in_one_retry() {
    for mode in ["global", "scoped", "operator"] {
        let root = temp_root("legacy-partial-summary");
        let store = AgentTranscriptStore::new(&root);
        let original = batch("partial");
        store.fail_transcript_append_after_first();
        assert!(
            store
                .commit_accounted_transcript_batch(&original, 1)
                .is_err()
        );
        fs::write(root.join("partial/summary.json"), b"{\"version\":").unwrap();
        let cold = AgentTranscriptStore::new(&root);
        match mode {
            "global" => cold.recover_append_receipts().unwrap(),
            "scoped" => {
                let failures = cold
                    .recover_scoped_append_receipts_for_startup(
                        "$1",
                        &[("partial", 2)].into_iter().collect(),
                        Default::default(),
                    )
                    .unwrap();
                assert!(failures.is_empty(), "{failures:?}");
            }
            _ => {
                let mut record = agent_session_metadata("$1", "partial");
                record.transcript_entries = 2;
                let records = [record];
                cold.save_agent_session_metadata("$1", &records).unwrap();
                let backup = cold
                    .preserve_refused_startup_metadata(
                        "$1",
                        &records,
                        &["partial"].into_iter().collect(),
                    )
                    .unwrap();
                let digest = backup
                    .file_stem()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .rsplit('-')
                    .next()
                    .unwrap();
                assert_eq!(
                    cold.revalidate_refused_conversation("$1", "partial", digest)
                        .unwrap(),
                    2
                );
            }
        }
        assert_eq!(cold.inspect("partial").unwrap(), original.entries());
        assert_eq!(cold.summary("partial").unwrap().unwrap().entries, 2);
        assert!(journals(&root).is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}

/// Historical framing is physical evidence, not a request to normalize it.
/// The oversized row is outside the active tail but still checked on demand.
#[test]
fn converted_preserves_crlf_and_checks_oversized_occurrences_on_use() {
    let root = temp_root("converted-large");
    let store = AgentTranscriptStore::new(&root);
    let cid = "converted";
    let first = entry(cid, 1, TranscriptRole::User);
    store.append(&first).unwrap();
    let path = store.transcript_path(cid).unwrap();
    let original = format!("{}\r\n", encode_transcript_entry(&first).unwrap());
    fs::write(&path, &original).unwrap();
    let mut large = entry(cid, 2, TranscriptRole::Assistant);
    large.content = "x".repeat(1024 * 1024 + 1);
    let batch = TranscriptAppendBatch::owned_rows(vec![large]).unwrap();
    store.commit_accounted_transcript_batch(&batch, 2).unwrap();
    let ids = batch
        .row_accounting()
        .unwrap()
        .origins()
        .values()
        .copied()
        .collect();
    assert_eq!(
        store.sealed_occurrences(cid, &ids).unwrap().unwrap(),
        batch.entries()
    );
    let mut bytes = fs::read(&path).unwrap();
    assert!(bytes.starts_with(original.as_bytes()));
    bytes[5000] = b'y';
    fs::write(&path, &bytes).unwrap();
    assert!(store.sealed_occurrences(cid, &ids).is_err());
    assert!(store.settle_transcript_append_receipt(&batch, 2).is_err());
    assert!(store.inspect(cid).is_err());
    fs::remove_dir_all(root).unwrap();
}

/// Neither damaged placement nor changed source may be blessed by rebuilding
/// the disposable locator. A rollback leaves the original evidence intact.
#[test]
fn converted_repair_requires_original_bytes_and_accounting() {
    let root = temp_root("converted-repair");
    let store = AgentTranscriptStore::new(&root);
    let cid = "converted";
    let prefix = converted(&store, cid);
    let path = store.transcript_path(cid).unwrap();
    let raw = fs::read(&path).unwrap();
    let db = rusqlite::Connection::open(root.join(cid).join("row-origins.sqlite3")).unwrap();
    db.execute_batch("UPDATE raw_frames SET start=start+1 WHERE sequence=3; DELETE FROM raw_nodes WHERE height=0 AND slot=0;").unwrap();
    assert!(store.settle_transcript_append_receipt(&prefix, 1).is_err());
    let mut damaged = raw.clone();
    let pos = damaged.windows(7).position(|w| w == b"content").unwrap();
    damaged[pos] = b'C';
    fs::write(&path, &damaged).unwrap();
    assert!(store.rebuild_raw_frame_index(cid).is_err());
    assert_eq!(fs::read(&path).unwrap(), damaged);
    fs::write(&path, &raw).unwrap();
    assert!(store.inspect(cid).is_err());
    assert!(store.rebuild_raw_frame_index(cid).unwrap());
    store.settle_transcript_append_receipt(&prefix, 1).unwrap();
    assert_eq!(store.next_sequence(cid).unwrap(), 129);
    db.execute_batch(
        "DELETE FROM row_digests WHERE sequence='3'; DELETE FROM origins WHERE sequence='3';",
    )
    .unwrap();
    assert!(store.inspect(cid).is_err());
    assert!(store.rebuild_raw_frame_index(cid).is_err());
    assert!(store.archive_session(cid, 123).is_err());
    drop(db);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn converted_archive_restores_original_seals_and_occurrences() {
    let root = temp_root("converted-restore");
    let store = AgentTranscriptStore::new(&root);
    let cid = "converted";
    let prefix = converted(&store, cid);
    let path = store.transcript_path(cid).unwrap();
    let raw = fs::read(&path).unwrap();
    store.archive_session(cid, 123).unwrap();
    assert!(!path.exists());
    store.restore_archived_session(cid).unwrap();
    let reopened = AgentTranscriptStore::new(&root);
    reopened
        .settle_transcript_append_receipt(&prefix, 1)
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), raw);
    assert_eq!(reopened.inspect(cid).unwrap(), prefix.entries());
    assert!(journals(&root).is_empty());
    fs::remove_dir_all(root).unwrap();
}

/// Captures exact journal evidence without interpreting it as source authority.
fn journals(root: &std::path::Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut paths = fs::read_dir(root.join(".append-receipts"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

/// The v6 domain binds the original proposal, not just equal physical rows.
/// Exact retries remain journal-only until commit; late completion requires
/// exact raw bytes and original published placement before it can retire.
#[test]
fn ordinary_accounted_receipt_binds_original_proposal_through_commit_and_retry() {
    let root = temp_root("ordinary-accounted-codec");
    let store = AgentTranscriptStore::new(&root);
    let original = batch("accounted-ordinary");
    let origins = original.row_accounting().unwrap().origins().clone();
    assert_ne!(origins[&1], origins[&2]);
    store
        .accept_transcript_append_receipt(&original, 7)
        .unwrap();
    assert!(
        !store
            .transcript_path(original.conversation_id())
            .unwrap()
            .exists()
    );
    let retained = journals(&root);
    assert_eq!(retained.len(), 1);
    let encoded: serde_json::Value = serde_json::from_slice(&retained[0].1).unwrap();
    assert_eq!(encoded["version"], 6);
    assert_eq!(encoded["row_accounting"]["version"], 1);
    assert!(encoded.get("compaction_epoch").is_none());
    assert!(encoded.get("initial_row_accounting").is_none());
    store
        .accept_transcript_append_receipt(&original.clone(), 7)
        .unwrap();
    assert_eq!(journals(&root), retained);
    let foreign = TranscriptAppendBatch::owned_rows(original.entries().to_vec()).unwrap();
    assert!(store.accept_transcript_append_receipt(&foreign, 7).is_err());
    assert_eq!(journals(&root), retained);
    assert!(
        store
            .settle_transcript_append_receipt(&original, 7)
            .is_err()
    );
    assert_eq!(journals(&root), retained);
    assert!(
        store
            .commit_accounted_transcript_batch(&original, 7)
            .unwrap()
            > 0
    );
    assert!(store.pending_append_receipts().unwrap().is_empty());
    let raw = fs::read(store.transcript_path(original.conversation_id()).unwrap()).unwrap();
    // A future bounded replay can verify a lagging original proposal without
    // trusting text or an occurrence alone: the existing accounting owner must
    // durably bind every persisted field to that same original occurrence.
    let index = rusqlite::Connection::open(
        root.join(original.conversation_id())
            .join("row-origins.sqlite3"),
    )
    .unwrap();
    for row in original.entries() {
        let (origin, digest): (String, String) = index
            .query_row(
                "SELECT origin, digest FROM row_digests WHERE sequence=?1",
                [row.sequence.to_string()],
                |value| Ok((value.get(0)?, value.get(1)?)),
            )
            .unwrap();
        assert_eq!(origin, String::from(origins[&row.sequence]));
        assert_eq!(digest, store.transcript_entry_revision(row).unwrap());
    }
    drop(index);
    assert_eq!(
        store.inspect(original.conversation_id()).unwrap(),
        original.entries()
    );
    assert_eq!(
        store
            .commit_accounted_transcript_batch(&original.clone(), 7)
            .unwrap(),
        0
    );
    assert_eq!(
        fs::read(store.transcript_path(original.conversation_id()).unwrap()).unwrap(),
        raw
    );
    let cold = AgentTranscriptStore::new(&root)
        .conversation_replay_snapshot(original.conversation_id(), &[], |_| {
            Some((ConversationTranscriptRead::All, true))
        })
        .unwrap();
    assert_eq!(cold.row_origins, origins);
    assert!(
        store
            .commit_accounted_transcript_batch(&foreign, 8)
            .is_err()
    );
    assert!(store.pending_append_receipts().unwrap().is_empty());
    fs::remove_dir_all(root).unwrap();
}

/// Tampering with a well-shaped original proposal must invalidate its digest,
/// including descriptive costs. Unsupported shapes must likewise preserve the
/// damaged journal and refuse recovery before an earlier unrelated write.
#[test]
fn ordinary_accounted_receipt_rejects_tampering_before_unrelated_recovery() {
    for fault in ["origin", "cost", "version", "unknown-field", "initial"] {
        let root = temp_root("ordinary-accounted-tamper");
        let store = AgentTranscriptStore::new(&root);
        let proposed = batch("zzz-tampered");
        let origin = proposed.row_accounting().unwrap().origins()[&1];
        let record = ContextBlockRecord::for_occurrence(
            origin,
            &ContextBlock::reference_event(
                ContextSourceKind::TranscriptAssistant,
                "source",
                "rendered source",
            ),
        )
        .unwrap();
        let mut accounting = serde_json::to_value(proposed.row_accounting().unwrap()).unwrap();
        accounting["records"]["1"] = serde_json::to_value(record).unwrap();
        let original = TranscriptAppendBatch::rows(proposed.entries().to_vec())
            .unwrap()
            .with_row_accounting(serde_json::from_value(accounting).unwrap())
            .unwrap();
        store
            .accept_transcript_append_receipt(&original, 1)
            .unwrap();
        let (path, bytes) = journals(&root).pop().unwrap();
        let mut encoded: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        match fault {
            "origin" => {
                let replacement = mez_agent::ContextBlockOccurrenceId::allocate();
                let value = serde_json::to_value(replacement).unwrap();
                encoded["row_accounting"]["origins"]["1"] = value.clone();
                encoded["row_accounting"]["records"]["1"]["occurrence_id"] = value;
            }
            "cost" => {
                let cost = &mut encoded["row_accounting"]["records"]["1"]["framed_input_tokens"];
                *cost = (cost.as_u64().unwrap() + 1).into();
            }
            "version" => encoded["row_accounting"]["version"] = 99.into(),
            "unknown-field" => encoded["row_accounting"]["future_authority"] = true.into(),
            _ => encoded["initial_row_accounting"] = encoded["row_accounting"].clone(),
        }
        fs::write(&path, serde_json::to_vec(&encoded).unwrap()).unwrap();
        // Admit the independent owner first so its valid journal exists even
        // while the selected conversation's damaged receipt remains isolated.
        let earlier = entry("000-earlier", 1, TranscriptRole::User);
        store
            .accept_append_receipt(std::slice::from_ref(&earlier), 1)
            .unwrap();
        let retained = journals(&root);
        assert!(store.pending_append_receipts().is_err(), "{fault}");
        assert!(store.recover_append_receipts().is_err(), "{fault}");
        assert_eq!(journals(&root), retained, "{fault}");
        for cid in [original.conversation_id(), &earlier.conversation_id] {
            assert!(!store.transcript_path(cid).unwrap().exists(), "{fault}");
        }
        let independent = entry("independent-healthy", 1, TranscriptRole::User);
        store.append(&independent).unwrap();
        assert_eq!(
            store.inspect(&independent.conversation_id).unwrap(),
            vec![independent]
        );
        fs::remove_dir_all(root).unwrap();
    }
}

/// An accepted journal owns the raw/map crash window. Both a partial raw prefix
/// and complete raw rows with no overrides recover under the replay's existing
/// lease, without deadlock or draining another conversation's valid receipt.
#[test]
fn ordinary_accounted_cold_replay_recovers_partial_publication_under_one_lease() {
    for whole_raw in [false, true] {
        let root = temp_root("ordinary-accounted-partial");
        let store = AgentTranscriptStore::new(&root);
        let original = batch("original-partial");
        store
            .accept_transcript_append_receipt(&original, 1)
            .unwrap();
        let unrelated = entry("unrelated-pending", 1, TranscriptRole::User);
        store
            .accept_append_receipt(std::slice::from_ref(&unrelated), 1)
            .unwrap();
        store
            .append_many(if whole_raw {
                original.entries()
            } else {
                &original.entries()[..1]
            })
            .unwrap();
        let prefix = fs::read(store.transcript_path(original.conversation_id()).unwrap()).unwrap();
        if whole_raw {
            let before = journals(&root);
            let error = store
                .lock_direct_resume_replay_snapshot(original.conversation_id())
                .err()
                .unwrap();
            assert!(
                error
                    .message()
                    .contains("occurrence publication is incomplete"),
                "{error}"
            );
            assert_eq!(journals(&root), before);
            assert_eq!(
                fs::read(store.transcript_path(original.conversation_id()).unwrap()).unwrap(),
                prefix
            );
        }
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn({
            let cold = AgentTranscriptStore::new(&root);
            move || {
                tx.send(
                    cold.conversation_replay_snapshot("original-partial", &[], |_| {
                        // The healthy Latest path can reuse its pre-recovery
                        // scan; this fixture must instead see the recovered tail.
                        Some((ConversationTranscriptRead::Latest(2), true))
                    }),
                )
                .unwrap()
            }
        });
        let replay = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("single-lease replay must finish")
            .unwrap();
        worker.join().unwrap();
        assert_eq!(replay.view.committed, original.entries());
        assert_eq!(
            replay.row_origins,
            *original.row_accounting().unwrap().origins()
        );
        assert!(
            fs::read(store.transcript_path(original.conversation_id()).unwrap())
                .unwrap()
                .starts_with(&prefix)
        );
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![unrelated.clone()]]
        );
        assert!(
            !store
                .transcript_path(&unrelated.conversation_id)
                .unwrap()
                .exists()
        );
        fs::remove_dir_all(root).unwrap();
    }
}

/// A conflicting retained receipt is refused after one strict archive pass.
/// No reconciliation or row publication should take place on this path.
#[test]
fn ordinary_accounted_replay_recovery_conflict_scans_archive_once() {
    let root = temp_root("ordinary-recovery-conflict-decodes");
    let store = AgentTranscriptStore::new(&root);
    let cid = "recovery-conflict";
    let retained = batch(cid);
    store
        .accept_transcript_append_receipt(&retained, 1)
        .unwrap();
    let mut rows = retained.entries().to_vec();
    rows[0].content.push_str(" different durable row");
    rows.extend((3..=12).map(|sequence| entry(cid, sequence, TranscriptRole::Assistant)));
    store.append_many(&rows).unwrap();
    let path = store.transcript_path(cid).unwrap();
    let raw = fs::read(&path).unwrap();
    let receipts = journals(&root);

    let before = crate::transcript_decode_count();
    let result = store
        .conversation_replay_snapshot(cid, &[], |_| Some((ConversationTranscriptRead::All, true)));
    let decoded = crate::transcript_decode_count() - before;
    let unchanged = fs::read(path).unwrap() == raw && journals(&root) == receipts;
    fs::remove_dir_all(&root).unwrap();
    assert!(!root.exists());

    let error = result
        .err()
        .expect("conflicting durable row must refuse replay");
    assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::Conflict);
    assert_eq!(
        error.message(),
        "replay recovery receipt conflicts with durable source"
    );
    assert!(
        unchanged,
        "refusal must retain the original archive and receipt"
    );
    // One preceding legacy handoff scan, then one checked recovery scan.
    assert!(
        decoded <= 2 * rows.len() as u64,
        "{decoded} archive decodes"
    );
}

/// Fresh proposals cannot adopt already committed unaccounted history merely
/// because all raw fields match. Genuine legacy archive identity stays intact.
#[test]
fn ordinary_accounted_admission_refuses_equal_committed_legacy_adoption() {
    let root = temp_root("ordinary-accounted-legacy-adoption");
    let store = AgentTranscriptStore::new(&root);
    let original = batch("legacy-committed");
    store.append_many(original.entries()).unwrap();
    let raw = fs::read(store.transcript_path(original.conversation_id()).unwrap()).unwrap();
    let before = store
        .conversation_replay_snapshot(original.conversation_id(), &[], |_| {
            Some((ConversationTranscriptRead::All, true))
        })
        .unwrap();
    assert_ne!(
        before.row_origins,
        *original.row_accounting().unwrap().origins()
    );
    assert!(
        store
            .accept_transcript_append_receipt(&original, 1)
            .is_err()
    );
    assert!(store.pending_append_receipts().unwrap().is_empty());
    let after = store
        .conversation_replay_snapshot(original.conversation_id(), &[], |_| {
            Some((ConversationTranscriptRead::All, true))
        })
        .unwrap();
    assert_eq!(before.row_origins, after.row_origins);
    assert_eq!(
        fs::read(store.transcript_path(original.conversation_id()).unwrap()).unwrap(),
        raw
    );
    fs::remove_dir_all(root).unwrap();
}

/// Global recovery must preflight immutable placement and descriptive cache
/// integrity before an earlier valid receipt can write unrelated raw history.
/// Corruption remains for diagnosis while independent ordinary I/O still works.
#[test]
fn ordinary_accounted_recovery_preflights_conflicts_before_unrelated_mutation() {
    for fault in [
        "placement",
        "cache-identity",
        "cache-format",
        "schema",
        "missing",
    ] {
        let root = temp_root("ordinary-accounted-global-preflight");
        let store = AgentTranscriptStore::new(&root);
        let original = batch("zzz-accounted");
        store
            .commit_accounted_transcript_batch(&original, 1)
            .unwrap();
        store
            .accept_transcript_append_receipt(&original, 1)
            .unwrap();
        let earlier = entry("000-earlier", 1, TranscriptRole::User);
        store
            .accept_append_receipt(std::slice::from_ref(&earlier), 1)
            .unwrap();
        let database = root.join("zzz-accounted/row-origins.sqlite3");
        let foreign = ContextBlockRecord::allocate(&ContextBlock::reference_event(
            ContextSourceKind::TranscriptAssistant,
            "foreign",
            "foreign source",
        ))
        .unwrap();
        if fault == "missing" {
            fs::remove_file(&database).unwrap();
        } else {
            let db = Connection::open(&database).unwrap();
            match fault {
                "placement" => {
                    db.execute(
                        "UPDATE origins SET origin=?1 WHERE sequence='2'",
                        [String::from(foreign.occurrence_id())],
                    )
                    .unwrap();
                }
                "schema" => {
                    db.execute_batch("DROP TABLE row_costs;").unwrap();
                }
                _ => {
                    let origin = original.row_accounting().unwrap().origins()[&2];
                    let record = if fault == "cache-identity" {
                        foreign
                    } else {
                        ContextBlockRecord::for_occurrence(
                            origin,
                            &ContextBlock::reference_event(
                                ContextSourceKind::TranscriptAssistant,
                                "cached",
                                "source",
                            ),
                        )
                        .unwrap()
                    };
                    let mut encoded = serde_json::to_value(record).unwrap();
                    if fault == "cache-format" {
                        encoded["format_version"] = 99.into();
                    }
                    db.execute(
                        "INSERT INTO row_costs VALUES (?1, ?2)",
                        rusqlite::params![String::from(origin), encoded.to_string()],
                    )
                    .unwrap();
                }
            }
        }
        let retained = journals(&root);
        let data = fs::read(&database).ok();
        let raw = fs::read(store.transcript_path(original.conversation_id()).unwrap()).unwrap();
        assert!(store.recover_append_receipts().is_err(), "{fault}");
        assert_eq!(journals(&root), retained, "{fault}");
        assert_eq!(fs::read(&database).ok(), data, "{fault}");
        assert_eq!(
            fs::read(store.transcript_path(original.conversation_id()).unwrap()).unwrap(),
            raw,
            "{fault}"
        );
        assert!(
            !store
                .transcript_path(&earlier.conversation_id)
                .unwrap()
                .exists(),
            "{fault}"
        );
        let independent = entry("independent-append", 1, TranscriptRole::User);
        store.append(&independent).unwrap();
        assert_eq!(
            store.inspect(&independent.conversation_id).unwrap(),
            vec![independent]
        );
        fs::remove_dir_all(root).unwrap();
    }
}
