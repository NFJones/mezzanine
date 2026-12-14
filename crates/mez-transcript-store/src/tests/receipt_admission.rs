//! Deterministic exact-conversation receipt admission/retirement regressions.
//!
//! Fixtures use temporary stores and per-handle channel barriers, never physical
//! shell processes or providers. Every competing settlement finishes after the
//! reader enumerates paths and before it can open those paths.

use super::*;
use std::sync::mpsc;
use std::time::Duration;

/// The same physical overlap proof applies before admission and during a
/// writer's receipt recheck, but neither failure grants receipt retirement.
#[test]
fn accounted_receipt_distinguishes_verified_overlap_from_unqualified_failure() {
    let root = temp_root("receipt-verified-overlap");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("verified-overlap", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let different = TranscriptEntry {
        content: "different durable content".into(),
        ..row.clone()
    };
    let bytes = format!("{}\n", encode_transcript_entry(&different).unwrap());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, &bytes).unwrap();
    let admission = store
        .accept_transcript_append_receipt(&batch, 1)
        .unwrap_err();
    assert_eq!(admission.kind(), crate::TranscriptStoreErrorKind::Conflict);
    assert!(admission.is_verified_receipt_overlap_mismatch());
    assert!(admission.overlap_receipt_artifacts_observed_absent());
    assert!(store.pending_append_receipts().unwrap().is_empty());
    assert_eq!(fs::read_to_string(&path).unwrap(), bytes);

    fs::remove_file(&path).unwrap();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    fs::write(&path, &bytes).unwrap();
    let append = store
        .commit_accounted_transcript_batch(&batch, 1)
        .unwrap_err();
    assert!(append.is_verified_receipt_overlap_mismatch());
    assert!(!append.overlap_receipt_artifacts_observed_absent());
    assert_eq!(
        append.ordinary_append_stage(),
        Some(crate::OrdinaryAppendFailureStage::ReceiptAdmission)
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), bytes);

    let directory = root.join(".append-receipts");
    let receipt = fs::read_dir(&directory)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let original_receipt = fs::read(&receipt).unwrap();
    let staged = receipt.with_extension("json.tmp");
    fs::rename(&receipt, &staged).unwrap();
    let staged_refusal = store
        .accept_transcript_append_receipt(&batch, 1)
        .unwrap_err();
    assert!(staged_refusal.is_verified_receipt_overlap_mismatch());
    assert!(!staged_refusal.overlap_receipt_artifacts_observed_absent());
    assert_eq!(fs::read(&staged).unwrap(), original_receipt);
    assert!(!receipt.exists());
    fs::rename(&staged, &receipt).unwrap();

    let alias = path.with_extension("alias");
    fs::hard_link(&path, &alias).unwrap();
    let linked = store
        .commit_accounted_transcript_batch(&batch, 1)
        .unwrap_err();
    assert!(!linked.is_verified_receipt_overlap_mismatch());
    fs::remove_file(alias).unwrap();
    fs::write(&path, "malformed RAW\n").unwrap();
    let malformed = store
        .commit_accounted_transcript_batch(&batch, 1)
        .unwrap_err();
    assert!(!malformed.is_verified_receipt_overlap_mismatch());
    assert_eq!(store.pending_append_receipts().unwrap(), vec![vec![row]]);
    fs::remove_dir_all(root).unwrap();
}

/// An exact row match on an unlinked descriptor does not qualify the selected
/// archive, even if its replacement contains the same bytes.
#[test]
fn receipt_overlap_refuses_raw_replacement_during_scan() {
    let root = temp_root("receipt-overlap-replacement");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("overlap-replacement", 1, TranscriptRole::User);
    let path = store.transcript_path(&row.conversation_id).unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bytes = format!("{}\n", encode_transcript_entry(&row).unwrap());
    fs::write(&path, &bytes).unwrap();
    let replacement = path.with_extension("replacement");
    fs::write(&replacement, &bytes).unwrap();
    let lease = store
        .acquire_conversation_lock(&row.conversation_id)
        .unwrap();
    assert_eq!(
        store
            .inspect_claimed_transcript_rows_locked(&row.conversation_id, |_| Some(&row))
            .unwrap(),
        (1, true)
    );
    let mut replaced = false;
    let observed = store.inspect_claimed_transcript_rows_locked(&row.conversation_id, |_| {
        fs::rename(&replacement, &path).unwrap();
        replaced = true;
        Some(&row)
    });
    drop(lease);
    fs::remove_dir_all(root).unwrap();
    assert!(replaced);
    assert_eq!(
        observed.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
}

/// A different lock name is not proof that two payload destinations are disjoint.
#[cfg(unix)]
#[test]
fn accounted_receipt_refuses_aliased_conversation_directory() {
    let root = temp_root("accounted-alias-admission");
    let store = AgentTranscriptStore::new(root.clone());
    let original = root.join("conversation-a");
    let alias = root.join("conversation-b");
    fs::create_dir_all(&original).unwrap();
    std::os::unix::fs::symlink(&original, &alias).unwrap();
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![entry(
        "conversation-b",
        1,
        TranscriptRole::User,
    )])
    .unwrap();

    let admission = store.accept_transcript_append_receipt(&batch, 1);
    let receipts = store.pending_append_receipts().unwrap();
    let original_empty = fs::read_dir(&original).unwrap().next().is_none();
    fs::remove_dir_all(root).unwrap();

    assert!(
        admission.is_err(),
        "an aliased payload directory was admitted"
    );
    assert!(
        receipts.is_empty(),
        "refusal must not leave a replayable receipt"
    );
    assert!(original_empty, "admission mutated the aliased destination");
}

/// Refusing a new alias during commit must preserve the already accepted rows.
#[cfg(unix)]
#[test]
fn accounted_commit_preserves_receipt_when_destination_becomes_an_alias() {
    let root = temp_root("accounted-alias-commit");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let other = root.join("conversation-a");
    let destination = root.join("conversation-b");
    fs::create_dir_all(&other).unwrap();
    std::os::unix::fs::symlink(&other, &destination).unwrap();

    let commit = store.commit_accounted_transcript_batch(&batch, 1);
    let other_empty = fs::read_dir(&other).unwrap().next().is_none();
    assert!(fs::symlink_metadata(&destination).unwrap().is_symlink());
    fs::remove_file(&destination).unwrap();
    let receipts = store.pending_append_receipts().unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let rows = store.inspect(&row.conversation_id).unwrap();
    let remaining = store.pending_append_receipts().unwrap();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(
        commit.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert!(other_empty, "commit mutated the aliased destination");
    assert_eq!(receipts, vec![vec![row.clone()]]);
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows, vec![row]);
    assert!(remaining.is_empty());
}

/// Distinct conversation directories do not make hard-linked raw files independent.
#[cfg(unix)]
#[test]
fn accounted_receipt_refuses_hard_linked_raw_destination() {
    let root = temp_root("accounted-raw-alias-admission");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row]).unwrap();
    let original = store.transcript_path("conversation-a").unwrap();
    let alias = store.transcript_path(batch.conversation_id()).unwrap();
    fs::create_dir_all(original.parent().unwrap()).unwrap();
    fs::create_dir_all(alias.parent().unwrap()).unwrap();
    fs::write(&original, b"").unwrap();
    fs::hard_link(&original, &alias).unwrap();

    let admission = store.accept_transcript_append_receipt(&batch, 1);
    let receipts = store.pending_append_receipts().unwrap();
    let original_bytes = fs::read(&original).unwrap();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(
        admission.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert!(
        receipts.is_empty(),
        "an aliased destination cannot own a fresh receipt"
    );
    assert!(original_bytes.is_empty());
}

/// A newly aliased raw destination cannot consume the already-synced receipt.
#[cfg(unix)]
#[test]
fn accounted_commit_preserves_receipt_when_raw_destination_is_hard_linked() {
    let root = temp_root("accounted-raw-alias-commit");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let original = store.transcript_path("conversation-a").unwrap();
    let alias = store.transcript_path(batch.conversation_id()).unwrap();
    fs::create_dir_all(original.parent().unwrap()).unwrap();
    fs::create_dir_all(alias.parent().unwrap()).unwrap();
    fs::write(&original, b"").unwrap();
    fs::hard_link(&original, &alias).unwrap();

    let refused = store.commit_accounted_transcript_batch(&batch, 1);
    let original_bytes = fs::read(&original).unwrap();
    fs::remove_file(&alias).unwrap();
    let held = store.pending_append_receipts().unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let rows = store.inspect(&row.conversation_id).unwrap();
    let remaining = store.pending_append_receipts().unwrap();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert!(
        original_bytes.is_empty(),
        "commit changed the foreign raw file"
    );
    assert_eq!(held, vec![vec![row.clone()]]);
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows, vec![row]);
    assert!(remaining.is_empty());
}

/// A summary alias must not let one append rewrite a sibling's discovery data.
#[test]
fn accounted_commit_preserves_receipt_when_summary_is_aliased() {
    use std::os::unix::fs::symlink;

    for hard_link in [true, false] {
        let root = temp_root("accounted-summary-alias");
        let store = AgentTranscriptStore::new(&root);
        let a = entry("conversation-a", 1, TranscriptRole::User);
        store.append(&a).unwrap();
        let original = root.join("conversation-a/summary.json");
        let before = fs::read(&original).unwrap();
        let b = entry("conversation-b", 1, TranscriptRole::User);
        let batch = crate::TranscriptAppendBatch::owned_rows(vec![b.clone()]).unwrap();
        store.accept_transcript_append_receipt(&batch, 1).unwrap();
        let alias = root.join("conversation-b/summary.json");
        fs::create_dir_all(alias.parent().unwrap()).unwrap();
        if hard_link {
            fs::hard_link(&original, &alias).unwrap();
        } else {
            symlink(&original, &alias).unwrap();
        }

        let refused = store.commit_accounted_transcript_batch(&batch, 1);
        let unchanged = fs::read(&original).unwrap() == before;
        let raw_appeared = store.transcript_path(&b.conversation_id).unwrap().exists();
        fs::remove_file(&alias).unwrap();
        let held = store.pending_append_receipts().unwrap();
        let recovered = store.commit_accounted_transcript_batch(&batch, 1);
        let rows = store.inspect(&b.conversation_id).unwrap();
        let remaining = store.pending_append_receipts().unwrap();
        fs::remove_dir_all(root).unwrap();

        assert!(unchanged, "append changed a sibling's summary");
        assert_eq!(
            refused.unwrap_err().kind(),
            crate::TranscriptStoreErrorKind::Conflict
        );
        assert!(!raw_appeared);
        assert_eq!(held, vec![vec![b.clone()]]);
        assert!(recovered.unwrap() > 0);
        assert_eq!(rows, vec![b]);
        assert!(remaining.is_empty());
    }
}

/// A leaf alias installed after preflight must not receive an ordinary append.
#[cfg(unix)]
#[test]
fn accounted_commit_refuses_raw_alias_installed_during_receipt_scan() {
    let root = temp_root("accounted-late-raw-alias");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let original = store.transcript_path("conversation-a").unwrap();
    let destination = store.transcript_path(batch.conversation_id()).unwrap();
    fs::create_dir_all(original.parent().unwrap()).unwrap();
    fs::create_dir_all(destination.parent().unwrap()).unwrap();
    fs::write(&original, b"").unwrap();

    let (observed, entered) = mpsc::channel();
    let (release, held) = mpsc::channel();
    store.gate_next_receipt_enumeration_for_tests(observed, held);
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let linked = reached
        .is_ok()
        .then(|| fs::hard_link(&original, &destination));
    let released = release.send(());
    let refused = writer.join().unwrap();
    let foreign_bytes = fs::read(&original).unwrap();
    if matches!(linked, Some(Ok(()))) {
        fs::remove_file(&destination).unwrap();
    }
    let receipts = store.pending_append_receipts();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let rows = store.inspect(&row.conversation_id);
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    reached.expect("commit did not reach the receipt scan");
    linked.unwrap().unwrap();
    released.unwrap();
    assert!(foreign_bytes.is_empty(), "late alias received the append");
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert_eq!(receipts.unwrap(), vec![vec![row.clone()]]);
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
}

/// Both failures retain the same original receipt, but only the second attempt
/// enters raw reconciliation and leaves a visible prefix.
#[test]
fn accounted_failure_stage_distinguishes_prewrite_and_partial_append() {
    use crate::OrdinaryAppendFailureStage;

    let root = temp_root("accounted-append-failure-stage");
    let store = AgentTranscriptStore::new(&root);
    let cid = "conversation-a";
    let rows = vec![
        entry(cid, 1, TranscriptRole::User),
        entry(cid, 2, TranscriptRole::Assistant),
    ];
    let batch = crate::TranscriptAppendBatch::owned_rows(rows.clone()).unwrap();

    store.fail_next_transcript_append();
    let before = store.commit_accounted_transcript_batch(&batch, 1);
    let raw_absent = !store.transcript_path(cid).unwrap().exists();
    let pending_before = store.pending_append_receipts().unwrap();

    store.fail_transcript_append_after_first();
    let partial = store.commit_accounted_transcript_batch(&batch, 1);
    let prefix = store.inspect(cid).unwrap();
    let pending_partial = store.pending_append_receipts().unwrap();

    let recovery = store.commit_accounted_transcript_batch(&batch, 1);
    let recovered = store.inspect(cid).unwrap();
    let pending_recovered = store.pending_append_receipts().unwrap();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(
        before.unwrap_err().ordinary_append_stage(),
        Some(OrdinaryAppendFailureStage::BeforeRawReconciliation)
    );
    assert!(raw_absent);
    assert_eq!(pending_before, vec![rows.clone()]);
    assert_eq!(
        partial.unwrap_err().ordinary_append_stage(),
        Some(OrdinaryAppendFailureStage::RawReconciliation)
    );
    assert_eq!(prefix, rows[..1]);
    assert_eq!(pending_partial, pending_before);
    assert!(recovery.unwrap() > 0);
    assert_eq!(recovered, rows);
    assert!(pending_recovered.is_empty());
}

/// Catalog publication must follow the complete synced ordinary batch. If it
/// fails, cold recovery must settle the original receipt without extending RAW.
#[test]
fn accounted_batch_recovers_after_catalog_publication_failure() {
    let root = temp_root("accounted-batch-catalog-failure");
    let store = AgentTranscriptStore::new(&root);
    store.initialize(100).unwrap();
    let cid = "conversation-a";
    let rows = vec![
        entry(cid, 1, TranscriptRole::User),
        entry(cid, 2, TranscriptRole::Assistant),
    ];
    let batch = crate::TranscriptAppendBatch::owned_rows(rows.clone()).unwrap();
    let path = store.transcript_path(cid).unwrap();
    store.fail_transcript_append_before_catalog();
    let error = store
        .commit_accounted_transcript_batch(&batch, 1)
        .unwrap_err();
    assert_eq!(
        error.ordinary_append_stage(),
        Some(crate::OrdinaryAppendFailureStage::RawReconciliation)
    );
    assert!(error.message().contains("before catalog"));
    let written = store.inspect(cid).unwrap();
    let raw = fs::read(&path).unwrap();
    let summary = store.summary(cid).unwrap().unwrap();
    assert!(store.catalog_saved_session(cid).unwrap().is_none());
    assert_eq!(
        store.pending_append_receipts().unwrap(),
        std::slice::from_ref(&rows)
    );
    drop(store);

    let cold = AgentTranscriptStore::new(&root);
    cold.recover_append_receipts().unwrap();
    let recovered = fs::read(path).unwrap();
    let recovered_summary = cold.catalog_saved_session(cid).unwrap().unwrap().summary;
    {
        let _lease = cold.acquire_conversation_lock(cid).unwrap();
        assert_eq!(
            cold.indexed_row_origins_locked(cid, &rows)
                .unwrap()
                .as_ref(),
            Some(batch.row_accounting().unwrap().origins())
        );
    }
    assert!(cold.pending_append_receipts().unwrap().is_empty());
    fs::remove_dir_all(root).unwrap();
    assert_eq!(written, rows);
    assert_eq!(summary.entries, rows.len());
    assert_eq!(recovered_summary, summary);
    assert_eq!(recovered, raw);
}

/// An already-written row still needs a checked descriptor before its receipt
/// can retire. Add a second link after preflight, without replacing the row.
#[cfg(unix)]
#[test]
fn accounted_matched_row_repair_refuses_late_raw_alias() {
    use std::os::unix::fs::PermissionsExt;

    let root = temp_root("accounted-late-matched-row-alias");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let conversation = batch.conversation_id();
    store.fail_transcript_append_after_first();
    let interrupted = store
        .commit_accounted_transcript_batch(&batch, 1)
        .unwrap_err();
    assert!(
        interrupted.message().contains("after first commit"),
        "{interrupted}"
    );
    assert_eq!(store.inspect(conversation).unwrap(), vec![row.clone()]);
    assert_eq!(
        store.pending_append_receipts().unwrap(),
        vec![vec![row.clone()]]
    );
    let destination = store.transcript_path(conversation).unwrap();
    let witness = root.join("second-link");
    let expected_bytes = fs::read(&destination).unwrap();
    fs::set_permissions(&destination, fs::Permissions::from_mode(0o644)).unwrap();

    let (observed, entered) = mpsc::channel();
    let (release, held) = mpsc::channel();
    store.gate_next_receipt_enumeration_for_tests(observed, held);
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let linked = reached
        .is_ok()
        .then(|| fs::hard_link(&destination, &witness));
    let released = release.send(());
    let refused = writer.join().unwrap();
    let mode_after_refusal = fs::metadata(&destination).unwrap().permissions().mode() & 0o777;
    let bytes_after_refusal = fs::read(&destination).unwrap();
    if matches!(linked, Some(Ok(()))) {
        fs::remove_file(&witness).unwrap();
    }
    let receipts = store.pending_append_receipts();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let final_mode = fs::metadata(&destination).unwrap().permissions().mode() & 0o777;
    let final_bytes = fs::read(&destination).unwrap();
    let rows = store.inspect(conversation);
    let accounting = (|| {
        let _lease = store.acquire_conversation_lock(conversation)?;
        store.verify_ordinary_accounting_committed_locked(&batch)
    })();
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    reached.expect("retry did not reach the receipt scan");
    linked.unwrap().unwrap();
    released.unwrap();
    assert_eq!(
        mode_after_refusal, 0o644,
        "matched-row repair changed aliased mode"
    );
    assert_eq!(bytes_after_refusal, expected_bytes);
    let error = refused.unwrap_err();
    assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::Conflict);
    assert_eq!(
        error.message(),
        "transcript raw path requires a regular file with exactly one link"
    );
    assert_eq!(receipts.unwrap(), vec![vec![row.clone()]]);
    assert_eq!(recovered.unwrap(), 0);
    assert_eq!(final_mode, 0o600);
    assert_eq!(final_bytes, expected_bytes);
    assert_eq!(rows.unwrap(), vec![row]);
    accounting.unwrap();
    assert!(remaining.unwrap().is_empty());
}

/// Equal rows at the same pathname do not prove the validated file was synced.
#[test]
fn accounted_matched_row_repair_refuses_replaced_raw_file() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let root = temp_root("accounted-replaced-matched-file");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let conversation = batch.conversation_id();
    store.fail_transcript_append_after_first();
    let interrupted = store
        .commit_accounted_transcript_batch(&batch, 1)
        .unwrap_err();
    assert!(interrupted.message().contains("after first commit"));
    assert_eq!(
        store.pending_append_receipts().unwrap(),
        vec![vec![row.clone()]]
    );
    let path = store.transcript_path(conversation).unwrap();
    let original = root.join("original-raw");
    let replacement = root.join("replacement-raw");
    let expected_bytes = fs::read(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&replacement, &expected_bytes).unwrap();
    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o640)).unwrap();
    assert_ne!(
        fs::metadata(&path).unwrap().ino(),
        fs::metadata(&replacement).unwrap().ino()
    );

    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.matched_raw_repair_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let swapped = reached.is_ok().then(|| {
        fs::rename(&path, &original)?;
        fs::rename(&replacement, &path)
    });
    let released = release.send(());
    let refused = writer.join().unwrap();
    reached.expect("retry did not reach matched-row repair");
    swapped.unwrap().unwrap();
    released.unwrap();

    let original_mode = fs::metadata(&original).unwrap().mode() & 0o777;
    let replacement_mode = fs::metadata(&path).unwrap().mode() & 0o777;
    let original_bytes = fs::read(&original).unwrap();
    let replacement_bytes = fs::read(&path).unwrap();
    let held = store.pending_append_receipts();
    fs::rename(&original, &path).unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let final_mode = fs::metadata(&path).unwrap().mode() & 0o777;
    let final_bytes = fs::read(&path).unwrap();
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(replacement_mode, 0o640, "repair chmodded the replacement");
    assert_eq!(original_mode, 0o644);
    assert_eq!(original_bytes, expected_bytes);
    assert_eq!(replacement_bytes, expected_bytes);
    let error = refused.unwrap_err();
    assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::Conflict);
    assert_eq!(
        error.message(),
        "transcript raw file changed during reconciliation"
    );
    assert_eq!(held.unwrap(), vec![vec![row]]);
    assert_eq!(recovered.unwrap(), 0);
    assert_eq!(final_mode, 0o600);
    assert_eq!(final_bytes, expected_bytes);
    assert!(remaining.unwrap().is_empty());
}

/// A valid byte-for-byte substitute must not authorize deletion of the receipt
/// for the archive that was actually repaired and synced.
#[test]
fn accounted_matched_settlement_preserves_receipt_when_raw_is_replaced() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let root = temp_root("accounted-replaced-before-settlement");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let conversation = batch.conversation_id();
    store.fail_transcript_append_after_first();
    let interrupted = store
        .commit_accounted_transcript_batch(&batch, 1)
        .unwrap_err();
    assert!(interrupted.message().contains("after first commit"));

    let path = store.transcript_path(conversation).unwrap();
    let original = root.join("original");
    let replacement = root.join("replacement");
    let expected = fs::read(&path).unwrap();
    fs::write(&replacement, &expected).unwrap();
    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o640)).unwrap();
    assert_ne!(
        fs::metadata(&path).unwrap().ino(),
        fs::metadata(&replacement).unwrap().ino()
    );
    let receipt_directory = root.join(".append-receipts");
    let receipt_paths = fs::read_dir(&receipt_directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(receipt_paths.len(), 1);
    let receipt = &receipt_paths[0];
    let expected_receipt = fs::read(receipt).unwrap();

    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.receipt_settlement_scan_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let swapped = reached.is_ok().then(|| {
        fs::rename(&path, &original)?;
        fs::rename(&replacement, &path)
    });
    let released = release.send(());
    let refused = writer.join().unwrap();
    reached.expect("retry did not reach receipt settlement");
    swapped.unwrap().unwrap();
    released.unwrap();

    let held = fs::read(receipt);
    let replacement_mode = fs::metadata(&path).unwrap().mode() & 0o777;
    let replacement_bytes = fs::read(&path).unwrap();
    fs::rename(&original, &path).unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let final_bytes = fs::read(&path).unwrap();
    let rows = store.inspect(conversation);
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(
        held.expect("settlement removed the original receipt"),
        expected_receipt
    );
    assert_eq!(replacement_mode, 0o640);
    assert_eq!(replacement_bytes, expected);
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert_eq!(recovered.unwrap(), 0);
    assert_eq!(final_bytes, expected);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
}

/// The new rows still match, but a valid-looking edit to the earlier prefix
/// must not make the original live write eligible for receipt retirement.
#[test]
fn accounted_extension_settlement_refuses_changed_prefix() {
    let root = temp_root("accounted-changed-prefix-at-settlement");
    let store = AgentTranscriptStore::new(&root);
    let cid = "conversation-b";
    let first = entry(cid, 1, TranscriptRole::User);
    let last = entry(cid, 2, TranscriptRole::Assistant);
    let prefix = crate::TranscriptAppendBatch::owned_rows(vec![first.clone()]).unwrap();
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![last.clone()]).unwrap();
    store.commit_accounted_transcript_batch(&prefix, 1).unwrap();
    store.accept_transcript_append_receipt(&batch, 2).unwrap();
    let path = store.transcript_path(cid).unwrap();
    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.receipt_settlement_scan_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 2)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let changed = reached.is_ok().then(|| {
        let original = fs::read(&path).unwrap();
        let mut changed = first.clone();
        changed.content = "content X".into();
        let changed = format!(
            "{}\n{}\n",
            encode_transcript_entry(&changed).unwrap(),
            encode_transcript_entry(&last).unwrap()
        );
        assert_eq!(original.len(), changed.len());
        fs::write(&path, changed.as_bytes()).unwrap();
        (original, changed)
    });
    let released = release.send(());
    let refused = writer.join().unwrap();
    reached.expect("commit did not reach receipt settlement");
    released.unwrap();
    let (original, changed) = changed.unwrap();
    let after = fs::read(&path).unwrap();
    let held = store.pending_append_receipts().unwrap();
    fs::write(&path, &original).unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 2);
    let final_bytes = fs::read(&path).unwrap();
    let remaining = store.pending_append_receipts().unwrap();
    fs::remove_dir_all(root).unwrap();

    let error = refused.unwrap_err();
    assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::Conflict);
    assert_eq!(
        error.ordinary_append_stage(),
        Some(crate::OrdinaryAppendFailureStage::ReceiptSettlement)
    );
    assert_eq!(after, changed.as_bytes());
    assert_eq!(held, [vec![last]]);
    assert_eq!(recovered.unwrap(), 0);
    assert_eq!(final_bytes, original);
    assert!(remaining.is_empty());
}

/// An equivalent placement database is not the file the writer published to.
#[test]
fn accounted_settlement_preserves_receipt_when_placement_is_replaced() {
    let root = temp_root("accounted-replaced-placement-before-settlement");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let conversation = batch.conversation_id();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let placement = root.join(conversation).join("row-origins.sqlite3");
    let original = root.join("original-placement.sqlite3");
    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.receipt_settlement_scan_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let swapped = reached.is_ok().then(|| {
        fs::rename(&placement, &original)?;
        let bytes = fs::read(&original)?;
        fs::write(&placement, &bytes)?;
        Ok::<_, std::io::Error>(bytes)
    });
    let released = release.send(());
    let refused = writer.join().unwrap();
    reached.expect("commit did not reach receipt settlement");
    let expected = swapped.unwrap().unwrap();
    released.unwrap();

    let held = store.pending_append_receipts().unwrap();
    let replacement_bytes = fs::read(&placement).unwrap();
    fs::rename(&original, &placement).unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let rows = store.inspect(conversation);
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert_eq!(replacement_bytes, expected);
    assert_eq!(held, vec![vec![row.clone()]]);
    assert_eq!(recovered.unwrap(), 0);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
}

/// Settlement must not delete a receipt in a directory other than the one read.
#[test]
fn accounted_settlement_preserves_receipts_when_directory_changes() {
    accounted_settlement_preserves_receipt_after_rebinding(false);
}

/// A returned RAW write does not let a displaced lock retire its receipt.
#[test]
fn accounted_settlement_preserves_receipt_when_lock_changes() {
    accounted_settlement_preserves_receipt_after_rebinding(true);
}

fn accounted_settlement_preserves_receipt_after_rebinding(replace_lock: bool) {
    let root = temp_root("accounted-replaced-receipt-directory");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let directory = root.join(".append-receipts");
    let original = root.join("original-receipts");
    let substitute = root.join("substitute-receipts");
    fs::create_dir(&substitute).unwrap();
    let mut receipts = fs::read_dir(&directory).unwrap();
    let name = receipts.next().unwrap().unwrap().file_name();
    assert!(receipts.next().is_none());
    drop(receipts);
    let bytes = fs::read(directory.join(&name)).unwrap();
    fs::write(substitute.join(&name), &bytes).unwrap();

    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.receipt_settlement_scan_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let lock = root.join(".conversation-locks/conversation-b.lock");
    let original_lock = root.join("original.lock");
    let swapped = reached.is_ok().then(|| {
        if replace_lock {
            fs::rename(&lock, &original_lock)?;
            fs::write(&lock, b"replacement lock")
        } else {
            fs::rename(&directory, &original)?;
            fs::rename(&substitute, &directory)
        }
    });
    let released = release.send(());
    let refused = writer.join().unwrap();
    reached.expect("commit did not reach receipt settlement");
    swapped.unwrap().unwrap();
    released.unwrap();

    let held = if replace_lock {
        assert_eq!(fs::read(&lock).unwrap(), b"replacement lock");
        fs::rename(&original_lock, &lock).unwrap();
        fs::read(directory.join(&name))
    } else {
        let held = fs::read(original.join(&name));
        let untouched = fs::read(directory.join(&name));
        fs::rename(&directory, &substitute).unwrap();
        fs::rename(&original, &directory).unwrap();
        assert_eq!(untouched.expect("settlement removed the substitute"), bytes);
        held
    };
    let raw = store.transcript_path(batch.conversation_id()).unwrap();
    let before = fs::read(&raw).unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let after = fs::read(&raw).unwrap();
    let rows = store.inspect(batch.conversation_id());
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(held.unwrap(), bytes);
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert_eq!(recovered.unwrap(), 0);
    assert_eq!(after, before);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
}

/// A publication conflict preserves the occupied name and leaves raw storage untouched.
#[test]
fn accounted_publication_preserves_occupied_receipt() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let root = temp_root("accounted-occupied-receipt-publication");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let raw = store.transcript_path(batch.conversation_id()).unwrap();
    let directory = root.join(".append-receipts");
    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.receipt_publication_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let install = || -> std::io::Result<_> {
        let staging = fs::read_dir(&directory)?
            .next()
            .ok_or_else(|| std::io::Error::other("missing staged receipt"))??
            .path();
        assert_eq!(
            staging.extension().and_then(|value| value.to_str()),
            Some("tmp")
        );
        let destination = staging.with_extension("");
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&destination)?;
        std::io::Write::write_all(&mut file, b"occupied receipt")?;
        file.set_permissions(fs::Permissions::from_mode(0o640))?;
        Ok((staging, destination, file.metadata()?))
    };
    let installed = reached.is_ok().then(install);
    let released = release.send(());
    let refused = writer.join().unwrap();
    reached.expect("commit did not reach receipt publication");
    let (staging, destination, original) = installed.unwrap().unwrap();
    released.unwrap();

    let selected = fs::metadata(&destination);
    let contents = fs::read(&destination);
    let staging_retained = staging.is_file();
    let raw_exists = raw.exists();
    let recovered = if contents
        .as_deref()
        .is_ok_and(|bytes| bytes == b"occupied receipt")
    {
        fs::remove_file(&destination).unwrap();
        Some(store.commit_accounted_transcript_batch(&batch, 1))
    } else {
        None
    };
    let rows = store.inspect(batch.conversation_id());
    let remaining = store.pending_append_receipts();
    let staging_remains = staging.exists();
    fs::remove_dir_all(root).unwrap();

    let selected = selected.expect("publication displaced the occupied receipt");
    assert_eq!(
        (selected.dev(), selected.ino()),
        (original.dev(), original.ino())
    );
    assert_eq!(selected.mode() & 0o777, 0o640);
    assert_eq!(contents.unwrap(), b"occupied receipt");
    assert!(staging_retained);
    assert!(!raw_exists);
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert!(recovered.unwrap().unwrap() > 0);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
    assert!(!staging_remains);
}

/// A staged receipt belongs to the directory in which it was written and synced.
#[test]
fn accounted_publication_preserves_staging_when_directory_changes() {
    let root = temp_root("accounted-publication-directory-changed");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let raw = store.transcript_path(batch.conversation_id()).unwrap();
    let directory = root.join(".append-receipts");
    let original = root.join("original-receipts");
    let substitute = root.join("substitute-receipts");
    fs::create_dir_all(&substitute).unwrap();

    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.receipt_publication_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let swapped = reached.is_ok().then(|| -> std::io::Result<_> {
        let name = fs::read_dir(&directory)?
            .next()
            .ok_or_else(|| std::io::Error::other("missing staged receipt"))??
            .file_name();
        let bytes = fs::read(directory.join(&name))?;
        fs::write(substitute.join(&name), &bytes)?;
        fs::rename(&directory, &original)?;
        fs::rename(&substitute, &directory)?;
        Ok((name, bytes))
    });
    let released = release.send(());
    let refused = writer.join().unwrap();
    reached.expect("commit did not reach receipt publication");
    let (name, bytes) = swapped.unwrap().unwrap();
    released.unwrap();

    let held = fs::read(original.join(&name));
    let untouched = fs::read(directory.join(&name));
    let raw_exists = raw.exists();
    fs::rename(&directory, &substitute).unwrap();
    fs::rename(&original, &directory).unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let rows = store.inspect(batch.conversation_id());
    let remaining = store.pending_append_receipts();
    let staging_remains = directory.join(&name).exists();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(
        untouched.expect("publication consumed substitute staging"),
        bytes
    );
    assert_eq!(held.unwrap(), bytes);
    assert!(!raw_exists);
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
    assert!(!staging_remains);
}

/// Run the permission check in a separate process: umask is process-wide.
#[test]
fn first_receipt_publication_repairs_directory_mode() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    const ROOT: &str = "MEZ_TEST_RECEIPT_UMASK_ROOT";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = std::path::PathBuf::from(root);
        let store = AgentTranscriptStore::new(&root);
        let a = entry("conversation-a", 1, TranscriptRole::User);
        let b = entry("conversation-b", 1, TranscriptRole::User);
        let a_batch = crate::TranscriptAppendBatch::owned_rows(vec![a.clone()]).unwrap();
        let b_batch = crate::TranscriptAppendBatch::owned_rows(vec![b.clone()]).unwrap();
        let directory = root.join(".append-receipts");
        assert!(!directory.exists());
        let (observed, entered) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        *store.receipt_directory_creation_barrier.lock().unwrap() =
            Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
        let first = thread::spawn({
            let store = store.clone();
            move || store.accept_transcript_append_receipt(&a_batch, 1)
        });
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let (finished, result) = mpsc::channel();
        let second = thread::spawn({
            let store = store.clone();
            move || {
                let result = store.accept_transcript_append_receipt(&b_batch, 2);
                let _ = finished.send(result);
            }
        });
        let admitted_before_release = result.recv_timeout(Duration::from_secs(5));
        let receipts_before_release = store.pending_append_receipts();
        release.send(()).unwrap();
        first.join().unwrap().unwrap();
        second.join().unwrap();
        admitted_before_release
            .expect("independent admission waited on cold directory creation")
            .expect("independent admission observed an unusable receipt directory");
        assert_eq!(receipts_before_release.unwrap(), vec![vec![b.clone()]]);
        assert!(!root.join(".append-receipts.provisioning").exists());
        assert_eq!(
            fs::metadata(directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![a], vec![b]]
        );
        return;
    }

    let root = temp_root("receipt-restrictive-umask");
    fs::create_dir(&root).unwrap();
    let result = Command::new("sh")
        .args(["-c", "umask 0400; exec \"$@\"", "receipt-umask"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::receipt_admission::first_receipt_publication_repairs_directory_mode",
        ])
        .env(ROOT, &root)
        .output();
    // A failing child can leave the generated directory without read access.
    for name in [".append-receipts", ".append-receipts.provisioning"] {
        let directory = root.join(name);
        if fs::symlink_metadata(&directory).is_ok_and(|metadata| metadata.is_dir()) {
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    fs::remove_dir_all(root).unwrap();
    let output = result.unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Cold provisioning may reuse an empty private stage, not adopt foreign data.
#[test]
fn receipt_directory_provisioning_refuses_foreign_staging_contents() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let root = temp_root("receipt-directory-occupied-staging");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let staging = root.join(".append-receipts.provisioning");
    let target = root.join("alias-target");
    fs::create_dir_all(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o500)).unwrap();
    symlink(&target, &staging).unwrap();
    let aliased = store.accept_transcript_append_receipt(&batch, 1);
    assert!(aliased.is_err());
    assert_eq!(fs::read_link(&staging).unwrap(), target);
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o500
    );
    assert!(!root.join(".append-receipts").exists());
    fs::remove_file(&staging).unwrap();

    fs::create_dir(&staging).unwrap();
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
    let occupant = staging.join("do-not-publish");
    fs::write(&occupant, b"unrelated").unwrap();
    assert!(store.accept_transcript_append_receipt(&batch, 1).is_err());
    assert_eq!(fs::read(&occupant).unwrap(), b"unrelated");
    assert!(!root.join(".append-receipts").exists());

    // An empty stage left by an interrupted creator can be reused.
    fs::remove_file(occupant).unwrap();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    assert!(!staging.exists());
    assert_eq!(store.pending_append_receipts().unwrap(), vec![vec![row]]);
    fs::remove_dir_all(root).unwrap();
}

/// Retry may repair the original private receipt, but not a shared file.
#[test]
fn accounted_receipt_retry_repairs_only_an_exclusive_receipt() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let root = temp_root("accounted-existing-receipt-repair");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let directory = root.join(".append-receipts");
    let mut entries = fs::read_dir(&directory).unwrap();
    let receipt = entries.next().unwrap().unwrap().path();
    assert!(entries.next().is_none());
    drop(entries);
    let bytes = fs::read(&receipt).unwrap();
    let initial = fs::metadata(&receipt).unwrap();
    let shared = root.join("receipt-copy");
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o750)).unwrap();
    fs::set_permissions(&receipt, fs::Permissions::from_mode(0o640)).unwrap();
    fs::hard_link(&receipt, &shared).unwrap();

    let refused = store.accept_transcript_append_receipt(&batch, 1);
    let shared_mode = fs::metadata(&shared).unwrap().mode() & 0o777;
    let shared_bytes = fs::read(&shared).unwrap();
    let directory_mode = fs::metadata(&directory).unwrap().mode() & 0o777;
    fs::remove_file(&shared).unwrap();

    let repaired = store.accept_transcript_append_receipt(&batch, 1);
    let after = fs::metadata(&receipt).unwrap();
    let after_bytes = fs::read(&receipt).unwrap();
    let repaired_directory_mode = fs::metadata(&directory).unwrap().mode() & 0o777;
    let pending = store.pending_append_receipts();
    let raw_exists = store
        .transcript_path(batch.conversation_id())
        .unwrap()
        .exists();
    let committed = store.commit_accounted_transcript_batch(&batch, 1);
    let rows = store.inspect(batch.conversation_id());
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(shared_mode, 0o640);
    assert_eq!(shared_bytes, bytes);
    assert_eq!(directory_mode, 0o750);
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    repaired.unwrap();
    assert_eq!((after.dev(), after.ino()), (initial.dev(), initial.ino()));
    assert_eq!(after.mode() & 0o777, 0o600);
    assert_eq!(repaired_directory_mode, 0o700);
    assert_eq!(after_bytes, bytes);
    assert_eq!(pending.unwrap(), vec![vec![row.clone()]]);
    assert!(!raw_exists);
    assert!(committed.unwrap() > 0);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
}

/// A durable receipt is not permission to append after the conversation
/// lease has stopped selecting the current lock file.
#[test]
fn accounted_extension_refuses_replaced_lease_before_raw_write() {
    refuse_replaced_lease_during_accounted_commit(false);
}

/// RAW writer setup must not publish its staged placement database after
/// the original lease stops selecting the current lock.
#[test]
fn accounted_commit_refuses_replaced_lease_before_placement_publication() {
    refuse_replaced_lease_during_accounted_commit(true);
}

fn refuse_replaced_lease_during_accounted_commit(during_placement_setup: bool) {
    let root = temp_root("accounted-replaced-extension-lease");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let path = store.transcript_path(batch.conversation_id()).unwrap();
    let lock = root.join(".conversation-locks/conversation-b.lock");
    let original = root.join("original.lock");
    let receipt = fs::read_dir(root.join(".append-receipts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let admitted = fs::read(&receipt).unwrap();
    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let gate = if during_placement_setup {
        &store.row_origins_publication_barrier
    } else {
        &store.raw_extension_barrier
    };
    *gate.lock().unwrap() = Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let replaced = reached.is_ok().then(|| {
        fs::rename(&lock, &original)?;
        fs::write(&lock, b"replacement lock")
    });
    let released = release.send(());
    let result = writer.join().unwrap();
    reached.unwrap();
    replaced.unwrap().unwrap();
    released.unwrap();

    let raw_appeared = path.exists();
    let placement_appeared = path.with_file_name("row-origins.sqlite3").exists();
    let retained = fs::read(&receipt);
    let replacement = fs::read(&lock);
    fs::rename(&original, &lock).unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let rows = store.inspect(batch.conversation_id());
    let retired = !receipt.exists();
    fs::remove_dir_all(root).unwrap();

    let error = result.unwrap_err();
    assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::Conflict);
    assert_eq!(
        error.ordinary_append_stage(),
        Some(crate::OrdinaryAppendFailureStage::RawReconciliation)
    );
    assert!(!raw_appeared);
    assert!(!placement_appeared);
    assert_eq!(retained.unwrap(), admitted);
    assert_eq!(replacement.unwrap(), b"replacement lock");
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(retired);
}

/// Extending an archive must not write into a substitute for the validated prefix.
#[test]
fn accounted_extension_refuses_replaced_raw_prefix() {
    let root = temp_root("accounted-replaced-extension-prefix");
    let store = AgentTranscriptStore::new(&root);
    let conversation = "conversation-b";
    let prefix = entry(conversation, 1, TranscriptRole::User);
    let row = entry(conversation, 2, TranscriptRole::Assistant);
    let first = crate::TranscriptAppendBatch::owned_rows(vec![prefix.clone()]).unwrap();
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    store.commit_accounted_transcript_batch(&first, 1).unwrap();
    store.accept_transcript_append_receipt(&batch, 2).unwrap();

    let path = store.transcript_path(conversation).unwrap();
    let original = root.join("original");
    let replacement = root.join("replacement");
    let before = fs::read(&path).unwrap();
    fs::write(&replacement, &before).unwrap();
    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.raw_extension_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 2)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let swapped = reached.is_ok().then(|| {
        fs::rename(&path, &original)?;
        fs::rename(&replacement, &path)
    });
    let released = release.send(());
    let refused = writer.join().unwrap();
    reached.expect("commit did not reach the raw extension boundary");
    swapped.unwrap().unwrap();
    released.unwrap();

    let replacement_bytes = fs::read(&path).unwrap();
    let original_bytes = fs::read(&original).unwrap();
    let held = store.pending_append_receipts();
    fs::rename(&original, &path).unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 2);
    let final_bytes = fs::read(&path).unwrap();
    let rows = store.inspect(conversation);
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(replacement_bytes, before, "appended into the replacement");
    assert_eq!(original_bytes, before);
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert_eq!(held.unwrap(), vec![vec![row.clone()]]);
    assert_eq!(recovered.unwrap(), final_bytes.len() - before.len());
    assert!(final_bytes.starts_with(&before));
    assert_eq!(rows.unwrap(), vec![prefix, row]);
    assert!(remaining.unwrap().is_empty());
}

/// Inode identity alone does not preserve the validated chronology. Refuse
/// a same-length edit after the scan before extending the damaged prefix.
#[test]
fn accounted_extension_refuses_in_place_raw_damage() {
    let root = temp_root("accounted-in-place-prefix-damage");
    let store = AgentTranscriptStore::new(&root);
    let cid = "conversation-b";
    let prefix = entry(cid, 1, TranscriptRole::User);
    let row = entry(cid, 2, TranscriptRole::Assistant);
    let first = crate::TranscriptAppendBatch::owned_rows(vec![prefix.clone()]).unwrap();
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    store.commit_accounted_transcript_batch(&first, 1).unwrap();
    store.accept_transcript_append_receipt(&batch, 2).unwrap();
    let path = store.transcript_path(cid).unwrap();
    let before = fs::read(&path).unwrap();
    let mut damaged = before.clone();
    *damaged.last_mut().unwrap() = b'x';
    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.raw_extension_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 2)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let changed = reached.is_ok().then(|| fs::write(&path, &damaged));
    let released = release.send(());
    let refused = writer.join().unwrap();
    reached.expect("commit did not reach the raw extension boundary");
    changed.unwrap().unwrap();
    released.unwrap();
    let after = fs::read(&path).unwrap();
    let pending = store.pending_append_receipts().unwrap();
    fs::write(&path, &before).unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 2);
    let rows = store.inspect(cid).unwrap();
    let remaining = store.pending_append_receipts().unwrap();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(after, damaged, "writer extended a damaged prefix");
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert_eq!(pending, [vec![row.clone()]]);
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows, [prefix, row]);
    assert!(remaining.is_empty());
}

/// Writer setup must not promote or extend a raw file that appeared after
/// reconciliation observed an empty destination.
#[test]
fn accounted_first_append_refuses_late_raw_file_without_mutation() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    for layout in ["legacy", "canonical"] {
        let root = temp_root(&format!("accounted-late-first-raw-{layout}"));
        let store = AgentTranscriptStore::new(&root);
        let row = entry("conversation-b", 1, TranscriptRole::User);
        let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
        let conversation = batch.conversation_id();
        store.accept_transcript_append_receipt(&batch, 1).unwrap();
        let path = store.transcript_path(conversation).unwrap();
        let legacy = store.legacy_transcript_path_for(conversation).unwrap();
        let late = if layout == "legacy" { &legacy } else { &path };
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert!(!path.exists() && !legacy.exists());

        let (observed, entered) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        *store.raw_extension_barrier.lock().unwrap() =
            Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
        let writer = thread::spawn({
            let store = store.clone();
            let batch = batch.clone();
            move || store.commit_accounted_transcript_batch(&batch, 1)
        });
        let reached = entered.recv_timeout(Duration::from_secs(5));
        let installed = reached.is_ok().then(|| {
            fs::write(late, b"unqualified raw bytes")?;
            fs::set_permissions(late, fs::Permissions::from_mode(0o640))?;
            fs::metadata(late)
        });
        let released = release.send(());
        let refused = writer.join().unwrap();
        reached.expect("commit did not reach the raw extension boundary");
        let installed = installed.unwrap().unwrap();
        released.unwrap();

        let selected = fs::metadata(late);
        let late_bytes = fs::read(late);
        let unexpected_name_exists = if layout == "legacy" {
            path.exists()
        } else {
            legacy.exists()
        };
        let held = store.pending_append_receipts();
        // Clean up both names even if the defective writer moved the fixture.
        for candidate in [&legacy, &path] {
            if candidate.exists() {
                fs::remove_file(candidate).unwrap();
            }
        }
        let recovered = store.commit_accounted_transcript_batch(&batch, 1);
        let raw = fs::read(&path);
        let rows = store.inspect(conversation);
        let remaining = store.pending_append_receipts();
        fs::remove_dir_all(root).unwrap();

        let selected = selected.expect("refusal moved the late raw file");
        assert_eq!(
            (selected.dev(), selected.ino()),
            (installed.dev(), installed.ino())
        );
        assert_eq!(selected.mode() & 0o777, 0o640);
        assert_eq!(late_bytes.unwrap(), b"unqualified raw bytes");
        assert!(!unexpected_name_exists);
        assert_eq!(
            refused.unwrap_err().kind(),
            crate::TranscriptStoreErrorKind::Conflict
        );
        assert_eq!(held.unwrap(), vec![vec![row.clone()]]);
        assert_eq!(recovered.unwrap(), raw.unwrap().len());
        assert_eq!(rows.unwrap(), vec![row]);
        assert!(remaining.unwrap().is_empty());
    }
}

/// Legacy promotion must not chmod a file substituted for the renamed inode.
#[test]
fn accounted_legacy_extension_refuses_post_promotion_replacement() {
    use std::os::unix::fs::PermissionsExt;

    let root = temp_root("accounted-promoted-prefix-replaced");
    let store = AgentTranscriptStore::new(&root);
    let conversation = "conversation-b";
    let prefix = entry(conversation, 1, TranscriptRole::User);
    let row = entry(conversation, 2, TranscriptRole::Assistant);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let legacy = store.legacy_transcript_path_for(conversation).unwrap();
    let current = store.transcript_path(conversation).unwrap();
    let original = root.join("original");
    let bytes = format!(
        "{}\n",
        crate::encoding::encode_transcript_entry(&prefix).unwrap()
    );
    fs::create_dir_all(&root).unwrap();
    fs::write(&legacy, &bytes).unwrap();
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o644)).unwrap();
    store.accept_transcript_append_receipt(&batch, 2).unwrap();

    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.legacy_promotion_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 2)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let swapped = reached.is_ok().then(|| {
        fs::rename(&current, &original)?;
        fs::write(&current, &bytes)?;
        fs::set_permissions(&current, fs::Permissions::from_mode(0o640))
    });
    let released = release.send(());
    let refused = writer.join().unwrap();
    reached.expect("commit did not reach the post-rename boundary");
    swapped.unwrap().unwrap();
    released.unwrap();

    let substitute = fs::read(&current);
    let substitute_mode = fs::metadata(&current).map(|metadata| metadata.permissions().mode());
    let original_bytes = fs::read(&original);
    let held = store.pending_append_receipts();
    fs::rename(&original, &current).unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 2);
    let rows = store.inspect(conversation);
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(substitute_mode.unwrap() & 0o777, 0o640);
    assert_eq!(substitute.unwrap(), bytes.as_bytes());
    assert_eq!(original_bytes.unwrap(), bytes.as_bytes());
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert_eq!(held.unwrap(), vec![vec![row.clone()]]);
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows.unwrap(), vec![prefix, row]);
    assert!(remaining.unwrap().is_empty());
}

/// Publishing the placement marker may rename the original raw file.
#[test]
fn accounted_matched_settlement_accepts_legacy_promotion() {
    use std::os::unix::fs::MetadataExt;

    let root = temp_root("accounted-matched-legacy-promotion");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let conversation = batch.conversation_id();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let legacy = store.legacy_transcript_path_for(conversation).unwrap();
    let current = store.transcript_path(conversation).unwrap();
    let bytes = format!(
        "{}\n",
        crate::encoding::encode_transcript_entry(&row).unwrap()
    );
    fs::write(&legacy, &bytes).unwrap();
    let legacy_stat = fs::metadata(&legacy).unwrap();
    assert!(!current.exists());
    assert!(!store.row_origins_required_locked(conversation).unwrap());

    let result = store.commit_accounted_transcript_batch(&batch, 1);
    let legacy_remains = legacy.exists();
    let stat = fs::metadata(&current);
    let raw = fs::read(&current);
    let receipts = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(result.unwrap(), 0);
    assert!(!legacy_remains);
    let stat = stat.unwrap();
    assert_eq!(
        (stat.dev(), stat.ino()),
        (legacy_stat.dev(), legacy_stat.ino())
    );
    assert_eq!(raw.unwrap(), bytes.as_bytes());
    assert!(receipts.unwrap().is_empty());
}

/// The advisory lease must not use or chmod a pre-existing foreign lock entry.
#[cfg(unix)]
#[test]
fn accounted_receipt_refuses_aliased_conversation_lock() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    for (alias_kind, mode) in [
        ("symlink", 0o644),
        ("hard-link", 0o644),
        ("hard-link-read-only", 0o444),
    ] {
        let root = temp_root(&format!("accounted-lock-alias-{alias_kind}"));
        let store = AgentTranscriptStore::new(&root);
        let foreign = root.join("foreign");
        let locks = root.join(".conversation-locks");
        fs::create_dir_all(&foreign).unwrap();
        let original = foreign.join("conversation-b.lock");
        fs::write(&original, b"foreign lock bytes").unwrap();
        fs::set_permissions(&original, fs::Permissions::from_mode(mode)).unwrap();
        fs::create_dir(&locks).unwrap();
        let alias = locks.join("conversation-b.lock");
        if alias_kind.starts_with("hard-link") {
            fs::hard_link(&original, &alias).unwrap();
        } else {
            symlink(&original, &alias).unwrap();
        }
        let row = entry("conversation-b", 1, TranscriptRole::User);
        let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
        let refused = store.accept_transcript_append_receipt(&batch, 1);
        let file_mode = fs::metadata(&original).unwrap().permissions().mode() & 0o777;
        let bytes = fs::read(&original).unwrap();
        fs::remove_file(alias).unwrap();
        let pending = store.pending_append_receipts();
        let recovered = store.commit_accounted_transcript_batch(&batch, 1);
        let rows = store.inspect(&row.conversation_id);
        fs::remove_dir_all(root).unwrap();

        assert_eq!(file_mode, mode, "{alias_kind}");
        assert_eq!(bytes, b"foreign lock bytes", "{alias_kind}");
        assert_eq!(
            refused.unwrap_err().kind(),
            crate::TranscriptStoreErrorKind::Conflict
        );
        assert!(pending.unwrap().is_empty(), "{alias_kind}");
        assert!(recovered.unwrap() > 0, "{alias_kind}");
        assert_eq!(rows.unwrap(), vec![row], "{alias_kind}");
    }
}

/// A waiter must not enter recovery under an old lease just because flock on
/// that descriptor succeeds. The replacement is a different lock owner.
#[cfg(unix)]
#[test]
fn conversation_lock_waiter_refuses_replaced_leaf() {
    refuse_rebound_conversation_lock(false);
}

/// The same leaf inode is not sufficient when reached through a directory alias.
#[cfg(unix)]
#[test]
fn conversation_lock_waiter_refuses_rebound_directory() {
    refuse_rebound_conversation_lock(true);
}

#[cfg(unix)]
fn refuse_rebound_conversation_lock(alias_directory: bool) {
    use std::os::unix::fs::symlink;

    let root = temp_root("conversation-lock-rebound-while-waiting");
    let store = AgentTranscriptStore::new(&root);
    let conversation = "conversation-a";
    let original = store
        .acquire_conversation_lock_without_recovery(conversation)
        .unwrap();
    let directory = root.join(".conversation-locks");
    let moved_directory = root.join("old-locks");
    let path = directory.join("conversation-a.lock");
    let entered = store.observe_fork_lock_contention_for_tests(conversation);
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let refused = std::thread::scope(|scope| {
        let waiter =
            scope.spawn(|| store.acquire_fork_conversation_lock(conversation, &[&cancelled]));
        // Finish the waiter even if observation or fixture replacement fails.
        let replaced = entered
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_ok();
        let replacement = replaced.then(|| {
            if alias_directory {
                fs::rename(&directory, &moved_directory)?;
                symlink(&moved_directory, &directory)
            } else {
                fs::rename(&path, root.join("old.lock"))?;
                fs::write(&path, b"replacement lock")
            }
        });
        drop(original);
        let result = waiter.join().unwrap();
        replacement
            .expect("waiter did not reach lock contention")
            .unwrap();
        result
    });
    let bytes = fs::read(&path).unwrap();
    if alias_directory {
        fs::remove_file(&directory).unwrap();
        fs::rename(&moved_directory, &directory).unwrap();
    }
    drop(
        store
            .acquire_conversation_lock_without_recovery(conversation)
            .unwrap(),
    );
    fs::remove_dir_all(root).unwrap();
    let error = refused.unwrap_err();
    assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::Conflict);
    assert_eq!(
        error.message(),
        "conversation lock changed during acquisition"
    );
    let expected: &[u8] = if alias_directory {
        b""
    } else {
        b"replacement lock"
    };
    assert_eq!(bytes, expected);
}

/// Refuse a pre-existing lock-directory alias before fixing private modes.
#[cfg(unix)]
#[test]
fn accounted_receipt_refuses_aliased_conversation_lock_directory() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let root = temp_root("accounted-lock-directory-alias");
    let foreign = root.join("foreign");
    let locks = root.join(".conversation-locks");
    fs::create_dir_all(&foreign).unwrap();
    fs::set_permissions(&foreign, fs::Permissions::from_mode(0o755)).unwrap();
    symlink(&foreign, &locks).unwrap();
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();

    let refused = store.accept_transcript_append_receipt(&batch, 1);
    let foreign_mode = fs::metadata(&foreign).unwrap().permissions().mode() & 0o777;
    let foreign_empty = fs::read_dir(&foreign).unwrap().next().is_none();
    fs::remove_file(&locks).unwrap();
    let pending = store.pending_append_receipts();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let rows = store.inspect(&row.conversation_id);
    fs::remove_dir_all(root).unwrap();

    assert_eq!(foreign_mode, 0o755);
    assert!(foreign_empty);
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert!(pending.unwrap().is_empty());
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows.unwrap(), vec![row]);
}

/// Opening the advisory lock must retain the owner's directory-mode repair.
#[cfg(unix)]
#[test]
fn accounted_receipt_repairs_owned_conversation_lock_directories() {
    use std::os::unix::fs::PermissionsExt;

    for mode in [0o300, 0o000] {
        let root = temp_root("accounted-lock-directory-mode");
        let locks = root.join(".conversation-locks");
        fs::create_dir_all(&locks).unwrap();
        fs::set_permissions(&locks, fs::Permissions::from_mode(mode)).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(mode)).unwrap();
        let store = AgentTranscriptStore::new(&root);
        let row = entry("conversation-b", 1, TranscriptRole::User);
        let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();

        let admission = store.accept_transcript_append_receipt(&batch, 1);
        let root_mode = fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let locks_mode = fs::metadata(&locks).unwrap().permissions().mode() & 0o777;
        fs::set_permissions(&locks, fs::Permissions::from_mode(0o700)).unwrap();
        let pending = store.pending_append_receipts();
        fs::remove_dir_all(root).unwrap();

        assert!(admission.is_ok(), "mode {mode:o}: {admission:?}");
        assert_eq!(root_mode, 0o700);
        assert_eq!(locks_mode, 0o700);
        assert_eq!(pending.unwrap(), vec![vec![row]]);
    }
}

/// The root-level fallback is a raw input even before a payload directory exists.
#[cfg(unix)]
#[test]
fn accounted_legacy_archive_rejects_hard_link_before_and_after_receipt_sync() {
    let root = temp_root("accounted-legacy-alias");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let original = store.legacy_transcript_path_for("conversation-a").unwrap();
    let legacy = store
        .legacy_transcript_path_for(batch.conversation_id())
        .unwrap();
    fs::create_dir_all(&root).unwrap();
    fs::write(&original, b"").unwrap();
    fs::hard_link(&original, &legacy).unwrap();

    let admission = store.accept_transcript_append_receipt(&batch, 1);
    let fresh_receipts = store.pending_append_receipts();
    let fresh_bytes = fs::read(&original).unwrap();
    fs::remove_file(&legacy).unwrap();
    if let Ok(()) = admission {
        fs::remove_dir_all(root).unwrap();
        panic!("ordinary admission accepted an aliased legacy archive");
    }

    // A regular single-link legacy archive can still own a receipt.
    fs::write(&legacy, b"").unwrap();
    let accepted = store.accept_transcript_append_receipt(&batch, 1);
    fs::remove_file(&legacy).unwrap();
    fs::hard_link(&original, &legacy).unwrap();
    let commit = store.commit_accounted_transcript_batch(&batch, 1);
    let foreign_bytes = fs::read(&original).unwrap();
    let raw_exists = store
        .transcript_path(batch.conversation_id())
        .unwrap()
        .exists();
    fs::remove_file(&legacy).unwrap();
    let held = store.pending_append_receipts();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let rows = store.inspect(&row.conversation_id);
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    let conflict = crate::TranscriptStoreErrorKind::Conflict;
    assert_eq!(admission.unwrap_err().kind(), conflict);
    assert!(fresh_receipts.unwrap().is_empty());
    assert!(fresh_bytes.is_empty());
    accepted.unwrap();
    assert_eq!(commit.unwrap_err().kind(), conflict);
    assert!(foreign_bytes.is_empty());
    assert!(!raw_exists);
    assert_eq!(held.unwrap(), vec![vec![row.clone()]]);
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
}

/// A valid placement database can belong to another conversation's lease.
#[cfg(unix)]
#[test]
fn accounted_receipt_refuses_hard_linked_placement_database() {
    let root = temp_root("accounted-placement-alias-admission");
    let store = AgentTranscriptStore::new(&root);
    let lease = store
        .acquire_conversation_lock_without_recovery("conversation-a")
        .unwrap();
    drop(store.open_row_origins_locked("conversation-a").unwrap());
    drop(lease);
    let original = root.join("conversation-a/row-origins.sqlite3");
    let original_bytes = fs::read(&original).unwrap();
    let alias = root.join("conversation-b/row-origins.sqlite3");
    fs::create_dir_all(alias.parent().unwrap()).unwrap();
    fs::hard_link(&original, &alias).unwrap();
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![entry(
        "conversation-b",
        1,
        TranscriptRole::User,
    )])
    .unwrap();

    let admission = store.accept_transcript_append_receipt(&batch, 1);
    fs::remove_file(alias).unwrap();
    let receipts = store.pending_append_receipts().unwrap();
    let foreign_bytes = fs::read(&original).unwrap();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(
        admission.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert!(receipts.is_empty());
    assert_eq!(foreign_bytes, original_bytes);
}

/// The shared recovery opener must enforce placement ownership even when
/// the caller did not pass through ordinary receipt preflight.
#[cfg(unix)]
#[test]
fn conversation_recovery_refuses_aliased_placement_database() {
    use std::os::unix::fs::symlink;

    for hard_link in [false, true] {
        let root = temp_root("recovery-placement-alias");
        let store = AgentTranscriptStore::new(&root);
        let lease = store.acquire_conversation_lock("conversation-a").unwrap();
        drop(store.open_row_origins_locked("conversation-a").unwrap());
        drop(lease);
        let original = root.join("conversation-a/row-origins.sqlite3");
        let before = fs::read(&original).unwrap();
        let alias = root.join("conversation-b/row-origins.sqlite3");
        fs::create_dir(alias.parent().unwrap()).unwrap();
        if hard_link {
            fs::hard_link(&original, &alias).unwrap();
        } else {
            symlink(&original, &alias).unwrap();
        }

        let refusal = store.acquire_conversation_lock("conversation-b");
        let after = fs::read(&original).unwrap();
        fs::remove_file(&alias).unwrap();
        drop(store.acquire_conversation_lock("conversation-a").unwrap());
        fs::remove_dir_all(root).unwrap();

        assert_eq!(
            refusal.unwrap_err().kind(),
            crate::TranscriptStoreErrorKind::Conflict
        );
        assert_eq!(after, before);
    }
}

/// A newly aliased SQLite companion must not advance the raw or receipt frontier.
#[cfg(unix)]
#[test]
fn accounted_commit_preserves_receipt_when_placement_companion_is_aliased() {
    let root = temp_root("accounted-placement-alias-commit");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let original = root.join("conversation-a/foreign-bytes");
    let alias = root.join("conversation-b/row-origins.sqlite3-journal");
    fs::create_dir_all(original.parent().unwrap()).unwrap();
    fs::create_dir_all(alias.parent().unwrap()).unwrap();
    fs::write(&original, b"foreign placement bytes").unwrap();
    std::os::unix::fs::symlink(&original, &alias).unwrap();

    let refused = store.commit_accounted_transcript_batch(&batch, 1);
    let raw_exists = store
        .transcript_path(batch.conversation_id())
        .unwrap()
        .exists();
    let foreign_bytes = fs::read(&original).unwrap();
    let unlink = fs::remove_file(alias);
    let held = store.pending_append_receipts();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let rows = store.inspect(&row.conversation_id);
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert!(!raw_exists);
    assert_eq!(foreign_bytes, b"foreign placement bytes");
    unlink.unwrap();
    assert_eq!(held.unwrap(), vec![vec![row.clone()]]);
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
}

/// A companion can appear after preflight while initialization is in flight.
/// Keep the original receipt and do not let the live database become visible.
#[test]
fn accounted_commit_preserves_receipt_when_placement_companion_appears_during_initialization() {
    for during_creation in [true, false] {
        let root = temp_root("accounted-late-placement-companion");
        let store = AgentTranscriptStore::new(&root);
        let row = entry("conversation-b", 1, TranscriptRole::User);
        let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
        let conversation = batch.conversation_id();
        store.accept_transcript_append_receipt(&batch, 1).unwrap();
        let raw = store.transcript_path(conversation).unwrap();
        let placement = raw.with_file_name("row-origins.sqlite3");
        let staging = raw.with_file_name(".row-origins.sqlite3.new");
        let obstruction = if during_creation {
            raw.with_file_name(".row-origins.sqlite3.new-journal")
        } else {
            raw.with_file_name("row-origins.sqlite3-journal")
        };
        let (observed, entered) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let gate = if during_creation {
            &store.row_origins_creation_barrier
        } else {
            &store.row_origins_publication_barrier
        };
        *gate.lock().unwrap() = Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
        let writer = thread::spawn({
            let store = store.clone();
            let batch = batch.clone();
            move || store.commit_accounted_transcript_batch(&batch, 1)
        });
        let reached = entered.recv_timeout(Duration::from_secs(5));
        let installed = reached.is_ok().then(|| fs::create_dir(&obstruction));
        let released = release.send(());
        let refused = writer.join().unwrap();
        reached.unwrap();
        installed.unwrap().unwrap();
        released.unwrap();

        let raw_exists = raw.exists();
        let placement_exists = placement.exists();
        let staging_exists = staging.exists();
        let obstruction_was_preserved = obstruction.is_dir();
        fs::remove_dir(&obstruction).unwrap();
        let held = store.pending_append_receipts();
        let recovered = store.commit_accounted_transcript_batch(&batch, 1);
        let rows = store.inspect(conversation);
        let remaining = store.pending_append_receipts();
        fs::remove_dir_all(root).unwrap();

        assert_eq!(
            refused.unwrap_err().kind(),
            crate::TranscriptStoreErrorKind::Conflict
        );
        assert!(!raw_exists);
        assert!(!placement_exists);
        assert_eq!(staging_exists, !during_creation);
        assert!(obstruction_was_preserved);
        assert_eq!(held.unwrap(), vec![vec![row.clone()]]);
        assert!(recovered.unwrap() > 0);
        assert_eq!(rows.unwrap(), vec![row]);
        assert!(remaining.unwrap().is_empty());
    }
}

/// The final placement entry can become occupied while its database is staged.
#[test]
fn accounted_commit_preserves_late_placement_destination() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let root = temp_root("accounted-late-placement-destination");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let conversation = batch.conversation_id();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let raw = store.transcript_path(conversation).unwrap();
    let placement = raw.with_file_name("row-origins.sqlite3");
    let receipt_paths = fs::read_dir(root.join(".append-receipts"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(receipt_paths.len(), 1);
    let receipt = &receipt_paths[0];
    let receipt_bytes = fs::read(receipt).unwrap();

    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.row_origins_publication_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let installed = reached.is_ok().then(|| {
        fs::write(&placement, b"occupied placement destination")?;
        fs::set_permissions(&placement, fs::Permissions::from_mode(0o640))?;
        fs::metadata(&placement)
    });
    let released = release.send(());
    let refused = writer.join().unwrap();
    reached.expect("commit did not reach placement publication");
    let installed = installed.unwrap().unwrap();
    released.unwrap();

    let after = fs::metadata(&placement).unwrap();
    let after_bytes = fs::read(&placement).unwrap();
    let raw_exists = raw.exists();
    let held = fs::read(receipt);
    let recovered = if (after.dev(), after.ino()) == (installed.dev(), installed.ino()) {
        fs::remove_file(&placement).unwrap();
        Some(store.commit_accounted_transcript_batch(&batch, 1))
    } else {
        None
    };
    let rows = store.inspect(conversation);
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(
        (after.dev(), after.ino()),
        (installed.dev(), installed.ino())
    );
    assert_eq!(after.mode() & 0o777, 0o640);
    assert_eq!(after_bytes, b"occupied placement destination");
    assert!(!raw_exists);
    assert_eq!(held.unwrap(), receipt_bytes);
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert!(recovered.unwrap().unwrap() > 0);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
}

/// An equivalent SQLite image is not the file this commit initialized.
#[test]
fn accounted_commit_preserves_replaced_placement_staging_image() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let root = temp_root("accounted-replaced-placement-stage");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let conversation = batch.conversation_id();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let raw = store.transcript_path(conversation).unwrap();
    let staging = raw.with_file_name(".row-origins.sqlite3.new");
    let saved = raw.with_file_name("saved-stage");
    let placement = raw.with_file_name("row-origins.sqlite3");
    let receipts = fs::read_dir(root.join(".append-receipts"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(receipts.len(), 1);
    let receipt = &receipts[0];
    let receipt_bytes = fs::read(receipt).unwrap();

    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.row_origins_publication_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let installed = reached.is_ok().then(|| -> std::io::Result<_> {
        fs::rename(&staging, &saved)?;
        let image = fs::read(&saved)?;
        fs::write(&staging, &image)?;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o640))?;
        Ok((fs::metadata(&staging)?, image))
    });
    let released = release.send(());
    let refused = writer.join().unwrap();

    let after = fs::metadata(&staging);
    let staged_bytes = fs::read(&staging);
    let original_bytes = fs::read(&saved);
    let payload_exists = raw.exists() || placement.exists();
    let held = fs::read(receipt);
    let recovered = if !payload_exists && after.is_ok() && saved.exists() {
        fs::rename(&saved, &staging).unwrap();
        Some(store.commit_accounted_transcript_batch(&batch, 1))
    } else {
        None
    };
    let rows = store.inspect(conversation);
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    reached.expect("commit did not reach placement publication");
    let (installed, image) = installed.unwrap().unwrap();
    released.unwrap();
    let after = after.expect("commit moved the replacement staging image");
    assert_eq!(
        (after.dev(), after.ino()),
        (installed.dev(), installed.ino())
    );
    assert_eq!(after.mode() & 0o777, 0o640);
    assert_eq!(staged_bytes.unwrap(), image);
    assert_eq!(original_bytes.unwrap(), image);
    assert!(!payload_exists);
    assert_eq!(held.unwrap(), receipt_bytes);
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert!(recovered.unwrap().unwrap() > 0);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
}

/// A staging entry created after cleanup cannot be reused by the running commit.
#[test]
fn accounted_commit_preserves_late_placement_staging_entry() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let root = temp_root("accounted-late-placement-staging");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let conversation = batch.conversation_id();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let raw = store.transcript_path(conversation).unwrap();
    let staging = raw.with_file_name(".row-origins.sqlite3.new");
    let placement = raw.with_file_name("row-origins.sqlite3");

    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.row_origins_creation_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let installed = reached.is_ok().then(|| {
        fs::write(&staging, b"stale staging fixture")?;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o640))?;
        fs::metadata(&staging)
    });
    let released = release.send(());
    let refused = writer.join().unwrap();

    let after = fs::metadata(&staging);
    let staged_bytes = fs::read(&staging);
    let payload_exists = raw.exists() || placement.exists();
    let held = store.pending_append_receipts();
    // The next lease discards the regular interrupted staging entry as before.
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let mode = fs::metadata(&placement).map(|metadata| metadata.mode() & 0o777);
    let staging_remains = staging.exists();
    let rows = store.inspect(conversation);
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    reached.expect("commit did not reach staging creation");
    let installed = installed.unwrap().unwrap();
    released.unwrap();
    let after = after.expect("commit displaced the staging entry");
    assert_eq!(
        (after.dev(), after.ino()),
        (installed.dev(), installed.ino())
    );
    assert_eq!(after.mode() & 0o777, 0o640);
    assert_eq!(staged_bytes.unwrap(), b"stale staging fixture");
    assert!(!payload_exists);
    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert_eq!(held.unwrap(), vec![vec![row.clone()]]);
    assert!(recovered.unwrap() > 0);
    assert_eq!(mode.unwrap(), 0o600);
    assert!(!staging_remains);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
}

/// A directory replacement before placement staging must not receive any
/// staging file, RAW data, or placement state from the original writer.
#[test]
fn accounted_commit_leaves_rebound_placement_directory_untouched() {
    let root = temp_root("accounted-rebound-placement-directory");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-b", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let conversation = batch.conversation_id();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let raw = store.transcript_path(conversation).unwrap();
    let directory = raw.parent().unwrap();
    let original = root.join("original-placement-directory");
    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.row_origins_creation_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || store.commit_accounted_transcript_batch(&batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let replaced = reached.is_ok().then(|| {
        fs::rename(directory, &original)?;
        fs::create_dir(directory)
    });
    let released = release.send(());
    let refused = writer.join().unwrap();
    reached.expect("commit did not reach placement staging");
    replaced.unwrap().unwrap();
    released.unwrap();

    let replacement_empty = fs::read_dir(directory).unwrap().next().is_none();
    let original_staged = original.join(".row-origins.sqlite3.new").exists();
    let held = store.pending_append_receipts().unwrap();
    let replacement = root.join("replacement-placement-directory");
    fs::rename(directory, replacement).unwrap();
    fs::rename(original, directory).unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let rows = store.inspect(conversation);
    let remaining = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    assert!(
        replacement_empty,
        "writer touched the replacement directory"
    );
    assert!(!original_staged, "writer knew the selection had changed");
    let error = refused.unwrap_err();
    assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::Conflict);
    assert_eq!(
        error.message(),
        "transcript row origins directory changed during initialization"
    );
    assert_eq!(held, vec![vec![row.clone()]]);
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
}

/// Receipt settlement must retain both the directory and its admitted file
/// across placement work, even if a replacement carries the same bytes.
#[test]
fn accounted_commit_settles_only_its_admitted_receipt() {
    for (preadmitted, replace_directory) in
        [(false, true), (true, true), (false, false), (true, false)]
    {
        let root = temp_root("accounted-admission-through-settlement");
        fs::create_dir_all(&root).unwrap();
        let store = AgentTranscriptStore::new(&root);
        let row = entry("conversation-b", 1, TranscriptRole::User);
        let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
        if preadmitted {
            store.accept_transcript_append_receipt(&batch, 1).unwrap();
        }
        let directory = root.join(".append-receipts");
        let original = root.join("original-receipts");
        let replacement = root.join("replacement-receipts");
        fs::create_dir(&replacement).unwrap();
        let (observed, entered) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        *store.row_origins_creation_barrier.lock().unwrap() =
            Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
        let writer = thread::spawn({
            let store = store.clone();
            let batch = batch.clone();
            move || store.commit_accounted_transcript_batch(&batch, 1)
        });
        let reached = entered.recv_timeout(Duration::from_secs(5));
        let substituted = reached.is_ok().then(|| -> std::io::Result<_> {
            let receipt = fs::read_dir(&directory)?.next().unwrap()?;
            let name = receipt.file_name();
            let bytes = fs::read(receipt.path())?;
            if replace_directory {
                fs::copy(receipt.path(), replacement.join(&name))?;
                fs::rename(&directory, &original)?;
                fs::rename(&replacement, &directory)?;
            } else {
                fs::create_dir(&original)?;
                fs::rename(receipt.path(), original.join(&name))?;
                fs::copy(original.join(&name), receipt.path())?;
            }
            Ok((name, bytes))
        });
        let released = release.send(());
        let outcome = writer.join().unwrap();
        reached.expect("writer did not reach placement initialization");
        let (name, bytes) = substituted.unwrap().unwrap();
        released.unwrap();

        let held = fs::read(original.join(&name));
        let untouched = fs::read(directory.join(&name));
        if replace_directory {
            fs::rename(&directory, &replacement).unwrap();
            fs::rename(&original, &directory).unwrap();
        } else {
            fs::rename(original.join(&name), directory.join(&name)).unwrap();
        }
        let recovered = store.commit_accounted_transcript_batch(&batch, 1);
        let rows = store.inspect(batch.conversation_id());
        let remaining = store.pending_append_receipts();
        fs::remove_dir_all(root).unwrap();

        let error = outcome.expect_err("writer settled without its admitted receipt");
        assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::Conflict);
        assert_eq!(
            error.ordinary_append_stage(),
            Some(crate::OrdinaryAppendFailureStage::ReceiptSettlement)
        );
        assert_eq!(held.unwrap(), bytes);
        assert_eq!(untouched.unwrap(), bytes);
        assert_eq!(recovered.unwrap(), 0);
        assert_eq!(rows.unwrap(), vec![row]);
        assert!(remaining.unwrap().is_empty());
    }
}

/// The ordinary accounted path must retire B's own receipt even while A's
/// writer holds its conversation mutation lease inside the same store.
#[test]
fn accounted_transcript_commit_progresses_during_other_conversation_write() {
    assert_accounted_commit_progresses_during_other_conversation_write(
        IndependentWriteGate::Inventory,
    );
}

/// The same guarantee must hold once A reaches actual placement creation,
/// not only while it enumerates receipts before reconciling the append.
#[test]
fn accounted_transcript_commit_progresses_during_other_placement_creation() {
    assert_accounted_commit_progresses_during_other_conversation_write(
        IndependentWriteGate::Placement,
    );
}

/// Even after A has published RAW and placement, B can retire its own
/// receipt without retiring A's still-held receipt in the shared directory.
#[test]
fn accounted_transcript_commit_progresses_during_other_receipt_settlement() {
    assert_accounted_commit_progresses_during_other_conversation_write(
        IndependentWriteGate::Settlement,
    );
}

#[derive(Clone, Copy)]
enum IndependentWriteGate {
    Inventory,
    Placement,
    Settlement,
}

fn assert_accounted_commit_progresses_during_other_conversation_write(gate: IndependentWriteGate) {
    let root = temp_root("accounted-independent-write");
    let store = AgentTranscriptStore::new(root.clone());
    let a = entry("conversation-a", 1, TranscriptRole::User);
    let b = entry("conversation-b", 1, TranscriptRole::User);
    let a_batch = crate::TranscriptAppendBatch::owned_rows(vec![a.clone()]).unwrap();
    let b_batch = crate::TranscriptAppendBatch::owned_rows(vec![b.clone()]).unwrap();
    store.accept_transcript_append_receipt(&a_batch, 1).unwrap();
    let receipt = fs::read_dir(root.join(".append-receipts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let original_receipt = fs::read(&receipt).unwrap();
    let (observed_tx, observed_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    match gate {
        IndependentWriteGate::Inventory => {
            store.gate_next_receipt_enumeration_for_tests(observed_tx, release_rx);
        }
        IndependentWriteGate::Placement | IndependentWriteGate::Settlement => {
            let barrier = match gate {
                IndependentWriteGate::Placement => &store.row_origins_creation_barrier,
                _ => &store.receipt_settlement_scan_barrier,
            };
            *barrier.lock().unwrap() = Some(crate::types::ArchiveRecoveryReadBarrier {
                observed: observed_tx,
                resume: release_rx,
            });
        }
    }
    let writer = thread::spawn({
        let store = store.clone();
        move || store.commit_accounted_transcript_batch(&a_batch, 1)
    });
    observed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    let sibling = thread::spawn({
        let store = store.clone();
        let b = b.clone();
        move || {
            let progress = (|| -> crate::Result<bool> {
                store.accept_transcript_append_receipt(&b_batch, 2)?;
                store.commit_accounted_transcript_batch(&b_batch, 2)?;
                Ok(!store.has_unsettled_append_receipts(&b.conversation_id)?
                    && store.inspect(&b.conversation_id)? == [b])
            })();
            let _ = done_tx.send(progress);
        }
    });
    let before_release = done_rx.recv_timeout(Duration::from_secs(5));
    let a_appeared = store.transcript_path(&a.conversation_id).unwrap().exists();
    let held_receipt = fs::read(&receipt);
    release_tx.send(()).unwrap();
    let written = writer.join().unwrap();
    sibling.join().unwrap();
    let final_a = store.inspect(&a.conversation_id);
    let receipts = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();
    assert_eq!(a_appeared, matches!(gate, IndependentWriteGate::Settlement));
    assert!(before_release.expect("B stalled behind A").unwrap());
    assert_eq!(held_receipt.unwrap(), original_receipt);
    assert!(written.unwrap() > 0);
    assert_eq!(final_a.unwrap(), vec![a]);
    assert!(receipts.unwrap().is_empty());
}

/// A staged first receipt in a newly created shared directory is not a
/// dependency of another conversation's ordinary admission or settlement.
#[test]
fn accounted_transcript_commit_progresses_during_first_receipt_publication() {
    let root = temp_root("accounted-independent-first-publication");
    let store = AgentTranscriptStore::new(&root);
    store.initialize(100).unwrap();
    let directory = root.join(".append-receipts");
    assert!(!directory.exists());
    let a = entry("conversation-a", 1, TranscriptRole::User);
    let b = entry("conversation-b", 1, TranscriptRole::User);
    let a_batch = crate::TranscriptAppendBatch::owned_rows(vec![a.clone()]).unwrap();
    let b_batch = crate::TranscriptAppendBatch::owned_rows(vec![b.clone()]).unwrap();
    let a_path = store.transcript_path(&a.conversation_id).unwrap();
    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.receipt_publication_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        move || store.accept_transcript_append_receipt(&a_batch, 1)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let before = fs::read_dir(&directory).and_then(|paths| {
        paths
            .map(|path| {
                let path = path?.path();
                Ok((path.clone(), fs::read(path)?))
            })
            .collect::<std::io::Result<Vec<_>>>()
    });
    let (done, completed) = mpsc::channel();
    let sibling = thread::spawn({
        let store = store.clone();
        let b = b.clone();
        move || {
            let result = (|| -> crate::Result<_> {
                store.accept_transcript_append_receipt(&b_batch, 2)?;
                let bytes = store.commit_accounted_transcript_batch(&b_batch, 2)?;
                let published = store.catalog_saved_session(&b.conversation_id)?;
                Ok((bytes, store.inspect(&b.conversation_id)?, published))
            })();
            let _ = done.send(result);
        }
    });
    let progress = completed.recv_timeout(Duration::from_secs(3));
    let a_visible = a_path.exists();
    let pending = fs::read_dir(&directory).and_then(|paths| {
        paths
            .map(|path| path.map(|path| path.path()))
            .collect::<std::io::Result<Vec<_>>>()
    });
    let staged = before
        .as_ref()
        .ok()
        .and_then(|files| files.first())
        .map(|(path, _)| fs::read(path));
    let released = release.send(());
    let admitted = writer.join();
    sibling.join().unwrap();
    let left = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    reached.expect("A did not stage its first receipt");
    released.unwrap();
    admitted.unwrap().unwrap();
    let [(path, original)] = before.as_ref().unwrap().as_slice() else {
        panic!("expected exactly one staged receipt");
    };
    assert_eq!(
        path.extension().and_then(|value| value.to_str()),
        Some("tmp")
    );
    let (bytes, rows, published) = progress.expect("B stalled behind A's publication").unwrap();
    assert!(bytes > 0);
    assert_eq!(rows, [b]);
    assert_eq!(published.unwrap().summary.entries, 1);
    assert_eq!(pending.unwrap().as_slice(), std::slice::from_ref(path));
    assert_eq!(&staged.unwrap().unwrap(), original);
    assert!(!a_visible);
    assert_eq!(left.unwrap(), [vec![a]]);
}

/// An independent writer may reach the shared catalog barrier after syncing
/// RAW, but cannot acknowledge or retire its receipt before publication.
#[test]
#[ignore = "exercises the full five-second production catalog lock budget"]
fn accounted_transcript_commit_retains_receipt_during_catalog_contention() {
    let root = temp_root("accounted-catalog-contention");
    let store = AgentTranscriptStore::new(&root);
    store.initialize(100).unwrap();
    let cid = "conversation-b";
    let row = entry(cid, 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    store.accept_transcript_append_receipt(&batch, 1).unwrap();
    let receipt = fs::read_dir(root.join(".append-receipts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let original_receipt = fs::read(&receipt).unwrap();

    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join(".catalog-migration.lock"))
        .unwrap();
    // Allow candidate lookup under a shared lock, but deny the exclusive upsert.
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockShared).unwrap();
    let error = store
        .commit_accounted_transcript_batch(&batch, 1)
        .unwrap_err();
    assert!(error.message().contains("catalog migration lock is busy"));
    assert_eq!(
        error.ordinary_append_stage(),
        Some(crate::OrdinaryAppendFailureStage::RawReconciliation)
    );
    let path = store.transcript_path(cid).unwrap();
    let raw = fs::read(&path).unwrap();
    assert_eq!(store.inspect(cid).unwrap(), batch.entries());
    assert_eq!(store.summary(cid).unwrap().unwrap().entries, 1);
    assert!(store.catalog_saved_session(cid).unwrap().is_none());
    assert_eq!(fs::read(&receipt).unwrap(), original_receipt);
    assert_eq!(store.pending_append_receipts().unwrap(), [vec![row]]);
    drop(lock);
    drop(store);

    let cold = AgentTranscriptStore::new(&root);
    cold.recover_append_receipts().unwrap();
    assert_eq!(fs::read(path).unwrap(), raw);
    assert_eq!(cold.inspect(cid).unwrap(), batch.entries());
    assert_eq!(cold.summary(cid).unwrap().unwrap().entries, 1);
    assert_eq!(
        cold.catalog_saved_session(cid)
            .unwrap()
            .unwrap()
            .summary
            .entries,
        1
    );
    {
        let _lease = cold.acquire_conversation_lock(cid).unwrap();
        assert_eq!(
            cold.indexed_row_origins_locked(cid, batch.entries())
                .unwrap()
                .as_ref(),
            Some(batch.row_accounting().unwrap().origins())
        );
    }
    assert!(!receipt.exists());
    assert!(cold.pending_append_receipts().unwrap().is_empty());
    fs::remove_dir_all(root).unwrap();
}

/// The store can commit an independent accounted append while A is paused
/// under its real conversation lease, in either admission or writer recheck.
/// This is the storage control for the actor's held-receipt regressions.
#[test]
fn accounted_append_commits_while_other_conversation_inventory_is_held() {
    for at_write in [false, true] {
        let root = temp_root("accounted-held-conversation");
        let store = AgentTranscriptStore::new(&root);
        fs::create_dir_all(root.join(".append-receipts")).unwrap();
        let batch = |id| {
            crate::TranscriptAppendBatch::owned_rows(vec![entry(id, 1, TranscriptRole::User)])
                .unwrap()
        };
        let a = batch("conversation-a");
        let b = batch("conversation-b");
        if at_write {
            store.accept_transcript_append_receipt(&a, 1).unwrap();
        }

        let (observed, entered) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        store.gate_conversation_receipt_enumeration_for_tests(
            a.conversation_id(),
            observed,
            resume,
        );
        let a_worker = thread::spawn({
            let store = store.clone();
            let a = a.clone();
            move || {
                if at_write {
                    store.commit_accounted_transcript_batch(&a, 1).map(drop)
                } else {
                    store.accept_transcript_append_receipt(&a, 1)
                }
            }
        });
        let gate = entered.recv_timeout(Duration::from_secs(5));
        let (committed, observed_commit) = mpsc::channel();
        let b_worker = thread::spawn({
            let store = store.clone();
            let b = b.clone();
            move || {
                let result = store.commit_accounted_transcript_batch(&b, 2);
                let _ = committed.send(result);
            }
        });
        let b_result = observed_commit.recv_timeout(Duration::from_secs(5));
        // Only inspect B after its writer has returned: a timed-out writer
        // could still own B's lease while waiting for the gate held by A.
        let b_before_release = matches!(&b_result, Ok(Ok(_))).then(|| {
            (
                store.inspect(b.conversation_id()),
                store.has_unsettled_append_receipts(b.conversation_id()),
            )
        });
        let a_written = store.transcript_path(a.conversation_id()).unwrap().exists();
        let released = release.send(());
        let a_result = a_worker.join();
        b_worker.join().unwrap();
        gate.unwrap();
        released.unwrap();
        a_result.unwrap().unwrap();
        assert!(b_result.unwrap().unwrap() > 0);
        let (b_before_release, b_pending) = b_before_release.unwrap();
        assert_eq!(b_before_release.unwrap(), b.entries());
        assert!(!b_pending.unwrap());
        assert!(!a_written);
        if !at_write {
            store.commit_accounted_transcript_batch(&a, 1).unwrap();
        }
        assert_eq!(store.inspect(a.conversation_id()).unwrap(), a.entries());
        assert!(store.pending_append_receipts().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}

/// A's lock cannot protect B's receipt pathname. Retire B after A enumerates
/// it, then require A's unrelated valid admission to succeed without a retry.
/// This forces the historical stat/open NotFound rather than hoping for a race.
#[test]
fn transcript_receipt_admission_survives_other_conversation_retirement() {
    let root = temp_root("receipt-enumeration-retirement");
    let store = AgentTranscriptStore::new(root.clone());
    let a = entry("conversation-a", 1, TranscriptRole::User);
    let b = entry("conversation-b", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&b), 1)
        .unwrap();
    store.append(&b).unwrap();
    let (observed_tx, observed_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    store.gate_next_receipt_enumeration_for_tests(observed_tx, resume_rx);
    let admission = thread::spawn({
        let store = store.clone();
        let a = a.clone();
        move || store.accept_append_receipt(&[a], 1)
    });
    observed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // This separate handle has B's exact lock, not the paused A lock.
    AgentTranscriptStore::new(root.clone())
        .settle_append_receipt(std::slice::from_ref(&b), 1)
        .unwrap();
    resume_tx.send(()).unwrap();
    admission.join().unwrap().unwrap();
    assert_eq!(
        store.pending_append_receipts().unwrap(),
        vec![vec![a.clone()]]
    );
    store.recover_append_receipts().unwrap();
    assert_eq!(store.inspect(&a.conversation_id).unwrap(), vec![a]);
    assert_eq!(store.inspect(&b.conversation_id).unwrap(), vec![b]);
    assert!(store.pending_append_receipts().unwrap().is_empty());
    fs::remove_dir_all(root).unwrap();
}

/// Recovery's initial discovery owns no conversation yet. B may legitimately
/// settle before recovery acquires B's lock; a fresh locked enumeration must
/// omit that retired receipt while still recovering A's pending exact rows.
#[test]
fn transcript_receipt_recovery_survives_retirement_before_lock() {
    let root = temp_root("receipt-recovery-retirement");
    let store = AgentTranscriptStore::new(root.clone());
    let a = entry("conversation-a", 1, TranscriptRole::User);
    let b = entry("conversation-b", 1, TranscriptRole::User);
    for row in [&a, &b] {
        store
            .accept_append_receipt(std::slice::from_ref(row), 1)
            .unwrap();
    }
    store.append(&b).unwrap();
    let (observed_tx, observed_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    store.gate_next_receipt_enumeration_for_tests(observed_tx, resume_rx);
    let recovery = thread::spawn({
        let store = store.clone();
        move || store.recover_append_receipts()
    });
    observed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    AgentTranscriptStore::new(root.clone())
        .settle_append_receipt(std::slice::from_ref(&b), 1)
        .unwrap();
    resume_tx.send(()).unwrap();
    recovery.join().unwrap().unwrap();
    assert_eq!(store.inspect(&a.conversation_id).unwrap(), vec![a]);
    assert_eq!(store.inspect(&b.conversation_id).unwrap(), vec![b]);
    assert!(store.pending_append_receipts().unwrap().is_empty());
    fs::remove_dir_all(root).unwrap();
}

/// A captured receipt inventory cannot authorize an append in another directory,
/// even when the replacement starts with byte-identical receipts.
#[test]
fn accounted_receipt_admission_refuses_replaced_inventory_directory() {
    let root = temp_root("accounted-replaced-inventory");
    let store = AgentTranscriptStore::new(&root);
    let first = crate::TranscriptAppendBatch::owned_rows(vec![entry(
        "conversation-a",
        1,
        TranscriptRole::User,
    )])
    .unwrap();
    let second = crate::TranscriptAppendBatch::owned_rows(vec![entry(
        "conversation-a",
        2,
        TranscriptRole::Assistant,
    )])
    .unwrap();
    store.accept_transcript_append_receipt(&first, 1).unwrap();
    let directory = root.join(".append-receipts");
    let original = root.join("original-receipts");
    let substitute = root.join("substitute-receipts");
    fs::create_dir(&substitute).unwrap();
    let receipt = fs::read_dir(&directory).unwrap().next().unwrap().unwrap();
    let name = receipt.file_name();
    let bytes = fs::read(receipt.path()).unwrap();
    fs::copy(receipt.path(), substitute.join(&name)).unwrap();

    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    store.gate_next_receipt_enumeration_for_tests(observed, resume);
    let admission = thread::spawn({
        let store = store.clone();
        let second = second.clone();
        move || store.accept_transcript_append_receipt(&second, 2)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let swapped = reached.is_ok().then(|| {
        fs::rename(&directory, &original)?;
        fs::rename(&substitute, &directory)
    });
    let released = release.send(());
    let refused = admission.join().unwrap();
    reached.unwrap();
    swapped.unwrap().unwrap();
    released.unwrap();

    let replacement_count = fs::read_dir(&directory).unwrap().count();
    let replacement_bytes = fs::read(directory.join(&name)).unwrap();
    let original_bytes = fs::read(original.join(&name)).unwrap();
    fs::rename(&directory, &substitute).unwrap();
    fs::rename(&original, &directory).unwrap();
    let retried = store.accept_transcript_append_receipt(&second, 2);
    let pending = store.pending_append_receipts().unwrap();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert_eq!(replacement_count, 1);
    assert_eq!(replacement_bytes, bytes);
    assert_eq!(original_bytes, bytes);
    retried.unwrap();
    assert_eq!(
        pending,
        vec![first.entries().to_vec(), second.entries().to_vec()]
    );
}

/// A live handoff cannot substitute a byte-identical journal or recreate a
/// missing one. Recovery after restoring the original file writes exactly once.
#[test]
fn selected_ordinary_receipt_requires_original_journal() {
    let root = temp_root("selected-ordinary-receipt-journal");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-a", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let selected = store.accept_ordinary_receipt_selection(&batch, 1).unwrap();
    let journal = fs::read_dir(root.join(".append-receipts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let original = root.join("original-journal");
    let bytes = fs::read(&journal).unwrap();
    let raw = store.transcript_path(batch.conversation_id()).unwrap();
    fs::rename(&journal, &original).unwrap();

    let absent = store.commit_selected_ordinary_receipt(&batch, 1, &selected);
    let recreated = journal.exists();
    fs::write(&journal, &bytes).unwrap();
    let replaced = store.commit_selected_ordinary_receipt(&batch, 1, &selected);
    let replacement_bytes = fs::read(&journal).unwrap();
    let raw_appeared = raw.exists();
    fs::rename(&original, &journal).unwrap();

    let wrong_generation = store.commit_selected_ordinary_receipt(&batch, 2, &selected);
    let recovered = store.commit_selected_ordinary_receipt(&batch, 1, &selected);
    let original_raw = fs::read(&raw).unwrap();
    let observed_again = store.commit_selected_ordinary_receipt(&batch, 1, &selected);
    let raw_after_observation = fs::read(&raw).unwrap();
    // Having observed retirement does not let an old claim consume a new
    // file at its journal name, even when the payload is identical.
    fs::write(&journal, &bytes).unwrap();
    let reused_name = store.commit_selected_ordinary_receipt(&batch, 1, &selected);
    let reused_bytes = fs::read(&journal).unwrap();
    fs::remove_file(&journal).unwrap();
    let mut conflicting_row = row.clone();
    conflicting_row.created_at_unix_seconds ^= 1;
    let conflicting_raw = format!(
        "{}\n",
        crate::encode_transcript_entry(&conflicting_row).unwrap()
    );
    fs::write(&raw, &conflicting_raw).unwrap();
    let conflicting_rows = store
        .commit_selected_ordinary_receipt(&batch, 1, &selected)
        .unwrap_err();
    assert_eq!(
        conflicting_rows.kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert_eq!(
        conflicting_rows.ordinary_append_stage(),
        Some(crate::OrdinaryAppendFailureStage::ReceiptSettlement)
    );
    assert!(!conflicting_rows.is_verified_receipt_overlap_mismatch());
    assert_eq!(fs::read(&raw).unwrap(), conflicting_raw.as_bytes());
    assert!(!journal.exists());
    fs::write(&raw, []).unwrap();
    let missing_rows = store.commit_selected_ordinary_receipt(&batch, 1, &selected);
    let raw_after_refusal = fs::read(&raw).unwrap();
    fs::write(&raw, &original_raw).unwrap();
    let rows = store.inspect(batch.conversation_id());
    let pending = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    for result in [absent, replaced, wrong_generation, reused_name] {
        assert_eq!(
            result.unwrap_err().kind(),
            crate::TranscriptStoreErrorKind::Conflict
        );
    }
    assert!(!recreated);
    assert!(!raw_appeared);
    assert_eq!(replacement_bytes, bytes);
    assert!(recovered.unwrap() > 0);
    assert_eq!(observed_again.unwrap(), 0);
    assert_eq!(raw_after_observation, original_raw);
    assert_eq!(reused_bytes, bytes);
    assert_eq!(
        missing_rows.unwrap_err().ordinary_append_stage(),
        Some(crate::OrdinaryAppendFailureStage::ReceiptSettlement)
    );
    assert!(raw_after_refusal.is_empty());
    assert_eq!(rows.unwrap(), [row]);
    assert!(pending.unwrap().is_empty());
}

/// The live handoff fences the admitted root even when the original journal
/// and conversation lock were both moved into the replacement root.
#[test]
fn selected_ordinary_receipt_requires_original_root() {
    let workspace = temp_root("selected-ordinary-receipt-root");
    let root = workspace.join("store");
    let original = workspace.join("original");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-a", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let selected = store.accept_ordinary_receipt_selection(&batch, 1).unwrap();
    fs::rename(&root, &original).unwrap();
    fs::create_dir(&root).unwrap();
    for child in fs::read_dir(&original).unwrap() {
        let child = child.unwrap();
        fs::rename(child.path(), root.join(child.file_name())).unwrap();
    }

    let refused = store.commit_selected_ordinary_receipt(&batch, 1, &selected);
    let raw_appeared = store
        .transcript_path(batch.conversation_id())
        .unwrap()
        .exists();
    let receipts = store.pending_append_receipts();
    for child in fs::read_dir(&root).unwrap() {
        let child = child.unwrap();
        fs::rename(child.path(), original.join(child.file_name())).unwrap();
    }
    fs::rename(&original, &root).unwrap();
    let recovered = store.commit_selected_ordinary_receipt(&batch, 1, &selected);
    let rows = store.inspect(batch.conversation_id());
    let pending = store.pending_append_receipts();
    fs::remove_dir_all(workspace).unwrap();

    assert_eq!(
        refused.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    assert!(!raw_appeared);
    assert_eq!(receipts.unwrap(), [vec![row.clone()]]);
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows.unwrap(), [row]);
    assert!(pending.unwrap().is_empty());
}

/// A live writer must still own the selected journal after the overlap scan,
/// not just when it entered the conversation lease.
#[test]
fn selected_ordinary_receipt_refuses_replaced_journal_before_raw() {
    let root = temp_root("selected-ordinary-receipt-before-raw");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-a", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let selected = store.accept_ordinary_receipt_selection(&batch, 1).unwrap();
    let journal = fs::read_dir(root.join(".append-receipts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let original = root.join("retained-journal");
    let bytes = fs::read(&journal).unwrap();
    let raw = store.transcript_path(batch.conversation_id()).unwrap();
    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.raw_extension_barrier.lock().unwrap() =
        Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    let writer = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        let selected = selected.clone();
        move || store.commit_selected_ordinary_receipt(&batch, 1, &selected)
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let replaced = reached.is_ok().then(|| {
        fs::rename(&journal, &original)?;
        fs::write(&journal, &bytes)
    });
    let released = release.send(());
    let result = writer.join().unwrap();
    reached.unwrap();
    replaced.unwrap().unwrap();
    released.unwrap();

    let raw_appeared = raw.exists();
    let replacement_bytes = fs::read(&journal).unwrap();
    fs::rename(&original, &journal).unwrap();
    let recovered = store.commit_selected_ordinary_receipt(&batch, 1, &selected);
    let rows = store.inspect(batch.conversation_id());
    let pending = store.pending_append_receipts();
    fs::remove_dir_all(root).unwrap();

    let error = result.unwrap_err();
    assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::Conflict);
    assert_eq!(
        error.ordinary_append_stage(),
        Some(crate::OrdinaryAppendFailureStage::RawReconciliation)
    );
    assert!(!raw_appeared);
    assert_eq!(replacement_bytes, bytes);
    assert!(recovered.unwrap() > 0);
    assert_eq!(rows.unwrap(), [row]);
    assert!(pending.unwrap().is_empty());
}

/// The receipt directory and lock can still identify the original children
/// after they move to a different root. That does not make the new root the
/// durability owner of an admission that started before the move.
#[test]
fn accounted_receipt_admission_refuses_changed_store_root() {
    refuse_changed_store_root(StoreRootCheck::Admission);
}

/// The live commit must recheck its admitted root before opening RAW for write.
#[test]
fn accounted_raw_append_refuses_changed_store_root() {
    refuse_changed_store_root(StoreRootCheck::BeforeRaw);
}

/// A valid conversation lease and staging directory do not authorize
/// publication when both have been moved under a different store root.
#[test]
fn accounted_placement_publication_refuses_changed_store_root() {
    refuse_changed_store_root(StoreRootCheck::BeforePlacement);
}

/// Even when the original catalog lock still matches, a changed root must
/// not receive catalog publication from the interrupted append.
#[test]
fn accounted_catalog_publication_refuses_changed_store_root() {
    refuse_changed_store_root(StoreRootCheck::BeforeCatalog);
}

/// Live settlement still owes the original receipt if its store root changes
/// after RAW and placement have been synced.
#[test]
fn accounted_receipt_settlement_refuses_changed_store_root() {
    refuse_changed_store_root(StoreRootCheck::Settlement);
}

#[derive(Clone, Copy)]
enum StoreRootCheck {
    Admission,
    BeforeRaw,
    BeforePlacement,
    BeforeCatalog,
    Settlement,
}

fn refuse_changed_store_root(check: StoreRootCheck) {
    let committing = !matches!(check, StoreRootCheck::Admission);
    let settling = matches!(check, StoreRootCheck::Settlement);
    let publishing_catalog = matches!(check, StoreRootCheck::BeforeCatalog);
    let publishing_placement = matches!(check, StoreRootCheck::BeforePlacement);
    let workspace = temp_root("receipt-root-selection");
    let root = workspace.join("store");
    let old_root = workspace.join("original");
    let store = AgentTranscriptStore::new(&root);
    let row = entry("conversation-a", 1, TranscriptRole::User);
    let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    fs::create_dir_all(root.join(".append-receipts")).unwrap();
    let original_receipt = committing.then(|| {
        store.accept_transcript_append_receipt(&batch, 1).unwrap();
        let path = fs::read_dir(root.join(".append-receipts"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let bytes = fs::read(&path).unwrap();
        (path, bytes)
    });

    let (observed, entered) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    if settling {
        *store.receipt_settlement_scan_barrier.lock().unwrap() =
            Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    } else if publishing_placement {
        *store.row_origins_publication_barrier.lock().unwrap() =
            Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    } else if publishing_catalog {
        *store.catalog_upsert_barrier.lock().unwrap() =
            Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    } else if committing {
        *store.raw_extension_barrier.lock().unwrap() =
            Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
    } else {
        store.gate_conversation_receipt_enumeration_for_tests(
            batch.conversation_id(),
            observed,
            resume,
        );
    }
    let worker = thread::spawn({
        let store = store.clone();
        let batch = batch.clone();
        move || {
            if committing {
                store.commit_accounted_transcript_batch(&batch, 1).map(drop)
            } else {
                store.accept_transcript_append_receipt(&batch, 1)
            }
        }
    });
    let reached = entered.recv_timeout(Duration::from_secs(5));
    let moved = reached.is_ok().then(|| -> std::io::Result<()> {
        fs::rename(&root, &old_root)?;
        fs::create_dir(&root)?;
        for child in fs::read_dir(&old_root)? {
            let child = child?;
            fs::rename(child.path(), root.join(child.file_name()))?;
        }
        Ok(())
    });
    let released = release.send(());
    let admission = worker.join().unwrap();
    reached.unwrap();
    moved.unwrap().unwrap();
    released.unwrap();

    let published = fs::read_dir(root.join(".append-receipts")).unwrap().count();
    let retained = original_receipt.map(|(path, bytes)| (fs::read(path), bytes));
    let raw = store.transcript_path(batch.conversation_id()).unwrap();
    let before = fs::read(&raw);
    let placement_published = raw.with_file_name("row-origins.sqlite3").exists();
    let catalog_before =
        publishing_catalog.then(|| store.catalog_saved_session(batch.conversation_id()));
    for child in fs::read_dir(&root).unwrap() {
        let child = child.unwrap();
        fs::rename(child.path(), old_root.join(child.file_name())).unwrap();
    }
    fs::rename(&old_root, &root).unwrap();
    let recovered = store.commit_accounted_transcript_batch(&batch, 1);
    let after = fs::read(&raw);
    let rows = store.inspect(batch.conversation_id());
    let remaining = store.pending_append_receipts();
    let catalog_after =
        publishing_catalog.then(|| store.catalog_saved_session(batch.conversation_id()));
    fs::remove_dir_all(workspace).unwrap();

    assert_eq!(
        admission.unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::Conflict
    );
    if let Some((actual, expected)) = retained {
        assert_eq!(published, 1);
        assert_eq!(actual.unwrap(), expected);
    } else {
        assert_eq!(published, 0);
    }
    if settling || publishing_catalog {
        assert_eq!(recovered.unwrap(), 0);
        assert_eq!(after.unwrap(), before.unwrap());
    } else {
        assert_eq!(before.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert!(recovered.unwrap() > 0);
    }
    if publishing_placement {
        assert!(!placement_published);
    }
    if let Some(catalog_before) = catalog_before {
        assert!(catalog_before.unwrap().is_none());
        assert_eq!(catalog_after.unwrap().unwrap().unwrap().summary.entries, 1);
    }
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(remaining.unwrap().is_empty());
}

/// A valid receipt inventory does not authorize rebinding the payload parent
/// while the original conversation lock is still held.
#[test]
fn accounted_receipt_refuses_replaced_payload_directory_after_inventory() {
    refuse_replaced_ordinary_owner(false, false);
}

/// A descriptor locked before inventory cannot authorize work once the
/// live name selects a different advisory lock.
#[test]
fn accounted_receipt_refuses_replaced_lock_after_inventory() {
    refuse_replaced_ordinary_owner(true, false);
}

/// Synced staging bytes must not be published under a displaced owner.
#[test]
fn accounted_receipt_refuses_replaced_owner_before_publication() {
    for replace_lock in [false, true] {
        refuse_replaced_ordinary_owner(replace_lock, true);
    }
}

fn refuse_replaced_ordinary_owner(replace_lock: bool, before_publication: bool) {
    for committing in [false, true] {
        let root = temp_root("accounted-replaced-payload-parent");
        let store = AgentTranscriptStore::new(&root);
        let row = entry("conversation-a", 1, TranscriptRole::User);
        let batch = crate::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
        let raw = store.transcript_path(batch.conversation_id()).unwrap();
        let directory = raw.parent().unwrap();
        let original = root.join("original-payload");
        fs::create_dir_all(directory).unwrap();
        let receipt_dir = root.join(".append-receipts");
        fs::create_dir(&receipt_dir).unwrap();
        if committing && !before_publication {
            store.accept_transcript_append_receipt(&batch, 1).unwrap();
        }

        let (observed, entered) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        if before_publication {
            *store.receipt_publication_barrier.lock().unwrap() =
                Some(crate::types::ArchiveRecoveryReadBarrier { observed, resume });
        } else {
            store.gate_conversation_receipt_enumeration_for_tests(
                batch.conversation_id(),
                observed,
                resume,
            );
        }
        let worker = thread::spawn({
            let store = store.clone();
            let batch = batch.clone();
            move || {
                if committing {
                    store.commit_accounted_transcript_batch(&batch, 1).map(drop)
                } else {
                    store.accept_transcript_append_receipt(&batch, 1)
                }
            }
        });
        let reached = entered.recv_timeout(Duration::from_secs(5));
        let replaced = reached.is_ok().then(|| {
            if replace_lock {
                let lock = root.join(".conversation-locks/conversation-a.lock");
                fs::rename(&lock, root.join("original.lock"))?;
                fs::write(lock, b"replacement lock")
            } else {
                fs::rename(directory, &original)?;
                fs::create_dir(directory)
            }
        });
        let released = release.send(());
        let result = worker.join().unwrap();
        reached.unwrap();
        replaced.unwrap().unwrap();
        released.unwrap();

        let replacement_count = fs::read_dir(directory).unwrap().count();
        let retained = store.pending_append_receipts();
        if before_publication {
            let mut files = fs::read_dir(&receipt_dir).unwrap();
            let staged = files.next().unwrap().unwrap().path();
            assert_eq!(
                staged.extension().and_then(|suffix| suffix.to_str()),
                Some("tmp")
            );
            assert!(files.next().is_none());
        }
        if replace_lock {
            let lock = root.join(".conversation-locks/conversation-a.lock");
            assert_eq!(fs::read(&lock).unwrap(), b"replacement lock");
            fs::rename(root.join("original.lock"), lock).unwrap();
        } else {
            fs::remove_dir(directory).unwrap();
            fs::rename(&original, directory).unwrap();
        }
        let recovered = store.commit_accounted_transcript_batch(&batch, 1);
        let rows = store.inspect(batch.conversation_id());
        let remaining = store.pending_append_receipts();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(
            result.unwrap_err().kind(),
            crate::TranscriptStoreErrorKind::Conflict
        );
        assert_eq!(replacement_count, 0);
        assert_eq!(
            retained.unwrap(),
            if committing && !before_publication {
                vec![vec![row.clone()]]
            } else {
                vec![]
            }
        );
        assert!(recovered.unwrap() > 0);
        assert_eq!(rows.unwrap(), vec![row]);
        assert!(remaining.unwrap().is_empty());
    }
}

/// A selected receipt disappearing while A's lock is held is not cooperative
/// retirement. Simulated external loss must still fail admission; this guards
/// against fixing the unrelated B race by broadly suppressing NotFound errors.
#[test]
fn transcript_receipt_admission_rejects_selected_path_disappearance() {
    let root = temp_root("receipt-selected-disappearance");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("conversation-a", 1, TranscriptRole::User);
    let second = entry("conversation-a", 2, TranscriptRole::Assistant);
    store.accept_append_receipt(&[first], 1).unwrap();
    let (observed_tx, observed_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    store.gate_next_receipt_enumeration_for_tests(observed_tx, resume_rx);
    let admission = thread::spawn({
        let store = store.clone();
        move || store.accept_append_receipt(&[second], 2)
    });
    observed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    fs::remove_file(
        root.join(".append-receipts/conversation-a-00000000000000000001-00000000000000000001.json"),
    )
    .unwrap();
    resume_tx.send(()).unwrap();
    let error = admission.join().unwrap().unwrap_err();
    assert!(error.message().contains("No such file or directory"));
    assert!(store.pending_append_receipts().unwrap().is_empty());
    assert!(!store.transcript_path("conversation-a").unwrap().exists());
    fs::remove_dir_all(root).unwrap();
}

/// The scoped scan and receipt installation remain in A's exact lock domain.
/// A second open cannot acquire that lock at the paused enumeration boundary;
/// after release a matching duplicate settles only its own generation.
#[test]
fn transcript_receipt_admission_retains_same_conversation_lock() {
    let root = temp_root("receipt-same-conversation-lock");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("conversation-a", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    store.append(&row).unwrap();
    let (observed_tx, observed_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    store.gate_next_receipt_enumeration_for_tests(observed_tx, resume_rx);
    let admission = thread::spawn({
        let store = store.clone();
        let row = row.clone();
        move || store.accept_append_receipt(&[row], 2)
    });
    observed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let contender = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join(".conversation-locks/conversation-a.lock"))
        .unwrap();
    let blocked = rustix::fs::flock(
        &contender,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )
    .map_err(std::io::Error::from)
    .unwrap_err();
    assert_eq!(blocked.kind(), std::io::ErrorKind::WouldBlock);
    resume_tx.send(()).unwrap();
    admission.join().unwrap().unwrap();
    store
        .settle_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    assert_eq!(
        store.pending_append_receipts().unwrap(),
        vec![vec![row.clone()]]
    );
    store
        .settle_append_receipt(std::slice::from_ref(&row), 2)
        .unwrap();
    assert!(store.pending_append_receipts().unwrap().is_empty());
    fs::remove_dir_all(root).unwrap();
}

/// Canonical B filenames route damage only to B's owner, not A or an A-prefix
/// match. B admission and global recovery still reject corrupt JSON, mismatched
/// identity/digest, directories and symlinks before replaying A's healthy rows.
#[cfg(unix)]
#[test]
fn transcript_receipt_scope_isolates_foreign_damage_but_recovery_fails_closed() {
    for damage in ["json", "identity", "digest", "directory", "symlink"] {
        let root = temp_root(&format!("receipt-damage-{damage}"));
        let store = AgentTranscriptStore::new(root.clone());
        let a = entry("a", 1, TranscriptRole::User);
        let b = entry("a-extra", 1, TranscriptRole::User);
        store
            .accept_append_receipt(std::slice::from_ref(&b), 1)
            .unwrap();
        let path =
            root.join(".append-receipts/a-extra-00000000000000000001-00000000000000000001.json");
        match damage {
            "json" => fs::write(&path, b"{broken").unwrap(),
            "identity" | "digest" => {
                let mut value: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                let field = if damage == "identity" {
                    "conversation_id"
                } else {
                    "digest"
                };
                value[field] = "a".into();
                fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            }
            "directory" => {
                fs::remove_file(&path).unwrap();
                fs::create_dir(&path).unwrap();
            }
            "symlink" => {
                let outside = root.join("redirected.json");
                fs::rename(&path, &outside).unwrap();
                std::os::unix::fs::symlink(&outside, &path).unwrap();
            }
            _ => unreachable!(),
        }
        store
            .accept_append_receipt(std::slice::from_ref(&a), 1)
            .unwrap();
        assert!(store.accept_append_receipt(&[b], 2).is_err(), "{damage}");
        assert!(store.recover_append_receipts().is_err(), "{damage}");
        assert!(!store.transcript_path("a").unwrap().exists(), "{damage}");
        assert!(path.exists(), "{damage}");
        fs::remove_dir_all(root).unwrap();
    }
}

/// Unknown names cannot be assigned to a safe other-conversation lock owner.
/// Reject unknown extensions, noncanonical/zero/overflow numeric fields and
/// malformed staging names in admission as well as recovery without mutation.
#[test]
fn transcript_receipt_admission_rejects_unknown_filename_identity() {
    for name in [
        "unknown.json",
        "unknown",
        "unknown.json.tmp",
        "other-1-00000000000000000001.json",
        "other-00000000000000000000-00000000000000000001.json",
        "other-00000000000000000001-00000000000000000000.json",
        "other-18446744073709551616-00000000000000000001.json",
        "other-00000000000000000001-18446744073709551616.json",
        "other-0000000000000000000x-00000000000000000001.json",
        "other-00000000000000000001-0000000000000000000１.json",
    ] {
        let root = temp_root("receipt-unknown-name");
        let store = AgentTranscriptStore::new(root.clone());
        let directory = root.join(".append-receipts");
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join(name);
        fs::write(&path, b"not authority").unwrap();
        let a = entry("a", 1, TranscriptRole::User);
        assert!(store.accept_append_receipt(&[a], 1).is_err(), "{name}");
        assert!(store.recover_append_receipts().is_err(), "{name}");
        assert_eq!(fs::read(&path).unwrap(), b"not authority");
        assert!(!store.transcript_path("a").unwrap().exists());
        fs::remove_dir_all(root).unwrap();
    }
}

/// Parsing from the right must preserve all valid hyphen/underscore CID forms,
/// numeric-looking suffixes and the full u64 generation range, not confuse a
/// CID prefix for ownership or narrow names previously emitted by admission.
#[test]
fn transcript_receipt_admission_preserves_exact_filename_identity() {
    let root = temp_root("receipt-filename-identity");
    let store = AgentTranscriptStore::new(root.clone());
    for id in ["a", "a-extra", "a-", "-", "_", "a-00000000000000000001"] {
        let row = entry(id, 1, TranscriptRole::User);
        store
            .accept_append_receipt(std::slice::from_ref(&row), u64::MAX)
            .unwrap();
        store
            .accept_append_receipt(std::slice::from_ref(&row), u64::MAX)
            .unwrap();
    }
    assert_eq!(store.pending_append_receipts().unwrap().len(), 6);
    store.recover_append_receipts().unwrap();
    assert!(store.pending_append_receipts().unwrap().is_empty());
    fs::remove_dir_all(root).unwrap();
}

/// Non-UTF8 receipt names are unknown identities, never lossy routing hints.
/// Admission and global recovery must both refuse them and leave bytes intact.
#[cfg(unix)]
#[test]
fn transcript_receipt_admission_rejects_non_utf8_filename() {
    use std::os::unix::ffi::OsStringExt;
    let root = temp_root("receipt-non-utf8-name");
    let store = AgentTranscriptStore::new(root.clone());
    fs::create_dir_all(root.join(".append-receipts")).unwrap();
    let path = root
        .join(".append-receipts")
        .join(std::ffi::OsString::from_vec(vec![
            0xff, b'.', b'j', b's', b'o', b'n',
        ]));
    fs::write(&path, b"unknown").unwrap();
    assert!(
        store
            .accept_append_receipt(&[entry("a", 1, TranscriptRole::User)], 1)
            .is_err()
    );
    assert!(store.recover_append_receipts().is_err());
    assert_eq!(fs::read(path).unwrap(), b"unknown");
    fs::remove_dir_all(root).unwrap();
}

/// Fork already owns both source and target locks. Retiring B after that
/// fence enumerates paths must not make a safe unrelated fork fail, while
/// retained source or target receipts must still prohibit fork publication.
#[test]
fn transcript_receipt_fork_fence_uses_only_locked_identities() {
    let root = temp_root("receipt-fork-retirement");
    let store = AgentTranscriptStore::new(root.clone());
    let a = entry("conversation-a", 1, TranscriptRole::User);
    let b = entry("conversation-b", 1, TranscriptRole::User);
    store.append(&a).unwrap();
    store
        .accept_append_receipt(std::slice::from_ref(&b), 1)
        .unwrap();
    store.append(&b).unwrap();
    let (observed_tx, observed_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    store.gate_next_receipt_enumeration_for_tests(observed_tx, resume_rx);
    let fork = thread::spawn({
        let store = store.clone();
        move || store.fork("conversation-a", "fork-target", 2)
    });
    observed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    AgentTranscriptStore::new(root.clone())
        .settle_append_receipt(&[b], 1)
        .unwrap();
    resume_tx.send(()).unwrap();
    fork.join().unwrap().unwrap();
    assert_eq!(store.inspect("fork-target").unwrap().len(), 1);
    store
        .accept_append_receipt(std::slice::from_ref(&a), 1)
        .unwrap();
    assert!(store.fork("conversation-a", "blocked-source", 3).is_err());
    store.settle_append_receipt(&[a], 1).unwrap();
    let reserved = entry("reserved-target", 1, TranscriptRole::User);
    store.accept_append_receipt(&[reserved], 1).unwrap();
    assert!(store.fork("conversation-a", "reserved-target", 3).is_err());
    assert!(!store.transcript_path("blocked-source").unwrap().exists());
    assert!(!store.transcript_path("reserved-target").unwrap().exists());
    fs::remove_dir_all(root).unwrap();
}
