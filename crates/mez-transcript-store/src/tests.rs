//! Tests for transcript persistence, forking, and TSV escaping.

/// Shared-index corruption, isolated checkpoints and legacy recovery.
mod active_metadata;
/// Ordinary pending proposals retain original identity through raw publication.
mod append_accounting;
/// Regression coverage for shared, saturating failure-injection countdowns.
mod failure_countdowns;
/// Forked active projections preserve source-owned compaction authority.
mod fork_epoch;
mod initial_accounting;
/// Projection-bearing append admission and complete crash recovery.
mod initial_projection;
/// Immutable presentation occurrence encoding and fork provenance.
mod occurrence;
/// Prefix publication compares both frozen epoch authority and physical rows.
mod prefix_proof;
/// Physical prefix verification never substitutes logical admission for sync.
mod prefix_seal;
/// Exact-conversation receipt admission and retirement race coverage.
mod receipt_admission;
/// Epoch and row windows share one native mutation lane and pending-row check.
mod replay_snapshot;
/// Full-row fingerprints share original append accounting and edit ownership.
mod row_images;
/// Content edits cannot invalidate an authoritative selective compaction summary.
mod selective_edit_fence;
/// Held sequence lookups and competing appends preserve mutation ownership.
mod sequence_coherence;
mod stable_records;
/// Durable summary origins, atomic legacy imports and descriptive cache repair.
mod summary_records;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::{
        Arc, Barrier,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};

use super::encoding::{
    decode_agent_session_metadata, decode_transcript_entry, encode_agent_session_metadata,
    encode_transcript_entry,
};
use crate::{decode_structured_prompt_history_entry, encode_structured_prompt_history_entry};

/// Encodes one provenance-free prompt-history entry for storage fixtures.
fn encode_prompt_history_entry(prompt: &str) -> crate::error::Result<String> {
    encode_structured_prompt_history_entry(&mez_mux::readline::ReadlineHistoryEntry::literal(
        prompt,
    ))
}
use super::store::{
    PRESENTATION_CLEAR_TAIL_COMPACT_BYTES, SESSION_OBJECTIVE_MIRRORS_MAX_BYTES,
    SESSION_OBJECTIVE_MIRRORS_MAX_ENTRIES,
};
use super::{
    AgentPresentationEntry, AgentTranscriptStore, CompareAndSwapTranscriptEntryResult,
    SavedSessionCursor, SavedSessionLifecycleFilter, SavedSessionPageAnchor, SavedSessionQuery,
};
use mez_agent::transcript::{AgentSessionMetadata, TranscriptEntry, TranscriptRole};
use mez_mux::readline::{ReadlineHistoryEntry, ReadlinePasteRange};
use rusqlite::Connection;

/// Builds a per-test temporary root that is unique within the current process.
pub(super) fn temp_root(name: &str) -> PathBuf {
    static NEXT_TEMP_ROOT_ID: AtomicU64 = AtomicU64::new(0);

    let unique = NEXT_TEMP_ROOT_ID.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "mez-transcript-{name}-{}-{unique}",
        std::process::id()
    ))
}

/// Holds a catalog advisory lock from a separate process for contention tests.
#[test]
#[ignore = "spawned as a child process by catalog lock contention tests"]
fn catalog_lock_holder_child_process() {
    let lock_path = std::env::var_os("MEZ_TEST_CATALOG_LOCK_PATH")
        .expect("catalog lock child path is set by its parent");
    let ready_path = std::env::var_os("MEZ_TEST_CATALOG_LOCK_READY_PATH")
        .expect("catalog lock child readiness path is set by its parent");
    let shared = std::env::var("MEZ_TEST_CATALOG_LOCK_SHARED")
        .expect("catalog lock mode is set by its parent")
        == "true";
    let hold_millis = std::env::var("MEZ_TEST_CATALOG_LOCK_HOLD_MILLIS")
        .expect("catalog lock duration is set by its parent")
        .parse::<u64>()
        .expect("catalog lock duration is an integer");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
        .expect("catalog lock file is available");
    let operation = if shared {
        rustix::fs::FlockOperation::LockShared
    } else {
        rustix::fs::FlockOperation::LockExclusive
    };
    rustix::fs::flock(&lock, operation).expect("child should acquire the catalog lock");
    fs::write(ready_path, b"ready").expect("child should signal lock ownership");
    thread::sleep(std::time::Duration::from_millis(hold_millis));
}

/// Starts the ignored lock-holder test and waits until its separate process
/// confirms that it owns the requested catalog lock.
fn spawn_catalog_lock_holder(
    lock_path: &std::path::Path,
    shared: bool,
    hold: std::time::Duration,
) -> std::process::Child {
    use std::process::{Command, Stdio};

    let ready_path = lock_path.with_extension("lock-holder-ready");
    let _ = fs::remove_file(&ready_path);
    let mut child = Command::new(std::env::current_exe().expect("test executable is available"))
        .args([
            "--exact",
            "tests::catalog_lock_holder_child_process",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MEZ_TEST_CATALOG_LOCK_PATH", lock_path)
        .env("MEZ_TEST_CATALOG_LOCK_READY_PATH", &ready_path)
        .env("MEZ_TEST_CATALOG_LOCK_SHARED", shared.to_string())
        .env(
            "MEZ_TEST_CATALOG_LOCK_HOLD_MILLIS",
            hold.as_millis().to_string(),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("catalog lock holder child should start");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !ready_path.exists() {
        if let Some(status) = child
            .try_wait()
            .expect("catalog lock holder child should remain observable")
        {
            panic!("catalog lock holder exited before acquiring its lock: {status}");
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("catalog lock holder did not acquire its lock before the deadline");
        }
        thread::sleep(std::time::Duration::from_millis(2));
    }
    child
}

/// Waits for a bounded catalog lock-holder process to release its lock.
fn wait_for_catalog_lock_holder(mut child: std::process::Child) {
    let status = child
        .wait()
        .expect("catalog lock holder child should exit cleanly");
    assert!(status.success(), "catalog lock holder failed: {status}");
}

/// Runs the entry operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn entry(conversation_id: &str, sequence: u64, role: TranscriptRole) -> TranscriptEntry {
    TranscriptEntry {
        conversation_id: conversation_id.to_string(),
        sequence,
        created_at_unix_seconds: 10 + sequence,
        role,
        turn_id: format!("turn-{sequence}"),
        agent_id: "a1".to_string(),
        pane_id: "%1".to_string(),
        content: format!("content {sequence}"),
    }
}

/// A checked reader waits for an append's row terminator under the same
/// conversation lock instead of classifying the in-flight row as corruption.
#[test]
fn transcript_view_waits_for_in_flight_row_terminator() {
    use super::ConversationTranscriptRead;
    use std::io::Write;
    use std::sync::mpsc;

    let root = temp_root("view-in-flight-row");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("in-flight", 1, TranscriptRole::User);
    let lock = store
        .acquire_conversation_lock(&row.conversation_id)
        .unwrap();
    let path = store.transcript_path(&row.conversation_id).unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(encode_transcript_entry(&row).unwrap().as_bytes())
        .unwrap();
    file.flush().unwrap();

    let (started, ready) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let reader = store.clone();
    let worker = thread::spawn(move || {
        started.send(()).unwrap();
        finished
            .send(reader.conversation_transcript_view(
                "in-flight",
                ConversationTranscriptRead::All,
                true,
                &[],
            ))
            .unwrap();
    });
    ready.recv().unwrap();
    assert!(
        result
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_err()
    );
    file.write_all(b"\n").unwrap();
    file.sync_all().unwrap();
    drop(lock);
    assert_eq!(
        result
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .logical,
        vec![row]
    );
    worker.join().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// An incomplete row remains corrupt after its writer releases the lock;
/// pending rows cannot turn that durable failure into a logical first write.
#[test]
fn transcript_view_rejects_abandoned_unterminated_row() {
    use super::ConversationTranscriptRead;
    use std::io::Write;

    let root = temp_root("view-abandoned-row");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("abandoned", 1, TranscriptRole::User);
    let lock = store
        .acquire_conversation_lock(&row.conversation_id)
        .unwrap();
    let path = store.transcript_path(&row.conversation_id).unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(encode_transcript_entry(&row).unwrap().as_bytes())
        .unwrap();
    file.sync_all().unwrap();
    drop(lock);
    let error = store
        .conversation_transcript_view(
            &row.conversation_id,
            ConversationTranscriptRead::All,
            false,
            std::slice::from_ref(&row),
        )
        .unwrap_err();
    assert!(error.message().contains("unterminated row"), "{error}");
    let _ = fs::remove_dir_all(root);
}

/// An absent first archive can expose queued rows logically, but cannot prove
/// that those rows are committed for a selective compaction epoch.
#[test]
fn transcript_view_separates_first_write_from_committed_rows() {
    use super::ConversationTranscriptRead;

    let root = temp_root("logical-first-write");
    let store = AgentTranscriptStore::new(root.clone());
    let pending = entry("first-write", 1, TranscriptRole::User);
    assert!(
        store
            .conversation_transcript_view(
                "first-write",
                ConversationTranscriptRead::Latest(0),
                true,
                std::slice::from_ref(&pending),
            )
            .is_err()
    );
    let view = store
        .conversation_transcript_view(
            "first-write",
            ConversationTranscriptRead::All,
            false,
            std::slice::from_ref(&pending),
        )
        .unwrap();
    assert!(view.committed.is_empty());
    assert_eq!(view.logical, vec![pending.clone()]);
    assert!(
        store
            .conversation_transcript_view(
                "first-write",
                ConversationTranscriptRead::All,
                true,
                std::slice::from_ref(&pending)
            )
            .is_err()
    );
    store.append(&pending).unwrap();
    let view = store
        .conversation_transcript_view(
            "first-write",
            ConversationTranscriptRead::Latest(1),
            true,
            &[pending],
        )
        .unwrap();
    assert_eq!(view.committed, view.logical);
    fs::remove_file(store.transcript_path("first-write").unwrap()).unwrap();
    assert!(
        store
            .conversation_transcript_view("first-write", ConversationTranscriptRead::All, true, &[])
            .is_err()
    );
    let _ = fs::remove_dir_all(root);
}

/// A zero-row projection cannot certify an existing damaged archive as sound
/// merely because it does not need to return any of its committed rows.
#[test]
fn transcript_view_zero_latest_rejects_damaged_archive() {
    use super::ConversationTranscriptRead;

    let root = temp_root("zero-latest-damaged-archive");
    let store = AgentTranscriptStore::new(root.clone());
    let second = entry("zero-latest-damaged", 2, TranscriptRole::User);
    store.append(&second).unwrap();
    assert!(
        store
            .conversation_transcript_view(
                &second.conversation_id,
                ConversationTranscriptRead::Latest(0),
                false,
                &[]
            )
            .is_err()
    );
    assert!(
        store
            .conversation_transcript_view(
                &second.conversation_id,
                ConversationTranscriptRead::Latest(0),
                true,
                &[]
            )
            .is_err()
    );
    let _ = fs::remove_dir_all(root);
}

/// Bounded replay cannot treat a surviving tail as complete committed history
/// when the archive has lost its leading row.
#[test]
fn transcript_view_rejects_missing_committed_prefix_in_latest_read() {
    use super::ConversationTranscriptRead;

    let root = temp_root("latest-missing-prefix");
    let store = AgentTranscriptStore::new(root.clone());
    let second = entry("latest-missing-prefix", 2, TranscriptRole::Assistant);
    store.append(&second).unwrap();
    assert!(
        store
            .conversation_transcript_view(
                &second.conversation_id,
                ConversationTranscriptRead::After(0),
                true,
                std::slice::from_ref(&second),
            )
            .is_err()
    );
    assert!(
        store
            .conversation_transcript_view(
                &second.conversation_id,
                ConversationTranscriptRead::Latest(1),
                true,
                std::slice::from_ref(&second),
            )
            .is_err()
    );
    let _ = fs::remove_dir_all(root);
}

/// A bounded replay tail cannot certify history with a missing committed
/// interior row, even when the first and returned last rows are intact.
#[test]
fn transcript_view_rejects_interior_committed_gap_in_latest_read() {
    use super::ConversationTranscriptRead;

    let root = temp_root("latest-interior-gap");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("latest-interior-gap", 1, TranscriptRole::User);
    let third = entry("latest-interior-gap", 3, TranscriptRole::Assistant);
    store.append(&first).unwrap();
    store.append(&third).unwrap();
    assert!(
        store
            .conversation_transcript_view(
                &first.conversation_id,
                ConversationTranscriptRead::Latest(1),
                true,
                &[]
            )
            .is_err()
    );
    let _ = fs::remove_dir_all(root);
}

/// A bounded read must reject a sequence-one row belonging to another
/// conversation even when the tail has the requested owner's content.
#[test]
fn transcript_view_rejects_foreign_committed_prefix_in_latest_read() {
    use super::ConversationTranscriptRead;

    let root = temp_root("latest-foreign-prefix");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("foreign", 1, TranscriptRole::User);
    let second = entry("target", 2, TranscriptRole::Assistant);
    let path = store.transcript_path("target").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let encoded = format!(
        "{}\n{}\n",
        encode_transcript_entry(&first).unwrap(),
        encode_transcript_entry(&second).unwrap()
    );
    fs::write(&path, encoded).unwrap();
    assert!(
        store
            .conversation_transcript_view(
                "target",
                ConversationTranscriptRead::Latest(1),
                true,
                std::slice::from_ref(&second)
            )
            .is_err()
    );
    let _ = fs::remove_dir_all(root);
}

/// A valid leading row cannot authorize a foreign row in a bounded tail.
#[test]
fn transcript_view_rejects_foreign_committed_suffix_in_latest_read() {
    use super::ConversationTranscriptRead;

    let root = temp_root("latest-foreign-suffix");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("target", 1, TranscriptRole::User);
    let foreign = entry("foreign", 2, TranscriptRole::Assistant);
    let path = store.transcript_path("target").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        format!(
            "{}\n{}\n",
            encode_transcript_entry(&first).unwrap(),
            encode_transcript_entry(&foreign).unwrap()
        ),
    )
    .unwrap();
    assert!(
        store
            .conversation_transcript_view(
                "target",
                ConversationTranscriptRead::Latest(1),
                true,
                &[]
            )
            .is_err()
    );
    let _ = fs::remove_dir_all(root);
}

/// Identical outstanding receipts for one first-write row represent one
/// logical entry, not a missing or conflicting archive prefix.
#[test]
fn transcript_view_accepts_identical_first_write_receipts() {
    use super::ConversationTranscriptRead;

    let root = temp_root("identical-first-write-receipts");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("identical-first-write", 1, TranscriptRole::User);
    let view = store
        .conversation_transcript_view(
            &row.conversation_id,
            ConversationTranscriptRead::All,
            false,
            &[row.clone(), row.clone()],
        )
        .unwrap();
    assert!(view.committed.is_empty());
    assert_eq!(view.logical, vec![row]);
    let _ = fs::remove_dir_all(root);
}

/// A fork's captured high-water excludes later parent rows while preserving
/// conflict detection and rejecting a missing captured boundary.
#[test]
fn transcript_view_through_captured_fork_boundary() {
    use super::ConversationTranscriptRead;

    let root = temp_root("captured-fork-boundary");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("captured-fork", 1, TranscriptRole::User);
    let second = entry("captured-fork", 2, TranscriptRole::Assistant);
    store.append(&first).unwrap();
    store.append(&second).unwrap();
    let view = store
        .conversation_transcript_view(
            &first.conversation_id,
            ConversationTranscriptRead::Through(1),
            true,
            std::slice::from_ref(&second),
        )
        .unwrap();
    assert_eq!(view.committed, vec![first.clone()]);
    assert_eq!(view.logical, vec![first.clone()]);
    let mut conflicting = first.clone();
    conflicting.content = "changed first row".to_string();
    assert!(
        store
            .conversation_transcript_view(
                &first.conversation_id,
                ConversationTranscriptRead::Through(1),
                true,
                &[conflicting],
            )
            .is_err()
    );
    assert!(
        store
            .conversation_transcript_view(
                &first.conversation_id,
                ConversationTranscriptRead::Through(3),
                true,
                &[],
            )
            .is_err()
    );
    fs::remove_file(store.transcript_path(&first.conversation_id).unwrap()).unwrap();
    assert!(
        store
            .conversation_transcript_view(
                &first.conversation_id,
                ConversationTranscriptRead::Through(2),
                true,
                &[first.clone(), second.clone(), first.clone(), second.clone()],
            )
            .is_err()
    );
    let first_write = store
        .conversation_transcript_view(
            &first.conversation_id,
            ConversationTranscriptRead::Through(2),
            false,
            &[first.clone(), second.clone(), first.clone(), second.clone()],
        )
        .unwrap();
    assert!(first_write.committed.is_empty());
    assert_eq!(first_write.logical, vec![first, second]);
    let _ = fs::remove_dir_all(root);
}

/// Bookkeeping retains only its turn and global catalog rows while validating
/// unrelated durable chronology and conflicting queued receipts.
#[test]
fn transcript_view_for_turn_preserves_identities_and_integrity() {
    use super::ConversationTranscriptRead;

    let root = temp_root("bookkeeping-turn-view");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("bookkeeping-turn", 1, TranscriptRole::User);
    let second = entry("bookkeeping-turn", 2, TranscriptRole::Assistant);
    store.append(&first).unwrap();
    store.append(&second).unwrap();
    let third = entry("bookkeeping-turn", 3, TranscriptRole::Tool);
    let mut catalog = third.clone();
    catalog.content = mez_agent::TranscriptContextEvent::mcp_catalog_snapshot("catalog", 3)
        .unwrap()
        .to_transcript_content();
    let view = store
        .conversation_transcript_view(
            &first.conversation_id,
            ConversationTranscriptRead::ForTurn(&first.turn_id),
            true,
            &[catalog.clone(), catalog.clone()],
        )
        .unwrap();
    assert_eq!(view.committed, vec![first.clone()]);
    assert_eq!(view.logical, vec![first.clone(), catalog]);
    let mut conflicting = second.clone();
    conflicting.content = "conflicting receipt".to_string();
    assert!(
        store
            .conversation_transcript_view(
                &first.conversation_id,
                ConversationTranscriptRead::ForTurn(&first.turn_id),
                true,
                &[conflicting],
            )
            .is_err()
    );
    fs::remove_file(store.transcript_path(&first.conversation_id).unwrap()).unwrap();
    assert!(
        store
            .conversation_transcript_view(
                &first.conversation_id,
                ConversationTranscriptRead::ForTurn(&first.turn_id),
                true,
                std::slice::from_ref(&first),
            )
            .is_err()
    );
    let first_write = store
        .conversation_transcript_view(
            &first.conversation_id,
            ConversationTranscriptRead::ForTurn(&first.turn_id),
            false,
            &[first.clone(), second.clone(), first.clone(), second],
        )
        .unwrap();
    assert!(first_write.committed.is_empty());
    assert_eq!(first_write.logical, vec![first]);
    let _ = fs::remove_dir_all(root);
}

/// A repeated multi-row receipt is one logical first-write prefix, while a
/// conflicting repetition or missing predecessor still fails closed.
#[test]
fn transcript_view_merges_repeated_multi_row_first_write_receipts() {
    use super::ConversationTranscriptRead;

    let root = temp_root("repeated-first-write-batches");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("first-write-batches", 1, TranscriptRole::User);
    let second = entry("first-write-batches", 2, TranscriptRole::Assistant);
    let rows = [first.clone(), second.clone(), first.clone(), second.clone()];
    let view = store
        .conversation_transcript_view(
            "first-write-batches",
            ConversationTranscriptRead::All,
            false,
            &rows,
        )
        .unwrap();
    assert!(view.committed.is_empty());
    assert_eq!(view.logical, vec![first.clone(), second.clone()]);
    let mut conflicting = rows.to_vec();
    conflicting[2].content = "conflict".to_string();
    assert!(
        store
            .conversation_transcript_view(
                "first-write-batches",
                ConversationTranscriptRead::All,
                false,
                &conflicting
            )
            .is_err()
    );
    assert!(
        store
            .conversation_transcript_view(
                "first-write-batches",
                ConversationTranscriptRead::All,
                false,
                std::slice::from_ref(&second)
            )
            .is_err()
    );
    let _ = fs::remove_dir_all(root);
}

/// Pending receipts cannot make a gapped committed archive valid history.
#[test]
fn transcript_view_rejects_committed_gap_with_pending_row() {
    use super::ConversationTranscriptRead;

    let root = temp_root("committed-gap-with-receipt");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("gap-with-receipt", 1, TranscriptRole::User);
    let second = entry("gap-with-receipt", 2, TranscriptRole::Assistant);
    let third = entry("gap-with-receipt", 3, TranscriptRole::Tool);
    store.append(&first).unwrap();
    store.append(&third).unwrap();
    assert!(
        store
            .conversation_transcript_view(
                "gap-with-receipt",
                ConversationTranscriptRead::After(3),
                true,
                &[],
            )
            .is_err()
    );
    assert!(
        store
            .conversation_transcript_view(
                "gap-with-receipt",
                ConversationTranscriptRead::All,
                true,
                std::slice::from_ref(&second),
            )
            .is_err()
    );
    let _ = fs::remove_dir_all(root);
}

/// A bounded view must not treat an unterminated durable row as committed,
/// even when an identical pending receipt could supply its contents.
#[test]
fn transcript_view_rejects_unterminated_committed_tail() {
    use super::ConversationTranscriptRead;

    let root = temp_root("unterminated-view-tail");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("unterminated-view-tail", 1, TranscriptRole::User);
    store.append(&row).unwrap();
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.pop(), Some(b'\n'));
    fs::write(&path, bytes).unwrap();
    assert!(
        store
            .conversation_transcript_view(
                &row.conversation_id,
                ConversationTranscriptRead::Latest(1),
                true,
                std::slice::from_ref(&row)
            )
            .is_err()
    );
    assert!(
        store
            .conversation_transcript_view(
                &row.conversation_id,
                ConversationTranscriptRead::After(0),
                true,
                std::slice::from_ref(&row)
            )
            .is_err()
    );
    let _ = fs::remove_dir_all(root);
}

/// Pending rows after a valid committed prefix cannot skip a sequence and
/// become a model-visible logical history.
#[test]
fn transcript_view_rejects_pending_gap_after_committed_prefix() {
    use super::ConversationTranscriptRead;

    let root = temp_root("pending-gap-after-commit");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("pending-gap", 1, TranscriptRole::User);
    let third = entry("pending-gap", 3, TranscriptRole::Assistant);
    store.append(&first).unwrap();
    assert!(
        store
            .conversation_transcript_view(
                "pending-gap",
                ConversationTranscriptRead::After(2),
                true,
                std::slice::from_ref(&third),
            )
            .is_err()
    );
    assert!(
        store
            .conversation_transcript_view(
                "pending-gap",
                ConversationTranscriptRead::After(1),
                true,
                std::slice::from_ref(&third),
            )
            .is_err()
    );
    assert!(
        store
            .conversation_transcript_view(
                "pending-gap",
                ConversationTranscriptRead::All,
                true,
                std::slice::from_ref(&third),
            )
            .is_err()
    );
    assert!(
        store
            .conversation_transcript_view(
                "pending-gap",
                ConversationTranscriptRead::Latest(2),
                true,
                std::slice::from_ref(&third),
            )
            .is_err()
    );
    let _ = fs::remove_dir_all(root);
}

/// Restart validation accepts writer-produced large rows while rejecting a
/// foreign row or an incomplete final record without treating either as history.
#[test]
fn transcript_restart_validation_checks_complete_owned_rows() {
    let root = temp_root("restart-validated-rows");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut first = entry("conv1", 1, TranscriptRole::User);
    first.content = "\\".repeat(1024 * 1024 + 1);
    store.append(&first).unwrap();
    assert_eq!(store.validate_restored_transcript("conv1").unwrap(), 1);
    let path = store.transcript_path("conv1").unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes.pop();
    fs::write(&path, &bytes).unwrap();
    assert!(store.validate_restored_transcript("conv1").is_err());
    bytes.push(b'\n');
    fs::write(&path, &bytes).unwrap();
    store
        .append(&entry("conv2", 2, TranscriptRole::Assistant))
        .unwrap();
    let foreign = fs::read(store.transcript_path("conv2").unwrap()).unwrap();
    use std::io::Write;
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&foreign)
        .unwrap();
    assert!(store.validate_restored_transcript("conv1").is_err());
    let _ = fs::remove_dir_all(root);
}

/// Selective epochs must never replace direct user text or only half of one
/// typed execution group, and rejected writes leave the previous epoch intact.
#[test]
fn compaction_ranges_reject_protected_and_split_history() {
    let root = temp_root("compaction-ranges-protected");
    let store = AgentTranscriptStore::new(root.clone());
    let group = mez_agent::ContextExecutionGroupId::new("old-group").unwrap();
    let mut user = entry("ranges", 1, TranscriptRole::User);
    user.content = "keep this user instruction exact".to_string();
    store.append(&user).unwrap();
    for (sequence, source) in [
        (2, mez_agent::ContextSourceKind::TranscriptAssistant),
        (3, mez_agent::ContextSourceKind::ActionResult),
    ] {
        let mut row = entry("ranges", sequence, TranscriptRole::System);
        row.content = mez_agent::TranscriptContextEvent::execution_block_with_metadata(
            source,
            format!("block {sequence}"),
            format!("content {sequence}"),
            group.clone(),
            sequence - 1,
            None,
        )
        .unwrap()
        .to_transcript_content();
        store.append(&row).unwrap();
    }
    store
        .save_compaction_epoch("ranges", 0, "older summary")
        .unwrap();
    let previous = store.compaction_epoch("ranges").unwrap().unwrap();
    for (first_sequence, through_sequence) in [(1, 1), (2, 2), (1, 3)] {
        assert!(
            store
                .install_legacy_compaction_ranges_fixture(
                    "ranges",
                    0,
                    "older summary",
                    vec![super::types::AgentCompactionRange {
                        first_sequence,
                        through_sequence,
                        summary: "replacement summary".to_string(),
                    }],
                )
                .is_err()
        );
        assert_eq!(
            store.compaction_epoch("ranges").unwrap(),
            Some(previous.clone())
        );
    }
    store
        .install_legacy_compaction_ranges_fixture(
            "ranges",
            0,
            "older summary",
            vec![super::types::AgentCompactionRange {
                first_sequence: 2,
                through_sequence: 3,
                summary: "replacement summary".to_string(),
            }],
        )
        .unwrap();
    assert_eq!(store.inspect("ranges").unwrap()[0].content, user.content);
    let _ = fs::remove_dir_all(root);
}

/// An editor may replace a still-valid typed execution row after compaction
/// planning. Publication compares the entire frozen row under the conversation
/// lock and leaves the previous epoch authoritative on a mismatch.
#[test]
fn selective_publication_rejects_changed_frozen_source() {
    let root = temp_root("frozen-selective-source");
    let store = AgentTranscriptStore::new(root.clone());
    let mut row = entry("frozen-source", 1, TranscriptRole::System);
    row.content = mez_agent::TranscriptContextEvent::execution_block_with_metadata(
        mez_agent::ContextSourceKind::TranscriptAssistant,
        "assistant",
        "original",
        mez_agent::ContextExecutionGroupId::new("frozen-group").unwrap(),
        1,
        None,
    )
    .unwrap()
    .to_transcript_content();
    store.append(&row).unwrap();
    store
        .save_compaction_epoch("frozen-source", 0, "prior")
        .unwrap();
    let prior = store.compaction_epoch("frozen-source").unwrap();
    let epoch = super::AgentCompactionEpoch {
        summary_records: None,
        version: 2,
        conversation_id: "frozen-source".to_string(),
        through_sequence: 0,
        summary: "prior".to_string(),
        ranges: vec![super::AgentCompactionRange {
            first_sequence: 1,
            through_sequence: 1,
            summary: "model summary".to_string(),
        }],
    };
    let changed = mez_agent::TranscriptContextEvent::execution_block_with_metadata(
        mez_agent::ContextSourceKind::TranscriptAssistant,
        "assistant",
        "changed",
        mez_agent::ContextExecutionGroupId::new("frozen-group").unwrap(),
        1,
        None,
    )
    .unwrap()
    .to_transcript_content();
    store
        .compare_and_swap_entry_content(
            "frozen-source",
            1,
            "%1",
            &store.transcript_entry_revision(&row).unwrap(),
            changed,
        )
        .unwrap();
    assert!(
        store
            .save_compaction_ranges_with_proof(epoch, &[row])
            .is_err()
    );
    assert_eq!(store.compaction_epoch("frozen-source").unwrap(), prior);
    let _ = fs::remove_dir_all(root);
}

/// An accepted append receipt is logical recovery evidence, not a committed
/// execution row eligible for selective epoch publication.
#[test]
fn selective_publication_rejects_receipt_only_source() {
    let root = temp_root("receipt-only-selective-source");
    let store = AgentTranscriptStore::new(root.clone());
    let mut row = entry("receipt-only-source", 1, TranscriptRole::System);
    row.content = mez_agent::TranscriptContextEvent::execution_block_with_metadata(
        mez_agent::ContextSourceKind::TranscriptAssistant,
        "assistant",
        "pending source",
        mez_agent::ContextExecutionGroupId::new("receipt-only-group").unwrap(),
        1,
        None,
    )
    .unwrap()
    .to_transcript_content();
    store
        .accept_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    let epoch = super::AgentCompactionEpoch {
        summary_records: None,
        version: 2,
        conversation_id: row.conversation_id.clone(),
        through_sequence: 0,
        summary: String::new(),
        ranges: vec![super::AgentCompactionRange {
            first_sequence: 1,
            through_sequence: 1,
            summary: "model summary".to_string(),
        }],
    };
    assert!(
        store
            .save_compaction_ranges_with_proof(epoch, &[row])
            .is_err()
    );
    assert!(
        store
            .compaction_epoch("receipt-only-source")
            .unwrap()
            .is_none()
    );
    assert_eq!(store.pending_append_receipts().unwrap().len(), 1);
    let _ = fs::remove_dir_all(root);
}

/// A selected execution row cannot authorize a selective epoch when another
/// committed sequence is missing from the archive.
#[test]
fn selective_publication_rejects_gapped_committed_archive() {
    let root = temp_root("selective-gapped-archive");
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("selective-gap", 1, TranscriptRole::User))
        .unwrap();
    let mut selected = entry("selective-gap", 3, TranscriptRole::System);
    selected.content = mez_agent::TranscriptContextEvent::execution_block_with_metadata(
        mez_agent::ContextSourceKind::TranscriptAssistant,
        "assistant",
        "selected",
        mez_agent::ContextExecutionGroupId::new("selected-group").unwrap(),
        1,
        None,
    )
    .unwrap()
    .to_transcript_content();
    store.append(&selected).unwrap();
    let epoch = super::AgentCompactionEpoch {
        summary_records: None,
        version: 2,
        conversation_id: "selective-gap".to_string(),
        through_sequence: 0,
        summary: String::new(),
        ranges: vec![super::AgentCompactionRange {
            first_sequence: 3,
            through_sequence: 3,
            summary: "model summary".to_string(),
        }],
    };
    assert!(
        store
            .save_compaction_ranges_with_proof(epoch, &[selected])
            .is_err()
    );
    assert!(store.compaction_epoch("selective-gap").unwrap().is_none());
    let _ = fs::remove_dir_all(root);
}

/// A valid proof for later raw source cannot authorize extension of a retired
/// selective mode. Original retained summary records and raw bytes stay intact.
#[test]
fn selective_publication_extends_prior_range_with_new_source_proof() {
    let root = temp_root("successive-selective-source");
    let store = AgentTranscriptStore::new(root.clone());
    let mut rows = Vec::new();
    for sequence in [1, 3] {
        let mut row = entry("successive-source", sequence, TranscriptRole::System);
        row.content = mez_agent::TranscriptContextEvent::execution_block_with_metadata(
            mez_agent::ContextSourceKind::TranscriptAssistant,
            format!("assistant {sequence}"),
            format!("source {sequence}"),
            mez_agent::ContextExecutionGroupId::new(format!("group-{sequence}")).unwrap(),
            1,
            None,
        )
        .unwrap()
        .to_transcript_content();
        if sequence == 3 {
            store
                .append(&entry("successive-source", 2, TranscriptRole::User))
                .unwrap();
        }
        store.append(&row).unwrap();
        rows.push(row);
    }
    let mut epoch = super::AgentCompactionEpoch {
        summary_records: None,
        version: 2,
        conversation_id: "successive-source".to_string(),
        through_sequence: 0,
        summary: String::new(),
        ranges: vec![super::AgentCompactionRange {
            first_sequence: 1,
            through_sequence: 1,
            summary: "first summary".to_string(),
        }],
    };
    epoch.allocate_summary_records().unwrap();
    store
        .install_legacy_compaction_fixture(epoch.clone())
        .unwrap();
    let original = epoch.clone();
    epoch.ranges.push(super::AgentCompactionRange {
        first_sequence: 3,
        through_sequence: 3,
        summary: "second summary".to_string(),
    });
    epoch.summary_records.as_mut().unwrap().ranges.push(
        mez_agent::ContextBlockRecord::allocate(&super::selective_summary_block("second summary"))
            .unwrap(),
    );
    let mut wrong = epoch.clone();
    wrong.summary_records.as_mut().unwrap().ranges[0] =
        mez_agent::ContextBlockRecord::allocate(&super::selective_summary_block("first summary"))
            .unwrap();
    assert!(
        store
            .save_compaction_ranges_with_proof(wrong, &rows[1..])
            .is_err(),
        "a new-range proof cannot replace an unchanged older summary occurrence"
    );
    let error = store
        .save_compaction_ranges_with_proof(epoch.clone(), &rows[1..])
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("selective compaction publication"),
        "{error}"
    );
    assert_eq!(
        store.compaction_epoch("successive-source").unwrap(),
        Some(original)
    );
    let _ = fs::remove_dir_all(root);
}

/// Refusing a retired selective publication leaves the complete previous prefix
/// and exact append-only source unchanged, rather than exposing a partial range.
#[test]
fn compaction_ranges_failed_publication_keeps_previous_epoch() {
    let root = temp_root("compaction-ranges-atomic");
    let store = AgentTranscriptStore::new(root.clone());
    let group = mez_agent::ContextExecutionGroupId::new("atomic-group").unwrap();
    let mut row = entry("ranges-atomic", 1, TranscriptRole::System);
    row.content = mez_agent::TranscriptContextEvent::execution_block_with_metadata(
        mez_agent::ContextSourceKind::TranscriptAssistant,
        "assistant",
        "exact original",
        group,
        1,
        None,
    )
    .unwrap()
    .to_transcript_content();
    store.append(&row).unwrap();
    store
        .save_compaction_epoch("ranges-atomic", 0, "previous")
        .unwrap();
    let previous = store.compaction_epoch("ranges-atomic").unwrap().unwrap();
    let error = store
        .save_compaction_ranges_with_proof(
            super::AgentCompactionEpoch {
                version: 2,
                conversation_id: "ranges-atomic".into(),
                through_sequence: 0,
                summary: "previous".into(),
                summary_records: None,
                ranges: vec![super::types::AgentCompactionRange {
                    first_sequence: 1,
                    through_sequence: 1,
                    summary: "replacement".to_string(),
                }],
            },
            std::slice::from_ref(&row),
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("selective compaction publication"),
        "{error}"
    );
    assert_eq!(
        store.compaction_epoch("ranges-atomic").unwrap(),
        Some(previous)
    );
    assert_eq!(store.inspect("ranges-atomic").unwrap(), vec![row]);
    let _ = fs::remove_dir_all(root);
}

/// A failed first publication before sidecar rename must leave the original
/// transcript replayable after reopening, with no required epoch marker.
#[test]
fn compaction_epoch_first_publication_before_rename_is_recoverable() {
    let root = temp_root("compaction-epoch-first-rename");
    let store = AgentTranscriptStore::new(root.clone());
    let rows = (1..=3)
        .map(|sequence| entry("first-epoch", sequence, TranscriptRole::User))
        .collect::<Vec<_>>();
    for row in &rows {
        store.append(row).unwrap();
    }
    store.fail_next_compaction_epoch_before_rename();
    assert!(
        store
            .save_compaction_epoch("first-epoch", 1, "summary")
            .is_err()
    );
    let reopened = AgentTranscriptStore::new(root.clone());
    assert_eq!(reopened.compaction_epoch("first-epoch").unwrap(), None);
    assert_eq!(reopened.inspect("first-epoch").unwrap(), rows);
    reopened
        .save_compaction_epoch("first-epoch", 1, "summary")
        .unwrap();
    assert_eq!(
        reopened
            .compaction_epoch("first-epoch")
            .unwrap()
            .unwrap()
            .through_sequence,
        1
    );
    let _ = fs::remove_dir_all(root);
}

/// A crash after the durable first sidecar rename but before metadata marking
/// still exposes the complete epoch and exact append-only source on restart.
#[test]
fn compaction_epoch_first_publication_before_marker_is_readable() {
    let root = temp_root("compaction-epoch-first-marker");
    let store = AgentTranscriptStore::new(root.clone());
    let rows = (1..=3)
        .map(|sequence| entry("first-marker", sequence, TranscriptRole::User))
        .collect::<Vec<_>>();
    for row in &rows {
        store.append(row).unwrap();
    }
    store.fail_next_compaction_epoch_before_marker();
    assert!(
        store
            .save_compaction_epoch("first-marker", 1, "summary")
            .is_err()
    );
    let reopened = AgentTranscriptStore::new(root.clone());
    assert_eq!(
        reopened
            .compaction_epoch("first-marker")
            .unwrap()
            .unwrap()
            .summary,
        "summary"
    );
    assert_eq!(reopened.inspect("first-marker").unwrap(), rows);
    reopened
        .save_compaction_epoch("first-marker", 1, "summary")
        .unwrap();
    fs::remove_file(root.join("first-marker/compaction-epoch.json")).unwrap();
    assert!(reopened.compaction_epoch("first-marker").is_err());
    let _ = fs::remove_dir_all(root);
}

/// A failed epoch replacement must leave the previous summary and boundary
/// together, while the append-only archive and later exact suffix remain intact.
#[test]
fn compaction_epoch_replacement_is_atomic_and_suffix_is_exact() {
    let root = temp_root("compaction-epoch-atomic");
    let store = AgentTranscriptStore::new(root.clone());
    for sequence in 1..=4 {
        store
            .append(&entry("epoch", sequence, TranscriptRole::User))
            .unwrap();
    }
    store
        .save_compaction_epoch("epoch", 1, "first summary")
        .unwrap();
    let previous = store.compaction_epoch("epoch").unwrap().unwrap();
    store.fail_next_compaction_epoch_write();
    assert!(
        store
            .save_compaction_epoch("epoch", 2, "failed summary")
            .is_err()
    );
    assert_eq!(store.compaction_epoch("epoch").unwrap(), Some(previous));
    assert!(!root.join("epoch/.compaction-epoch.json.tmp").exists());
    store
        .save_compaction_epoch("epoch", 2, "second summary")
        .unwrap();
    store
        .append(&entry("epoch", 5, TranscriptRole::Assistant))
        .unwrap();
    assert_eq!(
        store
            .inspect_after_sequence("epoch", 2)
            .unwrap()
            .iter()
            .map(|row| row.sequence)
            .collect::<Vec<_>>(),
        [3, 4, 5]
    );
    assert_eq!(store.inspect("epoch").unwrap().len(), 5);
    assert_eq!(
        store.compaction_epoch("epoch").unwrap().unwrap().summary,
        "second summary"
    );
    fs::write(root.join("epoch/compaction-epoch.json"), b"invalid json").unwrap();
    assert!(store.compaction_epoch("epoch").is_err());
    let _ = fs::remove_dir_all(root);
}

/// A missing committed sidecar or syntactically valid boundary beyond the
/// transcript must fail visibly rather than replay a shortened raw suffix.
#[test]
fn compaction_epoch_missing_or_corrupt_boundary_fails_closed() {
    let root = temp_root("compaction-epoch-corrupt");
    let store = AgentTranscriptStore::new(root.clone());
    for sequence in 1..=3 {
        store
            .append(&entry("epoch", sequence, TranscriptRole::User))
            .unwrap();
    }
    store.save_compaction_epoch("epoch", 1, "summary").unwrap();
    let path = root.join("epoch/compaction-epoch.json");
    let previous = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    assert!(
        store
            .compaction_epoch("epoch")
            .unwrap_err()
            .message()
            .contains("missing")
    );
    fs::write(
        &path,
        r#"{"version":1,"conversation_id":"epoch","through_sequence":99,"summary":"summary"}"#,
    )
    .unwrap();
    assert!(
        store
            .compaction_epoch("epoch")
            .unwrap_err()
            .message()
            .contains("boundary")
    );
    fs::write(&path, previous).unwrap();
    assert_eq!(
        store
            .compaction_epoch("epoch")
            .unwrap()
            .unwrap()
            .through_sequence,
        1
    );
    let _ = fs::remove_dir_all(root);
}

/// A zero-boundary summary creates an empty archive before publication, and
/// losing that archive after a later append cannot silently erase exact rows.
#[test]
fn compaction_epoch_zero_boundary_precedes_first_transcript_write() {
    let root = temp_root("compaction-epoch-zero-boundary");
    let store = AgentTranscriptStore::new(root.clone());
    store.save_compaction_epoch("epoch", 0, "summary").unwrap();
    assert!(store.transcript_path("epoch").unwrap().exists());
    assert_eq!(
        store
            .compaction_epoch("epoch")
            .unwrap()
            .unwrap()
            .through_sequence,
        0
    );
    assert!(store.inspect_after_sequence("epoch", 0).unwrap().is_empty());
    store
        .append(&entry("epoch", 1, TranscriptRole::User))
        .unwrap();
    assert_eq!(store.inspect_after_sequence("epoch", 0).unwrap().len(), 1);
    fs::remove_file(store.transcript_path("epoch").unwrap()).unwrap();
    assert!(store.compaction_epoch("epoch").is_err());
    assert!(store.inspect_after_sequence("epoch", 0).is_err());
    let _ = fs::remove_dir_all(root);
}

/// An accepted publication must be readable under the encoded sidecar size
/// limit, including JSON escapes and framing bytes.
#[test]
fn compaction_epoch_rejects_oversized_encoded_summary_before_publication() {
    let root = temp_root("compaction-epoch-size");
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("epoch", 1, TranscriptRole::User))
        .unwrap();
    let escaped = "\\".repeat(600_000);
    assert!(store.save_compaction_epoch("epoch", 1, &escaped).is_err());
    assert_eq!(store.compaction_epoch("epoch").unwrap(), None);
    store
        .save_compaction_epoch("epoch", 1, "short summary")
        .unwrap();
    assert_eq!(
        store.compaction_epoch("epoch").unwrap().unwrap().summary,
        "short summary"
    );
    let _ = fs::remove_dir_all(root);
}

/// A later unwritable sidecar must not prevent restoration of an earlier name
/// Concurrent checkpoint contenders cannot erase the winning immutable identity
/// or catalog when their conflicting candidate fails. Ordered retained locks
/// serialize the capture/commit/rollback interval rather than just each write.
#[test]
fn primary_agent_identity_concurrent_checkpoint_preserves_winner() {
    let root = temp_root("primary-identity-concurrent");
    let store = AgentTranscriptStore::new(root.clone());
    let barrier = Arc::new(Barrier::new(2));
    let workers = ["first-name", "second-name"].map(|name| {
        let store = store.clone();
        let barrier = barrier.clone();
        thread::spawn(move || {
            let mut record = agent_session_metadata("$names", "shared-root");
            record.primary_display_name = Some(name.into());
            record.allowed_actions = Some(mez_agent::AllowedActionSet::say_only());
            barrier.wait();
            (
                name,
                store.save_agent_session_metadata_checkpoint("$names", &[record]),
            )
        })
    });
    let outcomes = workers.map(|worker| worker.join().unwrap());
    assert_eq!(
        outcomes.iter().filter(|(_, result)| result.is_ok()).count(),
        1
    );
    let winner = outcomes
        .iter()
        .find(|(_, result)| result.is_ok())
        .unwrap()
        .0;
    assert_eq!(
        store
            .conversation_primary_display_name("shared-root")
            .unwrap()
            .as_deref(),
        Some(winner)
    );
    assert_eq!(
        store.conversation_allowed_actions("shared-root").unwrap(),
        Some(mez_agent::AllowedActionSet::say_only())
    );
    fs::remove_dir_all(root).unwrap();
}

/// A later unwritable sidecar must not prevent restoration of an earlier name
/// and catalog. The failing record already owns an equal catalog, so failure
/// occurs in the name phase rather than before name publication begins.
#[test]
fn primary_agent_identity_checkpoint_restores_earlier_sidecars_on_failure() {
    let root = temp_root("primary-identity-multiple-failure");
    let store = AgentTranscriptStore::new(root.clone());
    let actions = mez_agent::AllowedActionSet::say_only();
    store
        .save_conversation_allowed_actions("second", Some(actions.clone()))
        .unwrap();
    fs::create_dir(root.join("second/.metadata.json.tmp")).unwrap();
    let mut first = agent_session_metadata("$names", "first");
    first.primary_display_name = Some("first-name".into());
    first.allowed_actions = Some(actions.clone());
    let mut second = agent_session_metadata("$names", "second");
    second.primary_display_name = Some("second-name".into());
    second.allowed_actions = Some(actions.clone());
    assert!(
        store
            .save_agent_session_metadata_checkpoint("$names", &[first, second])
            .is_err()
    );
    assert!(
        store
            .conversation_primary_display_name("first")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .conversation_allowed_actions("first")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.conversation_allowed_actions("second").unwrap(),
        Some(actions)
    );
    fs::remove_dir_all(root).unwrap();
}

/// Failed compound metadata publication must restore newly captured identities,
/// while later successful publication remains first-write/equality-only.
#[test]
fn primary_agent_identity_checkpoint_rolls_back_and_preserves_capture() {
    let root = temp_root("primary-identity-checkpoint");
    let store = AgentTranscriptStore::new(root.clone());
    let mut record = agent_session_metadata("$names", "named-root");
    record.primary_display_name = Some("reserved-name".to_string());
    store.fail_next_agent_session_metadata_write();
    assert!(
        store
            .save_agent_session_metadata_checkpoint("$names", &[record.clone()])
            .is_err()
    );
    assert!(
        store
            .conversation_primary_display_name("named-root")
            .unwrap()
            .is_none()
    );
    store
        .save_agent_session_metadata_checkpoint("$names", &[record.clone()])
        .unwrap();
    assert_eq!(
        store
            .conversation_primary_display_name("named-root")
            .unwrap()
            .as_deref(),
        Some("reserved-name")
    );
    assert!(
        store
            .save_conversation_primary_display_name("named-root", "replacement")
            .is_err()
    );
    assert_eq!(
        decode_agent_session_metadata(&encode_agent_session_metadata(&record).unwrap()).unwrap(),
        record
    );
    fs::remove_dir_all(root).unwrap();
}

/// Builds minimal valid active-session metadata for persistence and migration tests.
pub(super) fn agent_session_metadata(
    mezzanine_session_id: &str,
    conversation_id: &str,
) -> AgentSessionMetadata {
    AgentSessionMetadata {
        mezzanine_session_id: mezzanine_session_id.to_string(),
        pane_id: "%1".to_string(),
        conversation_id: conversation_id.to_string(),
        budget_reference: None,
        native_message_incarnation: None,
        persistent_subagent_owned: false,
        primary_display_name: None,
        steering_recovery: Vec::new(),
        prompt_cache_lineage_id: format!("lineage-{conversation_id}"),
        visibility: "visible".to_string(),
        running_turn_id: None,
        running_turn_kind: None,
        transcript_entries: 0,
        log_level: "normal".to_string(),
        pane_model_profile: None,
        pane_model_profile_selection: None,
        planning_enabled: false,
        response_style: None,
        directive: None,
        routing_enabled: None,
        root_routing_policy: None,
        approval_policy: None,
        pane_permission_preset_override: None,
        pane_approval_policy_override: None,
        working_directory: None,
        project_root: None,
        token_usage: Default::default(),
        token_usage_by_model: BTreeMap::new(),
        project_token_usage: Vec::new(),
        context_usage: None,
        context_usage_snapshot: None,
        latest_request_usage: None,
        allowed_actions: None,
    }
}

/// Builds one presentation fixture with multiline display and copy payloads.
pub(super) fn presentation(conversation_id: &str, sequence: u64) -> AgentPresentationEntry {
    AgentPresentationEntry {
        conversation_id: conversation_id.to_string(),
        sequence,
        created_at_unix_seconds: 20 + sequence,
        presentation: None,
        pane_id: "%1".to_string(),
        turn_id: Some(format!("turn-{sequence}")),
        terminal_width: 80,
        style_names: vec!["assistant".to_string(), "status".to_string()],
        display_lines: vec!["mez> hello".to_string(), "agent: done".to_string()],
        copy_lines: vec!["mez> raw hello".to_string(), "agent: raw done".to_string()],
        ansi_text: Some("\r\n\u{1b}[1m▐ mez> hello\u{1b}[0m\r\n".to_string()),
        source_text: None,
        source_content_type: None,
    }
}

/// Builds one modest presentation entry for a test-owned compaction threshold.
fn compacting_presentation(conversation_id: &str, sequence: u64) -> AgentPresentationEntry {
    let mut entry = presentation(conversation_id, sequence);
    entry.display_lines = vec![format!("mez> {}", "x".repeat(2 * 1024))];
    entry.style_names = vec!["assistant".to_string()];
    entry.copy_lines = entry.display_lines.clone();
    entry.ansi_text = None;
    entry
}

/// Verifies production stores retain the documented 256 KiB cleartext tail.
#[test]
fn transcript_store_uses_production_presentation_compaction_threshold() {
    assert_eq!(PRESENTATION_CLEAR_TAIL_COMPACT_BYTES, 256 * 1024);
}

/// Verifies that the store can append, list, inspect, and delete one
/// conversation using the durable TSV representation.
#[test]
fn transcript_store_appends_lists_inspects_and_deletes_conversations() {
    let root = temp_root("basic");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("conv1", 1, TranscriptRole::User))
        .unwrap();
    store
        .append(&entry("conv1", 2, TranscriptRole::Assistant))
        .unwrap();

    let entries = store.inspect("conv1").unwrap();
    let summaries = store.list().unwrap();

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].role, TranscriptRole::Assistant);
    assert!(root.join("conv1").join("history.tsv").exists());
    assert!(!root.join("conv1.tsv").exists());
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].entries, 2);
    assert_eq!(summaries[0].last_turn_id, "turn-2");
    assert!(store.delete("conv1").unwrap());
    assert!(store.inspect("conv1").is_err());

    let _ = fs::remove_dir_all(root);
}

/// Verifies conversation-kind metadata round trips, legacy sessions default to
/// root, malformed sidecars fail closed, and deletion removes the sidecar.
///
/// Resume discovery depends on this classification, so corrupt metadata must
/// never silently expose a delegated child as an ordinary root conversation.
#[test]
fn transcript_store_persists_validates_and_deletes_conversation_kind() {
    let root = temp_root("conversation-kind");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("legacy-root", 1, TranscriptRole::User))
        .unwrap();
    store
        .append(&entry("durable-child", 1, TranscriptRole::User))
        .unwrap();

    assert_eq!(
        store.conversation_kind("legacy-root").unwrap(),
        mez_agent::AgentConversationKind::Root
    );
    store
        .save_subagent_conversation_contract(
            "durable-child",
            mez_agent::SubagentSessionLineage {
                parent_agent_id: "agent-%1".to_string(),
                root_agent_id: "agent-%1".to_string(),
                depth: 1,
                display_name: "durable child".to_string(),
                terminal: false,
            },
            mez_agent::AllowedActionSet::say_only(),
        )
        .unwrap();
    assert_eq!(
        store.conversation_kind("durable-child").unwrap(),
        mez_agent::AgentConversationKind::Subagent
    );
    assert_eq!(
        store
            .saved_sessions()
            .unwrap()
            .into_iter()
            .find(|session| session.summary.conversation_id == "durable-child")
            .unwrap()
            .conversation_kind,
        mez_agent::AgentConversationKind::Subagent
    );

    fs::write(
        root.join("durable-child").join("metadata.json"),
        b"{\"version\":1,\"conversation_kind\":\"unknown\"}\n",
    )
    .unwrap();
    let error = store.conversation_kind("durable-child").unwrap_err();
    assert_eq!(
        error.kind(),
        crate::error::TranscriptStoreErrorKind::InvalidArgs
    );
    assert!(
        error
            .message()
            .contains("invalid conversation metadata kind")
    );

    assert!(store.delete("durable-child").unwrap());
    assert!(!root.join("durable-child").join("metadata.json").exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies conversation-owned action catalogs and spawned-session lineage are
/// immutable after their initial capture.
///
/// Later active-pane checkpoints must be able to repeat the original values,
/// but cannot clear or replace the durable provider contract or structural
/// delegation identity.
#[test]
fn transcript_store_rejects_action_catalog_and_lineage_overwrites() {
    let root = temp_root("immutable-catalog-and-lineage");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("child", 1, TranscriptRole::User))
        .unwrap();
    let catalog = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::ShellCommand,
    ]);
    let lineage = mez_agent::SubagentSessionLineage {
        parent_agent_id: "agent-%1".to_string(),
        root_agent_id: "agent-%1".to_string(),
        depth: 1,
        display_name: "child".to_string(),
        terminal: false,
    };
    store
        .save_subagent_conversation_contract("child", lineage.clone(), catalog.clone())
        .unwrap();
    store
        .save_subagent_conversation_contract("child", lineage.clone(), catalog.clone())
        .unwrap();
    assert!(
        store
            .save_subagent_conversation_contract(
                "child",
                mez_agent::SubagentSessionLineage {
                    terminal: true,
                    ..lineage.clone()
                },
                catalog.clone(),
            )
            .is_err()
    );
    assert!(
        store
            .save_subagent_conversation_contract(
                "child",
                lineage.clone(),
                mez_agent::AllowedActionSet::from_actions([mez_agent::AllowedAction::Say]),
            )
            .is_err()
    );
    assert_eq!(
        store.conversation_allowed_actions("child").unwrap(),
        Some(catalog)
    );
    assert_eq!(
        store.conversation_subagent_lineage("child").unwrap(),
        Some(lineage)
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies a catalog-upsert failure restores the exact prior metadata sidecar
/// and leaves the discovery row root-classified, so failed child creation has
/// no durable subagent contract to survive later spawn cleanup.
#[test]
fn transcript_store_rolls_back_subagent_contract_when_catalog_upsert_fails() {
    let root = temp_root("subagent-contract-catalog-rollback");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("child", 1, TranscriptRole::User))
        .unwrap();
    let metadata_path = root.join("child").join("metadata.json");
    let original = b"{\"version\":1,\"conversation_kind\":\"root\"}\n";
    fs::write(&metadata_path, original).unwrap();
    store.fail_next_subagent_contract_catalog_upsert();

    let error = store
        .save_subagent_conversation_contract(
            "child",
            mez_agent::SubagentSessionLineage {
                parent_agent_id: "agent-%1".to_string(),
                root_agent_id: "agent-%1".to_string(),
                depth: 1,
                display_name: "child".to_string(),
                terminal: false,
            },
            mez_agent::AllowedActionSet::say_only(),
        )
        .unwrap_err();

    assert!(
        error
            .message()
            .contains("injected subagent contract catalog upsert failure")
    );
    assert_eq!(fs::read(&metadata_path).unwrap(), original);
    assert_eq!(
        store.conversation_kind("child").unwrap(),
        mez_agent::AgentConversationKind::Root
    );
    assert_eq!(
        store
            .catalog_saved_session("child")
            .unwrap()
            .unwrap()
            .conversation_kind,
        mez_agent::AgentConversationKind::Root
    );

    store
        .append(&entry("new-child", 1, TranscriptRole::User))
        .unwrap();
    let new_metadata_path = root.join("new-child").join("metadata.json");
    // Preserve the original absent-metadata rollback case using a genuine
    // pre-projection fixture, rather than the current append producer's marker.
    fs::remove_file(&new_metadata_path).unwrap();
    fs::remove_file(root.join("new-child").join("row-origins.sqlite3")).unwrap();
    assert!(!new_metadata_path.exists());
    store.fail_next_subagent_contract_catalog_upsert();
    assert!(
        store
            .save_subagent_conversation_contract(
                "new-child",
                mez_agent::SubagentSessionLineage {
                    parent_agent_id: "agent-%1".to_string(),
                    root_agent_id: "agent-%1".to_string(),
                    depth: 1,
                    display_name: "new child".to_string(),
                    terminal: false,
                },
                mez_agent::AllowedActionSet::say_only(),
            )
            .is_err()
    );
    assert!(!new_metadata_path.exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies terminal child lineage rejects a persisted spawn surface before
/// storage readers can restore an internally contradictory delegation contract.
#[test]
fn transcript_store_rejects_terminal_subagent_lineage_with_spawn_catalog() {
    let root = temp_root("terminal-lineage-spawn-catalog");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("terminal-child", 1, TranscriptRole::User))
        .unwrap();
    fs::write(
        root.join("terminal-child").join("metadata.json"),
        r#"{"version":2,"conversation_kind":"subagent","allowed_actions":{"actions":["Say","SpawnAgent"],"spawn_agent_sizing":{"sizes":[]}},"subagent_lineage":{"parent_agent_id":"agent-%1","root_agent_id":"agent-%1","depth":1,"display_name":"terminal child","terminal":true}}"#,
    )
    .unwrap();

    let error = store
        .conversation_allowed_actions("terminal-child")
        .unwrap_err();
    assert_eq!(
        error.kind(),
        crate::error::TranscriptStoreErrorKind::InvalidArgs
    );
    assert!(
        error
            .message()
            .contains("terminal subagent conversation metadata cannot contain spawn_agent"),
        "{error}"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies the child-contract writer rejects terminal spawn authority before
/// it can create a metadata sidecar or reclassify the existing catalog row.
///
/// A caller that constructs contradictory terminal lineage must leave the
/// durable conversation exactly as it was, rather than relying on a later
/// metadata reader to detect an already-persisted invalid contract.
#[test]
fn transcript_store_rejects_terminal_spawn_contract_without_durable_mutation() {
    let root = temp_root("terminal-contract-pre-mutation");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("terminal-child", 1, TranscriptRole::User))
        .unwrap();
    let metadata_path = root.join("terminal-child").join("metadata.json");
    // Model a genuinely old raw archive with neither placement state nor its
    // marker. Invalid contract admission must not import state as a side effect.
    fs::remove_file(&metadata_path).unwrap();
    fs::remove_file(root.join("terminal-child").join("row-origins.sqlite3")).unwrap();
    assert!(!metadata_path.exists());

    let error = store
        .save_subagent_conversation_contract(
            "terminal-child",
            mez_agent::SubagentSessionLineage {
                parent_agent_id: "agent-%1".to_string(),
                root_agent_id: "agent-%1".to_string(),
                depth: 1,
                display_name: "terminal child".to_string(),
                terminal: true,
            },
            mez_agent::AllowedActionSet::from_actions([
                mez_agent::AllowedAction::Say,
                mez_agent::AllowedAction::SpawnAgent,
            ])
            .with_spawn_agent_sizing(mez_agent::SpawnAgentSizing { sizes: Vec::new() }),
        )
        .unwrap_err();

    assert_eq!(
        error.kind(),
        crate::error::TranscriptStoreErrorKind::InvalidArgs
    );
    assert!(
        error
            .message()
            .contains("terminal subagent conversation metadata cannot contain spawn_agent"),
        "{error}"
    );
    assert!(!metadata_path.exists());
    assert_eq!(
        store
            .catalog_saved_session("terminal-child")
            .unwrap()
            .unwrap()
            .conversation_kind,
        mez_agent::AgentConversationKind::Root
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies invalid first action-catalog captures leave durable metadata
/// untouched so a later valid provider contract can be captured.
#[test]
fn transcript_store_rejects_invalid_first_action_catalog_without_metadata_mutation() {
    let root = temp_root("invalid-first-action-catalog");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("catalog", 1, TranscriptRole::User))
        .unwrap();

    let invalid_catalogs = [
        mez_agent::AllowedActionSet::from_actions([]),
        mez_agent::AllowedActionSet::capability_decision(),
        mez_agent::AllowedActionSet::say_only()
            .with_config_change_setting_path_description("orphaned setting paths"),
        mez_agent::AllowedActionSet::say_only().with_spawn_agent_sizing(
            mez_agent::SpawnAgentSizing {
                sizes: vec![mez_agent::SpawnAgentSizeOption {
                    size: "invalid".to_string(),
                    profile_name: "profile".to_string(),
                    execution_profile: None,
                    allowed_reasoning_efforts: Vec::new(),
                }],
            },
        ),
    ];
    for catalog in invalid_catalogs {
        assert!(
            store
                .save_conversation_allowed_actions("catalog", Some(catalog))
                .is_err()
        );
        assert_eq!(store.conversation_allowed_actions("catalog").unwrap(), None);
    }

    let valid_catalog = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::ShellCommand,
    ]);
    store
        .save_conversation_allowed_actions("catalog", Some(valid_catalog.clone()))
        .unwrap();
    assert_eq!(
        store.conversation_allowed_actions("catalog").unwrap(),
        Some(valid_catalog)
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies malformed persisted root catalogs fail closed at the shared
/// metadata read boundary used by exact lookup, restart, and direct resume.
///
/// Root conversations may legitimately predate catalog persistence, but a
/// present catalog must satisfy the same durable contract as a child catalog.
#[test]
fn transcript_store_rejects_malformed_persisted_root_action_catalogs() {
    let root = temp_root("invalid-persisted-root-action-catalog");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    for (conversation_id, catalog) in [
        ("empty", r#"{"actions":[]}"#),
        (
            "controller-only",
            r#"{"actions":["Say","RequestCapability"]}"#,
        ),
        (
            "orphaned-metadata",
            r#"{"actions":["Say"],"config_change_setting_path_description":"orphaned"}"#,
        ),
    ] {
        store
            .append(&entry(conversation_id, 1, TranscriptRole::User))
            .unwrap();
        fs::write(
            root.join(conversation_id).join("metadata.json"),
            format!(r#"{{"version":2,"conversation_kind":"root","allowed_actions":{catalog}}}"#),
        )
        .unwrap();
        let error = store
            .conversation_allowed_actions(conversation_id)
            .unwrap_err();
        assert_eq!(
            error.kind(),
            crate::error::TranscriptStoreErrorKind::InvalidArgs
        );
        assert!(error.message().contains("persisted"), "{error}");
    }
    let _ = fs::remove_dir_all(root);
}

/// Verifies a user objective shares the versioned metadata sidecar with the
/// conversation kind, lazily migrates v1 metadata, and is removed with its
/// conversation rather than inheriting into a fork.
#[test]
fn transcript_store_persists_user_objective_without_overwriting_kind() {
    let root = temp_root("user-objective-metadata");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("source", 1, TranscriptRole::User))
        .unwrap();
    store
        .save_subagent_conversation_contract(
            "source",
            mez_agent::SubagentSessionLineage {
                parent_agent_id: "agent-%1".to_string(),
                root_agent_id: "agent-%1".to_string(),
                depth: 1,
                display_name: "source child".to_string(),
                terminal: false,
            },
            mez_agent::AllowedActionSet::say_only(),
        )
        .unwrap();
    assert!(
        store
            .save_user_objective("source", Some("  Ship\tthe\nobjective contract  "))
            .unwrap()
    );
    assert_eq!(
        store.user_objective("source").unwrap().as_deref(),
        Some("Ship the objective contract")
    );
    assert_eq!(
        store.conversation_kind("source").unwrap(),
        mez_agent::AgentConversationKind::Subagent
    );
    store.fork("source", "fork", 2).unwrap();
    assert_eq!(store.user_objective("fork").unwrap(), None);

    fs::write(
        root.join("source").join("metadata.json"),
        b"{\"version\":1,\"conversation_kind\":\"root\"}\n",
    )
    .unwrap();
    assert_eq!(store.user_objective("source").unwrap(), None);
    assert!(
        store
            .save_user_objective("source", Some("Migrated objective"))
            .unwrap()
    );
    let metadata = fs::read_to_string(root.join("source").join("metadata.json")).unwrap();
    assert!(metadata.contains("\"version\":6"));
    assert!(metadata.contains("\"conversation_kind\":\"root\""));
    assert!(store.delete("source").unwrap());
    assert!(!root.join("source").join("metadata.json").exists());
    let _ = fs::remove_dir_all(root);
}

/// Persistent child metadata round-trips its immutable owner, objective, and
/// narrowed scope while v1/v2 records retain task-lifetime defaults.
#[test]
fn transcript_store_round_trips_persistent_contract_and_legacy_task_defaults() {
    let root = temp_root("persistent-contract-round-trip");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("persistent-child", 1, TranscriptRole::User))
        .unwrap();
    let lineage = mez_agent::SubagentSessionLineage {
        parent_agent_id: "agent-%1".to_string(),
        root_agent_id: "agent-%1".to_string(),
        depth: 1,
        display_name: "persistent child".to_string(),
        terminal: false,
    };
    let scope = mez_agent::SubagentScopeDeclaration {
        cooperation_mode: mez_agent::CooperationMode::OwnedWrite,
        approval_provenance: mez_agent::SubagentApprovalProvenance::Requested,
        current_directory: "/repo".to_string(),
        read_scopes: vec!["/repo".to_string()],
        write_scopes: vec!["/repo/src".to_string()],
        permission_preset: Some(mez_agent::PermissionPreset::Auto),
    };
    store
        .save_persistent_subagent_conversation_contract(
            "persistent-child",
            lineage.clone(),
            mez_agent::AllowedActionSet::say_only(),
            "parent-conversation",
            "  Triage\tMMP work  ",
            scope.clone(),
        )
        .unwrap();

    assert_eq!(
        store.subagent_lifetime("persistent-child").unwrap(),
        mez_agent::SubagentLifetime::Persistent
    );
    assert_eq!(
        store
            .persistent_subagent_parent_conversation("persistent-child")
            .unwrap()
            .as_deref(),
        Some("parent-conversation")
    );
    assert_eq!(
        store
            .parent_objective("persistent-child")
            .unwrap()
            .as_deref(),
        Some("Triage MMP work")
    );
    assert_eq!(
        store.persistent_subagent_scope("persistent-child").unwrap(),
        Some(scope)
    );
    assert_eq!(
        store
            .conversation_subagent_lineage("persistent-child")
            .unwrap(),
        Some(lineage)
    );

    for (conversation_id, version) in [("legacy-v1", 1), ("legacy-v2", 2)] {
        store
            .append(&entry(conversation_id, 1, TranscriptRole::User))
            .unwrap();
        fs::write(
            root.join(conversation_id).join("metadata.json"),
            format!(r#"{{"version":{version},"conversation_kind":"root"}}"#),
        )
        .unwrap();
        assert_eq!(
            store.subagent_lifetime(conversation_id).unwrap(),
            mez_agent::SubagentLifetime::Task
        );
        assert_eq!(store.parent_objective(conversation_id).unwrap(), None);
        assert_eq!(
            store.persistent_subagent_scope(conversation_id).unwrap(),
            None
        );
    }
    let _ = fs::remove_dir_all(root);
}

/// Verifies an objective set and clear remain successful after their atomic
/// metadata commits when the rebuildable discovery catalog cannot refresh.
#[test]
fn transcript_store_user_objective_commit_survives_catalog_refresh_failure() {
    let root = temp_root("user-objective-catalog-refresh-failure");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("source", 1, TranscriptRole::User))
        .unwrap();
    let catalog_path = store.catalog_path();
    fs::remove_file(&catalog_path).unwrap();
    fs::create_dir(&catalog_path).unwrap();

    assert!(
        store
            .save_user_objective("source", Some("Committed despite catalog failure"))
            .unwrap()
    );
    assert_eq!(
        store.user_objective("source").unwrap().as_deref(),
        Some("Committed despite catalog failure")
    );
    assert!(store.save_user_objective("source", None).unwrap());
    assert_eq!(store.user_objective("source").unwrap(), None);
    let _ = fs::remove_dir_all(root);
}

/// Verifies oversized presentation tails are moved into concatenated zstd
/// frames while later cleartext appends remain replayable after them.
#[test]
fn transcript_store_compacts_presentation_tail_into_zstd_history() {
    let root = temp_root("presentation-zstd");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1024)
        .unwrap();
    let first = compacting_presentation("conv1", 1);
    let second = compacting_presentation("conv1", 2);
    let third = presentation("conv1", 3);

    store.append_presentation(&first).unwrap();
    store.append_presentation(&second).unwrap();
    store.append_presentation(&third).unwrap();

    let inspected = store.inspect_presentation("conv1").unwrap();
    let next = store.next_presentation_sequence("conv1").unwrap();
    let compressed_path = store.presentation_compressed_path("conv1").unwrap();
    let cleartext_path = store.presentation_path("conv1").unwrap();

    assert!(compressed_path.exists());
    assert!(cleartext_path.exists());
    assert_eq!(
        inspected,
        vec![
            first.normalized_for_agent_log_wrap(),
            second.normalized_for_agent_log_wrap(),
            third.normalized_for_agent_log_wrap()
        ]
    );
    assert_eq!(next, 4);
    let _ = fs::remove_dir_all(root);
}

/// Commits one earlier tail and leaves a later cleartext tail pending publication.
///
/// Reproduces `compact_presentation_tail_if_needed` up to the boundary of the
/// next publication: entries 1-2 are already committed as one valid zstd frame
/// with the cleartext tail truncated, and entries 3-4 are appended to the
/// cleartext tail that a subsequent compaction would move into a new frame.
/// Returns the store root, both presentation paths, the exact pending tail bytes
/// and the entries every recovery must preserve.
fn pending_presentation_frame_fixture(
    label: &str,
) -> (
    PathBuf,
    AgentTranscriptStore,
    PathBuf,
    PathBuf,
    Vec<u8>,
    Vec<AgentPresentationEntry>,
) {
    let root = temp_root(label);
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(64 * 1024 * 1024)
        .unwrap();
    let first = compacting_presentation("conv1", 1);
    let second = compacting_presentation("conv1", 2);
    store.append_presentation(&first).unwrap();
    store.append_presentation(&second).unwrap();
    let cleartext = store.presentation_path("conv1").unwrap();
    let compressed = store.presentation_compressed_path("conv1").unwrap();
    // Commit entries 1-2 exactly as one completed compaction would.
    let committed_tail = fs::read(&cleartext).unwrap();
    let frame = zstd::stream::encode_all(&committed_tail[..], 0).unwrap();
    fs::write(&compressed, &frame).unwrap();
    fs::write(&cleartext, b"").unwrap();
    // A later tail is still cleartext when the next publication starts.
    let third = compacting_presentation("conv1", 3);
    let fourth = compacting_presentation("conv1", 4);
    store.append_presentation(&third).unwrap();
    store.append_presentation(&fourth).unwrap();
    let pending_tail = fs::read(&cleartext).unwrap();
    assert!(!pending_tail.is_empty());
    (
        root,
        store,
        compressed,
        cleartext,
        pending_tail,
        vec![first, second, third, fourth],
    )
}

/// An interrupted frame append must not make committed history unreadable.
///
/// Compaction appends and syncs the frame before truncating the cleartext tail,
/// so a crash inside that append leaves a partially written frame next to the
/// intact committed tail. The intact tail is then the authoritative source of
/// exactly those occurrences: earlier committed frames and the tail must remain
/// readable, and the uncommitted partial frame must not destroy them.
#[test]
fn transcript_store_recovers_interrupted_presentation_frame_append() {
    let (root, store, compressed, cleartext, pending_tail, entries) =
        pending_presentation_frame_fixture("presentation-zstd-torn-frame");
    let frame = zstd::stream::encode_all(&pending_tail[..], 0).unwrap();
    let frame_offset = fs::metadata(&compressed).unwrap().len();
    write_pending_presentation_compaction_witness(
        &cleartext,
        frame_offset,
        frame.len() as u64,
        &pending_tail,
    );
    let mut torn = fs::read(&compressed).unwrap();
    torn.extend_from_slice(&frame[..frame.len() / 2]);
    fs::write(&compressed, &torn).unwrap();
    // The cleartext tail is still exactly the committed source of that frame.
    assert_eq!(fs::read(&cleartext).unwrap(), pending_tail);

    let inspected = store
        .inspect_presentation("conv1")
        .expect("committed frames and the intact tail stay recoverable");
    assert_eq!(
        inspected,
        entries
            .iter()
            .map(|entry| entry.normalized_for_agent_log_wrap())
            .collect::<Vec<_>>()
    );
    assert_eq!(store.next_presentation_sequence("conv1").unwrap(), 5);
    let _ = fs::remove_dir_all(root);
}

/// A published frame whose cleartext source was not retired must not duplicate.
///
/// The frame is synced before the tail truncate, so a crash in between leaves the
/// same occurrences in both files. Replay concatenates both sources, and those
/// occurrences must still be delivered exactly once in sequence order rather than
/// duplicated or silently dropped.
#[test]
fn transcript_store_deduplicates_published_presentation_frame_with_live_tail() {
    let (root, store, compressed, cleartext, pending_tail, entries) =
        pending_presentation_frame_fixture("presentation-zstd-untruncated-tail");
    let frame = zstd::stream::encode_all(&pending_tail[..], 0).unwrap();
    let frame_offset = fs::metadata(&compressed).unwrap().len();
    write_pending_presentation_compaction_witness(
        &cleartext,
        frame_offset,
        frame.len() as u64,
        &pending_tail,
    );
    let mut published = fs::read(&compressed).unwrap();
    published.extend_from_slice(&frame);
    fs::write(&compressed, &published).unwrap();
    // The tail truncate never ran: the identical occurrences remain cleartext.
    assert_eq!(fs::read(&cleartext).unwrap(), pending_tail);

    let inspected = store
        .inspect_presentation("conv1")
        .expect("both copies describe the same committed occurrences");
    assert_eq!(
        inspected,
        entries
            .iter()
            .map(|entry| entry.normalized_for_agent_log_wrap())
            .collect::<Vec<_>>()
    );
    assert_eq!(store.next_presentation_sequence("conv1").unwrap(), 5);
    let _ = fs::remove_dir_all(root);
}

/// Publishes the witness record exactly as the store does before a frame exists.
fn write_pending_presentation_compaction_witness(
    cleartext: &std::path::Path,
    frame_offset: u64,
    frame_length: u64,
    source: &[u8],
) -> PathBuf {
    use sha2::{Digest, Sha256};

    let mut hash = Sha256::new();
    hash.update(source);
    let digest = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let path = cleartext.with_file_name("presentation-compaction.witness");
    fs::write(
        &path,
        format!(
            "format=1\nframe_offset={frame_offset}\nframe_length={frame_length}\nsource_bytes={}\nsource_digest={digest}\n",
            source.len()
        ),
    )
    .unwrap();
    path
}

/// Stages a retirement exactly as the store does for the current witness identity.
fn write_presentation_retirement_stage(cleartext: &std::path::Path, source: &[u8]) -> PathBuf {
    let witness = cleartext.with_file_name("presentation-compaction.witness");
    let mut bytes = fs::read(&witness)
        .expect("current witness must exist")
        .to_vec();
    bytes.extend_from_slice(b"stage=complete\n\n");
    bytes.extend_from_slice(source);
    let path = cleartext.with_file_name("presentation.tsv.retiring");
    fs::write(&path, bytes).unwrap();
    path
}

/// The next publication finishes a proven overlap before adding its own frame.
///
/// Recovery runs while the conversation write lock is held, so the retired prefix
/// is exactly the source the committed frame consumed and any later rows survive,
/// then the new tail is published normally and no witness is left behind.
#[test]
fn transcript_store_retires_proven_overlap_before_next_presentation_publication() {
    let (root, _store, compressed, cleartext, pending_tail, entries) =
        pending_presentation_frame_fixture("presentation-zstd-recovery");
    let frame = zstd::stream::encode_all(&pending_tail[..], 0).unwrap();
    let frame_offset = fs::metadata(&compressed).unwrap().len();
    write_pending_presentation_compaction_witness(
        &cleartext,
        frame_offset,
        frame.len() as u64,
        &pending_tail,
    );
    let mut published = fs::read(&compressed).unwrap();
    published.extend_from_slice(&frame);
    fs::write(&compressed, &published).unwrap();

    // A small-threshold store publishes the next tail and must recover first.
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1024)
        .unwrap();
    let fifth = compacting_presentation("conv1", 5);
    store.append_presentation(&fifth).unwrap();

    let mut expected = entries;
    expected.push(fifth);
    assert_eq!(
        store.inspect_presentation("conv1").unwrap(),
        expected
            .iter()
            .map(|entry| entry.normalized_for_agent_log_wrap())
            .collect::<Vec<_>>()
    );
    assert_eq!(store.next_presentation_sequence("conv1").unwrap(), 6);
    assert!(fs::read(&cleartext).unwrap().is_empty());
    assert!(
        !cleartext
            .with_file_name("presentation-compaction.witness")
            .exists()
    );
    let _ = fs::remove_dir_all(root);
}

/// An unrecognized witness format is not evidence and never authorizes dropping data.
#[test]
fn transcript_store_ignores_unknown_presentation_compaction_witness_format() {
    let (root, store, compressed, cleartext, pending_tail, _entries) =
        pending_presentation_frame_fixture("presentation-zstd-unknown-witness");
    let frame = zstd::stream::encode_all(&pending_tail[..], 0).unwrap();
    let frame_offset = fs::metadata(&compressed).unwrap().len();
    let witness = write_pending_presentation_compaction_witness(
        &cleartext,
        frame_offset,
        frame.len() as u64,
        &pending_tail,
    );
    let record = fs::read_to_string(&witness)
        .unwrap()
        .replace("format=1", "format=2");
    fs::write(&witness, record).unwrap();
    let mut torn = fs::read(&compressed).unwrap();
    torn.extend_from_slice(&frame[..frame.len() / 2]);
    fs::write(&compressed, &torn).unwrap();

    // With no recognized witness the store keeps its strict decode contract
    // rather than guessing that the suffix was uncommitted.
    assert!(store.inspect_presentation("conv1").is_err());
    let _ = fs::remove_dir_all(root);
}

/// A publication that already retired its source completes instead of erroring.
///
/// Interruption after the cleartext truncate but before the evidence was retired
/// leaves a committed frame, its witness and an empty tail. New rows may already be
/// waiting, and recovery must recognize that the source was retired rather than
/// treat the fresh tail as an overlap mismatch.
#[test]
fn transcript_store_completes_publication_after_source_was_retired() {
    let (root, _store, compressed, cleartext, pending_tail, entries) =
        pending_presentation_frame_fixture("presentation-zstd-retired-source");
    let frame = zstd::stream::encode_all(&pending_tail[..], 0).unwrap();
    let frame_offset = fs::metadata(&compressed).unwrap().len();
    write_pending_presentation_compaction_witness(
        &cleartext,
        frame_offset,
        frame.len() as u64,
        &pending_tail,
    );
    let mut published = fs::read(&compressed).unwrap();
    published.extend_from_slice(&frame);
    fs::write(&compressed, &published).unwrap();
    // The truncate ran; only retiring the evidence was interrupted.
    fs::write(&cleartext, b"").unwrap();

    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1024)
        .unwrap();
    let fifth = compacting_presentation("conv1", 5);
    store.append_presentation(&fifth).unwrap();

    let mut expected = entries;
    expected.push(fifth);
    assert_eq!(
        store.inspect_presentation("conv1").unwrap(),
        expected
            .iter()
            .map(|entry| entry.normalized_for_agent_log_wrap())
            .collect::<Vec<_>>()
    );
    assert!(
        !cleartext
            .with_file_name("presentation-compaction.witness")
            .exists()
    );
    let _ = fs::remove_dir_all(root);
}

/// A complete byte range is not content proof, so a damaged frame keeps its source.
#[test]
fn transcript_store_refuses_to_retire_source_for_damaged_frame() {
    let (root, _store, compressed, cleartext, pending_tail, _entries) =
        pending_presentation_frame_fixture("presentation-zstd-damaged-frame");
    let frame = zstd::stream::encode_all(&pending_tail[..], 0).unwrap();
    let frame_offset = fs::metadata(&compressed).unwrap().len();
    write_pending_presentation_compaction_witness(
        &cleartext,
        frame_offset,
        frame.len() as u64,
        &pending_tail,
    );
    let mut published = fs::read(&compressed).unwrap();
    published.extend_from_slice(&frame);
    // Same length, damaged payload: the recorded range alone proves nothing.
    let damaged_at = usize::try_from(frame_offset).unwrap() + frame.len() / 2;
    published[damaged_at] ^= 0x5a;
    fs::write(&compressed, &published).unwrap();

    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1024)
        .unwrap();
    assert!(
        store
            .append_presentation(&compacting_presentation("conv1", 5))
            .is_err()
    );
    // The intact cleartext source must still be there.
    assert_eq!(fs::read(&cleartext).unwrap(), pending_tail);
    // Reading must also refuse to present the altered frame as proven source.
    assert!(store.inspect_presentation("conv1").is_err());
    let _ = fs::remove_dir_all(root);
}

/// Evidence published before the first frame file exists is a not-started state.
///
/// First publication can die after the witness is durable but before
/// `presentation.tsv.zst` is created. Nothing was published, so recovery must not
/// require the missing file and must leave the intact cleartext tail authoritative.
#[test]
fn transcript_store_recovers_first_publication_that_never_created_history() {
    let root = temp_root("presentation-zstd-first-publication");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(64 * 1024 * 1024)
        .unwrap();
    let first = compacting_presentation("conv1", 1);
    store.append_presentation(&first).unwrap();
    let cleartext = store.presentation_path("conv1").unwrap();
    let compressed = store.presentation_compressed_path("conv1").unwrap();
    assert!(!compressed.exists());
    let source = fs::read(&cleartext).unwrap();
    let frame = zstd::stream::encode_all(&source[..], 0).unwrap();
    write_pending_presentation_compaction_witness(&cleartext, 0, frame.len() as u64, &source);

    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1024)
        .unwrap();
    let second = compacting_presentation("conv1", 2);
    store.append_presentation(&second).unwrap();

    assert_eq!(
        store.inspect_presentation("conv1").unwrap(),
        [first, second]
            .iter()
            .map(|entry| entry.normalized_for_agent_log_wrap())
            .collect::<Vec<_>>()
    );
    assert!(
        !cleartext
            .with_file_name("presentation-compaction.witness")
            .exists()
    );
    let _ = fs::remove_dir_all(root);
}

/// A staged retirement that already installed its remainder still converges.
///
/// Recovery stages the whole tail before atomically installing the remainder, so an
/// interruption after that install leaves the witness plus the staged copy. The
/// next recovery must prefer the staged source and finish without guessing.
#[test]
fn transcript_store_completes_retirement_after_interrupted_remainder_install() {
    let (root, _store, compressed, cleartext, pending_tail, entries) =
        pending_presentation_frame_fixture("presentation-zstd-staged-retirement");
    let frame = zstd::stream::encode_all(&pending_tail[..], 0).unwrap();
    let frame_offset = fs::metadata(&compressed).unwrap().len();
    write_pending_presentation_compaction_witness(
        &cleartext,
        frame_offset,
        frame.len() as u64,
        &pending_tail,
    );
    let mut published = fs::read(&compressed).unwrap();
    published.extend_from_slice(&frame);
    fs::write(&compressed, &published).unwrap();
    // Stage the pre-retirement tail, then install the (empty) remainder.
    let retiring = write_presentation_retirement_stage(&cleartext, &pending_tail);
    fs::write(&cleartext, b"").unwrap();

    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1024)
        .unwrap();
    let fifth = compacting_presentation("conv1", 5);
    store.append_presentation(&fifth).unwrap();

    let mut expected = entries;
    expected.push(fifth);
    assert_eq!(
        store.inspect_presentation("conv1").unwrap(),
        expected
            .iter()
            .map(|entry| entry.normalized_for_agent_log_wrap())
            .collect::<Vec<_>>()
    );
    assert!(!retiring.exists());
    let _ = fs::remove_dir_all(root);
}

/// Newer rows appended after an interruption survive the retirement transaction.
///
/// The published frame consumed only the earlier tail A, so a tail of A followed by
/// newer B must retire exactly A and keep B - including when recovery is entered
/// with the remainder already installed and the stage still present.
#[test]
fn transcript_store_retires_only_consumed_prefix_and_keeps_newer_rows() {
    let (root, _store, compressed, cleartext, pending_tail, entries) =
        pending_presentation_frame_fixture("presentation-zstd-nonempty-remainder");
    let frame = zstd::stream::encode_all(&pending_tail[..], 0).unwrap();
    let frame_offset = fs::metadata(&compressed).unwrap().len();
    write_pending_presentation_compaction_witness(
        &cleartext,
        frame_offset,
        frame.len() as u64,
        &pending_tail,
    );
    let mut published = fs::read(&compressed).unwrap();
    published.extend_from_slice(&frame);
    fs::write(&compressed, &published).unwrap();
    // A newer row lands in the tail while the retirement is still pending.
    let fifth = compacting_presentation("conv1", 5);
    let fifth_bytes = fifth.normalized_for_agent_log_wrap().encode().unwrap();
    let mut newer_tail = pending_tail.clone();
    newer_tail.extend_from_slice(fifth_bytes.as_bytes());
    newer_tail.push(b'\n');
    fs::write(&cleartext, &newer_tail).unwrap();
    // Re-enter with the remainder already installed and the stage still present.
    let retiring = write_presentation_retirement_stage(&cleartext, &newer_tail);
    fs::write(&cleartext, fifth_bytes.as_bytes()).unwrap();

    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1024)
        .unwrap();
    store
        .append_presentation(&compacting_presentation("conv1", 6))
        .unwrap();

    let mut expected = entries;
    expected.push(fifth);
    expected.push(compacting_presentation("conv1", 6));
    let inspected = store.inspect_presentation("conv1").unwrap();
    assert_eq!(
        inspected,
        expected
            .iter()
            .map(|entry| entry.normalized_for_agent_log_wrap())
            .collect::<Vec<_>>()
    );
    assert!(!retiring.exists());
    let _ = fs::remove_dir_all(root);
}

/// A retirement stage from another generation is never treated as authority.
///
/// Cleanup can leave a staged copy after its evidence was retired. A later
/// publication has its own identity, so recovery must discard that stale stage
/// instead of preferring it over the state the live witness describes.
#[test]
fn transcript_store_ignores_retirement_stage_from_another_generation() {
    let (root, _store, compressed, cleartext, pending_tail, _entries) =
        pending_presentation_frame_fixture("presentation-zstd-cross-generation");
    let frame = zstd::stream::encode_all(&pending_tail[..], 0).unwrap();
    let frame_offset = fs::metadata(&compressed).unwrap().len();
    write_pending_presentation_compaction_witness(
        &cleartext,
        frame_offset,
        frame.len() as u64,
        &pending_tail,
    );
    let mut published = fs::read(&compressed).unwrap();
    published.extend_from_slice(&frame);
    fs::write(&compressed, &published).unwrap();
    // Retire the evidence and the cleartext source, but leave the stage behind.
    let stale_stage = write_presentation_retirement_stage(&cleartext, &pending_tail);
    fs::write(&cleartext, b"").unwrap();
    let stale_bytes = fs::read(&stale_stage).unwrap();
    fs::remove_file(cleartext.with_file_name("presentation-compaction.witness")).unwrap();

    // A later generation publishes its own tail normally.
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1024)
        .unwrap();
    store
        .append_presentation(&compacting_presentation("conv1", 5))
        .unwrap();
    // That generation is then interrupted after its frame was published.
    let sixth = presentation("conv1", 6);
    let mut sixth_source = sixth.encode().unwrap();
    sixth_source.push('\n');
    fs::write(&cleartext, &sixth_source).unwrap();
    let later_offset = fs::metadata(&compressed).unwrap().len();
    let later_frame = zstd::stream::encode_all(sixth_source.as_bytes(), 0).unwrap();
    write_pending_presentation_compaction_witness(
        &cleartext,
        later_offset,
        later_frame.len() as u64,
        sixth_source.as_bytes(),
    );
    let mut with_later = fs::read(&compressed).unwrap();
    with_later.extend_from_slice(&later_frame);
    fs::write(&compressed, &with_later).unwrap();
    // The retired generation's stage reappears while this witness is pending.
    fs::write(&stale_stage, &stale_bytes).unwrap();

    store
        .append_presentation(&presentation("conv1", 7))
        .unwrap();

    let inspected = store.inspect_presentation("conv1").unwrap();
    assert_eq!(
        inspected
            .iter()
            .map(|entry| entry.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5, 6, 7]
    );
    assert!(!stale_stage.exists());
    let _ = fs::remove_dir_all(root);
}

/// Evidence that does not account for later frames must not hide them.
#[test]
fn transcript_store_reads_strictly_when_witness_does_not_cover_later_frame() {
    let (root, store, compressed, cleartext, pending_tail, _entries) =
        pending_presentation_frame_fixture("presentation-zstd-stale-witness");
    let frame = zstd::stream::encode_all(&pending_tail[..], 0).unwrap();
    let frame_offset = fs::metadata(&compressed).unwrap().len();
    write_pending_presentation_compaction_witness(
        &cleartext,
        frame_offset,
        frame.len() as u64,
        &pending_tail,
    );
    let mut published = fs::read(&compressed).unwrap();
    published.extend_from_slice(&frame);
    // A later, independent publication also succeeded, so this witness now covers
    // only part of the compressed history.
    let mut later_source = presentation("conv1", 5).encode().unwrap();
    later_source.push('\n');
    let later_frame = zstd::stream::encode_all(later_source.as_bytes(), 0).unwrap();
    published.extend_from_slice(&later_frame);
    fs::write(&compressed, &published).unwrap();
    fs::write(&cleartext, b"").unwrap();

    let inspected = store.inspect_presentation("conv1").unwrap();
    assert_eq!(
        inspected
            .iter()
            .map(|entry| entry.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
    let _ = fs::remove_dir_all(root);
}

/// A partial evidence record is not recognized and never authorizes shortening.
#[test]
fn transcript_store_treats_partial_witness_record_as_no_evidence() {
    let (root, store, compressed, cleartext, pending_tail, _entries) =
        pending_presentation_frame_fixture("presentation-zstd-partial-witness");
    let frame = zstd::stream::encode_all(&pending_tail[..], 0).unwrap();
    let frame_offset = fs::metadata(&compressed).unwrap().len();
    let witness = write_pending_presentation_compaction_witness(
        &cleartext,
        frame_offset,
        frame.len() as u64,
        &pending_tail,
    );
    let record = fs::read_to_string(&witness).unwrap();
    let mut torn = fs::read(&compressed).unwrap();
    torn.extend_from_slice(&frame[..frame.len() / 2]);
    fs::write(&compressed, &torn).unwrap();

    for malformed in [
        record
            .lines()
            .filter(|line| !line.starts_with("source_digest="))
            .collect::<Vec<_>>()
            .join("\n"),
        record.replace(
            &record
                .lines()
                .find(|line| line.starts_with("source_digest="))
                .unwrap()
                .to_string(),
            "source_digest=0011aabb",
        ),
    ] {
        fs::write(&witness, malformed).unwrap();
        assert!(store.inspect_presentation("conv1").is_err());
    }
    let _ = fs::remove_dir_all(root);
}

/// Verifies one presentation batch allocates contiguous sequences under the
/// conversation lock instead of requiring actor-side index reads.
///
/// Entries crossing the worker boundary are intentionally unsequenced. The
/// store must append them in enqueue order after the existing durable tail and
/// update the sequence index once for the complete batch.
#[test]
fn transcript_store_appends_unsequenced_presentation_batch_contiguously() {
    let root = temp_root("presentation-batch");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append_presentation(&presentation("conv1", 1))
        .unwrap();
    let mut second = presentation("conv1", 0);
    second.created_at_unix_seconds = 22;
    second.turn_id = Some("turn-batch-2".to_string());
    let mut third = presentation("conv1", 0);
    third.created_at_unix_seconds = 23;
    third.turn_id = Some("turn-batch-3".to_string());

    let bytes = store.append_presentation_many(&[second, third]).unwrap();
    let inspected = store.inspect_presentation("conv1").unwrap();

    assert!(bytes > 0);
    assert_eq!(
        inspected
            .iter()
            .map(|entry| entry.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(inspected[1].turn_id.as_deref(), Some("turn-batch-2"));
    assert_eq!(inspected[2].turn_id.as_deref(), Some("turn-batch-3"));
    assert_eq!(store.next_presentation_sequence("conv1").unwrap(), 4);
    let _ = fs::remove_dir_all(root);
}

/// Verifies a presentation batch rejects mixed conversation ownership.
///
/// The persistence worker may coalesce only adjacent entries for one durable
/// conversation; rejecting a mixed batch prevents ordering fences from being
/// crossed accidentally by future queue changes.
#[test]
fn transcript_store_rejects_mixed_conversation_presentation_batch() {
    let root = temp_root("presentation-mixed-batch");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let error = store
        .append_presentation_many(&[presentation("conv1", 0), presentation("conv2", 0)])
        .unwrap_err();

    assert!(
        error
            .message()
            .contains("presentation batch entries must share one conversation")
    );
    assert!(!root.join("conv1").exists());
    assert!(!root.join("conv2").exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies durable presentation appends normalize display and copy rows to the
/// recorded pane width so replay does not depend on terminal soft wrapping.
#[test]
fn transcript_store_wraps_presentation_rows_to_recorded_terminal_width() {
    let root = temp_root("presentation-wrap");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut entry = presentation("conv1", 1);
    entry.terminal_width = 12;
    entry.style_names = vec!["assistant".to_string()];
    entry.display_lines = vec!["mez> alpha beta gamma".to_string()];
    entry.copy_lines = vec!["copy alpha beta gamma".to_string()];

    store.append_presentation(&entry).unwrap();

    let inspected = store.inspect_presentation("conv1").unwrap();

    assert_eq!(inspected[0].display_lines, vec!["mez> alpha", "beta gamma"]);
    assert_eq!(inspected[0].style_names, vec!["assistant", "assistant"]);
    assert_eq!(inspected[0].copy_lines, vec!["copy alpha", "beta gamma"]);
    assert!(inspected[0].ansi_text.is_none());
    let _ = fs::remove_dir_all(root);
}

/// Verifies source-backed presentation records preserve their semantic payload
/// rather than normalizing a geometry-specific projection during persistence.
#[test]
fn transcript_store_round_trips_source_backed_presentation_without_wrapping() {
    let root = temp_root("presentation-source");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut entry = presentation("conv1", 1);
    entry.terminal_width = 12;
    entry.display_lines = vec!["mez> alpha beta gamma".to_string()];
    entry.style_names = vec!["assistant".to_string()];
    entry.copy_lines = vec!["alpha beta gamma".to_string()];
    entry.ansi_text = None;
    entry.source_text = Some("# Heading\n\nalpha beta gamma".to_string());
    entry.source_content_type = Some("text/markdown; charset=utf-8".to_string());

    store.append_presentation(&entry).unwrap();

    let inspected = store.inspect_presentation("conv1").unwrap();

    assert_eq!(inspected, vec![entry]);
    let _ = fs::remove_dir_all(root);
}

/// Verifies presentation row normalization wraps rows at the recorded terminal
/// width, independently of the process-wide agent log wrap configuration.
#[test]
fn transcript_store_wraps_presentation_rows_at_recorded_width() {
    let root = temp_root("presentation-cap");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut entry = presentation("conv1", 1);
    entry.terminal_width = 120;
    entry.style_names = vec!["assistant".to_string()];
    entry.display_lines = vec!["x".repeat(130)];
    entry.copy_lines = entry.display_lines.clone();
    entry.ansi_text = None;

    store.append_presentation(&entry).unwrap();

    let inspected = store.inspect_presentation("conv1").unwrap();

    assert_eq!(inspected[0].display_lines[0].len(), 120);
    assert_eq!(inspected[0].display_lines[1].len(), 10);
    assert_eq!(inspected[0].copy_lines, inspected[0].display_lines);
    let _ = fs::remove_dir_all(root);
}

/// Verifies that `append_many` preserves ordinary transcript append semantics
/// while reporting encoded bytes for async persistence diagnostics.
#[test]
fn transcript_store_append_many_reports_written_bytes() {
    let root = temp_root("append-many");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let entries = vec![
        entry("conv1", 1, TranscriptRole::User),
        entry("conv1", 2, TranscriptRole::Assistant),
    ];

    let bytes = store.append_many(&entries).unwrap();
    let inspected = store.inspect("conv1").unwrap();

    assert!(bytes > 0);
    assert_eq!(inspected, entries);
    let _ = fs::remove_dir_all(root);
}

/// An accepted receipt must survive a process restart before the worker
/// appends anything, and replay must reject a competing batch at its sequence.
#[test]
fn transcript_store_receipt_recovers_unwritten_batch_after_restart() {
    let root = temp_root("accepted-receipt-restart");
    let store = AgentTranscriptStore::new(root.clone());
    let entries = vec![
        entry("conv1", 1, TranscriptRole::User),
        entry("conv1", 2, TranscriptRole::Assistant),
    ];
    let staging =
        root.join(".append-receipts/conv1-00000000000000000001-00000000000000000001.json.tmp");
    fs::create_dir_all(staging.parent().unwrap()).unwrap();
    fs::write(&staging, b"interrupted before rename").unwrap();
    store.accept_append_receipt(&entries, 1).unwrap();
    assert!(store.settle_append_receipt(&entries, 1).is_err());
    store.append(&entries[0]).unwrap();
    assert!(store.settle_append_receipt(&entries, 1).is_err());
    let mut collision = entries.clone();
    collision[0].content = "competing content".to_string();
    assert!(store.accept_append_receipt(&collision, 2).is_err());
    drop(store);

    let restarted = AgentTranscriptStore::new(root.clone());
    assert_eq!(
        restarted.pending_append_receipts().unwrap(),
        vec![entries.clone()]
    );
    restarted.recover_append_receipts().unwrap();
    assert_eq!(restarted.inspect("conv1").unwrap(), entries);
    assert!(restarted.pending_append_receipts().unwrap().is_empty());
    restarted.recover_append_receipts().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// Reusing an exact receipt must restore private permissions on both the
/// journal and its directory before acknowledging the accepted rows.
#[cfg(unix)]
#[test]
fn transcript_store_receipt_retry_restores_private_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let root = temp_root("receipt-retry-permissions");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("conv1", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    let directory = root.join(".append-receipts");
    let path = directory.join("conv1-00000000000000000001-00000000000000000001.json");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    store
        .accept_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    assert_eq!(
        fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let _ = fs::remove_dir_all(root);
}

/// Overlapping accepted batches share exact rows and replay only their missing
/// suffix, even when the earlier worker committed a partial prefix.
#[test]
fn transcript_store_receipt_recovers_overlapping_batches() {
    let root = temp_root("overlapping-append-receipts");
    let store = AgentTranscriptStore::new(root.clone());
    let rows = vec![
        entry("conv1", 1, TranscriptRole::User),
        entry("conv1", 2, TranscriptRole::Assistant),
        entry("conv1", 3, TranscriptRole::Tool),
    ];
    store.accept_append_receipt(&rows[..2], 1).unwrap();
    store.accept_append_receipt(&rows[1..], 2).unwrap();
    store.append(&rows[0]).unwrap();
    drop(store);

    let restarted = AgentTranscriptStore::new(root.clone());
    restarted.recover_append_receipts().unwrap();
    assert_eq!(restarted.inspect("conv1").unwrap(), rows);
    assert!(restarted.pending_append_receipts().unwrap().is_empty());
    let _ = fs::remove_dir_all(root);
}

/// A late acknowledgment for an older generation must leave a newer exact
/// receipt available until its own matching settlement or startup replay.
/// A lost receipt is not evidence that an append committed. A late duplicate
/// may be ignored only after its exact rows exist in the durable archive.
#[test]
fn transcript_store_missing_receipt_requires_committed_rows() {
    let root = temp_root("missing-receipt-settlement");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("conv1", 1, TranscriptRole::User);
    assert!(
        store
            .settle_append_receipt(std::slice::from_ref(&row), 1)
            .is_err()
    );
    store
        .accept_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    let receipt =
        root.join(".append-receipts/conv1-00000000000000000001-00000000000000000001.json");
    fs::remove_file(&receipt).unwrap();
    assert!(
        store
            .settle_append_receipt(std::slice::from_ref(&row), 1)
            .is_err()
    );
    store.append_many(std::slice::from_ref(&row)).unwrap();
    store
        .settle_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    let _ = fs::remove_dir_all(root);
}

/// A late acknowledgment for an older generation must leave a newer exact
/// receipt available until its own matching settlement or startup replay.
#[test]
fn transcript_store_receipt_settlement_fences_late_generation() {
    let root = temp_root("receipt-late-generation");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("conv1", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    store
        .accept_append_receipt(std::slice::from_ref(&row), 2)
        .unwrap();
    store.append_many(std::slice::from_ref(&row)).unwrap();
    store
        .settle_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    assert_eq!(
        store.pending_append_receipts().unwrap(),
        vec![vec![row.clone()]]
    );
    store
        .settle_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    assert_eq!(
        store.pending_append_receipts().unwrap(),
        vec![vec![row.clone()]]
    );
    store.recover_append_receipts().unwrap();
    assert!(store.pending_append_receipts().unwrap().is_empty());
    assert_eq!(store.inspect("conv1").unwrap(), vec![row]);
    let _ = fs::remove_dir_all(root);
}

/// A receipt moved to an older generation's filename must not be retired by
/// that older acknowledgment even when its rows and digest are identical.
#[test]
fn transcript_store_rejects_receipt_generation_mismatch_on_settlement() {
    let root = temp_root("receipt-generation-mismatch");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("conv1", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&row), 2)
        .unwrap();
    store.append_many(std::slice::from_ref(&row)).unwrap();
    let directory = root.join(".append-receipts");
    let newer = directory.join("conv1-00000000000000000001-00000000000000000002.json");
    let older = directory.join("conv1-00000000000000000001-00000000000000000001.json");
    fs::rename(newer, &older).unwrap();
    assert!(
        store
            .settle_append_receipt(std::slice::from_ref(&row), 1)
            .is_err()
    );
    assert!(older.exists());
    let _ = fs::remove_dir_all(root);
}

/// A redirected receipt directory must not carry private transcript content
/// outside the configured store or be accepted as a recovery source.
#[cfg(unix)]
#[test]
fn transcript_store_rejects_symlinked_receipt_directory() {
    use std::os::unix::fs::symlink;

    let root = temp_root("symlinked-append-receipts");
    let outside = temp_root("outside-append-receipts");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, root.join(".append-receipts")).unwrap();
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("conv1", 1, TranscriptRole::User);
    assert!(
        store
            .accept_append_receipt(std::slice::from_ref(&row), 1)
            .is_err()
    );
    assert!(store.recover_append_receipts().is_err());
    assert!(fs::read_dir(&outside).unwrap().next().is_none());
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(outside);
}

/// Settlement must not follow a receipt symlink even when it names an exact
/// batch; a redirected file is not actor-owned recovery evidence.
#[cfg(unix)]
#[test]
fn transcript_store_rejects_symlinked_receipt_on_settlement() {
    use std::os::unix::fs::symlink;

    let root = temp_root("symlinked-append-receipt-file");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("conv1", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    store.append_many(std::slice::from_ref(&row)).unwrap();
    let path = root.join(".append-receipts/conv1-00000000000000000001-00000000000000000001.json");
    let outside = root.join("outside-receipt.json");
    fs::rename(&path, &outside).unwrap();
    symlink(&outside, &path).unwrap();
    assert!(
        store
            .settle_append_receipt(std::slice::from_ref(&row), 1)
            .is_err()
    );
    assert!(path.is_symlink());
    assert!(outside.exists());
    let _ = fs::remove_dir_all(root);
}

/// Replacing the journal directory after receipt admission must not make a
/// worker acknowledgment follow and retire a file outside the store.
#[cfg(unix)]
#[test]
fn transcript_store_rejects_redirected_receipt_directory_on_settlement() {
    use std::os::unix::fs::symlink;

    let root = temp_root("redirected-receipt-settlement");
    let outside = temp_root("outside-receipt-settlement");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("conv1", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    store.append_many(std::slice::from_ref(&row)).unwrap();
    fs::rename(root.join(".append-receipts"), &outside).unwrap();
    symlink(&outside, root.join(".append-receipts")).unwrap();

    assert!(
        store
            .settle_append_receipt(std::slice::from_ref(&row), 1)
            .is_err()
    );
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(outside);
}

/// Conflicting retained receipts must be rejected before either batch changes
/// the archive, even if both records are individually valid and well-formed.
#[test]
fn transcript_store_rejects_conflicting_receipts_before_replay() {
    let root = temp_root("conflicting-append-receipts");
    let store = AgentTranscriptStore::new(root.clone());
    let original = entry("conv1", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&original), 1)
        .unwrap();
    let first = root.join(".append-receipts/conv1-00000000000000000001-00000000000000000001.json");
    let held = root.join("held-receipt.json");
    fs::rename(&first, &held).unwrap();
    let mut conflicting = original.clone();
    conflicting.content = "different content".to_string();
    store
        .accept_append_receipt(std::slice::from_ref(&conflicting), 2)
        .unwrap();
    fs::rename(&held, &first).unwrap();

    assert!(store.recover_append_receipts().is_err());
    assert!(!store.transcript_path("conv1").unwrap().exists());
    assert_eq!(store.pending_append_receipts().unwrap().len(), 2);
    let _ = fs::remove_dir_all(root);
}

/// A conflict in a later conversation must be found before startup replays
/// an unrelated accepted batch and changes its archive.
#[test]
fn transcript_store_preflights_durable_conflicts_across_conversations() {
    let root = temp_root("receipt-cross-conversation-conflict");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("aaa", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&first), 1)
        .unwrap();
    let later = entry("zzz", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&later), 1)
        .unwrap();
    let mut changed = later.clone();
    changed.content = "different durable row".to_string();
    store.append(&changed).unwrap();

    assert!(store.recover_append_receipts().is_err());
    assert!(!store.transcript_path("aaa").unwrap().exists());
    assert_eq!(store.inspect("zzz").unwrap(), vec![changed]);
    assert_eq!(store.pending_append_receipts().unwrap().len(), 2);
    let _ = fs::remove_dir_all(root);
}

/// Matching bytes through a hard link are not a checked recovery source.
/// Refuse the selected inventory before replay changes an earlier archive.
#[test]
fn transcript_store_preflights_aliased_raw_across_conversations() {
    let root = temp_root("receipt-cross-conversation-raw-alias");
    let store = AgentTranscriptStore::new(&root);
    let first = entry("aaa", 1, TranscriptRole::User);
    let later = entry("zzz", 1, TranscriptRole::User);
    for row in [&first, &later] {
        store
            .accept_append_receipt(std::slice::from_ref(row), 1)
            .unwrap();
    }
    store.append(&later).unwrap();
    let raw = store.transcript_path("zzz").unwrap();
    let before = fs::read(&raw).unwrap();
    let alias = root.join("raw-alias");
    fs::hard_link(&raw, &alias).unwrap();

    let error = store.recover_append_receipts().unwrap_err();
    let earlier_written = store.transcript_path("aaa").unwrap().exists();
    let pending = store.pending_append_receipts().unwrap();
    let raw_after = fs::read(&raw).unwrap();
    let alias_after = fs::read(&alias).unwrap();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::Conflict);
    assert!(
        !earlier_written,
        "recovery wrote before checking the later RAW source"
    );
    assert_eq!(pending, [vec![first], vec![later]]);
    assert_eq!(raw_after, before);
    assert_eq!(alias_after, before);
}

/// A gap in a later conversation's retained receipts must be detected before
/// recovery writes an unrelated earlier conversation's accepted batch.
#[test]
fn transcript_store_preflights_receipt_gaps_across_conversations() {
    let root = temp_root("receipt-cross-conversation-gap");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("aaa", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&first), 1)
        .unwrap();
    let missing = entry("zzz", 1, TranscriptRole::User);
    let later = entry("zzz", 2, TranscriptRole::Assistant);
    store
        .accept_append_receipt(std::slice::from_ref(&missing), 1)
        .unwrap();
    store
        .accept_append_receipt(std::slice::from_ref(&later), 1)
        .unwrap();
    fs::remove_file(
        root.join(".append-receipts/zzz-00000000000000000001-00000000000000000001.json"),
    )
    .unwrap();

    assert!(store.recover_append_receipts().is_err());
    assert!(!store.transcript_path("aaa").unwrap().exists());
    assert!(!store.transcript_path("zzz").unwrap().exists());
    let _ = fs::remove_dir_all(root);
}

/// Independent conversations have independent sequence spaces; preflighting
/// one receipt must not interpret the next conversation as a missing row.
#[test]
fn transcript_store_replays_receipts_for_independent_conversations() {
    let root = temp_root("receipt-independent-conversations");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("aaa", 1, TranscriptRole::User);
    let second = entry("zzz", 1, TranscriptRole::Assistant);
    store
        .accept_append_receipt(std::slice::from_ref(&first), 1)
        .unwrap();
    store
        .accept_append_receipt(std::slice::from_ref(&second), 1)
        .unwrap();
    store.recover_append_receipts().unwrap();
    assert_eq!(store.inspect("aaa").unwrap(), vec![first]);
    assert_eq!(store.inspect("zzz").unwrap(), vec![second]);
    let _ = fs::remove_dir_all(root);
}

/// A damaged accepted receipt cannot be skipped or replayed as a different
/// batch after restart; its archive remains unchanged for manual recovery.
#[test]
fn transcript_store_rejects_corrupt_append_receipt_without_mutation() {
    let root = temp_root("corrupt-append-receipt");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("conv1", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&row), 1)
        .unwrap();
    let path = root.join(".append-receipts/conv1-00000000000000000001-00000000000000000001.json");
    let mut bytes = fs::read(&path).unwrap();
    let position = bytes.iter().position(|byte| *byte == b'c').unwrap();
    bytes[position] = b'x';
    fs::write(&path, bytes).unwrap();

    let restarted = AgentTranscriptStore::new(root.clone());
    assert!(restarted.recover_append_receipts().is_err());
    assert!(!store.transcript_path("conv1").unwrap().exists());
    assert!(path.exists());
    let _ = fs::remove_dir_all(root);
}

/// An accepted receipt survives interrupted file sync or derived metadata
/// writes; startup repairs the exact row before retiring recovery evidence.
#[test]
fn transcript_store_receipt_recovers_late_append_faults_after_restart() {
    for (name, inject) in [
        (
            "sync",
            AgentTranscriptStore::fail_transcript_append_before_sync as fn(&AgentTranscriptStore),
        ),
        (
            "summary",
            AgentTranscriptStore::fail_transcript_append_before_summary,
        ),
        (
            "catalog",
            AgentTranscriptStore::fail_transcript_append_before_catalog,
        ),
    ] {
        let root = temp_root(&format!("receipt-late-{name}"));
        let store = AgentTranscriptStore::new(root.clone());
        let row = entry("conv1", 1, TranscriptRole::User);
        store
            .accept_append_receipt(std::slice::from_ref(&row), 1)
            .unwrap();
        inject(&store);
        assert!(store.append_many(std::slice::from_ref(&row)).is_err());
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![row.clone()]]
        );
        drop(store);

        let restarted = AgentTranscriptStore::new(root.clone());
        restarted.recover_append_receipts().unwrap();
        assert_eq!(restarted.inspect("conv1").unwrap(), vec![row]);
        assert!(restarted.pending_append_receipts().unwrap().is_empty());
        let _ = fs::remove_dir_all(root);
    }
}

/// A receipt for a sequence already committed with different contents must
/// fail before journaling, rather than poison every later startup recovery.
#[test]
fn transcript_store_rejects_receipt_conflicting_with_durable_row() {
    let root = temp_root("receipt-durable-conflict");
    let store = AgentTranscriptStore::new(root.clone());
    let original = entry("conv1", 1, TranscriptRole::User);
    store.append(&original).unwrap();
    let mut conflicting = original.clone();
    conflicting.content = "different content".to_string();

    assert!(
        store
            .accept_append_receipt(std::slice::from_ref(&conflicting), 1)
            .is_err()
    );
    assert!(store.pending_append_receipts().unwrap().is_empty());
    store.recover_append_receipts().unwrap();
    assert_eq!(store.inspect("conv1").unwrap(), vec![original]);
    let _ = fs::remove_dir_all(root);
}

/// Concurrent admission of conflicting claims must leave exactly one valid
/// receipt; the conversation lock must fence both the scan and installation.
#[test]
fn transcript_store_concurrent_receipt_admission_rejects_conflict() {
    let root = temp_root("receipt-concurrent-conflict");
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("conv1", 1, TranscriptRole::User);
    let mut second = first.clone();
    second.content = "competing content".to_string();
    let barrier = Arc::new(Barrier::new(3));
    let workers = [first.clone(), second.clone()]
        .into_iter()
        .map(|row| {
            let store = store.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                store.accept_append_receipt(std::slice::from_ref(&row), 1)
            })
        })
        .collect::<Vec<_>>();
    barrier.wait();
    let outcomes = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(outcomes.iter().filter(|outcome| outcome.is_ok()).count(), 1);
    let pending = store.pending_append_receipts().unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0] == vec![first] || pending[0] == vec![second]);
    store.recover_append_receipts().unwrap();
    assert_eq!(store.inspect("conv1").unwrap(), pending[0]);
    let _ = fs::remove_dir_all(root);
}

/// An orphaned sequence must not become an accepted receipt that prevents
/// startup replay of other healthy conversations.
#[test]
fn transcript_store_rejects_receipt_without_predecessor() {
    let root = temp_root("receipt-missing-predecessor");
    let store = AgentTranscriptStore::new(root.clone());
    let second = entry("conv1", 2, TranscriptRole::Assistant);
    assert!(
        store
            .accept_append_receipt(std::slice::from_ref(&second), 1)
            .is_err()
    );
    assert!(store.pending_append_receipts().unwrap().is_empty());

    let first = entry("conv1", 1, TranscriptRole::User);
    store
        .accept_append_receipt(std::slice::from_ref(&first), 1)
        .unwrap();
    store
        .accept_append_receipt(std::slice::from_ref(&second), 1)
        .unwrap();
    store.recover_append_receipts().unwrap();
    store
        .accept_append_receipt(std::slice::from_ref(&first), 1)
        .unwrap();
    store.recover_append_receipts().unwrap();
    assert_eq!(store.inspect("conv1").unwrap(), vec![first, second]);
    let _ = fs::remove_dir_all(root);
}

/// A worker retry after a partial append must not duplicate its committed
/// prefix or allow a conflicting sequence to replace that prefix.
#[test]
fn transcript_store_append_many_reconciles_partial_commit() {
    let root = temp_root("append-many-partial");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let entries = vec![
        entry("conv1", 1, TranscriptRole::User),
        entry("conv1", 2, TranscriptRole::Assistant),
    ];
    store.append(&entries[0]).unwrap();
    let mut conflict = entries.clone();
    conflict[0].content = "different first row".to_string();
    assert!(store.append_many(&conflict).is_err());
    assert_eq!(store.inspect("conv1").unwrap(), vec![entries[0].clone()]);
    store.append_many(&entries).unwrap();
    assert_eq!(store.inspect("conv1").unwrap(), entries);
    let _ = fs::remove_dir_all(root);
}

/// An exact old row does not justify acknowledging a receipt if the durable
/// archive contains a later row with a missing sequence in between.
#[test]
fn transcript_store_append_many_rejects_gapped_durable_history() {
    let root = temp_root("append-many-gapped-history");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("conv1", 1, TranscriptRole::User);
    store.append(&first).unwrap();
    store
        .append(&entry("conv1", 3, TranscriptRole::Assistant))
        .unwrap();
    assert!(store.append_many(std::slice::from_ref(&first)).is_err());
    let _ = fs::remove_dir_all(root);
}

/// A new append cannot extend a valid-looking tail when an older interior
/// row is missing from the committed archive.
#[test]
fn transcript_store_append_many_rejects_interior_gap_before_new_row() {
    let root = temp_root("append-many-interior-gap");
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("conv1", 1, TranscriptRole::User))
        .unwrap();
    store
        .append(&entry("conv1", 3, TranscriptRole::Assistant))
        .unwrap();
    let path = store.transcript_path("conv1").unwrap();
    let before = fs::read(&path).unwrap();
    assert!(
        store
            .append_many(&[entry("conv1", 4, TranscriptRole::Tool)])
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    let _ = fs::remove_dir_all(root);
}

/// An exact row in a suffix cannot prove that missing earlier archive rows
/// survived an uncertain write.
#[test]
fn transcript_store_append_many_rejects_missing_durable_prefix() {
    let root = temp_root("append-many-missing-prefix");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let second = entry("conv1", 2, TranscriptRole::User);
    store.append(&second).unwrap();
    assert!(store.append_many(std::slice::from_ref(&second)).is_err());
    assert_eq!(store.inspect("conv1").unwrap(), vec![second]);
    let _ = fs::remove_dir_all(root);
}

/// A missing leading row also invalidates a new append after the damaged tail.
#[test]
fn transcript_store_append_many_rejects_missing_prefix_before_new_row() {
    let root = temp_root("append-many-missing-prefix-new-row");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let second = entry("conv1", 2, TranscriptRole::User);
    store.append(&second).unwrap();
    assert!(
        store
            .append_many(&[entry("conv1", 3, TranscriptRole::Assistant)])
            .is_err()
    );
    assert_eq!(store.inspect("conv1").unwrap(), vec![second]);
    let _ = fs::remove_dir_all(root);
}

/// An owned tail cannot justify appending when the archive's leading row
/// belongs to another conversation, even if that row has sequence one.
#[test]
fn transcript_store_append_many_rejects_foreign_leading_row() {
    let root = temp_root("append-many-foreign-prefix");
    let store = AgentTranscriptStore::new(root.clone());
    let path = store.transcript_path("conv1").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let foreign = entry("other", 1, TranscriptRole::User);
    let second = entry("conv1", 2, TranscriptRole::Assistant);
    fs::write(
        &path,
        format!(
            "{}\n{}\n",
            encode_transcript_entry(&foreign).unwrap(),
            encode_transcript_entry(&second).unwrap()
        ),
    )
    .unwrap();
    let before = fs::read(&path).unwrap();
    assert!(
        store
            .append_many(&[entry("conv1", 3, TranscriptRole::Tool)])
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    let _ = fs::remove_dir_all(root);
}

/// An interrupted row without its terminating newline cannot be acknowledged
/// as a complete durable record or extended by another append.
#[test]
fn transcript_store_append_many_rejects_unterminated_last_row() {
    let root = temp_root("append-many-unterminated-last-row");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("conv1", 1, TranscriptRole::User);
    store.append(&first).unwrap();
    let path = store.transcript_path("conv1").unwrap();
    let mut bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.pop(), Some(b'\n'));
    fs::write(&path, &bytes).unwrap();
    assert!(store.append_many(std::slice::from_ref(&first)).is_err());
    assert!(
        store
            .append_many(&[entry("conv1", 2, TranscriptRole::Assistant)])
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let _ = fs::remove_dir_all(root);
}

/// A malformed first row cannot be decoded or extended by a new batch,
/// regardless of its size; the archive bytes remain unchanged.
#[test]
fn transcript_store_append_many_rejects_oversized_first_row() {
    let root = temp_root("append-many-oversized-first-row");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let path = store.transcript_path("conv1").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let oversized = vec![b'a'; 2 * 1024 * 1024 + 1];
    fs::write(&path, &oversized).unwrap();
    assert!(
        store
            .append_many(&[entry("conv1", 1, TranscriptRole::User)])
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), oversized);
    let _ = fs::remove_dir_all(root);
}

/// A valid large encoded first row must remain appendable and idempotent even
/// when escaping makes it larger than the ordinary bounded tail read window.
#[test]
fn transcript_store_append_many_accepts_large_first_row() {
    let root = temp_root("append-many-large-first-row");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut first = entry("conv1", 1, TranscriptRole::User);
    first.content = "\\".repeat(1024 * 1024 + 1);
    store.append(&first).unwrap();
    assert_eq!(store.append_many(std::slice::from_ref(&first)).unwrap(), 0);
    let second = entry("conv1", 2, TranscriptRole::Assistant);
    store.append_many(std::slice::from_ref(&second)).unwrap();
    assert_eq!(store.inspect("conv1").unwrap(), vec![first, second]);
    let _ = fs::remove_dir_all(root);
}

/// One worker receipt names one conversation; reject mixed batches before any
/// archive can commit a prefix under a different conversation lock.
#[test]
fn transcript_store_append_many_rejects_mixed_conversations() {
    let root = temp_root("append-many-mixed");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let rows = [
        entry("conv1", 1, TranscriptRole::User),
        entry("conv2", 1, TranscriptRole::Assistant),
    ];
    assert!(store.append_many(&rows).is_err());
    assert!(store.inspect("conv1").is_err());
    assert!(store.inspect("conv2").is_err());
    let _ = fs::remove_dir_all(root);
}

/// A failure after the first durable row has an uncertain outcome; a subsequent
/// identical batch must reconcile the prefix without duplicating its sequence.
#[test]
fn transcript_store_append_many_recovers_after_partial_write() {
    let root = temp_root("append-many-fault-after-first");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let entries = vec![
        entry("conv1", 1, TranscriptRole::User),
        entry("conv1", 2, TranscriptRole::Assistant),
    ];
    store.fail_transcript_append_after_first();
    assert!(store.append_many(&entries).is_err());
    assert_eq!(store.inspect("conv1").unwrap(), vec![entries[0].clone()]);
    store.append_many(&entries).unwrap();
    assert_eq!(store.inspect("conv1").unwrap(), entries);
    let _ = fs::remove_dir_all(root);
}

/// A readable row written before an interrupted sync cannot be acknowledged
/// until its file and derived summary have been repaired under the same lock.
#[test]
fn transcript_store_append_many_recovers_before_sync() {
    let root = temp_root("append-many-fault-before-sync");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("conv1", 1, TranscriptRole::User);
    store.fail_transcript_append_before_sync();
    assert!(store.append_many(std::slice::from_ref(&row)).is_err());
    assert_eq!(store.inspect("conv1").unwrap(), vec![row.clone()]);
    assert_eq!(store.append_many(std::slice::from_ref(&row)).unwrap(), 0);
    assert_eq!(store.summary("conv1").unwrap().unwrap().entries, 1);
    assert_eq!(store.inspect("conv1").unwrap(), vec![row]);
    let _ = fs::remove_dir_all(root);
}

/// A row synced before summary publication is not acknowledged until retry
/// rebuilds its summary and catalog from the durable transcript contents.
#[test]
fn transcript_store_append_many_recovers_before_summary() {
    let root = temp_root("append-many-fault-before-summary");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("conv1", 1, TranscriptRole::User);
    store.fail_transcript_append_before_summary();
    assert!(store.append_many(std::slice::from_ref(&row)).is_err());
    assert_eq!(store.inspect("conv1").unwrap(), vec![row.clone()]);
    assert_eq!(store.append_many(std::slice::from_ref(&row)).unwrap(), 0);
    assert_eq!(store.summary("conv1").unwrap().unwrap().entries, 1);
    assert_eq!(store.inspect("conv1").unwrap(), vec![row]);
    let _ = fs::remove_dir_all(root);
}

/// A synced transcript and published summary still need an exact catalog
/// repair before the uncertain batch can be acknowledged.
#[test]
fn transcript_store_append_many_recovers_before_catalog() {
    let root = temp_root("append-many-fault-before-catalog");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();
    let row = entry("conv1", 1, TranscriptRole::User);
    store.fail_transcript_append_before_catalog();
    assert!(store.append_many(std::slice::from_ref(&row)).is_err());
    assert_eq!(store.inspect("conv1").unwrap(), vec![row.clone()]);
    assert!(store.catalog_saved_session("conv1").unwrap().is_none());
    assert_eq!(store.append_many(std::slice::from_ref(&row)).unwrap(), 0);
    assert_eq!(
        store
            .catalog_saved_session("conv1")
            .unwrap()
            .unwrap()
            .summary
            .entries,
        1
    );
    assert_eq!(store.inspect("conv1").unwrap(), vec![row]);
    let _ = fs::remove_dir_all(root);
}

/// A delayed acknowledgement for an older batch must not confuse newer rows
/// with the missing prefix or duplicate an already committed sequence.
#[test]
fn transcript_store_append_many_reconciles_before_later_append() {
    let root = temp_root("append-many-late-retry");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let entries = vec![
        entry("conv1", 1, TranscriptRole::User),
        entry("conv1", 2, TranscriptRole::Assistant),
    ];
    store.append_many(&entries).unwrap();
    let later = entry("conv1", 3, TranscriptRole::Tool);
    store.append(&later).unwrap();
    assert_eq!(store.append_many(&entries).unwrap(), 0);
    assert_eq!(
        store.inspect("conv1").unwrap(),
        [entries, vec![later]].concat()
    );
    let _ = fs::remove_dir_all(root);
}

/// Retrying an old receipt after a long non-user suffix must retain the most
/// recent user prompt and the exact durable row count in saved-session metadata.
#[test]
fn transcript_store_replayed_receipt_preserves_middle_prompt_summary() {
    let root = temp_root("append-many-middle-prompt");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("conv1", 1, TranscriptRole::User);
    store.append_many(std::slice::from_ref(&first)).unwrap();
    let mut middle = entry("conv1", 2, TranscriptRole::User);
    middle.content = "latest middle prompt".to_string();
    store.append(&middle).unwrap();
    for sequence in 3..=70 {
        store
            .append(&entry("conv1", sequence, TranscriptRole::Assistant))
            .unwrap();
    }
    let before = store.summary("conv1").unwrap().unwrap();
    assert_eq!(
        before.latest_user_prompt.as_deref(),
        Some("latest middle prompt")
    );
    let raw_path = store.transcript_path("conv1").unwrap();
    let raw_before = fs::read(&raw_path).unwrap();
    fs::remove_file(root.join("conv1").join("summary.json")).unwrap();
    assert_eq!(store.append_many(std::slice::from_ref(&first)).unwrap(), 0);
    assert_eq!(store.summary("conv1").unwrap().unwrap(), before);
    assert_eq!(fs::read(raw_path).unwrap(), raw_before);
    let _ = fs::remove_dir_all(root);
}

/// Verifies deleting one durable entry rewrites the remaining transcript in
/// order, keeps append sequencing contiguous, and refreshes summary metadata.
#[test]
fn transcript_store_deletes_one_entry_and_rebuilds_summary() {
    let root = temp_root("delete-entry");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append_many(&[
            entry("conv1", 1, TranscriptRole::User),
            entry("conv1", 2, TranscriptRole::Tool),
            entry("conv1", 3, TranscriptRole::Assistant),
        ])
        .unwrap();

    assert!(store.delete_entry("conv1", 2).unwrap());
    assert!(!store.delete_entry("conv1", 9).unwrap());

    let inspected = store.inspect("conv1").unwrap();
    assert_eq!(inspected.len(), 2);
    assert_eq!(inspected[0].content, "content 1");
    assert_eq!(inspected[0].sequence, 1);
    assert_eq!(inspected[1].content, "content 3");
    assert_eq!(inspected[1].sequence, 2);
    assert_eq!(store.next_sequence("conv1").unwrap(), 3);

    let summary = store.summary("conv1").unwrap().unwrap();
    assert_eq!(summary.entries, 2);
    assert_eq!(summary.last_turn_id, "turn-3");
    let _ = fs::remove_dir_all(root);
}

/// Verifies transcript content CAS preserves every non-content field, accepts
/// empty content, and refreshes private payload, summary, and catalog state.
#[test]
fn transcript_store_compare_and_swap_entry_content_is_atomic_and_derived_safe() {
    let root = temp_root("entry-content-cas");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();
    let original = entry("conv1", 1, TranscriptRole::User);
    store.append(&original).unwrap();
    let revision = store.transcript_entry_revision(&original).unwrap();

    let result = store
        .compare_and_swap_entry_content("conv1", 1, "%1", &revision, String::new())
        .unwrap();
    let CompareAndSwapTranscriptEntryResult::Updated(updated) = result else {
        panic!("expected transcript entry update, got {result:?}");
    };
    let mut expected = original.clone();
    expected.content.clear();
    assert_eq!(updated, expected);
    assert_eq!(store.inspect("conv1").unwrap(), vec![expected]);
    assert_eq!(store.summary("conv1").unwrap().unwrap().entries, 1);
    assert_eq!(
        store
            .catalog_saved_session("conv1")
            .unwrap()
            .unwrap()
            .summary
            .entries,
        1
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(
            fs::metadata(root.join("conv1").join("history.tsv"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let _ = fs::remove_dir_all(root);
}

/// Verifies stale, deleted, renumbered, and wrong-pane edit targets are
/// rejected without changing the currently persisted transcript entry.
#[test]
fn transcript_store_compare_and_swap_entry_content_fences_conflicts() {
    let root = temp_root("entry-content-cas-conflicts");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let first = entry("conv1", 1, TranscriptRole::User);
    let mut second = entry("conv1", 2, TranscriptRole::Assistant);
    second.pane_id = "%2".to_string();
    store.append_many(&[first.clone(), second.clone()]).unwrap();
    let first_revision = store.transcript_entry_revision(&first).unwrap();

    assert_eq!(
        store
            .compare_and_swap_entry_content(
                "conv1",
                2,
                "%1",
                &store.transcript_entry_revision(&second).unwrap(),
                "wrong pane".to_string(),
            )
            .unwrap(),
        CompareAndSwapTranscriptEntryResult::WrongPane
    );

    let CompareAndSwapTranscriptEntryResult::Updated(changed) = store
        .compare_and_swap_entry_content(
            "conv1",
            1,
            "%1",
            &first_revision,
            "changed once".to_string(),
        )
        .unwrap()
    else {
        panic!("initial transcript CAS should update");
    };
    assert!(matches!(
        store
            .compare_and_swap_entry_content(
                "conv1",
                1,
                "%1",
                &first_revision,
                "stale overwrite".to_string(),
            )
            .unwrap(),
        CompareAndSwapTranscriptEntryResult::Stale { .. }
    ));
    assert_eq!(store.inspect("conv1").unwrap()[0], changed);

    assert!(store.delete_entry("conv1", 1).unwrap());
    assert!(matches!(
        store
            .compare_and_swap_entry_content(
                "conv1",
                1,
                "%2",
                &store.transcript_entry_revision(&second).unwrap(),
                "renumbered overwrite".to_string(),
            )
            .unwrap(),
        CompareAndSwapTranscriptEntryResult::Stale { .. }
    ));
    assert_eq!(
        store
            .compare_and_swap_entry_content(
                "conv1",
                9,
                "%1",
                &first_revision,
                "deleted".to_string(),
            )
            .unwrap(),
        CompareAndSwapTranscriptEntryResult::Deleted
    );
    assert_eq!(store.inspect("conv1").unwrap()[0].content, second.content);
    let _ = fs::remove_dir_all(root);
}

/// Verifies that durable presentation entries are persisted separately from
/// model-facing transcript entries while retaining multiline copy text.
#[test]
fn transcript_store_appends_and_inspects_presentation_entries() {
    let root = temp_root("presentation");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let first = presentation("conv1", 1);
    let second = presentation("conv1", 2);

    store.append_presentation(&first).unwrap();
    store.append_presentation(&second).unwrap();
    let inspected = store.inspect_presentation("conv1").unwrap();
    let next = store.next_presentation_sequence("conv1").unwrap();

    assert_eq!(inspected, vec![first, second]);
    assert_eq!(next, 3);
    assert!(root.join("conv1").join("presentation.tsv").exists());
    assert!(store.inspect("conv1").is_err());
    let _ = fs::remove_dir_all(root);
}

/// Verifies saved-session listing uses the summary sidecar instead of decoding
/// the whole transcript after each conversation append.
///
/// Resume pickers and `/resume --latest` only need bounded metadata. This
/// regression corrupts the durable transcript after the summary sidecar exists;
/// listing must still use the sidecar and avoid the full transcript decode that
/// would otherwise fail before the saved-session picker can render.
#[test]
fn transcript_store_list_uses_summary_sidecar_without_full_decode() {
    let root = temp_root("summary-sidecar");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut first = entry("conv1", 1, TranscriptRole::System);
    first.content = "cwd=/workspace/mezzanine\nproject_root=/workspace".to_string();
    let mut second = entry("conv1", 2, TranscriptRole::System);
    second.content = mez_agent::TranscriptContextEvent::user_event(
        2,
        "user prompt",
        "continue the performance work",
    )
    .unwrap()
    .to_transcript_content();

    store.append(&first).unwrap();
    store.append(&second).unwrap();
    fs::write(
        store.transcript_path("conv1").unwrap(),
        "not a transcript\n",
    )
    .unwrap();

    let summaries = store.list().unwrap();

    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].conversation_id, "conv1");
    assert_eq!(summaries[0].entries, 2);
    assert_eq!(
        summaries[0].directory.as_deref(),
        Some("/workspace/mezzanine")
    );
    assert_eq!(
        summaries[0].latest_user_prompt.as_deref(),
        Some("continue the performance work")
    );
    assert!(store.inspect("conv1").is_err());
    let _ = fs::remove_dir_all(root);
}

/// Verifies bounded summary reconstruction finds a typed initial prompt after
/// a leading session-metadata row when the summary sidecar is unavailable.
///
/// Runtime persistence emits directory metadata before canonical user events.
/// Saved-session recovery must therefore scan its bounded prefix rather than
/// treating the first physical transcript row as the only possible prompt.
#[test]
fn transcript_store_summary_recovers_typed_prompt_after_leading_metadata() {
    let root = temp_root("summary-typed-prefix");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut metadata = entry("conv-typed-prefix", 1, TranscriptRole::System);
    metadata.content = "cwd=/workspace/mezzanine\nproject_root=/workspace".to_string();
    let mut prompt = entry("conv-typed-prefix", 2, TranscriptRole::System);
    prompt.content = mez_agent::TranscriptContextEvent::user_event(
        2,
        "user prompt",
        "restore the canonical initial prompt",
    )
    .unwrap()
    .to_transcript_content();

    store.append(&metadata).unwrap();
    store.append(&prompt).unwrap();
    fs::remove_file(root.join("conv-typed-prefix").join("summary.json")).unwrap();

    let summary = store.summary("conv-typed-prefix").unwrap().unwrap();

    assert_eq!(
        summary.initial_prompt.as_deref(),
        Some("restore the canonical initial prompt")
    );
    assert_eq!(summary.latest_user_prompt, summary.initial_prompt);
    assert_eq!(summary.directory.as_deref(), Some("/workspace/mezzanine"));
    let _ = fs::remove_dir_all(root);
}

/// Verifies bounded summary reconstruction scans past many prompt-boundary
/// records before finding a typed initial prompt when its sidecar is missing.
///
/// Runtime turns may retain more than 64 safe boundary records before their
/// prompt. The fallback remains byte-bounded but must not impose a separate
/// entry-count cutoff that hides a valid saved-session prompt preview.
#[test]
fn transcript_store_summary_recovers_typed_prompt_after_many_boundary_records() {
    let root = temp_root("summary-typed-many-boundaries");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    for sequence in 1..=65 {
        let mut boundary = entry(
            "conv-typed-many-boundaries",
            sequence,
            TranscriptRole::System,
        );
        boundary.content = format!("prompt boundary {sequence}");
        store.append(&boundary).unwrap();
    }
    let mut prompt = entry("conv-typed-many-boundaries", 66, TranscriptRole::System);
    prompt.content = mez_agent::TranscriptContextEvent::user_event(
        66,
        "user prompt",
        "recover the prompt after many boundaries",
    )
    .unwrap()
    .to_transcript_content();
    store.append(&prompt).unwrap();
    fs::remove_file(root.join("conv-typed-many-boundaries").join("summary.json")).unwrap();

    let summary = store
        .summary("conv-typed-many-boundaries")
        .unwrap()
        .unwrap();

    assert_eq!(
        summary.initial_prompt.as_deref(),
        Some("recover the prompt after many boundaries")
    );
    assert_eq!(summary.latest_user_prompt, summary.initial_prompt);
    let _ = fs::remove_dir_all(root);
}

/// Verifies presentation sequence allocation and bounded replay do not decode
/// compressed historical presentation frames.
///
/// Presentation histories can contain large compressed prefixes. Appending a new
/// row and resuming the visible tail should depend on the sequence index and the
/// cleartext tail only, so a corrupt legacy compressed prefix cannot force an
/// O(history) decode on ordinary append/resume paths.
#[test]
fn transcript_store_presentation_index_and_recent_replay_skip_compressed_history() {
    let root = temp_root("presentation-index");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone())
        .with_presentation_compaction_threshold(1024)
        .unwrap();

    store
        .append_presentation(&compacting_presentation("conv1", 1))
        .unwrap();
    fs::write(
        store.presentation_compressed_path("conv1").unwrap(),
        b"not zstd",
    )
    .unwrap();

    assert_eq!(store.next_presentation_sequence("conv1").unwrap(), 2);
    store
        .append_presentation(&presentation("conv1", 2))
        .unwrap();

    let recent = store
        .inspect_recent_presentation("conv1", 10, 1024 * 1024)
        .unwrap();

    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].sequence, 2);
    assert_eq!(store.next_presentation_sequence("conv1").unwrap(), 3);
    assert!(store.inspect_presentation("conv1").is_err());
    let _ = fs::remove_dir_all(root);
}

/// Verifies recent transcript inspection reads only the requested tail entries
/// and reports the next append sequence from that bounded tail.
///
/// Agent prompt assembly only needs recent transcript context. This regression
/// keeps that path independent from full-file reads so an unexpectedly large
/// transcript cannot be copied into memory just to find the latest entries.
#[test]
fn transcript_store_inspects_recent_entries_and_next_sequence_from_tail() {
    let root = temp_root("recent-tail");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    for sequence in 1..=12 {
        store
            .append(&entry("conv1", sequence, TranscriptRole::User))
            .unwrap();
    }

    let recent = store.inspect_recent("conv1", 2, 256).unwrap();
    let next_sequence = store.next_sequence("conv1").unwrap();

    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].sequence, 11);
    assert_eq!(recent[1].sequence, 12);
    assert_eq!(next_sequence, 13);
    let _ = fs::remove_dir_all(root);
}

/// Verifies retention applies inclusive age expiry before count enforcement,
/// includes named active sessions, protects live ids, and exempts archives.
#[test]
fn transcript_store_enforces_age_then_count_retention() {
    let root = temp_root("saved-session-retention");
    let _ = fs::remove_dir_all(&root);
    let mut store = AgentTranscriptStore::new(root.clone());
    store
        .set_saved_session_retention_policy(super::SavedSessionRetentionPolicy {
            max_active_sessions: 3,
            retention_days: 1,
        })
        .unwrap();
    let now = 200_000;
    let cutoff = now - 24 * 60 * 60;
    for (conversation_id, created_at) in [
        ("named-at-cutoff", cutoff),
        ("archived-old", cutoff - 1),
        ("protected-old", cutoff - 1),
        ("count-old", cutoff + 1),
        ("count-middle", cutoff + 2),
        ("count-new", cutoff + 3),
    ] {
        let mut transcript_entry = entry(conversation_id, 1, TranscriptRole::User);
        transcript_entry.created_at_unix_seconds = created_at;
        store.append(&transcript_entry).unwrap();
    }
    store
        .name_session("named-at-cutoff", "Named but expiring", cutoff, None, false)
        .unwrap();
    store.archive_session("archived-old", cutoff + 10).unwrap();
    let protected = ["PROTECTED-old".to_string()].into_iter().collect();

    let report = store
        .enforce_saved_session_retention(now, &protected)
        .unwrap();

    assert_eq!(
        report.deleted_conversation_ids,
        vec!["named-at-cutoff", "count-old"]
    );
    assert!(report.failures.is_empty());
    assert!(store.saved_session("named-at-cutoff").unwrap().is_none());
    assert!(store.saved_session("count-old").unwrap().is_none());
    assert!(store.saved_session("protected-old").unwrap().is_some());
    assert_eq!(
        store
            .saved_session("archived-old")
            .unwrap()
            .unwrap()
            .archived_at_unix_seconds,
        Some(cutoff + 10)
    );
    assert!(store.saved_session("count-middle").unwrap().is_some());
    assert!(store.saved_session("count-new").unwrap().is_some());
    let _ = fs::remove_dir_all(root);
}

/// Verifies names are durable independent metadata, merge with transcript
/// summaries, support zero-entry conversations, and disappear on deletion.
#[test]
fn transcript_store_persists_and_merges_named_sessions() {
    let root = temp_root("named-sessions");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("with-history", 1, TranscriptRole::User))
        .unwrap();

    store
        .name_session(
            "with-history",
            "  Release investigation  ",
            20,
            Some("/repo".to_string()),
            false,
        )
        .unwrap();
    store
        .name_session("empty-session", "Empty but durable", 30, None, false)
        .unwrap();

    let reopened = AgentTranscriptStore::new(root.clone());
    let sessions = reopened.saved_sessions().unwrap();
    let with_history = sessions
        .iter()
        .find(|session| session.summary.conversation_id == "with-history")
        .unwrap();
    assert_eq!(with_history.name.as_deref(), Some("Release investigation"));
    assert_eq!(with_history.summary.entries, 1);
    let empty = sessions
        .iter()
        .find(|session| session.summary.conversation_id == "empty-session")
        .unwrap();
    assert_eq!(empty.name.as_deref(), Some("Empty but durable"));
    assert_eq!(empty.summary.entries, 0);
    assert_eq!(empty.summary.last_created_at_unix_seconds, 30);

    assert!(reopened.delete("empty-session").unwrap());
    assert!(reopened.named_session("empty-session").unwrap().is_none());
    assert_eq!(reopened.saved_sessions().unwrap().len(), 1);
    let _ = fs::remove_dir_all(root);
}

/// Reads one catalog row's preferred-name flag for test assertions.
fn catalog_name_preferred(store: &AgentTranscriptStore, conversation_id: &str) -> i64 {
    let connection = Connection::open(store.catalog_path()).unwrap();
    connection
        .query_row(
            "SELECT name_preferred FROM saved_conversations WHERE conversation_id = ?1",
            [conversation_id],
            |row| row.get(0),
        )
        .unwrap()
}

/// Verifies ephemeral and durable names round-trip through the bounded naming
/// index while only the durable name is preferred by picker ranking.
#[test]
fn transcript_store_round_trips_ephemeral_and_durable_names() {
    let root = temp_root("ephemeral-named-sessions");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("durable-name", 1, TranscriptRole::User))
        .unwrap();
    store
        .append(&entry("ephemeral-name", 1, TranscriptRole::User))
        .unwrap();
    store
        .name_session("durable-name", "Durable title", 20, None, false)
        .unwrap();
    store
        .name_session("ephemeral-name", "Ephemeral title", 21, None, true)
        .unwrap();

    let reopened = AgentTranscriptStore::new(root.clone());
    let durable = reopened.named_session("durable-name").unwrap().unwrap();
    assert!(!durable.ephemeral);
    assert_eq!(durable.name, "Durable title");
    let ephemeral = reopened.named_session("ephemeral-name").unwrap().unwrap();
    assert!(ephemeral.ephemeral);
    assert_eq!(ephemeral.name, "Ephemeral title");
    let flags = reopened
        .named_sessions()
        .unwrap()
        .into_iter()
        .map(|session| (session.conversation_id, session.ephemeral))
        .collect::<Vec<_>>();
    assert_eq!(
        flags,
        vec![
            ("durable-name".to_string(), false),
            ("ephemeral-name".to_string(), true)
        ]
    );
    assert_eq!(catalog_name_preferred(&reopened, "durable-name"), 1);
    assert_eq!(catalog_name_preferred(&reopened, "ephemeral-name"), 0);

    // An ephemeral name is still a real name for display and lookup.
    let rows = reopened.saved_sessions().unwrap();
    let row = rows
        .iter()
        .find(|session| session.summary.conversation_id == "ephemeral-name")
        .unwrap();
    assert_eq!(row.name.as_deref(), Some("Ephemeral title"));
    let _ = fs::remove_dir_all(root);
}

/// Verifies named-session records written before the ephemeral flag existed
/// decode as durable preferred names on the import and rebuild paths.
#[test]
fn transcript_store_decodes_legacy_named_sessions_as_durable() {
    let root = temp_root("legacy-named-sessions");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("legacy-name", 1, TranscriptRole::User))
        .unwrap();
    fs::write(
        root.join("named-sessions.json"),
        r#"{"version":1,"sessions":[{"conversation_id":"legacy-name","name":"Legacy title","named_at_unix_seconds":30,"directory":"/legacy"}]}"#,
    )
    .unwrap();

    store.initialize(100).unwrap();

    let session = store.named_session("legacy-name").unwrap().unwrap();
    assert!(!session.ephemeral);
    assert_eq!(session.name, "Legacy title");
    assert_eq!(session.directory.as_deref(), Some("/legacy"));
    assert_eq!(store.named_sessions().unwrap().len(), 1);
    assert_eq!(catalog_name_preferred(&store, "legacy-name"), 1);

    store.rebuild_catalog(101).unwrap();

    assert_eq!(catalog_name_preferred(&store, "legacy-name"), 1);
    let _ = fs::remove_dir_all(root);
}

/// Verifies a plain assignment promotes a previous ephemeral name back to the
/// durable preferred partition and that clearing resets the preference.
#[test]
fn transcript_store_promotes_ephemeral_names_back_to_durable() {
    let root = temp_root("ephemeral-name-promotion");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("promoted-name", 1, TranscriptRole::User))
        .unwrap();
    store
        .name_session("promoted-name", "Ephemeral title", 20, None, true)
        .unwrap();
    assert!(
        store
            .named_session("promoted-name")
            .unwrap()
            .unwrap()
            .ephemeral
    );
    assert_eq!(catalog_name_preferred(&store, "promoted-name"), 0);

    store
        .name_session("promoted-name", "Durable title", 21, None, false)
        .unwrap();
    let promoted = store.named_session("promoted-name").unwrap().unwrap();
    assert!(!promoted.ephemeral);
    assert_eq!(promoted.name, "Durable title");
    assert_eq!(catalog_name_preferred(&store, "promoted-name"), 1);

    assert!(store.clear_session_name("promoted-name").unwrap());
    let connection = Connection::open(store.catalog_path()).unwrap();
    let cleared: (Option<String>, Option<i64>, i64) = connection
        .query_row(
            "SELECT name, named_at, name_preferred FROM saved_conversations
             WHERE conversation_id = 'promoted-name'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(cleared, (None, None, 1));
    drop(connection);
    let _ = fs::remove_dir_all(root);
}

/// Verifies count ties use UUID order and one failed candidate does not prevent
/// independent later deletions in the same retention pass.
#[test]
fn transcript_store_retention_orders_ties_and_reports_partial_failures() {
    let root = temp_root("saved-session-retention-failures");
    let _ = fs::remove_dir_all(&root);
    let mut store = AgentTranscriptStore::new(root.clone());
    store
        .set_saved_session_retention_policy(super::SavedSessionRetentionPolicy {
            max_active_sessions: 1,
            retention_days: 365,
        })
        .unwrap();
    for conversation_id in ["fail", "middle", "new"] {
        let mut transcript_entry = entry(conversation_id, 1, TranscriptRole::User);
        transcript_entry.created_at_unix_seconds = 100;
        store.append(&transcript_entry).unwrap();
    }
    fs::remove_file(root.join(".conversation-locks/fail.lock")).unwrap();
    fs::create_dir(root.join(".conversation-locks/fail.lock")).unwrap();

    let report = store
        .enforce_saved_session_retention(101, &BTreeSet::new())
        .unwrap();

    assert_eq!(report.deleted_conversation_ids, vec!["middle", "new"]);
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures[0].conversation_id, "fail");
    assert!(store.saved_session("fail").unwrap().is_some());
    assert!(store.saved_session("middle").unwrap().is_none());
    assert!(store.saved_session("new").unwrap().is_none());
    let _ = fs::remove_dir_all(root);
}

/// Verifies invalid names are rejected before the name index is mutated.
#[test]
fn transcript_store_rejects_invalid_session_names() {
    let root = temp_root("invalid-session-names");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());

    assert!(store.name_session("conv", "   ", 1, None, false).is_err());
    assert!(
        store
            .name_session("conv", "line\nbreak", 1, None, false)
            .is_err()
    );
    assert!(
        store
            .name_session("conv", &"x".repeat(81), 1, None, false)
            .is_err()
    );
    assert!(store.named_sessions().unwrap().is_empty());
    let _ = fs::remove_dir_all(root);
}

/// Verifies that async transcript and shared prompt-history writes use the same
/// durable layout and decoding behavior as the synchronous store API.
#[tokio::test]
async fn transcript_store_async_appends_entries_and_prompt_history() {
    let root = temp_root("async");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let entries = vec![
        entry("conv1", 1, TranscriptRole::User),
        entry("conv1", 2, TranscriptRole::Assistant),
    ];

    let bytes = store.append_many_async(&entries).await.unwrap();
    assert!(
        store
            .append_prompt_history_async("conv1", "inspect project")
            .await
            .unwrap()
    );
    assert!(
        store
            .append_command_prompt_history_async("list-buffers")
            .await
            .unwrap()
    );
    assert!(
        !store
            .append_command_prompt_history_async("list-buffers")
            .await
            .unwrap()
    );

    let inspected = store.inspect("conv1").unwrap();
    let history = store.prompt_history("conv1").unwrap();
    let command_history = store.command_prompt_history_async().await.unwrap();

    assert!(bytes > 0);
    assert_eq!(inspected, entries);
    assert_eq!(history, vec![String::from("inspect project")]);
    assert_eq!(command_history, vec![String::from("list-buffers")]);
    assert!(root.join("conv1").join("history.tsv").exists());
    assert!(root.join("history.sqlite").exists());
    assert!(!root.join("conv1").join("prompt-history.tsv").exists());
    assert!(!root.join("prompt-history.tsv").exists());
    assert!(!root.join("command-prompt-history.tsv").exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies that forking creates a new conversation identity with copied
/// entries and a replacement creation time.
#[test]
fn transcript_store_forks_conversation_to_fresh_identity() {
    let root = temp_root("fork");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("conv1", 1, TranscriptRole::User))
        .unwrap();
    store
        .append_presentation(&presentation("conv1", 1))
        .unwrap();

    let summary = store.fork("conv1", "conv2", 99).unwrap();
    let forked = store.inspect("conv2").unwrap();
    let forked_presentation = store.inspect_presentation("conv2").unwrap();

    assert_eq!(summary.conversation_id, "conv2");
    assert_eq!(forked[0].conversation_id, "conv2");
    assert_eq!(forked[0].created_at_unix_seconds, 99);
    assert_eq!(forked[0].content, "content 1");
    assert_eq!(forked_presentation[0].conversation_id, "conv2");
    assert_eq!(forked_presentation[0].created_at_unix_seconds, 99);
    assert_eq!(forked_presentation[0].display_lines[0], "mez> hello");

    let _ = fs::remove_dir_all(root);
}

/// Verifies that standard config-root placement uses a parent agent-session
/// directory with one child directory per conversation id.
#[test]
fn transcript_store_under_config_root_uses_session_directories() {
    let config_root = temp_root("config-root");
    let _ = fs::remove_dir_all(&config_root);
    let store = AgentTranscriptStore::under_config_root(config_root.clone());

    store
        .append(&entry("conv1", 1, TranscriptRole::User))
        .unwrap();

    assert_eq!(store.root(), config_root.join("agent-sessions"));
    assert_eq!(
        store.session_dir("conv1").unwrap(),
        config_root.join("agent-sessions").join("conv1")
    );
    assert_eq!(
        store.transcript_path("conv1").unwrap(),
        config_root
            .join("agent-sessions")
            .join("conv1")
            .join("history.tsv")
    );

    let _ = fs::remove_dir_all(config_root);
}

/// Verifies that submitted agent prompts are retained in one shared history
/// database, survive lookup through any conversation, and are not copied by
/// forks.
#[test]
fn transcript_store_persists_prompt_history_in_shared_file() {
    let root = temp_root("prompt-history");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("conv1", 1, TranscriptRole::User))
        .unwrap();
    assert!(store.append_prompt_history("conv1", "list files").unwrap());
    assert!(!store.append_prompt_history("conv1", "list files").unwrap());
    assert!(
        store
            .append_prompt_history("conv1", "build project")
            .unwrap()
    );
    assert!(store.append_prompt_history("conv1", "list files").unwrap());
    assert!(store.append_prompt_history("conv2", "run tests").unwrap());

    let history = vec![
        String::from("list files"),
        String::from("build project"),
        String::from("list files"),
        String::from("run tests"),
    ];
    assert_eq!(store.prompt_history("conv1").unwrap(), history);
    assert_eq!(store.prompt_history("conv2").unwrap(), history);
    assert!(root.join("history.sqlite").exists());
    assert!(!root.join("conv1").join("prompt-history.tsv").exists());
    assert!(!root.join("conv2").join("prompt-history.tsv").exists());
    assert_eq!(store.list().unwrap().len(), 1);

    let fork = store.fork("conv1", "conv3", 99).unwrap();
    assert_eq!(fork.conversation_id, "conv3");
    assert_eq!(store.prompt_history("conv3").unwrap(), history);
    assert!(!root.join("conv3").join("prompt-history.tsv").exists());

    let _ = fs::remove_dir_all(root);
}

/// Verifies pathological prompt history rejects one oversized entry and keeps
/// only the newest aggregate byte-bounded set.
#[test]
fn transcript_store_bounds_and_compacts_pathological_prompt_history() {
    let root = temp_root("prompt-history-bounds");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let oversized = "z".repeat(mez_mux::readline::MAX_READLINE_HISTORY_ENTRY_BYTES + 1);

    assert!(!store.append_prompt_history("conv1", &oversized).unwrap());
    let prompt_bytes = mez_mux::readline::MAX_READLINE_HISTORY_ENTRY_BYTES - 3;
    for index in 0..9 {
        let prompt = format!("{index:02}-{}", "x".repeat(prompt_bytes));
        assert!(store.append_prompt_history("conv1", &prompt).unwrap());
    }

    let history = store.prompt_history("reader").unwrap();
    assert_eq!(history.len(), 4);
    assert!(
        history.iter().map(String::len).sum::<usize>()
            <= mez_mux::readline::MAX_READLINE_HISTORY_BYTES
    );
    assert!(
        history
            .first()
            .is_some_and(|entry| entry.starts_with("05-"))
    );
    assert!(history.last().is_some_and(|entry| entry.starts_with("08-")));
    let connection = rusqlite::Connection::open(root.join("history.sqlite")).unwrap();
    let rows: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM history WHERE scope = 'agent'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 4, "retention keeps only the newest bounded rows");
    drop(connection);

    let _ = fs::remove_dir_all(root);
}

/// Verifies that the temporary per-conversation history layout is imported into
/// the history database once on the first write, in deterministic path order,
/// without deleting the source files or reading legacy rows afterwards.
#[test]
fn transcript_store_imports_isolated_prompt_history_once() {
    let root = temp_root("prompt-history-migration");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("conversation-b")).unwrap();
    fs::create_dir_all(root.join("conversation-a")).unwrap();
    fs::write(
        root.join("prompt-history.tsv"),
        format!(
            "{}\n{}\n",
            encode_prompt_history_entry("shared first").unwrap(),
            encode_prompt_history_entry("shared first").unwrap()
        ),
    )
    .unwrap();
    fs::write(
        root.join("conversation-a").join("prompt-history.tsv"),
        format!(
            "{}\n{}\n{}\n",
            encode_prompt_history_entry("shared first").unwrap(),
            encode_prompt_history_entry("from a").unwrap(),
            encode_prompt_history_entry("from a").unwrap()
        ),
    )
    .unwrap();
    fs::write(
        root.join("conversation-b").join("prompt-history.tsv"),
        format!(
            "{}\n{}\n",
            encode_prompt_history_entry("from a").unwrap(),
            encode_prompt_history_entry("from b").unwrap()
        ),
    )
    .unwrap();
    let store = AgentTranscriptStore::new(root.clone());

    assert_eq!(
        store.prompt_history("current").unwrap(),
        vec![
            String::from("shared first"),
            String::from("from a"),
            String::from("from b"),
        ]
    );
    assert!(
        !root.join("history.sqlite").exists(),
        "a read must not create or migrate the store"
    );
    assert!(
        root.join("conversation-a")
            .join("prompt-history.tsv")
            .exists()
    );

    // The first accepted append imports the legacy rows exactly once.
    assert!(
        store
            .append_prompt_history("current", "after import")
            .unwrap()
    );
    assert!(root.join("history.sqlite").exists());
    fs::write(
        root.join("conversation-a").join("prompt-history.tsv"),
        format!(
            "{}\n",
            encode_prompt_history_entry("late legacy row").unwrap()
        ),
    )
    .unwrap();
    assert_eq!(
        store.prompt_history("other").unwrap(),
        vec![
            String::from("shared first"),
            String::from("from a"),
            String::from("from b"),
            String::from("after import"),
        ]
    );

    let _ = fs::remove_dir_all(root);
}

/// Verifies that overlapping store handles cannot lose accepted shared prompt
/// history entries during the read-modify-rewrite operation.
#[test]
fn transcript_store_serializes_shared_prompt_history_writers() {
    let root = temp_root("prompt-history-concurrency");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let writers = 24;
    let barrier = Arc::new(Barrier::new(writers));
    let handles = (0..writers)
        .map(|index| {
            let store = store.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                store
                    .append_prompt_history(
                        &format!("conversation-{index}"),
                        &format!("prompt-{index}"),
                    )
                    .unwrap();
            })
        })
        .collect::<Vec<_>>();
    for handle in handles {
        handle.join().unwrap();
    }

    let history = store.prompt_history("reader").unwrap();
    assert_eq!(history.len(), writers);
    for index in 0..writers {
        assert!(history.contains(&format!("prompt-{index}")));
    }

    let _ = fs::remove_dir_all(root);
}

/// Verifies that primary command prompt history is stored under its own scope
/// in the shared history database while using the same bounded reload behavior.
#[test]
fn transcript_store_persists_command_prompt_history_in_shared_file() {
    let root = temp_root("command-history");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    assert!(
        store
            .append_prompt_history("conv1", "agent prompt")
            .unwrap()
    );
    assert!(store.append_command_prompt_history("help").unwrap());
    assert!(!store.append_command_prompt_history("help").unwrap());
    assert!(store.append_command_prompt_history("list-buffers").unwrap());
    assert!(store.append_command_prompt_history("help").unwrap());

    assert_eq!(
        store.command_prompt_history().unwrap(),
        vec![
            String::from("help"),
            String::from("list-buffers"),
            String::from("help"),
        ]
    );
    assert_eq!(
        store.prompt_history("conv1").unwrap(),
        vec![String::from("agent prompt")]
    );
    assert!(root.join("history.sqlite").exists());
    assert!(!root.join("prompt-history.tsv").exists());
    assert!(!root.join("command-prompt-history.tsv").exists());
    assert!(!root.join("conv1").join("prompt-history.tsv").exists());

    let _ = fs::remove_dir_all(root);
}

/// Verifies the prompt-history export renders both scopes in the legacy TSV
/// shape, keeps collapsed-paste provenance, and never creates the store.
#[test]
fn transcript_store_exports_prompt_history_without_creating_the_store() {
    let root = temp_root("prompt-history-export");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    assert!(
        store
            .export_prompt_history_tsv_read_only()
            .unwrap()
            .is_none(),
        "an absent store reports nothing to export"
    );
    assert!(
        !root.join("history.sqlite").exists() && !root.join("prompt-history.tsv").exists(),
        "an inspection must not create the store"
    );

    let structured = ReadlineHistoryEntry {
        text: "exported prompt".to_string(),
        collapsed_paste_ranges: vec![ReadlinePasteRange { start: 0, end: 8 }],
    };
    assert!(
        store
            .append_structured_prompt_history("conv", &structured)
            .unwrap()
    );
    assert!(store.append_command_prompt_history("help").unwrap());

    let export = store
        .export_prompt_history_tsv_read_only()
        .unwrap()
        .unwrap();
    assert!(
        export.starts_with("# agent\n"),
        "the export opens the agent section: {export}"
    );
    assert!(
        export.contains("\n# command\n"),
        "the export opens the command section: {export}"
    );
    assert!(
        export.contains(&encode_structured_prompt_history_entry(&structured).unwrap()),
        "the agent row keeps its collapsed-paste provenance: {export}"
    );
    assert!(
        export.contains(&encode_prompt_history_entry("help").unwrap()),
        "the command row renders in the legacy shape: {export}"
    );
    assert!(!root.join("prompt-history.tsv").exists());
    assert!(!root.join("command-prompt-history.tsv").exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies that active agent-session metadata is replaced per Mezzanine
/// session while preserving rows for unrelated sessions.
///
/// Rows written before the pane model identity extension remain valid: the
/// decoder treats the appended selection as absent without shifting older
/// metadata fields.
#[test]
fn agent_session_metadata_decoder_accepts_pre_pane_identity_rows() {
    let metadata = agent_session_metadata("$legacy", "legacy-conversation");
    let encoded = encode_agent_session_metadata(&metadata).unwrap();
    let encoded = pre_native_epoch_metadata(&encoded);
    let (pre_ownership_row, ownership) = encoded.rsplit_once('\t').unwrap();
    assert_eq!(ownership, "false");
    let (pre_recovery_row, recovery) = pre_ownership_row.rsplit_once('\t').unwrap();
    assert_eq!(recovery, "[]");
    let (pre_name_row, name) = pre_recovery_row.rsplit_once('\t').unwrap();
    assert!(name.is_empty());
    let (pre_partition_row, partitions) = pre_name_row
        .rsplit_once('\t')
        .expect("current metadata rows include project partitions");
    assert_eq!(partitions, "[]");
    let (legacy_row, appended_field) = pre_partition_row
        .rsplit_once('\t')
        .expect("current metadata rows include the appended selection field");
    assert!(appended_field.is_empty());

    let legacy_row = legacy_row.replacen(
        "mez-agent-session-metadata/7",
        "mez-agent-session-metadata/1",
        1,
    );
    assert_eq!(
        decode_agent_session_metadata(&legacy_row).unwrap(),
        metadata
    );
}

/// Versioned metadata preserves opaque project partitions and unknown cache
/// counters; inconsistent partitions fail validation rather than rewriting totals.
#[test]
fn agent_session_metadata_round_trips_project_partitions() {
    let mut metadata = agent_session_metadata("$partitions", "partition-conversation");
    let model = mez_agent::ModelTokenUsageKey::new("provider", "model");
    let usage = mez_agent::ModelTokenUsage {
        input_tokens: 7,
        output_tokens: 2,
        ..Default::default()
    };
    metadata.token_usage = usage;
    metadata.token_usage_by_model.insert(model.clone(), usage);
    metadata.project_token_usage = vec![mez_agent::ProjectTokenUsage {
        project_id: Some("12345678-1234-1234-1234-123456789abc".to_string()),
        model,
        usage,
    }];
    let encoded = encode_agent_session_metadata(&metadata).unwrap();
    assert!(encoded.starts_with("mez-agent-session-metadata/9\t"));
    assert_eq!(decode_agent_session_metadata(&encoded).unwrap(), metadata);
    metadata.project_token_usage[0].usage.input_tokens += 1;
    assert!(encode_agent_session_metadata(&metadata).is_err());
}

/// Recovery metadata preserves occurrence IDs, exact display bytes and typed
/// admission evidence. Version-three migration produces no invented receipts;
/// malformed duplicate IDs are rejected rather than silently deduplicated.
#[test]
fn agent_session_metadata_steering_recovery_round_trip_and_v3_migration() {
    use mez_agent::transcript::{SteeringRecoveryReceipt, SteeringRecoveryStatus};
    let mut metadata = agent_session_metadata("$recovery", "recovery-conversation");
    metadata.steering_recovery = vec![SteeringRecoveryReceipt {
        occurrence: Default::default(),
        id: "occurrence".into(),
        acceptance_order: 1,
        turn_id: Some("turn".into()),
        event_sequence: Some(9),
        display: "exact\t雪\r\n\\source".into(),
        status: SteeringRecoveryStatus::Admitted(7),
    }];
    let encoded = encode_agent_session_metadata(&metadata).unwrap();
    assert_eq!(decode_agent_session_metadata(&encoded).unwrap(), metadata);
    let encoded = pre_native_epoch_metadata(&encoded);
    let (pre_ownership, ownership) = encoded.rsplit_once('\t').unwrap();
    assert_eq!(ownership, "false");
    let (legacy, _) = pre_ownership.rsplit_once('\t').unwrap();
    let legacy = legacy.replacen(
        "mez-agent-session-metadata/7",
        "mez-agent-session-metadata/3",
        1,
    );
    let mut expected = metadata.clone();
    expected.steering_recovery.clear();
    assert_eq!(decode_agent_session_metadata(&legacy).unwrap(), expected);
    let mut unordered = metadata.clone();
    unordered.steering_recovery[0].acceptance_order = 9;
    let mut second = unordered.steering_recovery[0].clone();
    second.id = "second-occurrence".into();
    second.acceptance_order = 3;
    unordered.steering_recovery.push(second);
    let encoded = encode_agent_session_metadata(&unordered).unwrap();
    let encoded = pre_native_epoch_metadata(&encoded);
    let (pre_ownership, ownership) = encoded.rsplit_once('\t').unwrap();
    assert_eq!(ownership, "false");
    let (prefix, _) = pre_ownership.rsplit_once('\t').unwrap();
    let mut rows = serde_json::to_value(&unordered.steering_recovery).unwrap();
    for row in rows.as_array_mut().unwrap() {
        row.as_object_mut().unwrap().remove("acceptance_order");
    }
    let legacy = format!(
        "{}\t{}",
        prefix.replacen(
            "mez-agent-session-metadata/7",
            "mez-agent-session-metadata/4",
            1
        ),
        serde_json::to_string(&rows)
            .unwrap()
            .replace('\\', "\\\\")
            .replace('\t', "\\t")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    );
    let migrated = decode_agent_session_metadata(&legacy).unwrap();
    unordered.steering_recovery[0].acceptance_order = 1;
    unordered.steering_recovery[1].acceptance_order = 2;
    assert_eq!(migrated, unordered);
    metadata
        .steering_recovery
        .push(metadata.steering_recovery[0].clone());
    assert!(encode_agent_session_metadata(&metadata).is_err());
}

/// Verifies that active agent-session metadata is replaced per Mezzanine
/// session while preserving rows for unrelated sessions.
#[test]
fn transcript_store_replaces_agent_session_metadata_per_mezzanine_session() {
    let root = temp_root("agent-session-metadata");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let owned_token_usage_key = mez_agent::ModelTokenUsageKey::new("openai", "gpt-fast");
    let owned_token_usage = mez_agent::ModelTokenUsage {
        input_tokens: 100,
        output_tokens: 20,
        reasoning_tokens: 5,
        cached_input_tokens: Some(80),
        cache_write_input_tokens: Some(12),
    };
    let owned = AgentSessionMetadata {
        running_turn_id: Some("turn-1".to_string()),
        transcript_entries: 2,
        log_level: "trace".to_string(),
        pane_model_profile: Some("work".to_string()),
        pane_model_profile_selection: Some(mez_agent::transcript::PaneModelProfileSelection {
            provider: "openai".to_string(),
            model: "gpt-fast".to_string(),
            reasoning_profile: Some("high".to_string()),
            latency_preference: Some("priority".to_string()),
            provider_options: BTreeMap::from([(
                "service_tier".to_string(),
                "priority".to_string(),
            )]),
            capabilities: None,
            model_capabilities: None,
            multimodal_required: None,
            safety_tier: None,
        }),
        planning_enabled: true,
        response_style: Some("concise".to_string()),
        directive: Some("Prefer focused regressions.".to_string()),
        routing_enabled: Some(true),
        root_routing_policy: Some("in-place".to_string()),
        approval_policy: Some("full-access".to_string()),
        pane_permission_preset_override: Some("auto".to_string()),
        pane_approval_policy_override: Some("full-access".to_string()),
        working_directory: Some("/workspace/live".to_string()),
        project_root: Some("/workspace".to_string()),
        token_usage: owned_token_usage,
        token_usage_by_model: BTreeMap::from([(owned_token_usage_key, owned_token_usage)]),
        project_token_usage: Vec::new(),
        context_usage: Some("10%".to_string()),
        context_usage_snapshot: Some(mez_agent::AgentContextUsageSnapshot {
            input_tokens: 100,
            context_window_tokens: 1000,
            cached_input_tokens: Some(80),
        }),
        latest_request_usage: Some(mez_agent::LatestModelRequestUsage {
            model: mez_agent::ModelTokenUsageKey::new("openai", "gpt-fast"),
            usage: owned_token_usage,
        }),
        allowed_actions: Some(
            mez_agent::AllowedActionSet::from_actions([
                mez_agent::AllowedAction::Say,
                mez_agent::AllowedAction::SpawnAgent,
                mez_agent::AllowedAction::ConfigChange,
            ])
            .with_config_change_setting_path_description("persisted test setting paths")
            .with_spawn_agent_sizing(mez_agent::SpawnAgentSizing {
                sizes: vec![mez_agent::SpawnAgentSizeOption {
                    size: "small".to_string(),
                    profile_name: "persisted-small".to_string(),
                    execution_profile: Some(mez_agent::ModelProfile {
                        provider: "test-provider".to_string(),
                        model: "test-model".to_string(),
                        ..Default::default()
                    }),
                    allowed_reasoning_efforts: vec!["low".to_string(), "high".to_string()],
                }],
            }),
        ),
        ..agent_session_metadata("$live", "conv1")
    };
    let foreign = AgentSessionMetadata {
        visibility: "hidden".to_string(),
        transcript_entries: 1,
        ..agent_session_metadata("$other", "foreign")
    };

    assert_eq!(
        store
            .save_agent_session_metadata("$live", std::slice::from_ref(&owned))
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .save_agent_session_metadata("$other", std::slice::from_ref(&foreign))
            .unwrap(),
        1
    );
    let replacement = AgentSessionMetadata {
        conversation_id: "conv2".to_string(),
        running_turn_id: None,
        transcript_entries: 3,
        ..owned.clone()
    };
    assert_eq!(
        store
            .save_agent_session_metadata("$live", std::slice::from_ref(&replacement))
            .unwrap(),
        1
    );

    let live = store.load_agent_session_metadata("$live").unwrap();
    let other = store.load_agent_session_metadata("$other").unwrap();

    assert_eq!(live, vec![replacement]);
    assert_eq!(other, vec![foreign]);
    assert!(store.list().unwrap().is_empty());
    assert!(
        store
            .agent_session_metadata_checkpoint_file("$live")
            .exists()
    );
    assert!(
        store
            .agent_session_metadata_checkpoint_file("$other")
            .exists()
    );
    assert!(!store.agent_session_metadata_file().exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies catalog migration ignores root-owned control TSVs while importing
/// a genuine legacy transcript and preserving each control store unchanged.
///
/// Existing installations normally contain active-session metadata plus shared
/// agent and command prompt histories beside legacy `<conversation-id>.tsv`
/// transcripts. Startup and later exact-row repair must classify those reserved
/// files by ownership rather than attempting to decode them as transcripts.
#[test]
fn transcript_store_catalog_migration_ignores_root_control_tsv_files() {
    let root = temp_root("catalog-root-control-tsv");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let active_metadata = agent_session_metadata("$live", "active-conversation");
    store
        .save_agent_session_metadata("$live", std::slice::from_ref(&active_metadata))
        .unwrap();
    assert!(
        store
            .append_prompt_history("active-conversation", "inspect the migration")
            .unwrap()
    );
    assert!(store.append_command_prompt_history("list-buffers").unwrap());
    let legacy = entry("legacy", 1, TranscriptRole::User);
    fs::write(
        root.join("legacy.tsv"),
        format!("{}\n", encode_transcript_entry(&legacy).unwrap()),
    )
    .unwrap();

    store.initialize(100).unwrap();

    assert!(store.catalog_saved_session("legacy").unwrap().is_some());
    for reserved_id in [
        "active-agent-sessions",
        "command-prompt-history",
        "prompt-history",
    ] {
        assert!(store.catalog_saved_session(reserved_id).unwrap().is_none());
        assert!(store.saved_session(reserved_id).unwrap().is_none());
    }
    assert_eq!(
        store.load_agent_session_metadata("$live").unwrap(),
        vec![active_metadata]
    );
    assert_eq!(
        store.prompt_history("active-conversation").unwrap(),
        vec![String::from("inspect the migration")]
    );
    assert_eq!(
        store.command_prompt_history().unwrap(),
        vec![String::from("list-buffers")]
    );
    assert!(root.join(".catalog-migrated-v1").is_file());
    let _ = fs::remove_dir_all(root);
}

/// An old marker cannot certify a replacement database after a failed import.
/// The startup hold protects the damaged source even when no pane claims it.
#[test]
fn transcript_store_catalog_partial_initial_import_retries_retained_refusal() {
    let root = temp_root("catalog-partial-initial");
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();
    fs::remove_file(store.catalog_path()).unwrap();
    let healthy = entry("healthy", 1, TranscriptRole::User);
    fs::write(
        root.join("healthy.tsv"),
        format!("{}\n", encode_transcript_entry(&healthy).unwrap()),
    )
    .unwrap();
    let torn = root.join("torn.tsv");
    fs::write(&torn, b"torn fixture row").unwrap();

    assert!(store.initialize(101).is_err());
    assert!(!store.catalog_status().migration_complete);
    let refusals = store
        .initialize_for_initial_startup(102, &std::collections::BTreeSet::from(["torn"]))
        .unwrap();
    assert_eq!(
        refusals.keys().map(String::as_str).collect::<Vec<_>>(),
        ["torn"]
    );
    store.retain_startup_refusal("torn").unwrap();

    let reopened = AgentTranscriptStore::new(root.clone());
    let refusals = reopened
        .initialize_for_initial_startup(103, &Default::default())
        .unwrap();
    assert!(refusals.contains_key("torn"));
    let status = reopened.catalog_status();
    assert!(status.integrity_ok && !status.migration_complete);
    assert!(reopened.catalog_saved_session("healthy").unwrap().is_some());
    assert!(reopened.catalog_saved_session("torn").unwrap().is_none());
    assert!(reopened.rebuild_catalog(104).is_err());
    assert_eq!(fs::read(&torn).unwrap(), b"torn fixture row");
    fs::remove_dir_all(root).unwrap();
}

/// A valid prefix must not hide invalid UTF-8 in a later row's content.
#[test]
fn transcript_store_catalog_refuses_invalid_utf8_in_tail_only() {
    let root = temp_root("catalog-invalid-tail");
    fs::create_dir_all(&root).unwrap();
    let store = AgentTranscriptStore::new(root.clone());
    let mut first = entry("bad-tail", 1, TranscriptRole::User);
    first.content = "a".repeat(2 * 1024 * 1024);
    let mut raw = encode_transcript_entry(&first).unwrap().into_bytes();
    raw.push(b'\n');
    let mut second = entry("bad-tail", 2, TranscriptRole::User);
    second.content = "x".into();
    let mut tail = encode_transcript_entry(&second).unwrap().into_bytes();
    assert_eq!(*tail.last().unwrap(), b'x');
    *tail.last_mut().unwrap() = 0xff;
    raw.extend(tail);
    raw.push(b'\n');
    let path = root.join("bad-tail.tsv");
    fs::write(&path, &raw).unwrap();

    let refusals = store
        .initialize_for_initial_startup(100, &std::collections::BTreeSet::from(["bad-tail"]))
        .unwrap();
    assert!(refusals.contains_key("bad-tail"));
    assert!(!store.catalog_status().migration_complete);
    assert!(store.catalog_saved_session("bad-tail").unwrap().is_none());
    assert!(store.rebuild_catalog(101).is_err());
    assert_eq!(fs::read(path).unwrap(), raw);
    fs::remove_dir_all(root).unwrap();
}

/// Verifies that transcript TSV escaping preserves newlines and tabs across an
/// encode/decode round trip.
#[test]
fn transcript_entry_round_trips_escaped_content() {
    let original = TranscriptEntry {
        content: "line one\nline\ttwo".to_string(),
        ..entry("conv1", 1, TranscriptRole::Tool)
    };

    let decoded = decode_transcript_entry(&encode_transcript_entry(&original).unwrap()).unwrap();

    assert_eq!(decoded, original);
}

/// NUL-bearing output uses a versioned escape on disk and recovers its exact
/// content while older transcript rows retain their existing grammar.
#[test]
fn transcript_entry_round_trips_control_bearing_content() {
    let original = TranscriptEntry {
        content: "before\0after\\0\nline".to_string(),
        ..entry("conv1", 1, TranscriptRole::Tool)
    };
    let encoded = encode_transcript_entry(&original).unwrap();
    assert!(encoded.starts_with("mez-agent-transcript/2\t"));
    assert!(!encoded.contains('\0'));
    assert_eq!(decode_transcript_entry(&encoded).unwrap(), original);
    assert!(
        decode_transcript_entry(
            &encoded.replace("mez-agent-transcript/2", "mez-agent-transcript/1")
        )
        .is_err()
    );
}

/// Verifies v2 prompt-history rows preserve multiple UTF-8-aligned pasted
/// ranges while legacy v1 rows load as literal text with no invented provenance.
#[test]
fn prompt_history_codec_preserves_v2_ranges_and_loads_v1_literally() {
    let text = format!("typed {} middle {} end", "a".repeat(1100), "界".repeat(400));
    let first_start = "typed ".len();
    let second_start = first_start + 1100 + " middle ".len();
    let entry = ReadlineHistoryEntry {
        text: text.clone(),
        collapsed_paste_ranges: vec![
            ReadlinePasteRange {
                start: first_start,
                end: first_start + 1100,
            },
            ReadlinePasteRange {
                start: second_start,
                end: second_start + "界".len() * 400,
            },
        ],
    };

    let encoded = encode_structured_prompt_history_entry(&entry).unwrap();
    assert_eq!(
        decode_structured_prompt_history_entry(&encoded).unwrap(),
        entry
    );

    let legacy = format!("mez-agent-prompt-history/1\t{}", "z".repeat(1200));
    let decoded_legacy = decode_structured_prompt_history_entry(&legacy).unwrap();
    assert_eq!(decoded_legacy.text, "z".repeat(1200));
    assert!(decoded_legacy.collapsed_paste_ranges.is_empty());
    assert_eq!(decoded_legacy.rendered(), decoded_legacy.text);
}

/// Verifies both durable readline histories retain collapsed-paste ranges
/// across store reconstruction and replace duplicate raw-text metadata with
/// the newest submitted representation.
#[test]
fn transcript_store_round_trips_structured_agent_and_command_history() {
    let root = temp_root("structured-prompt-history");
    let _ = fs::remove_dir_all(&root);
    let raw = format!("before {} after", "p".repeat(1200));
    let literal = ReadlineHistoryEntry::literal(raw.clone());
    let structured = ReadlineHistoryEntry {
        text: raw.clone(),
        collapsed_paste_ranges: vec![ReadlinePasteRange {
            start: "before ".len(),
            end: "before ".len() + 1200,
        }],
    };
    let store = AgentTranscriptStore::new(root.clone());

    assert!(
        store
            .append_structured_prompt_history("conv", &literal)
            .unwrap()
    );
    assert!(
        store
            .append_structured_prompt_history("conv", &structured)
            .unwrap()
    );
    assert!(
        store
            .append_structured_command_prompt_history(&structured)
            .unwrap()
    );

    let reopened = AgentTranscriptStore::new(root.clone());
    assert_eq!(
        reopened.structured_prompt_history("conv").unwrap(),
        vec![structured.clone()]
    );
    assert_eq!(
        reopened.structured_command_prompt_history().unwrap(),
        vec![structured]
    );
    assert_eq!(reopened.prompt_history("conv").unwrap(), vec![raw]);

    let _ = fs::remove_dir_all(root);
}

/// Verifies first initialization imports every supported saved-session layout
/// into the private catalog without moving or deleting source payloads.
///
/// Existing installations can contain current directory sessions, legacy
/// root-level transcripts, presentation-only histories, subagents, and named
/// conversations with no payload. The one-time migration must preserve their
/// discovery metadata and prefer a directory payload over a duplicate legacy
/// transcript for the same durable identity.
#[test]
fn transcript_store_catalog_migrates_existing_session_metadata() {
    let root = temp_root("catalog-migration");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());

    let mut current = entry("current", 1, TranscriptRole::User);
    current.content = "project_root=/workspace/current\nship the catalog".to_string();
    store.append(&current).unwrap();
    store
        .save_subagent_conversation_contract(
            "current",
            mez_agent::SubagentSessionLineage {
                parent_agent_id: "agent-%1".to_string(),
                root_agent_id: "agent-%1".to_string(),
                depth: 1,
                display_name: "current child".to_string(),
                terminal: false,
            },
            mez_agent::AllowedActionSet::say_only(),
        )
        .unwrap();
    store
        .name_session("current", "Current session", 40, None, false)
        .unwrap();
    store
        .append_presentation(&presentation("presentation-only", 1))
        .unwrap();
    store
        .name_session(
            "presentation-only",
            "Presentation only",
            41,
            Some("/workspace/presentation".to_string()),
            false,
        )
        .unwrap();
    store
        .name_session("named-empty", "No payload yet", 42, None, false)
        .unwrap();

    let legacy = entry("legacy", 1, TranscriptRole::User);
    fs::write(
        root.join("legacy.tsv"),
        format!("{}\n", encode_transcript_entry(&legacy).unwrap()),
    )
    .unwrap();
    store
        .append(&entry("duplicate", 1, TranscriptRole::User))
        .unwrap();
    let duplicate_legacy = entry("duplicate", 1, TranscriptRole::Assistant);
    fs::write(
        root.join("duplicate.tsv"),
        format!("{}\n", encode_transcript_entry(&duplicate_legacy).unwrap()),
    )
    .unwrap();

    store.initialize(100).unwrap();

    let current = store.catalog_saved_session("current").unwrap().unwrap();
    assert_eq!(current.name.as_deref(), Some("Current session"));
    assert_eq!(
        current.conversation_kind,
        mez_agent::AgentConversationKind::Subagent
    );
    assert_eq!(current.summary.directory.as_deref(), None);
    let presentation = store
        .catalog_saved_session("presentation-only")
        .unwrap()
        .unwrap();
    assert_eq!(presentation.summary.entries, 0);
    assert_eq!(presentation.summary.last_turn_id, "turn-1");
    assert_eq!(
        presentation.summary.directory.as_deref(),
        Some("/workspace/presentation")
    );
    let named_empty = store.catalog_saved_session("named-empty").unwrap().unwrap();
    assert_eq!(named_empty.summary.entries, 0);
    assert_eq!(named_empty.summary.last_created_at_unix_seconds, 42);

    let connection = Connection::open(store.catalog_path()).unwrap();
    let records: i64 = connection
        .query_row("SELECT COUNT(*) FROM saved_conversations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(records, 5);
    let legacy_layout: String = connection
        .query_row(
            "SELECT payload_layout FROM saved_conversations WHERE conversation_id = 'legacy'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_layout, "legacy-tsv");
    let duplicate_layout: String = connection
        .query_row(
            "SELECT payload_layout FROM saved_conversations WHERE conversation_id = 'duplicate'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(duplicate_layout, "directory");
    let presentation_flags: (i64, i64) = connection
        .query_row(
            "SELECT has_transcript, has_presentation FROM saved_conversations
             WHERE conversation_id = 'presentation-only'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(presentation_flags, (0, 1));
    drop(connection);

    assert!(root.join("current").join("history.tsv").exists());
    assert!(root.join("legacy.tsv").exists());
    assert!(root.join("duplicate.tsv").exists());
    assert!(root.join("named-sessions.json").exists());
    assert!(root.join(".catalog-migrated-v1").exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies later startups preserve dual-written catalog metadata, while
/// deleting only the database causes retained sidecars to be imported again.
///
/// The marker makes ordinary startup bounded. The database itself remains
/// disposable, so losing it must recover catalog rows without touching saved
/// transcript payloads.
#[test]
fn transcript_store_catalog_restart_is_bounded_and_missing_database_recovers() {
    let root = temp_root("catalog-restart");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("before-migration", 1, TranscriptRole::User))
        .unwrap();
    store.initialize(100).unwrap();

    store
        .name_session("after-migration", "Not reimported", 101, None, false)
        .unwrap();
    store.initialize(102).unwrap();
    assert_eq!(
        store
            .catalog_saved_session("after-migration")
            .unwrap()
            .unwrap()
            .name
            .as_deref(),
        Some("Not reimported")
    );

    fs::remove_file(store.catalog_path()).unwrap();
    store.initialize(103).unwrap();
    assert!(
        store
            .catalog_saved_session("before-migration")
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store
            .catalog_saved_session("after-migration")
            .unwrap()
            .unwrap()
            .name
            .as_deref(),
        Some("Not reimported")
    );
    assert!(root.join("before-migration").join("history.tsv").exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies the catalog schema, indexes, integrity check, and private Unix
/// permissions are installed on an empty transcript root.
#[test]
fn transcript_store_catalog_initializes_private_indexed_schema() {
    let root = temp_root("catalog-schema");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());

    store.initialize(100).unwrap();

    let connection = Connection::open(store.catalog_path()).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 4);
    let quick_check: String = connection
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(quick_check, "ok");
    let indexes: Vec<String> = connection
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'index' AND tbl_name = 'saved_conversations'
             ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        indexes
            .iter()
            .any(|name| name == "saved_conversations_latest_root")
    );
    assert!(
        indexes
            .iter()
            .any(|name| name == "saved_conversations_picker")
    );
    assert!(
        indexes
            .iter()
            .any(|name| name == "saved_conversations_pruning")
    );
    drop(connection);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(store.catalog_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let _ = fs::remove_dir_all(root);
}

/// Verifies a schema-v1 catalog is upgraded in place with nullable archive
/// metadata while preserving every existing active saved-conversation row.
#[test]
fn transcript_store_catalog_migrates_v1_rows_to_active_v2_rows() {
    let root = temp_root("catalog-v1-v2-migration");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let store = AgentTranscriptStore::new(root.clone());
    let connection = Connection::open(store.catalog_path()).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE saved_conversations (
                 conversation_id TEXT PRIMARY KEY NOT NULL,
                 conversation_kind TEXT NOT NULL DEFAULT 'root',
                 name TEXT,
                 named_at INTEGER,
                 entry_count INTEGER NOT NULL DEFAULT 0,
                 first_created_at INTEGER NOT NULL,
                 last_created_at INTEGER NOT NULL,
                 last_turn_id TEXT NOT NULL DEFAULT '',
                 agent_id TEXT NOT NULL DEFAULT '',
                 pane_id TEXT NOT NULL DEFAULT '',
                 directory TEXT,
                 initial_prompt TEXT,
                 latest_user_prompt TEXT,
                 has_transcript INTEGER NOT NULL DEFAULT 0,
                 has_presentation INTEGER NOT NULL DEFAULT 0,
                 payload_layout TEXT NOT NULL DEFAULT 'directory',
                 catalog_updated_at INTEGER NOT NULL
             );
             INSERT INTO saved_conversations (
                 conversation_id, conversation_kind, entry_count,
                 first_created_at, last_created_at, last_turn_id,
                 agent_id, pane_id, latest_user_prompt, has_transcript,
                 payload_layout, catalog_updated_at
             ) VALUES (
                 'legacy-active', 'root', 1, 10, 20, 'turn-1',
                 'agent', '%1', 'legacy prompt', 1, 'directory', 20
             );
             PRAGMA user_version = 1;",
        )
        .unwrap();
    drop(connection);
    fs::write(root.join(".catalog-migrated-v1"), b"complete\n").unwrap();

    store.initialize(100).unwrap();

    let connection = Connection::open(store.catalog_path()).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 4);
    let lifecycle: (Option<i64>, Option<i64>, Option<String>) = connection
        .query_row(
            "SELECT archived_at, archive_compressed_bytes, archive_sha256
             FROM saved_conversations WHERE conversation_id = 'legacy-active'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(lifecycle, (None, None, None));
    let _ = fs::remove_dir_all(root);
}

/// Verifies v3 catalog migration resolves existing directories to the nearest
/// Git root, leaves missing directories unscoped, and retains saved CWDs.
#[test]
fn transcript_store_catalog_migrates_v3_project_scope() {
    let root = temp_root("catalog-v3-project-scope");
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("a")).unwrap();
    fs::create_dir_all(repo.join("b")).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    let store = AgentTranscriptStore::new(root.join("sessions"));
    fs::create_dir_all(store.root()).unwrap();
    let connection = Connection::open(store.catalog_path()).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE saved_conversations (
        conversation_id TEXT PRIMARY KEY, directory TEXT, conversation_kind TEXT,
        name TEXT, name_preferred INTEGER, entry_count INTEGER,
        first_created_at INTEGER, last_created_at INTEGER, last_turn_id TEXT,
        agent_id TEXT, pane_id TEXT, initial_prompt TEXT, latest_user_prompt TEXT,
        has_transcript INTEGER, has_presentation INTEGER, payload_layout TEXT,
        archived_at INTEGER, archive_compressed_bytes INTEGER, archive_sha256 TEXT,
        catalog_updated_at INTEGER);
        PRAGMA user_version = 3;",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO saved_conversations
        (conversation_id, directory, conversation_kind, name_preferred, entry_count,
         first_created_at, last_created_at, last_turn_id, agent_id, pane_id,
         latest_user_prompt, has_transcript, has_presentation, payload_layout, catalog_updated_at)
        VALUES ('saved', ?1, 'root', 1, 1, 10, 20, 'turn-1', 'agent', '%1',
                'prompt', 1, 0, 'directory', 20)",
            [repo.join("a").to_string_lossy().as_ref()],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO saved_conversations
        (conversation_id, directory, conversation_kind, name_preferred, entry_count,
         first_created_at, last_created_at, last_turn_id, agent_id, pane_id,
         latest_user_prompt, has_transcript, has_presentation, payload_layout, catalog_updated_at)
        VALUES ('missing', '/unavailable/mez-test-project', 'root', 1, 1,
                10, 20, 'turn-1', 'agent', '%1', 'prompt', 1, 0, 'directory', 20)",
            [],
        )
        .unwrap();
    drop(connection);
    fs::write(store.root().join(".catalog-migrated-v1"), b"complete\n").unwrap();
    store.initialize(100).unwrap();
    let connection = Connection::open(store.catalog_path()).unwrap();
    let saved: (String, Option<String>) = connection.query_row(
        "SELECT directory, project_root FROM saved_conversations WHERE conversation_id = 'saved'",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(saved.0, repo.join("a").to_string_lossy());
    assert_eq!(saved.1.as_deref(), Some(repo.to_string_lossy().as_ref()));
    let missing: Option<String> = connection
        .query_row(
            "SELECT project_root FROM saved_conversations WHERE conversation_id = 'missing'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(missing, None);
    let page = store
        .query_saved_sessions(&SavedSessionQuery {
            lifecycle: SavedSessionLifecycleFilter::Active,
            directory: None,
            project_root: saved.1,
            include_subagents: false,
            require_latest_user_prompt: true,
            search: None,
            anchor: None,
            limit: 10,
        })
        .unwrap();
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(
        page.sessions[0].summary.directory.as_deref(),
        Some(saved.0.as_str())
    );
    drop(connection);
    let _ = fs::remove_dir_all(root);
}

/// Verifies a readable catalog from a future release fails closed rather than
/// being overwritten or downgraded during startup initialization.
#[test]
fn transcript_store_catalog_rejects_future_schema_versions() {
    let root = temp_root("catalog-future-schema");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let store = AgentTranscriptStore::new(root.clone());
    let connection = Connection::open(store.catalog_path()).unwrap();
    connection.pragma_update(None, "user_version", 5).unwrap();
    drop(connection);

    let error = store.initialize(100).unwrap_err();

    assert_eq!(
        error.kind(),
        crate::error::TranscriptStoreErrorKind::InvalidState
    );
    assert!(error.message().contains("newer than supported version 4"));
    let error = store
        .initialize_for_initial_startup(101, &Default::default())
        .unwrap_err();
    assert!(error.message().contains("newer than supported version 4"));
    let connection = Connection::open(store.catalog_path()).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 5);
    let _ = fs::remove_dir_all(root);
}

/// Verifies startup recognizes an unreadable SQLite file, preserves it as the
/// rebuild backup, and reconstructs the catalog from retained session files.
///
/// Catalog corruption must not make durable transcripts unavailable or cause
/// payload cleanup. Only explicit SQLite corruption classes trigger this
/// recovery path; readable future schemas remain protected by the preceding
/// regression.
#[test]
fn transcript_store_catalog_recovers_from_corrupt_database() {
    let root = temp_root("catalog-corruption");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("recoverable", 1, TranscriptRole::User))
        .unwrap();
    store.initialize(100).unwrap();

    fs::write(store.catalog_path(), b"not a sqlite database").unwrap();
    let _ = fs::remove_file(format!("{}-wal", store.catalog_path().display()));
    let _ = fs::remove_file(format!("{}-shm", store.catalog_path().display()));

    store.initialize(101).unwrap();

    assert!(
        store
            .catalog_saved_session("recoverable")
            .unwrap()
            .is_some()
    );
    assert_eq!(
        fs::read(root.join(".catalog.sqlite3.backup")).unwrap(),
        b"not a sqlite database"
    );
    assert!(root.join("recoverable").join("history.tsv").exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies an explicit rebuild replaces divergent catalog contents from the
/// retained filesystem snapshot and keeps the prior valid database as backup.
#[test]
fn transcript_store_catalog_explicit_rebuild_restores_metadata() {
    let root = temp_root("catalog-explicit-rebuild");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("restore-me", 1, TranscriptRole::User))
        .unwrap();
    store.initialize(100).unwrap();

    let connection = Connection::open(store.catalog_path()).unwrap();
    connection
        .execute("DELETE FROM saved_conversations", [])
        .unwrap();
    drop(connection);
    assert!(store.catalog_saved_session("restore-me").unwrap().is_none());

    store.rebuild_catalog(101).unwrap();

    assert!(store.catalog_saved_session("restore-me").unwrap().is_some());
    assert!(root.join(".catalog.sqlite3.backup").exists());
    assert!(root.join("restore-me").join("history.tsv").exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies catalog discovery and repair exclude a version-one child sidecar
/// that lacks the durable delegation contract while retaining healthy roots.
///
/// Version-one child records cannot prove lineage or action authority and must
/// therefore remain unresumable, but one stale sidecar must not block ordinary
/// saved-session listing or reconstruction for unrelated conversations.
#[test]
fn transcript_store_catalog_skips_legacy_subagent_without_durable_contract() {
    let root = temp_root("catalog-legacy-subagent-contract");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("healthy-root", 1, TranscriptRole::User))
        .unwrap();
    store
        .append(&entry("legacy-child", 1, TranscriptRole::User))
        .unwrap();
    fs::write(
        root.join("legacy-child").join("metadata.json"),
        b"{\"version\":1,\"conversation_kind\":\"subagent\"}\n",
    )
    .unwrap();

    store.initialize(100).unwrap();
    assert!(
        store
            .catalog_saved_session("healthy-root")
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .catalog_saved_session("legacy-child")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.conversation_kind("legacy-child").unwrap(),
        mez_agent::AgentConversationKind::Subagent
    );
    assert_eq!(
        store.conversation_subagent_lineage("legacy-child").unwrap(),
        None
    );
    assert_eq!(
        store.conversation_allowed_actions("legacy-child").unwrap(),
        None
    );

    store.rebuild_catalog(101).unwrap();
    assert!(
        store
            .catalog_saved_session("healthy-root")
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .catalog_saved_session("legacy-child")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fs::read_to_string(root.join("legacy-child").join("metadata.json")).unwrap(),
        "{\"version\":1,\"conversation_kind\":\"subagent\"}\n"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies healthy catalog startup does not enumerate every indexed sidecar,
/// exact access fail-closes a newly incomplete legacy child without deleting
/// catalog state, and the retention pass reclaims the unreachable row.
#[test]
fn transcript_store_catalog_healthy_startup_defers_legacy_child_quarantine_to_exact_access() {
    let root = temp_root("catalog-indexed-legacy-subagent-contract");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("healthy-root", 1, TranscriptRole::User))
        .unwrap();
    store
        .append(&entry("indexed-legacy-child", 1, TranscriptRole::User))
        .unwrap();
    store.initialize(100).unwrap();
    assert!(
        store
            .catalog_saved_session("indexed-legacy-child")
            .unwrap()
            .is_some()
    );
    fs::write(
        root.join("indexed-legacy-child").join("metadata.json"),
        b"{\"version\":1,\"conversation_kind\":\"subagent\"}\n",
    )
    .unwrap();

    store.initialize(101).unwrap();

    assert!(
        store
            .catalog_saved_session("healthy-root")
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .catalog_saved_session("indexed-legacy-child")
            .unwrap()
            .is_some(),
        "healthy startup must not enumerate every catalog sidecar"
    );
    assert!(
        store
            .saved_session("indexed-legacy-child")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .catalog_saved_session("indexed-legacy-child")
            .unwrap()
            .is_some(),
        "a read must not delete the unresumable legacy child's catalog row"
    );
    store
        .enforce_saved_session_retention(102, &BTreeSet::from(["INDEXED-legacy-child".into()]))
        .unwrap();
    assert!(
        store
            .catalog_saved_session("indexed-legacy-child")
            .unwrap()
            .is_some()
    );
    store
        .enforce_saved_session_retention(102, &BTreeSet::new())
        .unwrap();
    assert!(
        store
            .catalog_saved_session("indexed-legacy-child")
            .unwrap()
            .is_none(),
        "the retention pass reclaims the unresumable legacy child"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies the latest-root walk skips an unresumable row that sorts first.
///
/// Reads no longer delete the rows they cannot resume, so the walk itself must
/// make progress: the indexed query re-selects the same newest row on every
/// call, and a root-indexed row whose sidecar later became a version-one child
/// document would otherwise spin `/resume --latest` forever. The cursor must
/// advance past the unresumable row and still return the newest resumable root,
/// without deleting the row it skipped.
#[test]
fn transcript_store_latest_root_session_skips_unresumable_legacy_child() {
    let root = temp_root("latest-root-unresumable-child");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("healthy-root", 1, TranscriptRole::User))
        .unwrap();
    store
        .append(&entry("stale-legacy-child", 9, TranscriptRole::User))
        .unwrap();
    store.initialize(100).unwrap();
    assert!(
        store
            .catalog_saved_session("stale-legacy-child")
            .unwrap()
            .is_some(),
        "the child is indexed as a root row before its sidecar changes"
    );
    fs::write(
        root.join("stale-legacy-child").join("metadata.json"),
        b"{\"version\":1,\"conversation_kind\":\"subagent\"}\n",
    )
    .unwrap();

    let latest = store
        .latest_root_session()
        .unwrap()
        .expect("the healthy root stays resumable behind the skipped row");
    assert_eq!(latest.summary.conversation_id, "healthy-root");
    assert!(
        store.saved_session("stale-legacy-child").unwrap().is_none(),
        "the stale child is not resumable"
    );
    assert!(
        store
            .catalog_saved_session("stale-legacy-child")
            .unwrap()
            .is_some(),
        "skipping a row must not delete it"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies the durable agent model identity round-trips through the sidecar and
/// that a sidecar written before the field existed still reads as no identity.
///
/// The identity is what a restart restores, so it must survive a write/read pair
/// with its selection intact, and legacy sidecars must stay readable instead of
/// failing the whole record decode.
#[test]
fn transcript_store_round_trips_agent_model_profile_identity() {
    let root = temp_root("agent-model-profile-identity");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("child", 1, TranscriptRole::User))
        .unwrap();
    assert_eq!(store.conversation_model_identity("child").unwrap(), None);

    let selection = crate::AgentModelProfileSelection {
        provider: "deepseek".to_string(),
        model: "deepseek-flash".to_string(),
        reasoning_profile: Some("max".to_string()),
        latency_preference: None,
        provider_options: std::collections::BTreeMap::new(),
        capabilities: None,
        model_capabilities: None,
        multimodal_required: None,
        safety_tier: None,
    };
    store
        .save_conversation_model_identity("child", "deepseek-flash:max", Some(&selection))
        .unwrap();
    let (name, restored) = store
        .conversation_model_identity("child")
        .unwrap()
        .expect("identity should round-trip");
    assert_eq!(name, "deepseek-flash:max");
    assert_eq!(restored, Some(selection));

    fs::create_dir_all(root.join("legacy")).unwrap();
    fs::write(
        root.join("legacy").join("metadata.json"),
        b"{\"version\":2,\"conversation_kind\":\"root\"}\n",
    )
    .unwrap();
    assert_eq!(store.conversation_model_identity("legacy").unwrap(), None);
    assert_eq!(
        store.conversation_kind("legacy").unwrap(),
        mez_agent::AgentConversationKind::Root
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies ordinary metadata mutations update the catalog only after their
/// filesystem payload or compatibility sidecar has been persisted.
///
/// Phase-two discovery reads SQLite directly, so transcript appends,
/// presentation-only sessions, conversation-kind changes, entry rewrites,
/// naming, name clearing, and deletion must remain visible without a rebuild.
#[test]
fn transcript_store_catalog_dual_writes_session_mutations() {
    let root = temp_root("catalog-dual-writes");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();

    store
        .append(&entry("conversation", 1, TranscriptRole::User))
        .unwrap();
    store
        .append(&entry("conversation", 2, TranscriptRole::Assistant))
        .unwrap();
    store
        .save_subagent_conversation_contract(
            "conversation",
            mez_agent::SubagentSessionLineage {
                parent_agent_id: "agent-%1".to_string(),
                root_agent_id: "agent-%1".to_string(),
                depth: 1,
                display_name: "catalogued child".to_string(),
                terminal: false,
            },
            mez_agent::AllowedActionSet::say_only(),
        )
        .unwrap();
    store
        .name_session(
            "conversation",
            "Catalogued",
            30,
            Some("/repo".to_string()),
            false,
        )
        .unwrap();
    store
        .append_presentation(&presentation("presentation-only", 1))
        .unwrap();

    let conversation = store
        .catalog_saved_session("conversation")
        .unwrap()
        .unwrap();
    assert_eq!(conversation.summary.entries, 2);
    assert_eq!(conversation.name.as_deref(), Some("Catalogued"));
    assert_eq!(
        conversation.conversation_kind,
        mez_agent::AgentConversationKind::Subagent
    );
    let presentation_only = store
        .catalog_saved_session("presentation-only")
        .unwrap()
        .unwrap();
    assert_eq!(presentation_only.summary.entries, 0);
    assert_eq!(presentation_only.summary.last_turn_id, "turn-1");

    assert!(store.delete_entry("conversation", 2).unwrap());
    assert_eq!(
        store
            .catalog_saved_session("conversation")
            .unwrap()
            .unwrap()
            .summary
            .entries,
        1
    );
    assert!(store.clear_session_name("conversation").unwrap());
    assert!(
        store
            .catalog_saved_session("conversation")
            .unwrap()
            .unwrap()
            .name
            .is_none()
    );

    store
        .name_session("conversation", "Keep empty", 31, None, false)
        .unwrap();
    assert!(store.delete_entry("conversation", 1).unwrap());
    let named_empty = store
        .catalog_saved_session("conversation")
        .unwrap()
        .unwrap();
    assert_eq!(named_empty.summary.entries, 0);
    assert_eq!(named_empty.name.as_deref(), Some("Keep empty"));

    assert!(store.delete("conversation").unwrap());
    assert!(
        store
            .catalog_saved_session("conversation")
            .unwrap()
            .is_none()
    );

    store
        .name_session("name-only", "Temporary", 32, None, false)
        .unwrap();
    assert!(store.clear_session_name("name-only").unwrap());
    assert!(store.catalog_saved_session("name-only").unwrap().is_none());
    let _ = fs::remove_dir_all(root);
}

/// Verifies a presentation append repairs missing catalog name metadata from
/// the retained compatibility sidecar without replaying the presentation log.
#[test]
fn transcript_store_catalog_presentation_repair_recovers_name_sidecar() {
    let root = temp_root("catalog-presentation-name-repair");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();
    store
        .name_session(
            "presentation",
            "Named presentation",
            31,
            Some("/repo".to_string()),
            false,
        )
        .unwrap();

    let connection = Connection::open(store.catalog_path()).unwrap();
    connection
        .execute(
            "DELETE FROM saved_conversations WHERE conversation_id = 'presentation'",
            [],
        )
        .unwrap();
    drop(connection);

    store
        .append_presentation(&presentation("presentation", 1))
        .unwrap();

    let repaired = store
        .catalog_saved_session("presentation")
        .unwrap()
        .unwrap();
    assert_eq!(repaired.name.as_deref(), Some("Named presentation"));
    assert_eq!(repaired.summary.directory.as_deref(), Some("/repo"));
    let _ = fs::remove_dir_all(root);
}

/// Verifies exact lookup repairs a missing row from one session's retained
/// files and removes a stale row whose payload disappeared.
///
/// The repair path must be UUID-local: an unrelated malformed sibling must not
/// be parsed or prevent the requested conversation from being recovered.
#[test]
fn transcript_store_catalog_exact_lookup_repairs_missing_and_stale_rows() {
    let root = temp_root("catalog-exact-repair");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();
    store
        .append(&entry("repair-me", 1, TranscriptRole::User))
        .unwrap();
    fs::create_dir_all(root.join("unrelated")).unwrap();
    fs::write(root.join("unrelated").join("metadata.json"), b"not json\n").unwrap();

    let connection = Connection::open(store.catalog_path()).unwrap();
    connection
        .execute(
            "DELETE FROM saved_conversations WHERE conversation_id = 'repair-me'",
            [],
        )
        .unwrap();
    drop(connection);

    let repaired = store.saved_session("repair-me").unwrap().unwrap();
    assert_eq!(repaired.summary.entries, 1);
    assert!(store.catalog_saved_session("repair-me").unwrap().is_some());

    fs::remove_dir_all(root.join("repair-me")).unwrap();
    assert!(store.saved_session("repair-me").unwrap().is_none());
    assert!(store.catalog_saved_session("repair-me").unwrap().is_none());
    let _ = fs::remove_dir_all(root);
}

/// Verifies latest lookup uses activity ordering, excludes subagents, and
/// advances past a stale newest root row without scanning all session files.
#[test]
fn transcript_store_catalog_latest_root_skips_subagents_and_stale_rows() {
    let root = temp_root("catalog-latest-root");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();

    let mut older_root = entry("older-root", 1, TranscriptRole::User);
    older_root.created_at_unix_seconds = 10;
    let mut newest_subagent = entry("newest-subagent", 1, TranscriptRole::User);
    newest_subagent.created_at_unix_seconds = 30;
    let mut stale_root = entry("stale-root", 1, TranscriptRole::User);
    stale_root.created_at_unix_seconds = 20;
    store.append(&older_root).unwrap();
    store.append(&newest_subagent).unwrap();
    store
        .save_subagent_conversation_contract(
            "newest-subagent",
            mez_agent::SubagentSessionLineage {
                parent_agent_id: "agent-%1".to_string(),
                root_agent_id: "agent-%1".to_string(),
                depth: 1,
                display_name: "newest child".to_string(),
                terminal: false,
            },
            mez_agent::AllowedActionSet::say_only(),
        )
        .unwrap();
    store.append(&stale_root).unwrap();
    fs::remove_dir_all(root.join("stale-root")).unwrap();

    let latest = store.latest_root_session().unwrap().unwrap();
    assert_eq!(latest.summary.conversation_id, "older-root");
    assert!(store.catalog_saved_session("stale-root").unwrap().is_none());
    let _ = fs::remove_dir_all(root);
}

/// Verifies an interactive catalog read remains fast while another writer
/// holds the catalog in WAL mode.
///
/// Picker reads and prefix completion run inside the serialized runtime actor,
/// so a contended writer must not park key handling behind a database write
/// transaction when opening a catalog that already has the current schema.
#[test]
fn transcript_store_interactive_catalog_read_stays_fast_during_writer() {
    let root = temp_root("interactive-catalog-busy");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root);
    store.initialize(100).unwrap();
    let query = SavedSessionQuery {
        lifecycle: SavedSessionLifecycleFilter::Active,
        directory: None,
        project_root: None,
        include_subagents: false,
        require_latest_user_prompt: false,
        search: None,
        anchor: None,
        limit: 1,
    };
    store
        .query_saved_sessions(&query)
        .expect("an uncontended interactive read should succeed");

    let catalog = super::catalog::catalog_path(&store);
    let holder = Connection::open(&catalog).unwrap();
    holder
        .busy_timeout(std::time::Duration::from_millis(0))
        .unwrap();
    holder.execute_batch("BEGIN IMMEDIATE;").unwrap();

    let started = std::time::Instant::now();
    let page = store
        .query_saved_sessions(&query)
        .expect("a WAL reader should coexist with a catalog writer");
    let elapsed = started.elapsed();
    assert!(page.sessions.is_empty());
    assert!(
        elapsed < std::time::Duration::from_millis(900),
        "interactive reads must use the short budget: elapsed={elapsed:?}"
    );
    holder.execute_batch("ROLLBACK;").unwrap();
}

/// Verifies a durable catalog mutation waits for a brief active writer instead
/// of inheriting the interactive picker-read busy budget.
///
/// Checkpoints and transcript writes must preserve their durable update after
/// short SQLite contention, while picker reads remain separately fail-fast.
#[test]
fn transcript_store_catalog_mutation_waits_for_brief_writer_contention() {
    let root = temp_root("catalog-mutation-waits-for-writer");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();

    let catalog = super::catalog::catalog_path(&store);
    let writer_ready = Arc::new(Barrier::new(2));
    let writer_ready_for_thread = writer_ready.clone();
    let writer = thread::spawn(move || {
        let holder = Connection::open(catalog).unwrap();
        holder
            .busy_timeout(std::time::Duration::from_millis(0))
            .unwrap();
        holder.execute_batch("BEGIN IMMEDIATE;").unwrap();
        writer_ready_for_thread.wait();
        thread::sleep(std::time::Duration::from_millis(300));
        holder.execute_batch("ROLLBACK;").unwrap();
    });
    writer_ready.wait();

    store
        .append(&entry("mutation-waits", 1, TranscriptRole::User))
        .expect("durable catalog mutation should wait for the active writer");
    writer.join().unwrap();
    assert!(
        store
            .catalog_saved_session("mutation-waits")
            .unwrap()
            .is_some()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies ordinary catalog mutations serialize behind the cross-process
/// writer lock before opening SQLite, rather than racing a second writer.
#[test]
fn transcript_store_catalog_mutation_waits_for_advisory_writer_lock() {
    let root = temp_root("catalog-mutation-waits-for-advisory-writer");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();

    let lock_path = root.join(".catalog-migration.lock");
    let writer = spawn_catalog_lock_holder(&lock_path, false, std::time::Duration::from_millis(75));

    let started_at = std::time::Instant::now();
    store
        .append(&entry("mutation-waits-for-lock", 1, TranscriptRole::User))
        .expect("catalog mutation should wait for the active advisory writer");
    assert!(
        started_at.elapsed() >= std::time::Duration::from_millis(25),
        "catalog mutation unexpectedly bypassed the cross-process writer lock"
    );
    wait_for_catalog_lock_holder(writer);
    assert!(
        store
            .catalog_saved_session("mutation-waits-for-lock")
            .unwrap()
            .is_some()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies ordinary mutations retain their production lock budget in tests.
/// A brief writer exceeding the former 100 ms fixture override must release
/// normally before the durable append proceeds, without bypassing exclusion.
#[test]
fn transcript_store_catalog_mutation_uses_standard_lock_budget() {
    let root = temp_root("catalog-standard-lock-budget");
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();
    let writer = spawn_catalog_lock_holder(
        &root.join(".catalog-migration.lock"),
        false,
        std::time::Duration::from_millis(250),
    );
    let result = store.append(&entry("standard-lock-budget", 1, TranscriptRole::User));
    wait_for_catalog_lock_holder(writer);
    result.expect(
        "ordinary mutations must retain the production lock wait, not a 100ms fixture budget",
    );
    assert!(
        store
            .catalog_saved_session("standard-lock-budget")
            .unwrap()
            .is_some()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies ordinary catalog mutations exclude another process holding shared
/// advisory ownership, rather than treating the lock as reader-compatible.
#[test]
fn transcript_store_catalog_mutation_waits_for_advisory_reader_lock() {
    let root = temp_root("catalog-mutation-waits-for-advisory-reader");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();

    let lock_path = root.join(".catalog-migration.lock");
    let reader = spawn_catalog_lock_holder(&lock_path, true, std::time::Duration::from_millis(75));

    let started_at = std::time::Instant::now();
    store
        .append(&entry(
            "mutation-waits-for-reader-lock",
            1,
            TranscriptRole::User,
        ))
        .expect("catalog mutation should wait for shared advisory ownership");
    assert!(
        started_at.elapsed() >= std::time::Duration::from_millis(25),
        "catalog mutation unexpectedly bypassed shared advisory ownership"
    );
    wait_for_catalog_lock_holder(reader);
    assert!(
        store
            .catalog_saved_session("mutation-waits-for-reader-lock")
            .unwrap()
            .is_some()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies archiving waits for a brief SQLite writer instead of using the
/// interactive picker-read budget for its catalog record lookup.
#[test]
fn transcript_store_archive_waits_for_brief_writer_contention() {
    let root = temp_root("archive-waits-for-writer");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("archive-waits", 1, TranscriptRole::User))
        .unwrap();

    let catalog = super::catalog::catalog_path(&store);
    let writer_ready = Arc::new(Barrier::new(2));
    let writer_ready_for_thread = writer_ready.clone();
    let writer = thread::spawn(move || {
        let holder = Connection::open(catalog).unwrap();
        holder
            .busy_timeout(std::time::Duration::from_millis(0))
            .unwrap();
        holder.execute_batch("BEGIN IMMEDIATE;").unwrap();
        writer_ready_for_thread.wait();
        thread::sleep(std::time::Duration::from_millis(300));
        holder.execute_batch("ROLLBACK;").unwrap();
    });
    writer_ready.wait();

    store
        .archive_session("archive-waits", 100)
        .expect("archive should wait for the active catalog writer");
    writer.join().unwrap();
    assert!(root.join("archived/archive-waits.tar.zst").is_file());
    let _ = fs::remove_dir_all(root);
}

/// Verifies retention deletion waits for a brief SQLite writer instead of
/// reporting the interactive picker-read busy diagnostic.
#[test]
fn transcript_store_retention_waits_for_brief_writer_contention() {
    let root = temp_root("retention-waits-for-writer");
    let _ = fs::remove_dir_all(&root);
    let mut store = AgentTranscriptStore::new(root.clone());
    store
        .set_saved_session_retention_policy(super::SavedSessionRetentionPolicy {
            max_active_sessions: 1,
            retention_days: 1,
        })
        .unwrap();
    let mut expired = entry("retention-waits", 1, TranscriptRole::User);
    expired.created_at_unix_seconds = 1;
    store.append(&expired).unwrap();

    let catalog = super::catalog::catalog_path(&store);
    let writer_ready = Arc::new(Barrier::new(2));
    let writer_ready_for_thread = writer_ready.clone();
    let writer = thread::spawn(move || {
        let holder = Connection::open(catalog).unwrap();
        holder
            .busy_timeout(std::time::Duration::from_millis(0))
            .unwrap();
        holder.execute_batch("BEGIN IMMEDIATE;").unwrap();
        writer_ready_for_thread.wait();
        thread::sleep(std::time::Duration::from_millis(300));
        holder.execute_batch("ROLLBACK;").unwrap();
    });
    writer_ready.wait();

    let report = store
        .enforce_saved_session_retention(24 * 60 * 60 + 1, &BTreeSet::new())
        .expect("retention should wait for the active catalog writer");
    writer.join().unwrap();
    assert_eq!(report.deleted_conversation_ids, ["retention-waits"]);
    assert!(report.failures.is_empty(), "{report:?}");
    let _ = fs::remove_dir_all(root);
}

/// Verifies an interactive catalog read surfaces the retryable busy diagnostic
/// when the exclusive migration lock is already held.
///
/// The interactive lock budget is independent of the database busy wait: a
/// reader that cannot take the shared migration lock within the short budget
/// must report the same retryable message instead of waiting for the startup
/// timeout.
#[test]
fn transcript_store_interactive_catalog_read_fails_fast_when_lock_held() {
    let root = temp_root("interactive-catalog-lock-busy");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root);
    store.initialize(100).unwrap();
    let query = SavedSessionQuery {
        lifecycle: SavedSessionLifecycleFilter::Active,
        directory: None,
        project_root: None,
        include_subagents: false,
        require_latest_user_prompt: false,
        search: None,
        anchor: None,
        limit: 1,
    };
    store
        .query_saved_sessions(&query)
        .expect("an uncontended interactive read should succeed");

    let lock_path = super::catalog::catalog_path(&store)
        .parent()
        .expect("catalog lives under the store root")
        .join(".catalog-migration.lock");
    // Separate open-file descriptions conflict even within this process.
    // Retain ownership until both reads finish instead of racing a timed child.
    let lock_holder = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    rustix::fs::flock(&lock_holder, rustix::fs::FlockOperation::LockExclusive).unwrap();

    let error = store
        .query_saved_sessions(&query)
        .expect_err("a locked interactive read must fail");
    assert!(
        error.message().contains("saved-session catalog is busy"),
        "{}",
        error.message()
    );
    let detail_error = store
        .saved_session("018f6b3a-1b2c-7000-9000-cafebabefeed")
        .expect_err("a locked detail read must fail");
    assert!(
        detail_error
            .message()
            .contains("saved-session catalog is busy"),
        "{}",
        detail_error.message()
    );
    drop(lock_holder);
    store.query_saved_sessions(&query).unwrap();
    let _ = fs::remove_dir_all(store.root());
}

/// Verifies completion is bounded and root-only, while picker pages retain
/// deterministic named-first ordering across forward, backward, and last-page
/// keyset boundaries.
///
/// Equal activity timestamps exercise the conversation-id tie-breaker. The
/// completion assertion includes a named zero-entry root and excludes a newer
/// delegated child so discovery semantics do not depend on transcript rows.
#[test]
fn transcript_store_catalog_bounds_completion_and_keyset_pages() {
    let root = temp_root("catalog-keyset-pages");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();

    for (conversation_id, created_at, content) in [
        ("named-a", 20, "cwd=/repo/a\nalpha needle"),
        ("named-b", 20, "cwd=/repo/a\nbeta needle"),
        ("unnamed-a", 30, "cwd=/repo/b\ngamma"),
        ("unnamed-b", 10, "cwd=/repo/b\ndelta"),
        ("root-prefix", 40, "completion root"),
        ("root-child", 50, "completion child"),
    ] {
        let mut transcript_entry = entry(conversation_id, 1, TranscriptRole::User);
        transcript_entry.created_at_unix_seconds = created_at;
        transcript_entry.content = content
            .split_once('\n')
            .map_or(content, |(_, text)| text)
            .to_string();
        store.append(&transcript_entry).unwrap();
        if let Some((directory, _)) = content.split_once('\n') {
            let mut context = entry(conversation_id, 2, TranscriptRole::System);
            context.created_at_unix_seconds = created_at;
            context.content = directory.to_string();
            store.append(&context).unwrap();
        }
    }
    store
        .name_session("named-a", "Named A", 20, None, false)
        .unwrap();
    store
        .name_session("named-b", "Named B", 20, None, false)
        .unwrap();
    store
        .name_session("root-zero", "Zero entry", 60, None, false)
        .unwrap();
    store
        .save_subagent_conversation_contract(
            "root-child",
            mez_agent::SubagentSessionLineage {
                parent_agent_id: "agent-%1".to_string(),
                root_agent_id: "agent-%1".to_string(),
                depth: 1,
                display_name: "root child".to_string(),
                terminal: false,
            },
            mez_agent::AllowedActionSet::say_only(),
        )
        .unwrap();

    let completion_ids = store
        .root_session_completions("root-", 2)
        .unwrap()
        .into_iter()
        .map(|session| session.summary.conversation_id)
        .collect::<Vec<_>>();
    assert_eq!(completion_ids, vec!["root-zero", "root-prefix"]);

    let query = SavedSessionQuery {
        lifecycle: SavedSessionLifecycleFilter::Active,
        directory: None,
        project_root: None,
        include_subagents: false,
        require_latest_user_prompt: true,
        search: None,
        anchor: None,
        limit: 2,
    };
    let first = store.query_saved_sessions(&query).unwrap().sessions;
    assert_eq!(
        first
            .iter()
            .map(|session| session.summary.conversation_id.as_str())
            .collect::<Vec<_>>(),
        vec!["named-a", "named-b"]
    );

    let second = store
        .query_saved_sessions(&SavedSessionQuery {
            anchor: Some(SavedSessionPageAnchor::After(
                SavedSessionCursor::from_session(first.last().unwrap()),
            )),
            ..query.clone()
        })
        .unwrap()
        .sessions;
    assert_eq!(
        second
            .iter()
            .map(|session| session.summary.conversation_id.as_str())
            .collect::<Vec<_>>(),
        vec!["root-prefix", "unnamed-a"]
    );

    let previous = store
        .query_saved_sessions(&SavedSessionQuery {
            anchor: Some(SavedSessionPageAnchor::Before(
                SavedSessionCursor::from_session(second.first().unwrap()),
            )),
            ..query.clone()
        })
        .unwrap()
        .sessions;
    assert_eq!(previous, first);

    let last = store
        .query_saved_sessions(&SavedSessionQuery {
            anchor: Some(SavedSessionPageAnchor::Last),
            ..query.clone()
        })
        .unwrap()
        .sessions;
    assert_eq!(
        last.iter()
            .map(|session| session.summary.conversation_id.as_str())
            .collect::<Vec<_>>(),
        vec!["unnamed-a", "unnamed-b"]
    );

    let filtered = store
        .query_saved_sessions(&SavedSessionQuery {
            directory: Some("/repo/a".to_string()),
            search: Some("NEEDLE".to_string()),
            anchor: None,
            limit: 10,
            ..query
        })
        .unwrap()
        .sessions;
    assert_eq!(
        filtered
            .iter()
            .map(|session| session.summary.conversation_id.as_str())
            .collect::<Vec<_>>(),
        vec!["named-a", "named-b"]
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies picker keyset pages rank durable names first and order ephemeral
/// names with unnamed rows by recency, without a gap or repeat at boundaries.
#[test]
fn transcript_store_picker_pages_exclude_ephemeral_names_from_the_named_rank() {
    let root = temp_root("catalog-ephemeral-picker-order");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    for (conversation_id, created_at) in [
        ("durable-new", 50),
        ("durable-old", 40),
        ("ephemeral-new", 30),
        ("ephemeral-old", 20),
        ("unnamed-new", 10),
    ] {
        let mut transcript_entry = entry(conversation_id, 1, TranscriptRole::User);
        transcript_entry.created_at_unix_seconds = created_at;
        store.append(&transcript_entry).unwrap();
    }
    for (conversation_id, name, ephemeral) in [
        ("durable-new", "Durable new", false),
        ("durable-old", "Durable old", false),
        ("ephemeral-new", "Ephemeral new", true),
        ("ephemeral-old", "Ephemeral old", true),
    ] {
        store
            .name_session(conversation_id, name, 60, None, ephemeral)
            .unwrap();
    }

    let query = SavedSessionQuery {
        lifecycle: SavedSessionLifecycleFilter::Active,
        directory: None,
        project_root: None,
        include_subagents: false,
        require_latest_user_prompt: false,
        search: None,
        anchor: None,
        limit: 2,
    };
    let page = |anchor: Option<SavedSessionPageAnchor>| {
        store
            .query_saved_sessions(&SavedSessionQuery {
                anchor,
                ..query.clone()
            })
            .unwrap()
            .sessions
    };
    let ids = |sessions: &[super::SavedAgentSession]| {
        sessions
            .iter()
            .map(|session| session.summary.conversation_id.clone())
            .collect::<Vec<_>>()
    };
    // An ephemeral name still carries a name, so its keyset rank comes from the
    // preferred-name expression rather than from name presence.
    let ephemeral_cursor = |session: &super::SavedAgentSession| SavedSessionCursor {
        named: false,
        last_created_at_unix_seconds: session.summary.last_created_at_unix_seconds,
        first_created_at_unix_seconds: session.summary.first_created_at_unix_seconds,
        conversation_id: session.summary.conversation_id.clone(),
    };

    let first = page(None);
    assert_eq!(ids(&first), vec!["durable-new", "durable-old"]);

    let second = page(Some(SavedSessionPageAnchor::After(
        SavedSessionCursor::from_session(first.last().unwrap()),
    )));
    assert_eq!(ids(&second), vec!["ephemeral-new", "ephemeral-old"]);

    let backwards = page(Some(SavedSessionPageAnchor::Before(ephemeral_cursor(
        second.first().unwrap(),
    ))));
    assert_eq!(ids(&backwards), vec!["durable-new", "durable-old"]);

    let third = page(Some(SavedSessionPageAnchor::After(ephemeral_cursor(
        second.last().unwrap(),
    ))));
    assert_eq!(ids(&third), vec!["unnamed-new"]);

    let third_backwards = page(Some(SavedSessionPageAnchor::Before(
        SavedSessionCursor::from_session(third.first().unwrap()),
    )));
    assert_eq!(
        ids(&third_backwards),
        vec!["ephemeral-new", "ephemeral-old"]
    );

    let mut seen = Vec::new();
    for sessions in [&first, &second, &third] {
        seen.extend(ids(sessions));
    }
    assert_eq!(
        seen,
        vec![
            "durable-new",
            "durable-old",
            "ephemeral-new",
            "ephemeral-old",
            "unnamed-new"
        ]
    );
    assert!(
        page(Some(SavedSessionPageAnchor::After(
            SavedSessionCursor::from_session(third.last().unwrap())
        )))
        .is_empty()
    );
    assert!(
        page(Some(SavedSessionPageAnchor::Before(
            SavedSessionCursor::from_session(first.first().unwrap())
        )))
        .is_empty()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies active discovery paths exclude archived rows while exact lookup
/// and an explicit archived pager query retain lifecycle-aware addressability.
#[test]
fn transcript_store_catalog_filters_active_and_archived_lifecycles() {
    let root = temp_root("catalog-lifecycle-filter");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut active_entry = entry("active-session", 1, TranscriptRole::User);
    active_entry.created_at_unix_seconds = 20;
    let mut archived_entry = entry("archived-session", 1, TranscriptRole::User);
    archived_entry.created_at_unix_seconds = 30;
    store.append(&active_entry).unwrap();
    store.append(&archived_entry).unwrap();
    let archived_info = store.archive_session("archived-session", 40).unwrap();

    assert_eq!(
        store
            .latest_root_session()
            .unwrap()
            .unwrap()
            .summary
            .conversation_id,
        "active-session"
    );
    assert!(
        store
            .root_session_completions("archived-", 10)
            .unwrap()
            .is_empty()
    );
    let archived = store.saved_session("archived-session").unwrap().unwrap();
    assert_eq!(archived.archived_at_unix_seconds, Some(40));
    assert_eq!(
        archived.archive_compressed_bytes,
        Some(archived_info.compressed_bytes)
    );

    let query = SavedSessionQuery {
        lifecycle: SavedSessionLifecycleFilter::Archived,
        directory: None,
        project_root: None,
        include_subagents: true,
        require_latest_user_prompt: true,
        search: None,
        anchor: None,
        limit: 10,
    };
    let archived_rows = store.query_saved_sessions(&query).unwrap().sessions;
    assert_eq!(archived_rows, vec![archived]);
    let active_rows = store
        .query_saved_sessions(&SavedSessionQuery {
            lifecycle: SavedSessionLifecycleFilter::Active,
            ..query
        })
        .unwrap()
        .sessions;
    assert_eq!(
        active_rows
            .iter()
            .map(|session| session.summary.conversation_id.as_str())
            .collect::<Vec<_>>(),
        vec!["active-session"]
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies archive and restore preserve transcript, presentation, naming,
/// classification, catalog lifecycle metadata, and standard tar+zstd layout.
#[test]
fn transcript_store_archives_and_restores_session_round_trip() {
    let root = temp_root("archive-round-trip");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let repo = root.join("project");
    let cwd = repo.join("src");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    store
        .append(&entry("archive-round-trip", 1, TranscriptRole::User))
        .unwrap();
    store
        .append(&entry("archive-round-trip", 2, TranscriptRole::Assistant))
        .unwrap();
    let mut context = entry("archive-round-trip", 3, TranscriptRole::System);
    context.content = format!("cwd={}", cwd.display());
    store.append(&context).unwrap();
    store
        .append_presentation(&presentation("archive-round-trip", 1))
        .unwrap();
    store
        .save_subagent_conversation_contract(
            "archive-round-trip",
            mez_agent::SubagentSessionLineage {
                parent_agent_id: "agent-%1".to_string(),
                root_agent_id: "agent-%1".to_string(),
                depth: 1,
                display_name: "archived child".to_string(),
                terminal: false,
            },
            mez_agent::AllowedActionSet::say_only(),
        )
        .unwrap();
    store
        .name_session(
            "archive-round-trip",
            "Archived work",
            30,
            Some("/repo".into()),
            false,
        )
        .unwrap();
    store
        .save_user_objective("archive-round-trip", Some("Preserve archived objective"))
        .unwrap();

    let archived = store.archive_session("archive-round-trip", 100).unwrap();

    assert_eq!(archived.archived_at_unix_seconds, 100);
    assert_eq!(archived.summary.entries, 3);
    assert_eq!(
        archived.summary.directory.as_deref(),
        Some(cwd.to_string_lossy().as_ref())
    );
    assert_eq!(
        archived.summary.project_root.as_deref(),
        Some(repo.to_string_lossy().as_ref())
    );
    assert_eq!(archived.name.as_deref(), Some("Archived work"));
    assert_eq!(
        archived.conversation_kind,
        mez_agent::AgentConversationKind::Subagent
    );
    assert!(!root.join("archive-round-trip").exists());
    let archive_path = root.join("archived/archive-round-trip.tar.zst");
    assert!(archive_path.is_file());
    assert!(root.join("archived/archive-round-trip.json").is_file());

    let decoder = zstd::stream::read::Decoder::new(fs::File::open(&archive_path).unwrap()).unwrap();
    let mut archive = tar::Archive::new(decoder);
    let paths = archive
        .entries()
        .unwrap()
        .map(|entry| entry.unwrap().path().unwrap().into_owned())
        .collect::<Vec<_>>();
    assert!(paths.contains(&PathBuf::from("archive-round-trip/history.tsv")));
    assert!(paths.contains(&PathBuf::from("archive-round-trip/archive-manifest.json")));

    let archived_record = store.saved_session("archive-round-trip").unwrap().unwrap();
    assert_eq!(archived_record.archived_at_unix_seconds, Some(100));
    assert_eq!(
        archived_record.archive_compressed_bytes,
        Some(archived.compressed_bytes)
    );
    assert_eq!(
        archived_record.archive_sha256.as_deref(),
        Some(archived.sha256.as_str())
    );

    let restored = store
        .restore_archived_session("archive-round-trip")
        .unwrap();

    assert_eq!(restored, archived);
    assert!(!archive_path.exists());
    assert!(!root.join("archived/archive-round-trip.json").exists());
    assert_eq!(store.inspect("archive-round-trip").unwrap().len(), 3);
    assert_eq!(
        store
            .inspect_presentation("archive-round-trip")
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .user_objective("archive-round-trip")
            .unwrap()
            .as_deref(),
        Some("Preserve archived objective")
    );
    let active_record = store.saved_session("archive-round-trip").unwrap().unwrap();
    assert_eq!(active_record.archived_at_unix_seconds, None);
    assert_eq!(active_record.name.as_deref(), Some("Archived work"));
    assert_eq!(active_record.summary.directory, archived.summary.directory);
    assert_eq!(
        active_record.summary.project_root,
        archived.summary.project_root
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies writing objective metadata promotes a legacy root TSV into the
/// directory payload that archive, restore, and delete all manage atomically.
///
/// Older roots can have only `<conversation-id>.tsv`. An objective write must
/// not leave that transcript outside the metadata directory, or archive would
/// retain an empty directory and delete would leave the legacy payload behind.
#[test]
fn transcript_store_promotes_legacy_tsv_before_archiving_objective_metadata() {
    let root = temp_root("legacy-objective-archive");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let legacy = entry("legacy-objective", 1, TranscriptRole::User);
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("legacy-objective.tsv"),
        format!("{}\n", encode_transcript_entry(&legacy).unwrap()),
    )
    .unwrap();
    store.initialize(10).unwrap();

    assert!(
        store
            .save_user_objective("legacy-objective", Some("Archive this legacy objective"))
            .unwrap()
    );
    assert!(!root.join("legacy-objective.tsv").exists());
    assert!(root.join("legacy-objective/history.tsv").is_file());
    assert!(root.join("legacy-objective/metadata.json").is_file());

    store.archive_session("legacy-objective", 20).unwrap();
    assert!(!root.join("legacy-objective").exists());
    assert!(!root.join("legacy-objective.tsv").exists());

    store.restore_archived_session("legacy-objective").unwrap();
    assert_eq!(store.inspect("legacy-objective").unwrap(), vec![legacy]);
    assert_eq!(
        store.user_objective("legacy-objective").unwrap().as_deref(),
        Some("Archive this legacy objective")
    );
    assert!(store.delete("legacy-objective").unwrap());
    assert!(!root.join("legacy-objective").exists());
    assert!(!root.join("legacy-objective.tsv").exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies a root legacy transcript and its directory-only presentation and
/// metadata sidecars archive as one logical payload and restore every surface.
///
/// Older installations can retain `id.tsv` while a later presentation or
/// objective write created `id/`. Archiving only the catalog-selected root TSV
/// would silently discard the sidecar directory; this regression proves both
/// active representations are staged, removed, and reconstructed together.
#[test]
fn transcript_store_archives_split_legacy_payload_with_sidecars() {
    let root = temp_root("split-legacy-archive");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let conversation_id = "split-legacy";
    let transcript = entry(conversation_id, 1, TranscriptRole::User);
    fs::create_dir_all(root.join(conversation_id)).unwrap();
    fs::write(
        root.join(format!("{conversation_id}.tsv")),
        format!("{}\n", encode_transcript_entry(&transcript).unwrap()),
    )
    .unwrap();
    store
        .append_presentation(&presentation(conversation_id, 1))
        .unwrap();
    fs::write(
        root.join(conversation_id).join("metadata.json"),
        b"{\"version\":2,\"conversation_kind\":\"root\",\"user_objective\":\"Restore split legacy objective\"}\n",
    )
    .unwrap();
    store.initialize(10).unwrap();
    let catalog = Connection::open(store.catalog_path()).unwrap();
    catalog
        .execute(
            "UPDATE saved_conversations SET payload_layout = 'directory' WHERE conversation_id = ?1",
            [conversation_id],
        )
        .unwrap();
    drop(catalog);

    store.archive_session(conversation_id, 20).unwrap();

    assert!(!root.join(format!("{conversation_id}.tsv")).exists());
    assert!(!root.join(conversation_id).exists());
    store.restore_archived_session(conversation_id).unwrap();
    assert_eq!(store.inspect(conversation_id).unwrap(), vec![transcript]);
    assert_eq!(
        store.inspect_presentation(conversation_id).unwrap().len(),
        1
    );
    assert_eq!(
        store.user_objective(conversation_id).unwrap().as_deref(),
        Some("Restore split legacy objective")
    );
    assert!(store.saved_session(conversation_id).unwrap().is_some());
    assert!(
        !root
            .join(format!("archived/{conversation_id}.tar.zst"))
            .exists()
    );
    assert!(
        !root
            .join(format!("archived/{conversation_id}.json"))
            .exists()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies a duplicate directory transcript and root TSV are archived as one
/// transaction, preserving directory metadata and presentation without leaving
/// an active root transcript for later catalog discovery.
///
/// Catalog repair selects the directory representation when both histories
/// exist. The archive transaction must nevertheless stage and remove the root
/// TSV too, or a later startup reconstructs a duplicate active conversation
/// alongside the restored archive payload.
#[test]
fn transcript_store_archives_duplicate_directory_and_legacy_transcripts_together() {
    let root = temp_root("duplicate-transcript-archive");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let conversation_id = "duplicate-transcript";
    let transcript = entry(conversation_id, 1, TranscriptRole::User);
    fs::create_dir_all(root.join(conversation_id)).unwrap();
    let encoded = format!("{}\n", encode_transcript_entry(&transcript).unwrap());
    fs::write(root.join(conversation_id).join("history.tsv"), &encoded).unwrap();
    fs::write(root.join(format!("{conversation_id}.tsv")), encoded).unwrap();
    store
        .append_presentation(&presentation(conversation_id, 1))
        .unwrap();
    fs::write(
        root.join(conversation_id).join("metadata.json"),
        b"{\"version\":2,\"conversation_kind\":\"root\",\"user_objective\":\"Preserve duplicate objective\"}\n",
    )
    .unwrap();
    store.initialize(10).unwrap();

    store.archive_session(conversation_id, 20).unwrap();

    assert!(!root.join(conversation_id).exists());
    assert!(!root.join(format!("{conversation_id}.tsv")).exists());
    assert!(
        store
            .saved_session(conversation_id)
            .unwrap()
            .unwrap()
            .archived_at_unix_seconds
            .is_some()
    );

    store.restore_archived_session(conversation_id).unwrap();
    assert_eq!(store.inspect(conversation_id).unwrap(), vec![transcript]);
    assert_eq!(
        store.inspect_presentation(conversation_id).unwrap().len(),
        1
    );
    assert_eq!(
        store.user_objective(conversation_id).unwrap().as_deref(),
        Some("Preserve duplicate objective")
    );
    assert!(!root.join(format!("{conversation_id}.tsv")).exists());
    AgentTranscriptStore::new(root.clone())
        .initialize(30)
        .unwrap();
    assert_eq!(
        AgentTranscriptStore::new(root.clone())
            .saved_sessions()
            .unwrap()
            .into_iter()
            .filter(|session| session.summary.conversation_id == conversation_id)
            .count(),
        1
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies startup completes an interrupted active-delete tombstone after
/// each durable deletion boundary: directory, root TSV, and naming/catalog
/// cleanup.
///
/// Split legacy layouts can contain both payload representations. A crash at
/// any boundary must not resurrect the remaining representation or leave a
/// stale catalog/name record after the next startup recovery pass.
#[test]
fn transcript_store_recovers_interrupted_active_delete_across_all_boundaries() {
    for (suffix, remove_directory, remove_legacy) in [
        ("directory", true, false),
        ("legacy", true, true),
        ("catalog", true, true),
    ] {
        let root = temp_root(&format!("active-delete-recovery-{suffix}"));
        let _ = fs::remove_dir_all(&root);
        let store = AgentTranscriptStore::new(root.clone());
        let conversation_id = format!("delete-active-{suffix}");
        let transcript = entry(&conversation_id, 1, TranscriptRole::User);
        fs::create_dir_all(root.join(&conversation_id)).unwrap();
        fs::write(
            root.join(format!("{conversation_id}.tsv")),
            format!("{}\n", encode_transcript_entry(&transcript).unwrap()),
        )
        .unwrap();
        store
            .append_presentation(&presentation(&conversation_id, 1))
            .unwrap();
        store.initialize(10).unwrap();
        store
            .name_session(&conversation_id, "Delete me", 11, None, false)
            .unwrap();
        fs::create_dir_all(root.join(".archive-recovery")).unwrap();
        fs::write(
            root.join(".archive-recovery").join(format!("{conversation_id}.json")),
            format!(
                "{{\"version\":1,\"conversation_id\":\"{conversation_id}\",\"operation\":\"delete-active\",\"payload_layout\":\"directory\"}}"
            ),
        )
        .unwrap();
        if remove_directory {
            fs::remove_dir_all(root.join(&conversation_id)).unwrap();
        }
        if remove_legacy {
            fs::remove_file(root.join(format!("{conversation_id}.tsv"))).unwrap();
        }

        store.initialize(20).unwrap();

        assert!(!root.join(&conversation_id).exists(), "{suffix}");
        assert!(
            !root.join(format!("{conversation_id}.tsv")).exists(),
            "{suffix}"
        );
        assert!(
            store
                .catalog_saved_session(&conversation_id)
                .unwrap()
                .is_none(),
            "{suffix}"
        );
        assert!(
            store.named_session(&conversation_id).unwrap().is_none(),
            "{suffix}"
        );
        assert!(
            !root
                .join(".archive-recovery")
                .join(format!("{conversation_id}.json"))
                .exists(),
            "{suffix}"
        );
        let _ = fs::remove_dir_all(root);
    }
}

/// Verifies a post-rename promotion permission failure restores the root TSV so
/// the catalog's legacy layout remains valid and lifecycle archive can proceed.
///
/// The history rename happens before its private-mode update. A failure at that
/// point must still carry rollback state, or the root TSV is silently stranded
/// in a directory payload that the catalog continues to classify as legacy.
#[test]
fn transcript_store_rolls_back_legacy_promotion_when_permissions_fail_after_rename() {
    let root = temp_root("legacy-objective-permission-failure");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let legacy = entry("legacy-permission-failure", 1, TranscriptRole::User);
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("legacy-permission-failure.tsv"),
        format!("{}\n", encode_transcript_entry(&legacy).unwrap()),
    )
    .unwrap();
    store.initialize(10).unwrap();

    store.fail_next_legacy_promotion_permissions_after_rename();
    assert!(
        store
            .save_user_objective("legacy-permission-failure", Some("must not persist"))
            .is_err()
    );
    assert!(root.join("legacy-permission-failure.tsv").is_file());
    assert!(!root.join("legacy-permission-failure/history.tsv").exists());
    assert!(
        store
            .catalog_saved_session("legacy-permission-failure")
            .unwrap()
            .is_some()
    );

    store
        .archive_session("legacy-permission-failure", 20)
        .unwrap();
    assert!(!root.join("legacy-permission-failure.tsv").exists());
    assert!(
        store
            .delete_archived_session("legacy-permission-failure")
            .unwrap()
    );
    assert!(
        store
            .catalog_saved_session("legacy-permission-failure")
            .unwrap()
            .is_none()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies startup repairs a catalog entry that still says `legacy-tsv` after
/// a process stops immediately after moving its root history into a directory.
///
/// The journal is the durable boundary between the history rename and metadata
/// replacement. Recovery must reclassify the active payload under the lock
/// before archive trusts the stale catalog, allowing archive to proceed without
/// an earlier exact catalog lookup repairing the row opportunistically.
#[test]
fn transcript_store_recovers_legacy_promotion_after_history_rename_before_catalog_update() {
    let root = temp_root("legacy-promotion-restart-recovery");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let conversation_id = "legacy-promotion-restart";
    let legacy = entry(conversation_id, 1, TranscriptRole::User);
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join(format!("{conversation_id}.tsv")),
        format!("{}\n", encode_transcript_entry(&legacy).unwrap()),
    )
    .unwrap();
    store.initialize(10).unwrap();

    fs::create_dir_all(root.join(".archive-recovery")).unwrap();
    fs::write(
        root.join(format!(".archive-recovery/{conversation_id}.json")),
        format!(
            "{{\"version\":1,\"conversation_id\":\"{conversation_id}\",\"operation\":\"promote-legacy\",\"payload_layout\":\"directory\"}}"
        ),
    )
    .unwrap();
    fs::create_dir_all(root.join(conversation_id)).unwrap();
    fs::rename(
        root.join(format!("{conversation_id}.tsv")),
        root.join(conversation_id).join("history.tsv"),
    )
    .unwrap();

    AgentTranscriptStore::new(root.clone())
        .initialize(20)
        .unwrap();
    store.archive_session(conversation_id, 30).unwrap();

    assert!(!root.join(conversation_id).exists());
    assert!(
        root.join(format!("archived/{conversation_id}.tar.zst"))
            .is_file()
    );
    assert!(
        !root
            .join(format!(".archive-recovery/{conversation_id}.json"))
            .exists()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies failed metadata replacement preserves a pre-existing v1 sidecar
/// while restoring the promoted transcript to its root TSV layout.
///
/// A sidecar that existed before promotion is not proof that the attempted v2
/// replacement committed. The failed transaction must retain its original
/// metadata, roll back the history move, keep the catalog coherent with the
/// legacy payload, and leave archive and delete able to consume the transcript.
#[test]
fn transcript_store_preserves_v1_metadata_when_legacy_promotion_replacement_fails() {
    let root = temp_root("legacy-v1-metadata-replacement-failure");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let conversation_id = "legacy-v1-metadata-failure";
    let legacy = entry(conversation_id, 1, TranscriptRole::User);
    let metadata_path = root.join(conversation_id).join("metadata.json");
    fs::create_dir_all(metadata_path.parent().unwrap()).unwrap();
    fs::write(
        root.join(format!("{conversation_id}.tsv")),
        format!("{}\n", encode_transcript_entry(&legacy).unwrap()),
    )
    .unwrap();
    fs::write(
        &metadata_path,
        "{\"version\":1,\"conversation_kind\":\"root\"}\n",
    )
    .unwrap();
    store.initialize(10).unwrap();

    store.fail_next_metadata_write_after_promotion();
    assert!(
        store
            .save_user_objective(conversation_id, Some("must not replace v1 metadata"))
            .is_err()
    );

    assert!(root.join(format!("{conversation_id}.tsv")).is_file());
    assert!(!root.join(conversation_id).join("history.tsv").exists());
    assert_eq!(
        fs::read_to_string(&metadata_path).unwrap(),
        "{\"version\":1,\"conversation_kind\":\"root\"}\n"
    );
    assert_eq!(
        store.conversation_kind(conversation_id).unwrap(),
        mez_agent::AgentConversationKind::Root
    );
    assert!(
        store
            .catalog_saved_session(conversation_id)
            .unwrap()
            .is_some()
    );

    store.archive_session(conversation_id, 20).unwrap();
    assert!(!root.join(format!("{conversation_id}.tsv")).exists());
    assert!(store.delete_archived_session(conversation_id).unwrap());
    assert!(
        store
            .catalog_saved_session(conversation_id)
            .unwrap()
            .is_none()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies restore rejects a tampered compressed payload without removing the
/// archive sidecar or installing a partial active conversation.
#[test]
fn transcript_store_restore_rejects_archive_digest_mismatch() {
    let root = temp_root("archive-digest-mismatch");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("archive-digest", 1, TranscriptRole::User))
        .unwrap();
    store.archive_session("archive-digest", 100).unwrap();
    let archive_path = root.join("archived/archive-digest.tar.zst");
    let mut bytes = fs::read(&archive_path).unwrap();
    bytes[0] ^= 0xff;
    fs::write(&archive_path, bytes).unwrap();

    let error = store
        .restore_archived_session("archive-digest")
        .unwrap_err();

    assert!(error.message().contains("digest verification failed"));
    assert!(archive_path.is_file());
    assert!(root.join("archived/archive-digest.json").is_file());
    assert!(!root.join("archive-digest").exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies explicit catalog reconstruction imports archive sidecars without
/// decompressing the archived payload or making it active by default.
#[test]
fn transcript_store_catalog_rebuild_imports_archived_sidecars() {
    let root = temp_root("archive-catalog-rebuild");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("archive-rebuild", 1, TranscriptRole::User))
        .unwrap();
    let archived = store.archive_session("archive-rebuild", 100).unwrap();
    fs::remove_file(store.catalog_path()).unwrap();

    store.initialize(101).unwrap();

    let rebuilt = store.saved_session("archive-rebuild").unwrap().unwrap();
    assert_eq!(rebuilt.archived_at_unix_seconds, Some(100));
    assert_eq!(
        rebuilt.archive_sha256.as_deref(),
        Some(archived.sha256.as_str())
    );
    assert!(store.latest_root_session().unwrap().is_none());
    let _ = fs::remove_dir_all(root);
}

/// Verifies mutable naming metadata remains consistent across the compatibility
/// index, archive sidecar, catalog row, and a later verified restore.
#[test]
fn transcript_store_updates_archived_session_names() {
    let root = temp_root("archive-name-update");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("archive-name", 1, TranscriptRole::User))
        .unwrap();
    store.archive_session("archive-name", 100).unwrap();

    store
        .name_session("archive-name", "Retained archive", 110, None, false)
        .unwrap();
    assert_eq!(
        store
            .saved_session("archive-name")
            .unwrap()
            .unwrap()
            .name
            .as_deref(),
        Some("Retained archive")
    );
    assert!(store.clear_session_name("archive-name").unwrap());
    assert_eq!(
        store.saved_session("archive-name").unwrap().unwrap().name,
        None
    );

    store.restore_archived_session("archive-name").unwrap();
    assert_eq!(
        store.saved_session("archive-name").unwrap().unwrap().name,
        None
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies startup repairs only the conversation named by an interrupted
/// archive journal and restores its staged active payload when no archive was installed.
#[test]
fn transcript_store_recovers_interrupted_archive_from_journal() {
    let root = temp_root("archive-journal-recovery");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("journal-recovery", 1, TranscriptRole::User))
        .unwrap();
    fs::rename(
        root.join("journal-recovery"),
        root.join(".archive-stage-journal-recovery"),
    )
    .unwrap();
    fs::create_dir_all(root.join(".archive-recovery")).unwrap();
    fs::write(
        root.join(".archive-recovery/journal-recovery.json"),
        br#"{"version":1,"conversation_id":"journal-recovery","operation":"archive","payload_layout":"directory"}"#,
    )
    .unwrap();

    store.initialize(101).unwrap();

    assert!(root.join("journal-recovery/history.tsv").is_file());
    assert!(!root.join(".archive-stage-journal-recovery").exists());
    assert!(
        !root
            .join(".archive-recovery/journal-recovery.json")
            .exists()
    );
    assert_eq!(store.inspect("journal-recovery").unwrap().len(), 1);
    assert_eq!(
        store
            .saved_session("journal-recovery")
            .unwrap()
            .unwrap()
            .archived_at_unix_seconds,
        None
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies archive reports success after its payload and catalog transition
/// commits even if its recovery-journal removal fails, and startup replay
/// idempotently removes the retained journal without restoring the archive.
///
/// Journal cleanup occurs after the durable archive pair and archived catalog
/// row are installed. Treating that cleanup as transactional would falsely
/// report failure for an archive that recovery can prove and preserve.
#[test]
fn transcript_store_archive_commit_survives_recovery_journal_cleanup_failure() {
    let root = temp_root("archive-journal-cleanup-failure");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let conversation_id = "archive-journal-cleanup";
    store
        .append(&entry(conversation_id, 1, TranscriptRole::User))
        .unwrap();

    store.fail_next_archive_recovery_journal_removal();
    assert!(store.archive_session(conversation_id, 10).is_ok());
    assert!(
        root.join(format!("archived/{conversation_id}.tar.zst"))
            .is_file()
    );
    assert!(!root.join(conversation_id).exists());
    assert!(
        store
            .catalog_saved_session(conversation_id)
            .unwrap()
            .unwrap()
            .archived_at_unix_seconds
            .is_some()
    );
    let journal = root.join(format!(".archive-recovery/{conversation_id}.json"));
    assert!(journal.is_file());

    AgentTranscriptStore::new(root.clone())
        .initialize(11)
        .unwrap();
    AgentTranscriptStore::new(root.clone())
        .initialize(12)
        .unwrap();
    assert!(!journal.exists());
    assert!(
        root.join(format!("archived/{conversation_id}.tar.zst"))
            .is_file()
    );
    assert!(!root.join(conversation_id).exists());
    assert!(
        store
            .catalog_saved_session(conversation_id)
            .unwrap()
            .unwrap()
            .archived_at_unix_seconds
            .is_some()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies restore reports success after installing its active payload and
/// catalog row when journal removal fails, while startup replay removes only
/// the retained journal and leaves the restored durable state intact.
///
/// A cleanup error follows removal of the archive pair, so returning it would
/// misrepresent a completed restore and invite callers to retry incorrectly.
#[test]
fn transcript_store_restore_commit_survives_recovery_journal_cleanup_failure() {
    let root = temp_root("restore-journal-cleanup-failure");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let conversation_id = "restore-journal-cleanup";
    store
        .append(&entry(conversation_id, 1, TranscriptRole::User))
        .unwrap();
    store.archive_session(conversation_id, 10).unwrap();

    store.fail_next_archive_recovery_journal_removal();
    assert!(store.restore_archived_session(conversation_id).is_ok());
    assert!(root.join(conversation_id).join("history.tsv").is_file());
    assert!(
        !root
            .join(format!("archived/{conversation_id}.tar.zst"))
            .exists()
    );
    assert_eq!(
        store
            .catalog_saved_session(conversation_id)
            .unwrap()
            .unwrap()
            .archived_at_unix_seconds,
        None
    );
    let journal = root.join(format!(".archive-recovery/{conversation_id}.json"));
    assert!(journal.is_file());

    AgentTranscriptStore::new(root.clone())
        .initialize(11)
        .unwrap();
    AgentTranscriptStore::new(root.clone())
        .initialize(12)
        .unwrap();
    assert!(!journal.exists());
    assert!(root.join(conversation_id).join("history.tsv").is_file());
    assert!(
        !root
            .join(format!("archived/{conversation_id}.tar.zst"))
            .exists()
    );
    assert_eq!(
        store
            .catalog_saved_session(conversation_id)
            .unwrap()
            .unwrap()
            .archived_at_unix_seconds,
        None
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies archived deletion reports success after deleting its archive pair
/// and catalog row when journal cleanup fails, and repeated startup recovery
/// preserves the deletion while removing the retained journal.
///
/// The journal is a replayable deletion tombstone after this commit boundary;
/// it must not turn a durable archived delete into a caller-visible failure.
#[test]
fn transcript_store_archived_delete_commit_survives_recovery_journal_cleanup_failure() {
    let root = temp_root("archived-delete-journal-cleanup-failure");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let conversation_id = "archived-delete-journal-cleanup";
    store
        .append(&entry(conversation_id, 1, TranscriptRole::User))
        .unwrap();
    store.archive_session(conversation_id, 10).unwrap();

    store.fail_next_archive_recovery_journal_removal();
    assert!(store.delete_archived_session(conversation_id).unwrap());
    assert!(
        !root
            .join(format!("archived/{conversation_id}.tar.zst"))
            .exists()
    );
    assert!(
        store
            .catalog_saved_session(conversation_id)
            .unwrap()
            .is_none()
    );
    let journal = root.join(format!(".archive-recovery/{conversation_id}.json"));
    assert!(journal.is_file());

    AgentTranscriptStore::new(root.clone())
        .initialize(11)
        .unwrap();
    AgentTranscriptStore::new(root.clone())
        .initialize(12)
        .unwrap();
    assert!(!journal.exists());
    assert!(
        !root
            .join(format!("archived/{conversation_id}.tar.zst"))
            .exists()
    );
    assert!(
        store
            .catalog_saved_session(conversation_id)
            .unwrap()
            .is_none()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies active deletion reports success after removing its payload and
/// catalog row when journal cleanup fails, and repeated startup recovery
/// idempotently completes the retained deletion tombstone.
///
/// This protects callers from retrying a delete whose requested lifecycle
/// transition is already durable solely because optional journal cleanup lost
/// a filesystem race or encountered a transient error.
#[test]
fn transcript_store_active_delete_commit_survives_recovery_journal_cleanup_failure() {
    let root = temp_root("active-delete-journal-cleanup-failure");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let conversation_id = "active-delete-journal-cleanup";
    store
        .append(&entry(conversation_id, 1, TranscriptRole::User))
        .unwrap();

    store.fail_next_archive_recovery_journal_removal();
    assert!(store.delete(conversation_id).unwrap());
    assert!(!root.join(conversation_id).exists());
    assert!(
        store
            .catalog_saved_session(conversation_id)
            .unwrap()
            .is_none()
    );
    let journal = root.join(format!(".archive-recovery/{conversation_id}.json"));
    assert!(journal.is_file());

    AgentTranscriptStore::new(root.clone())
        .initialize(11)
        .unwrap();
    AgentTranscriptStore::new(root.clone())
        .initialize(12)
        .unwrap();
    assert!(!journal.exists());
    assert!(!root.join(conversation_id).exists());
    assert!(
        store
            .catalog_saved_session(conversation_id)
            .unwrap()
            .is_none()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies a committed delete journal left by cleanup failure is retired when
/// the same conversation id is recreated, so restart recovery cannot erase the
/// replacement payload.
#[test]
fn transcript_store_recreated_conversation_survives_stale_delete_journal_replay() {
    let root = temp_root("active-delete-journal-recreate");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let conversation_id = "active-delete-journal-recreate";
    store
        .append(&entry(conversation_id, 1, TranscriptRole::User))
        .unwrap();

    store.fail_next_archive_recovery_journal_removal();
    assert!(store.delete(conversation_id).unwrap());
    let journal = root.join(format!(".archive-recovery/{conversation_id}.json"));
    assert!(journal.is_file());

    let mut recreated = entry(conversation_id, 1, TranscriptRole::User);
    recreated.content = "replacement content survives restart".to_string();
    store.append(&recreated).unwrap();
    assert!(!journal.exists());

    AgentTranscriptStore::new(root.clone())
        .initialize(20)
        .unwrap();
    assert_eq!(
        AgentTranscriptStore::new(root.clone())
            .inspect(conversation_id)
            .unwrap(),
        vec![recreated]
    );
    assert!(!journal.exists());
    let _ = fs::remove_dir_all(root);
}

/// An old deletion must not erase a new generation created by either
/// presentation writer before the next store initialization.
#[test]
fn presentation_only_recreation_survives_stale_delete_journal_replay() {
    use crate::archive::FAIL_PRESENTATION_DELETE_RETIREMENT_SYNC;
    use crate::store::PresentationAppendFailure;

    let root = temp_root("presentation-only-delete-journal-recreate");
    let store = AgentTranscriptStore::new(root.clone());
    for (conversation_id, batch) in [("single-row", false), ("batch-rows", true)] {
        store
            .append_presentation(&presentation(conversation_id, 1))
            .unwrap();
        store.fail_next_archive_recovery_journal_removal();
        assert!(store.delete(conversation_id).unwrap());
        let journal = root.join(format!(".archive-recovery/{conversation_id}.json"));
        assert!(journal.is_file());

        let mut replacement = presentation(conversation_id, 1);
        replacement.copy_lines[0] = "replacement presentation".into();
        let tail = store.presentation_path(conversation_id).unwrap();
        // First refuse after unlink, then refuse again if the directory still
        // cannot be synced, even though the journal name is already absent.
        for _ in 0..2 {
            FAIL_PRESENTATION_DELETE_RETIREMENT_SYNC.with(|fail| fail.set(true));
            let error = if batch {
                let error = store
                    .append_presentation_many_observed(std::slice::from_ref(&replacement))
                    .unwrap_err();
                assert!(matches!(error, PresentationAppendFailure::NotIssued(_)));
                error.into_error()
            } else {
                store.append_presentation(&replacement).unwrap_err()
            };
            assert_eq!(error.io_kind(), Some(std::io::ErrorKind::Other));
            assert!(!journal.exists());
            assert!(!tail.exists());
            assert!(!tail.with_file_name("presentation-index.tsv").exists());
        }
        if batch {
            store
                .append_presentation_many(std::slice::from_ref(&replacement))
                .unwrap();
        } else {
            store.append_presentation(&replacement).unwrap();
        }
        assert_eq!(
            store.inspect_presentation(conversation_id).unwrap(),
            [replacement.clone()]
        );
        let reopened = AgentTranscriptStore::new(root.clone());
        reopened.initialize(40).unwrap();
        assert_eq!(
            reopened.inspect_presentation(conversation_id).unwrap(),
            [replacement],
            "initialization must preserve the replacement from {conversation_id}"
        );
        assert!(!journal.exists());
    }
    fs::remove_dir_all(root).unwrap();
}

/// Public appends must not acknowledge rows that the original lifecycle owner
/// will delete on recovery. The same ID becomes writable after recovery.
#[test]
fn presentation_appends_refuse_unfinished_active_delete() {
    use crate::store::PresentationAppendFailure;

    let root = temp_root("presentation-unfinished-active-delete");
    let store = AgentTranscriptStore::new(root.clone());
    let cid = "unfinished-delete";
    store.append_presentation(&presentation(cid, 1)).unwrap();
    let tail = store.presentation_path(cid).unwrap();
    let index = tail.with_file_name("presentation-index.tsv");
    let original_tail = fs::read(&tail).unwrap();
    let original_index = fs::read(&index).unwrap();
    let directory = root.join(".archive-recovery");
    let batch = [presentation(cid, 2), presentation(cid, 3)];

    // A non-directory parent makes lookup fail even for privileged test runs.
    fs::write(&directory, b"not a directory").unwrap();
    let single = store.append_presentation(&batch[0]);
    let multiple = store.append_presentation_many_observed(&batch);
    assert!(
        matches!(single, Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotADirectory))
    );
    assert!(
        matches!(multiple, Err(PresentationAppendFailure::NotIssued(error)) if error.io_kind() == Some(std::io::ErrorKind::NotADirectory))
    );
    assert_eq!(fs::read(&tail).unwrap(), original_tail);
    assert_eq!(fs::read(&index).unwrap(), original_index);
    fs::remove_file(&directory).unwrap();

    fs::create_dir_all(&directory).unwrap();
    let journal = directory.join(format!("{cid}.json"));
    let intent = format!(
        "{{\"version\":1,\"conversation_id\":\"{cid}\",\"operation\":\"delete-active\",\"payload_layout\":\"directory\"}}"
    );
    fs::write(&journal, &intent).unwrap();

    let single = store.append_presentation(&batch[0]);
    let multiple = store.append_presentation_many_observed(&batch);
    let replay = store.lock_presentation_snapshot(cid);
    assert!(
        matches!(replay, Err(error) if error.kind() == crate::error::TranscriptStoreErrorKind::Conflict),
        "an unfinished deletion must not supply an authoritative presentation snapshot"
    );
    assert!(
        matches!(single, Err(error) if error.kind() == crate::error::TranscriptStoreErrorKind::Conflict)
    );
    assert!(
        matches!(multiple, Err(PresentationAppendFailure::NotIssued(error)) if error.kind() == crate::error::TranscriptStoreErrorKind::Conflict)
    );
    assert_eq!(fs::read(&tail).unwrap(), original_tail);
    assert_eq!(fs::read(&index).unwrap(), original_index);
    assert_eq!(fs::read_to_string(&journal).unwrap(), intent);

    let reopened = AgentTranscriptStore::new(root.clone());
    reopened.initialize(40).unwrap();
    assert!(!tail.exists());
    assert!(!journal.exists());
    let replacement = presentation(cid, 1);
    reopened.append_presentation(&replacement).unwrap();
    assert_eq!(reopened.inspect_presentation(cid).unwrap(), [replacement]);
    fs::remove_dir_all(root).unwrap();
}

/// Verifies restore recovery finalizes an installed active payload by removing
/// its matching archive pair, retaining objective metadata and a coherent
/// active catalog row, and allowing the conversation to complete a later
/// archive-and-delete lifecycle without reappearing after initialization.
///
/// A crash after restore installs the extracted directory but before it removes
/// the archive files leaves both representations on disk. The restore journal
/// makes the active payload authoritative, so recovery must remove both stale
/// archive files rather than retaining a duplicate that can resurrect later.
#[test]
fn transcript_store_recovers_installed_restore_by_removing_archive_pair() {
    let root = temp_root("restore-journal-installed-payload");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let conversation_id = "restore-journal-installed";
    store
        .append(&entry(conversation_id, 1, TranscriptRole::User))
        .unwrap();
    store
        .save_user_objective(conversation_id, Some("Finish interrupted restore recovery"))
        .unwrap();
    store.archive_session(conversation_id, 100).unwrap();

    let archive_path = root.join(format!("archived/{conversation_id}.tar.zst"));
    let sidecar_path = root.join(format!("archived/{conversation_id}.json"));
    let archive = fs::read(&archive_path).unwrap();
    let sidecar = fs::read(&sidecar_path).unwrap();
    store.restore_archived_session(conversation_id).unwrap();
    fs::write(&archive_path, archive).unwrap();
    fs::write(&sidecar_path, sidecar).unwrap();
    fs::create_dir_all(root.join(".archive-recovery")).unwrap();
    fs::write(
        root.join(format!(".archive-recovery/{conversation_id}.json")),
        format!(
            "{{\"version\":1,\"conversation_id\":\"{conversation_id}\",\"operation\":\"restore\",\"payload_layout\":\"directory\"}}"
        ),
    )
    .unwrap();

    store.initialize(101).unwrap();

    assert!(root.join(conversation_id).join("history.tsv").is_file());
    assert!(!archive_path.exists());
    assert!(!sidecar_path.exists());
    assert!(
        !root
            .join(format!(".archive-recovery/{conversation_id}.json"))
            .exists()
    );
    assert_eq!(
        store.user_objective(conversation_id).unwrap().as_deref(),
        Some("Finish interrupted restore recovery")
    );
    assert_eq!(
        store
            .catalog_saved_session(conversation_id)
            .unwrap()
            .unwrap()
            .archived_at_unix_seconds,
        None
    );

    store.archive_session(conversation_id, 102).unwrap();
    assert!(store.delete_archived_session(conversation_id).unwrap());
    assert!(
        store
            .catalog_saved_session(conversation_id)
            .unwrap()
            .is_none()
    );
    store.initialize(103).unwrap();
    assert!(store.saved_session(conversation_id).unwrap().is_none());
    assert!(!root.join(conversation_id).exists());
    assert!(!archive_path.exists());
    assert!(!sidecar_path.exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies an active payload wins catalog reconstruction when a retained
/// archive with the same UUID remains available for diagnosis.
#[test]
fn transcript_store_catalog_rebuild_prefers_active_over_archived_duplicate() {
    let root = temp_root("archive-active-precedence");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("duplicate-session", 1, TranscriptRole::User))
        .unwrap();
    store.archive_session("duplicate-session", 100).unwrap();
    fs::create_dir_all(root.join("duplicate-session")).unwrap();
    fs::write(
        root.join("duplicate-session/history.tsv"),
        format!(
            "{}\n",
            encode_transcript_entry(&entry("duplicate-session", 1, TranscriptRole::User)).unwrap()
        ),
    )
    .unwrap();
    fs::remove_file(store.catalog_path()).unwrap();

    store.initialize(101).unwrap();

    let rebuilt = store.saved_session("duplicate-session").unwrap().unwrap();
    assert_eq!(rebuilt.archived_at_unix_seconds, None);
    assert!(root.join("archived/duplicate-session.tar.zst").is_file());
    assert!(root.join("archived/duplicate-session.json").is_file());
    let _ = fs::remove_dir_all(root);
}

/// Verifies archive extraction path validation rejects absolute paths,
/// traversal, and unexpected top-level roots before touching the filesystem.
#[test]
fn transcript_store_archive_rejects_unsafe_entry_paths() {
    for path in [
        PathBuf::from("/archive-session/history.tsv"),
        PathBuf::from("archive-session/../escape"),
        PathBuf::from("other-session/history.tsv"),
    ] {
        assert!(
            super::archive::validate_archive_path(&path, "archive-session").is_err(),
            "unsafe archive path was accepted: {path:?}"
        );
    }
    assert!(
        super::archive::validate_archive_path(
            &PathBuf::from("archive-session/history.tsv"),
            "archive-session",
        )
        .is_ok()
    );
}

/// Exercises bounded catalog discovery against a realistically large metadata
/// set and verifies representative normal queries retain indexed plans.
///
/// This is ignored in ordinary CI because constructing 100,000 rows is scale
/// validation rather than a functional regression. It deliberately asserts
/// bounded result counts and query plans instead of wall-clock timing.
#[test]
#[ignore = "large saved-session catalog scale and query-plan check"]
fn transcript_store_catalog_scales_bounded_queries_to_one_hundred_thousand_rows() {
    let root = temp_root("catalog-scale");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();

    let mut connection = Connection::open(store.catalog_path()).unwrap();
    let transaction = connection.transaction().unwrap();
    {
        let mut insert = transaction
            .prepare(
                "INSERT INTO saved_conversations (
                     conversation_id, conversation_kind, name, named_at,
                     entry_count, first_created_at, last_created_at,
                     last_turn_id, agent_id, pane_id, directory, project_root,
                     initial_prompt, latest_user_prompt, has_transcript,
                     has_presentation, payload_layout, catalog_updated_at
                 ) VALUES (?1, 'root', ?2, ?3, 1, ?4, ?4, 'turn',
                           'agent', '%1', ?5, ?5, ?6, ?6, 1, 0, 'directory', ?4)",
            )
            .unwrap();
        for index in 0..100_000u64 {
            let conversation_id = format!("00000000-0000-0000-{:04x}-{index:012x}", index % 65_536);
            let name = (index % 10 == 0).then(|| format!("Named {index}"));
            let named_at = name.as_ref().map(|_| index as i64 + 1);
            let directory = if index % 2 == 0 { "/repo/a" } else { "/repo/b" };
            let prompt = format!("saved prompt {index}");
            insert
                .execute(rusqlite::params![
                    conversation_id,
                    name,
                    named_at,
                    index as i64 + 1,
                    directory,
                    prompt,
                ])
                .unwrap();
        }
    }
    transaction.commit().unwrap();

    assert_eq!(
        store
            .root_session_completions("00000000", 200)
            .unwrap()
            .len(),
        200
    );
    assert_eq!(
        store
            .query_saved_sessions(&SavedSessionQuery {
                lifecycle: SavedSessionLifecycleFilter::Active,
                directory: None,
                project_root: Some("/repo/a".to_string()),
                include_subagents: false,
                require_latest_user_prompt: true,
                search: None,
                anchor: None,
                limit: 40,
            })
            .unwrap()
            .sessions
            .len(),
        40
    );

    let picker_plan = connection
        .prepare(
            "EXPLAIN QUERY PLAN
             SELECT conversation_id FROM saved_conversations
             WHERE archived_at IS NULL
               AND project_root = '/repo/a' AND conversation_kind = 'root'
               AND latest_user_prompt IS NOT NULL
             ORDER BY (name IS NOT NULL) DESC, last_created_at DESC,
                      first_created_at DESC, conversation_id ASC
             LIMIT 40",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n");
    assert!(
        picker_plan.contains("saved_conversations_project_picker"),
        "{picker_plan}"
    );

    let completion_plan = connection
        .prepare(
            "EXPLAIN QUERY PLAN
             SELECT conversation_id FROM saved_conversations
             WHERE archived_at IS NULL AND conversation_kind = 'root'
             ORDER BY last_created_at DESC, first_created_at DESC,
                      conversation_id ASC
             LIMIT 200",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n");
    assert!(
        completion_plan.contains("saved_conversations_latest_root"),
        "{completion_plan}"
    );

    let exact_plan = connection
        .prepare(
            "EXPLAIN QUERY PLAN
             SELECT conversation_kind, name FROM saved_conversations
             WHERE conversation_id = '00000000-0000-0000-0000-000000000001'",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n");
    assert!(
        exact_plan.contains("sqlite_autoindex_saved_conversations_1"),
        "{exact_plan}"
    );

    let pruning_plan = connection
        .prepare(
            "EXPLAIN QUERY PLAN
             SELECT conversation_id FROM saved_conversations
             WHERE archived_at IS NULL
               AND (has_transcript = 1 OR has_presentation = 1)
             ORDER BY last_created_at ASC, first_created_at ASC,
                      conversation_id ASC
             LIMIT 40",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n");
    assert!(
        pruning_plan.contains("saved_conversations_pruning"),
        "{pruning_plan}"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies bounded status reports health and process-local indexed/repair metrics.
#[test]
fn transcript_store_catalog_status_reports_health_and_bounded_metrics() {
    let root = temp_root("catalog-status");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());

    let missing = store.catalog_status();
    assert!(!missing.database_exists);
    assert!(!missing.integrity_ok);
    assert!(missing.diagnostic.unwrap().contains("rebuild"));

    store.initialize(100).unwrap();
    store
        .append(&entry("status-session", 1, TranscriptRole::User))
        .unwrap();
    let before = store.catalog_status();
    assert!(before.database_exists);
    assert!(before.migration_complete);
    assert!(before.integrity_ok);
    assert_eq!(before.schema_version, Some(4));
    assert_eq!(before.indexed_conversations, Some(1));
    assert!(before.lock_available);

    let connection = Connection::open(store.catalog_path()).unwrap();
    connection
        .execute(
            "DELETE FROM saved_conversations WHERE conversation_id = 'status-session'",
            [],
        )
        .unwrap();
    drop(connection);
    assert!(store.saved_session("status-session").unwrap().is_some());

    let after = store.catalog_status();
    assert!(after.indexed_queries > before.indexed_queries);
    assert!(after.exact_repairs > before.exact_repairs);
    assert!(after.full_scans >= before.full_scans);
    let _ = fs::remove_dir_all(root);
}

/// Verifies rebuild rejects future schemas and removes stale temporary files.
#[test]
fn transcript_store_catalog_rebuild_rejects_future_schema_and_cleans_temporary_files() {
    let root = temp_root("catalog-rebuild-guards");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();
    fs::write(root.join(".catalog.sqlite3.rebuild"), b"stale").unwrap();
    fs::write(root.join(".catalog.sqlite3.rebuild-wal"), b"stale").unwrap();

    store.rebuild_catalog(101).unwrap();
    assert!(!root.join(".catalog.sqlite3.rebuild").exists());
    assert!(!root.join(".catalog.sqlite3.rebuild-wal").exists());

    let connection = Connection::open(store.catalog_path()).unwrap();
    connection.pragma_update(None, "user_version", 5).unwrap();
    drop(connection);
    let error = store.rebuild_catalog(102).unwrap_err();
    assert!(error.message().contains("refusing to rebuild or downgrade"));
    let connection = Connection::open(store.catalog_path()).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 5);
    let _ = fs::remove_dir_all(root);
}

/// Verifies a failed rebuild removes its temporary SQLite family and leaves
/// the previously healthy catalog available for indexed discovery.
#[test]
fn transcript_store_catalog_failed_rebuild_cleans_temporary_files() {
    let root = temp_root("catalog-failed-rebuild-cleanup");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();
    store
        .append(&entry("healthy", 1, TranscriptRole::User))
        .unwrap();
    fs::write(
        root.join("healthy").join("summary.json"),
        b"not valid summary json\n",
    )
    .unwrap();

    let error = store.rebuild_catalog(101).unwrap_err();
    assert!(
        error
            .message()
            .contains("conversation summary decode failed")
    );
    assert!(!root.join(".catalog.sqlite3.rebuild").exists());
    assert!(!root.join(".catalog.sqlite3.rebuild-wal").exists());
    assert!(!root.join(".catalog.sqlite3.rebuild-shm").exists());
    assert!(store.catalog_status().integrity_ok);
    assert!(store.catalog_saved_session("healthy").unwrap().is_some());
    let _ = fs::remove_dir_all(root);
}

/// Verifies status detects lock contention without waiting or scanning payloads.
#[test]
fn transcript_store_catalog_status_reports_lock_contention() {
    let root = temp_root("catalog-lock-status");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();
    let lock_path = root.join(".catalog-migration.lock");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
        .unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();

    let status = store.catalog_status();
    assert!(!status.lock_available);
    assert!(status.integrity_ok);
    let _ = fs::remove_dir_all(root);
}

/// Catalog mutation and status must not use another file as the shared lock.
#[test]
fn transcript_store_catalog_refuses_aliased_lock() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    use crate::TranscriptStoreErrorKind;

    let root = temp_root("catalog-aliased-lock");
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();
    let lock = root.join(".catalog-migration.lock");
    let target = root.join("unrelated-file");
    fs::remove_file(&lock).unwrap();
    fs::write(&target, b"unrelated").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();

    for link in [symlink::<&Path, &Path>, fs::hard_link::<&Path, &Path>] {
        link(&target, &lock).unwrap();
        let available = store.catalog_status().lock_available;
        let result = store.rebuild_catalog(101);
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert!(!available);
        assert_eq!(
            result.unwrap_err().kind(),
            TranscriptStoreErrorKind::Conflict
        );
        assert_eq!(mode, 0o640);
        assert_eq!(fs::read(&target).unwrap(), b"unrelated");
        fs::remove_file(&lock).unwrap();
    }
    store.rebuild_catalog(102).unwrap();
    assert!(store.catalog_status().integrity_ok);
    fs::remove_dir_all(root).unwrap();
}

/// Verifies an explicit rebuild reports bounded lock contention instead of
/// waiting indefinitely or entering the recovery scanner concurrently.
#[test]
fn transcript_store_catalog_rebuild_reports_bounded_lock_contention() {
    let budget = std::time::Duration::from_millis(50);
    check_rebuild_lock_contention(budget, |store| {
        crate::catalog::rebuild_with_lock_budget(store, 101, budget)
    });
}

/// Keep a real production-entrypoint deadline check available without making
/// every default harness spend five seconds holding an intentionally busy lock.
#[test]
#[ignore = "exercises the full five-second production catalog lock budget"]
fn transcript_store_catalog_rebuild_reports_production_lock_contention() {
    check_rebuild_lock_contention(std::time::Duration::from_secs(5), |store| {
        store.rebuild_catalog(101)
    });
}

fn check_rebuild_lock_contention(
    minimum_wait: std::time::Duration,
    rebuild: impl FnOnce(&AgentTranscriptStore) -> crate::error::Result<()>,
) {
    let root = temp_root("catalog-lock-rebuild");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store.initialize(100).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join(".catalog-migration.lock"))
        .unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();

    let start = std::time::Instant::now();
    let error = rebuild(&store).unwrap_err();

    assert!(start.elapsed() >= minimum_wait);
    assert!(error.message().contains("migration lock is busy"));
    assert!(!root.join(".catalog.sqlite3.rebuild").exists());
    assert!(store.catalog_status().integrity_ok);
    drop(lock);
    let _ = fs::remove_dir_all(root);
}

/// Verifies the generated-title sidecar bounds, stores, and retires titles.
#[test]
fn generated_title_mirror_bounds_and_retires_stored_titles() {
    let root = temp_root("generated-title-mirror");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());

    assert!(
        store
            .mirror_session_generated_title("title-session", "  Inspect\tTHE\nbacklog  ", 30)
            .unwrap()
    );
    assert_eq!(
        store
            .session_generated_title("title-session")
            .unwrap()
            .expect("stored title")
            .title,
        "Inspect THE backlog"
    );
    // An unchanged refresh is answered from this handle without touching the index.
    assert!(
        !store
            .mirror_session_generated_title("title-session", "Inspect THE backlog", 31)
            .unwrap()
    );
    // Oversize input is truncated to the shared title bound, not stored raw.
    assert!(
        store
            .mirror_session_generated_title("title-session", &"alpha ".repeat(40), 32)
            .unwrap()
    );
    let bounded = store
        .session_generated_title("title-session")
        .unwrap()
        .expect("bounded title")
        .title;
    assert!(bounded.chars().count() <= mez_agent::transcript::MAX_SESSION_TITLE_CHARS);
    assert!(bounded.starts_with("alpha alpha"));
    // A title that bounds to nothing retires the retained value.
    assert!(
        store
            .mirror_session_generated_title("title-session", "\u{7}\n", 33)
            .unwrap()
    );
    assert_eq!(
        store.session_generated_title("title-session").unwrap(),
        None
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies an unreadable generated-title index recovers on the next write.
#[test]
fn unreadable_generated_title_index_recovers_on_the_next_write() {
    let root = temp_root("generated-title-recovery");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("session-titles.json"), "{ not a title index").unwrap();

    assert!(
        store
            .mirror_session_generated_title("recovered-title", "Recovered title", 10)
            .unwrap()
    );
    assert_eq!(
        store
            .session_generated_title("recovered-title")
            .unwrap()
            .expect("recovered title")
            .title,
        "Recovered title"
    );
    assert!(root.join(".session-titles.json.unreadable").exists());
    let _ = fs::remove_dir_all(root);
}

/// Verifies an over-budget generated-title index is rebuilt, not left disabled.
#[test]
fn over_budget_generated_title_index_recovers_on_the_next_write() {
    let root = temp_root("generated-title-over-budget");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("session-titles.json"),
        "x".repeat(4 * 1024 * 1024 + 1),
    )
    .unwrap();

    assert!(
        store
            .mirror_session_generated_title("rebuilt-title", "Rebuilt title", 10)
            .unwrap()
    );
    assert_eq!(
        store
            .session_generated_title("rebuilt-title")
            .unwrap()
            .expect("rebuilt title")
            .title,
        "Rebuilt title"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies generated-title growth stays bounded by dropping the oldest rows.
#[test]
fn generated_title_mirror_compacts_to_its_entry_cap() {
    let root = temp_root("generated-title-compaction");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone())
        .with_session_title_mirror_max_entries(2)
        .unwrap();

    for (conversation, updated_at) in [
        ("oldest-title", 1_u64),
        ("middle-title", 2),
        ("newest-title", 3),
    ] {
        assert!(
            store
                .mirror_session_generated_title(conversation, "Bounded title", updated_at)
                .unwrap()
        );
    }
    assert_eq!(store.session_generated_title("oldest-title").unwrap(), None);
    assert!(
        store
            .session_generated_title("middle-title")
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .session_generated_title("newest-title")
            .unwrap()
            .is_some()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies a stored title is pruned when its conversation closes.
#[test]
fn removing_a_generated_title_prunes_only_that_conversation() {
    let root = temp_root("generated-title-prune");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    assert!(
        store
            .mirror_session_generated_title("pruned-title", "Ship the pruned title", 10)
            .unwrap()
    );
    assert!(
        store
            .mirror_session_generated_title("retained-title", "Ship the retained title", 11)
            .unwrap()
    );

    assert!(store.remove_session_title_mirror("pruned-title").unwrap());
    assert!(!store.remove_session_title_mirror("pruned-title").unwrap());
    assert_eq!(store.session_generated_title("pruned-title").unwrap(), None);
    assert!(
        store
            .session_generated_title("retained-title")
            .unwrap()
            .is_some()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies title generation is only considered before a title already exists.
#[test]
fn generated_title_generation_is_only_useful_without_a_stored_title() {
    let root = temp_root("generated-title-useful");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());

    assert!(
        !store
            .session_title_generation_probe("useful-session")
            .unwrap()
            .has_stored_generated_title
    );
    assert!(
        store
            .mirror_session_generated_title("useful-session", "Bounded title", 10)
            .unwrap()
    );
    assert!(
        store
            .session_title_generation_probe("useful-session")
            .unwrap()
            .has_stored_generated_title
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies a manual name, never a failed probe, refuses a title request.
#[test]
fn generated_title_generation_probe_reports_a_manual_name() {
    let root = temp_root("generated-title-manual-name");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("named-title-session", 1, TranscriptRole::User))
        .unwrap();
    store
        .name_session("named-title-session", "Operator name", 10, None, false)
        .unwrap();

    let probe = store
        .session_title_generation_probe("named-title-session")
        .unwrap();
    assert!(probe.has_manual_name);
    assert!(!probe.has_stored_generated_title);
    let _ = fs::remove_dir_all(root);
}

/// Verifies an unreadable, oversized, or version-mismatched title index is its
/// own failed probe and that a later probe rebuilds generation.
#[test]
fn generated_title_generation_probe_recovers_from_an_unreadable_index() {
    let cases = [
        ("corrupt", "{ not a title index".to_string()),
        ("oversized", "x".repeat(4 * 1024 * 1024 + 1)),
        (
            "version",
            serde_json::json!({"version": 99_u64, "titles": []}).to_string(),
        ),
    ];
    for (name, contents) in cases {
        let root = temp_root(&format!("generated-title-probe-{name}"));
        let _ = fs::remove_dir_all(&root);
        let store = AgentTranscriptStore::new(root.clone());
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("session-titles.json"), contents).unwrap();

        // A failed probe is an error, never a manual-name answer.
        assert!(
            store
                .session_title_generation_probe("probe-session")
                .is_err(),
            "{name} probe must fail"
        );
        assert_eq!(store.session_title_mirror_status().recoveries, 1, "{name}");
        assert!(
            root.join(".session-titles.json.unreadable").exists(),
            "{name}"
        );

        // The quarantined index reads as empty, so the next admission is admitted
        // and the next write rebuilds the index.
        let probe = store
            .session_title_generation_probe("probe-session")
            .unwrap();
        assert!(!probe.has_manual_name, "{name}");
        assert!(!probe.has_stored_generated_title, "{name}");
        assert!(
            store
                .mirror_session_generated_title("probe-session", "Rebuilt title", 10)
                .unwrap(),
            "{name}"
        );
        assert_eq!(
            store
                .session_generated_title("probe-session")
                .unwrap()
                .expect("rebuilt title")
                .title,
            "Rebuilt title",
            "{name}"
        );
        let _ = fs::remove_dir_all(root);
    }
}

/// Verifies a late settle cannot re-insert a title for a deleted conversation.
#[test]
fn deleting_a_conversation_keeps_a_late_generated_title_out_of_the_index() {
    let root = temp_root("generated-title-deleted");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("deleted-title-session", 1, TranscriptRole::User))
        .unwrap();
    assert!(
        store
            .mirror_session_generated_title("deleted-title-session", "First title", 10)
            .unwrap()
    );
    assert!(store.delete("deleted-title-session").unwrap());

    // The worker that started before the delete settles afterwards.
    assert!(
        !store
            .mirror_session_generated_title("deleted-title-session", "Late title", 11)
            .unwrap(),
        "a deleted conversation must not accept a late generated title"
    );
    assert_eq!(
        store
            .session_generated_title("deleted-title-session")
            .unwrap(),
        None
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies archived deletion and replay of its delete journal prune generated
/// title mirrors and retain the same late-worker tombstone as active deletion.
///
/// Archived payloads have no active session directory, so both the ordinary
/// delete path and startup recovery must explicitly retire display cache state;
/// otherwise a title worker started before archival deletion can resurrect a
/// deleted conversation in the generated-title index.
#[test]
fn archived_deletion_and_recovery_prune_generated_titles_and_tombstone_late_workers() {
    for interrupted in [false, true] {
        let root = temp_root(if interrupted {
            "archived-title-delete-recovery"
        } else {
            "archived-title-delete"
        });
        let _ = fs::remove_dir_all(&root);
        let store = AgentTranscriptStore::new(root.clone());
        let conversation_id = if interrupted {
            "archived-title-recovery"
        } else {
            "archived-title-direct"
        };
        store
            .append(&entry(conversation_id, 1, TranscriptRole::User))
            .unwrap();
        assert!(
            store
                .mirror_session_generated_title(conversation_id, "Archived title", 10)
                .unwrap()
        );
        store.archive_session(conversation_id, 20).unwrap();

        if interrupted {
            fs::create_dir_all(root.join(".archive-recovery")).unwrap();
            fs::write(
                root.join(format!(".archive-recovery/{conversation_id}.json")),
                format!(
                    "{{\"version\":1,\"conversation_id\":\"{conversation_id}\",\"operation\":\"delete\",\"payload_layout\":\"directory\"}}"
                ),
            )
            .unwrap();
            fs::remove_file(root.join(format!("archived/{conversation_id}.tar.zst"))).unwrap();
            store.initialize(30).unwrap();
        } else {
            assert!(store.delete_archived_session(conversation_id).unwrap());
        }

        assert_eq!(
            store.session_generated_title(conversation_id).unwrap(),
            None
        );
        assert!(
            !store
                .mirror_session_generated_title(conversation_id, "Late archived title", 40)
                .unwrap(),
            "{} deletion must reject a late title worker",
            if interrupted { "recovered" } else { "direct" }
        );
        assert_eq!(
            store.session_generated_title(conversation_id).unwrap(),
            None
        );
        let _ = fs::remove_dir_all(root);
    }
}

/// Verifies the persisted objective mirror tracks published refreshes and that
/// archived rows still render a title from the mirrored cache.
#[test]
fn objective_title_mirror_tracks_published_objective_refreshes() {
    let root = temp_root("objective-title-mirror");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut prompt = entry("mirror-session", 1, TranscriptRole::User);
    prompt.content = "Inspect the saved-session backlog".to_string();
    store.append(&prompt).unwrap();

    assert!(
        store
            .mirror_session_objective("mirror-session", "  Inspect\tthe\nbacklog  ", 30)
            .unwrap()
    );
    assert_eq!(
        store
            .session_objective_mirror("mirror-session")
            .unwrap()
            .map(|mirror| mirror.objective),
        Some("Inspect the backlog".to_string())
    );
    assert!(
        !store
            .mirror_session_objective("mirror-session", "Inspect the backlog", 31)
            .unwrap(),
        "an unchanged bounded objective must not rewrite the mirror"
    );
    assert!(
        store
            .mirror_session_objective("mirror-session", "Review the merged backlog", 32)
            .unwrap()
    );

    let session = store.saved_session("mirror-session").unwrap().unwrap();
    assert_eq!(
        session.objective_title.as_deref(),
        Some("Review the merged backlog")
    );

    store.archive_session("mirror-session", 40).unwrap();
    let archived = store
        .query_saved_sessions(&SavedSessionQuery {
            lifecycle: SavedSessionLifecycleFilter::Archived,
            directory: None,
            project_root: None,
            include_subagents: true,
            require_latest_user_prompt: false,
            search: None,
            anchor: None,
            limit: 10,
        })
        .unwrap()
        .sessions;
    let archived_row = archived
        .iter()
        .find(|session| session.summary.conversation_id == "mirror-session")
        .expect("archived session row");
    assert_eq!(
        archived_row.objective_title.as_deref(),
        Some("Review the merged backlog")
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies mirror writes reuse the shared title bounds and that an objective
/// that bounds to nothing retires the retained mirror.
#[test]
fn objective_title_mirror_bounds_published_values() {
    let root = temp_root("objective-title-bounds");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());

    assert!(
        store
            .mirror_session_objective("bounded-mirror", &"alpha ".repeat(40), 10)
            .unwrap()
    );
    let stored = store
        .session_objective_mirror("bounded-mirror")
        .unwrap()
        .expect("bounded mirror")
        .objective;
    assert!(stored.chars().count() <= 80, "{stored}");
    assert!(!stored.ends_with(' '), "{stored}");

    assert!(
        store
            .mirror_session_objective("bounded-mirror", "\u{7}\n", 11)
            .unwrap(),
        "an unboundable objective retires the retained mirror"
    );
    assert_eq!(
        store
            .session_objective_mirror("bounded-mirror")
            .unwrap()
            .map(|mirror| mirror.objective),
        None
    );
    assert!(
        !store
            .mirror_session_objective("bounded-mirror", "   ", 12)
            .unwrap(),
        "retiring an absent mirror changes nothing"
    );
    assert!(
        store
            .mirror_session_objective("bounded-mirror", "Reusable objective", 13)
            .unwrap(),
        "a retired mirror can be rebuilt"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies an unreadable mirror index degrades row rendering while the next
/// mirror write quarantines the bad file and rebuilds the index.
#[test]
fn unreadable_objective_title_mirror_index_recovers_on_the_next_write() {
    let root = temp_root("objective-title-recover");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("plain-session", 1, TranscriptRole::User))
        .unwrap();
    assert!(
        store
            .saved_session("plain-session")
            .unwrap()
            .unwrap()
            .objective_title
            .is_none()
    );

    fs::write(root.join("session-objectives.json"), "{ not json").unwrap();
    let session = store.saved_session("plain-session").unwrap().unwrap();
    assert!(session.objective_title.is_none());
    assert!(store.session_objective_mirror("plain-session").is_err());
    assert!(
        !store
            .mirror_session_objective("plain-session", "\u{7}", 12)
            .unwrap(),
        "retiring from an unreadable index changes no mirror"
    );
    assert!(
        store
            .mirror_session_objective("plain-session", "Recovered objective", 13)
            .unwrap(),
        "the next mirror write rebuilds an unreadable index"
    );
    assert_eq!(
        store
            .session_objective_mirror("plain-session")
            .unwrap()
            .map(|mirror| mirror.objective),
        Some("Recovered objective".to_string())
    );
    assert_eq!(
        store
            .saved_session("plain-session")
            .unwrap()
            .unwrap()
            .objective_title
            .as_deref(),
        Some("Recovered objective")
    );
    let status = store.session_objective_mirror_status();
    assert_eq!(status.recoveries, 1);
    assert!(status.quarantined_index);
    assert!(
        status
            .last_recovery_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("decode failed")),
        "{status:?}"
    );

    assert!(store.delete("plain-session").unwrap());
    assert!(
        store
            .session_objective_mirror("plain-session")
            .unwrap()
            .is_none(),
        "a delete prunes the recovered index"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies a version-mismatched mirror index recovers on the next write.
#[test]
fn version_mismatched_objective_title_mirror_index_recovers_on_the_next_write() {
    let root = temp_root("objective-title-version");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("session-objectives.json"),
        "{\"version\":9,\"objectives\":[]}",
    )
    .unwrap();

    assert!(
        store
            .mirror_session_objective("versioned-mirror", "Recovered objective", 10)
            .unwrap()
    );
    assert_eq!(
        store
            .session_objective_mirror("versioned-mirror")
            .unwrap()
            .map(|mirror| mirror.objective),
        Some("Recovered objective".to_string())
    );
    assert_eq!(store.session_objective_mirror_status().recoveries, 1);
    let _ = fs::remove_dir_all(root);
}

/// Verifies an over-budget mirror index recovers on the next write.
#[test]
fn over_budget_objective_title_mirror_index_recovers_on_the_next_write() {
    let root = temp_root("objective-title-over-budget");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    fs::create_dir_all(&root).unwrap();
    let over_budget = usize::try_from(SESSION_OBJECTIVE_MIRRORS_MAX_BYTES)
        .expect("mirror byte bound fits usize")
        + 1;
    fs::write(
        root.join("session-objectives.json"),
        " ".repeat(over_budget),
    )
    .unwrap();

    assert!(
        store
            .mirror_session_objective("over-budget-mirror", "Rebuilt objective", 10)
            .unwrap(),
        "an over-budget index is rebuilt from the incoming value"
    );
    assert_eq!(
        store
            .session_objective_mirror("over-budget-mirror")
            .unwrap()
            .map(|mirror| mirror.objective),
        Some("Rebuilt objective".to_string())
    );
    assert_eq!(store.session_objective_mirror_status().recoveries, 1);
    let _ = fs::remove_dir_all(root);
}

/// Verifies an over-cap mirror index compacts to its bounded entry count.
#[test]
fn over_cap_objective_title_mirror_index_compacts_on_write() {
    let root = temp_root("objective-title-over-cap");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    fs::create_dir_all(&root).unwrap();
    let objectives = (0..SESSION_OBJECTIVE_MIRRORS_MAX_ENTRIES + 40)
        .map(|index| super::types::SessionObjectiveMirror {
            conversation_id: format!("mirrored-{index:04}"),
            objective: format!("Bounded objective {index}"),
            updated_at_unix_seconds: index as u64,
        })
        .collect::<Vec<_>>();
    fs::write(
        root.join("session-objectives.json"),
        serde_json::to_vec(&serde_json::json!({ "version": 1, "objectives": objectives })).unwrap(),
    )
    .unwrap();

    assert!(
        store
            .mirror_session_objective("newest-mirror", "Newest objective", 10_000)
            .unwrap()
    );

    let raw = fs::read_to_string(root.join("session-objectives.json")).unwrap();
    let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let retained = value["objectives"].as_array().unwrap();
    assert_eq!(retained.len(), SESSION_OBJECTIVE_MIRRORS_MAX_ENTRIES);
    assert!(
        retained
            .iter()
            .any(|record| record["conversation_id"] == "newest-mirror")
    );
    assert!(
        !retained
            .iter()
            .any(|record| record["conversation_id"] == "mirrored-0000"),
        "the oldest mirrors are evicted first"
    );
    assert_eq!(
        store
            .session_objective_mirror("newest-mirror")
            .unwrap()
            .map(|mirror| mirror.objective),
        Some("Newest objective".to_string())
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies an unchanged mirror refresh performs no index read or write.
#[test]
fn unchanged_objective_title_mirror_refresh_skips_the_index() {
    let root = temp_root("objective-title-throttle");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());

    assert!(
        store
            .mirror_session_objective("throttled-mirror", "Stable objective", 10)
            .unwrap()
    );
    let before = store.session_objective_mirror_status();
    assert!(before.index_reads > 0, "{before:?}");
    assert!(before.index_writes > 0, "{before:?}");

    assert!(
        !store
            .mirror_session_objective("throttled-mirror", "  Stable   objective ", 11)
            .unwrap(),
        "an unchanged bounded objective must not rewrite the mirror"
    );
    let unchanged = store.session_objective_mirror_status();
    assert_eq!(unchanged.index_reads, before.index_reads);
    assert_eq!(unchanged.index_writes, before.index_writes);

    assert!(
        store
            .mirror_session_objective("throttled-mirror", "Changed objective", 12)
            .unwrap()
    );
    assert!(
        store.session_objective_mirror_status().index_writes > unchanged.index_writes,
        "a changed objective still writes"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies session-name validation rejects control and format characters.
#[test]
fn session_name_validation_rejects_format_characters() {
    let root = temp_root("session-name-format");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("format-name-session", 1, TranscriptRole::User))
        .unwrap();

    for name in [
        "Bidi\u{202e}name",
        "Zero\u{200b}width",
        "Isolate\u{2066}name",
        "Control\u{7}name",
    ] {
        let error = store
            .name_session("format-name-session", name, 10, None, false)
            .unwrap_err();
        assert!(
            error.message().contains("control or format"),
            "{name:?}: {}",
            error.message()
        );
    }
    assert!(
        store
            .name_session("format-name-session", "Plain name", 10, None, false)
            .is_ok()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies deleting a conversation prunes its persisted objective mirror.
#[test]
fn deleting_a_conversation_prunes_its_objective_title_mirror() {
    let root = temp_root("objective-title-prune");
    let _ = fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&entry("pruned-mirror", 1, TranscriptRole::User))
        .unwrap();
    store
        .mirror_session_objective("pruned-mirror", "Ship the pruned title", 10)
        .unwrap();

    assert!(store.delete("pruned-mirror").unwrap());

    assert!(
        store
            .session_objective_mirror("pruned-mirror")
            .unwrap()
            .is_none()
    );
    let _ = fs::remove_dir_all(root);
}

/// A single valid record larger than the context-preview byte window must still
/// allocate the next sequence; allocation reads only the final record.
#[test]
fn transcript_sequence_allocation_reads_large_complete_records() {
    let root = temp_root("sequence-large-record");
    let store = AgentTranscriptStore::new(root.clone());
    let mut large = entry("large-record", 1, TranscriptRole::Assistant);
    large.content = "x".repeat(3 * 1024 * 1024);
    assert!(store.append_many(std::slice::from_ref(&large)).unwrap() > 0);
    assert_eq!(
        store.next_sequence("large-record").unwrap(),
        2,
        "a valid oversized record still allocates the next sequence"
    );
    let follow = entry("large-record", 2, TranscriptRole::User);
    assert!(store.append_many(&[follow]).unwrap() > 0);
    assert_eq!(store.next_sequence("large-record").unwrap(), 3);
    let small = entry("small-record", 1, TranscriptRole::User);
    assert!(store.append_many(&[small]).unwrap() > 0);
    assert_eq!(store.next_sequence("small-record").unwrap(), 2);
    assert_eq!(
        store.next_sequence("absent-record").unwrap_err().kind(),
        crate::TranscriptStoreErrorKind::NotFound
    );
    let _ = fs::remove_dir_all(root);
}

/// A final row whose recorded conversation differs from the requested one must
/// not authorize the next sequence.
#[test]
fn transcript_sequence_allocation_rejects_a_foreign_final_row() {
    let root = temp_root("sequence-foreign-row");
    let store = AgentTranscriptStore::new(root.clone());
    let foreign = entry("other-conversation", 7, TranscriptRole::User);
    let path = store.transcript_path("wanted-conversation").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, encode_transcript_entry(&foreign).unwrap()).unwrap();
    let error = store.next_sequence("wanted-conversation").unwrap_err();
    assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::InvalidState);
    let _ = fs::remove_dir_all(root);
}

/// Boundary sizes, escaping, an empty file and sequence exhaustion all keep the
/// allocation contract: the backward scan straddles its 64 KiB chunk edges, the
/// encoded row stays one record, and overflow is reported rather than wrapped.
#[test]
fn transcript_sequence_allocation_handles_boundaries_and_exhaustion() {
    let root = temp_root("sequence-boundaries");
    let store = AgentTranscriptStore::new(root.clone());

    // Empty file allocates the first sequence.
    let empty_path = store.transcript_path("empty-record").unwrap();
    fs::create_dir_all(empty_path.parent().unwrap()).unwrap();
    fs::write(&empty_path, b"").unwrap();
    assert_eq!(store.next_sequence("empty-record").unwrap(), 1);

    // Chunk-edge and escaping cases: 64 KiB minus one, exactly 64 KiB, plus one,
    // and content carrying newlines, backslashes and non-ASCII text.
    for (name, content) in [
        ("edge-64k-minus-one", "a".repeat(64 * 1024 - 1)),
        ("edge-64k", "b".repeat(64 * 1024)),
        ("edge-64k-plus-one", "c".repeat(64 * 1024 + 1)),
        (
            "escaped-content",
            "line\nwith\\backslash and unicode \u{1f600} tail".to_string(),
        ),
    ] {
        let mut row = entry(name, 1, TranscriptRole::Assistant);
        row.content = content;
        assert!(store.append_many(std::slice::from_ref(&row)).unwrap() > 0);
        assert_eq!(store.next_sequence(name).unwrap(), 2, "{name}");
    }

    // Exhaustion is explicit rather than a saturated duplicate sequence.
    let mut exhausted = entry("exhausted-record", 1, TranscriptRole::User);
    exhausted.sequence = u64::MAX;
    let exhausted_path = store.transcript_path("exhausted-record").unwrap();
    fs::create_dir_all(exhausted_path.parent().unwrap()).unwrap();
    fs::write(
        &exhausted_path,
        encode_transcript_entry(&exhausted).unwrap(),
    )
    .unwrap();
    let error = store.next_sequence("exhausted-record").unwrap_err();
    assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::InvalidState);
    let _ = fs::remove_dir_all(root);
}

/// A tail whose final record has no terminating newline is reported as
/// unterminated framing rather than being decoded as a complete row.
#[test]
fn transcript_sequence_allocation_reports_an_unterminated_tail() {
    let root = temp_root("sequence-torn-tail");
    let store = AgentTranscriptStore::new(root.clone());
    let row = entry("torn-record", 1, TranscriptRole::User);
    let encoded = encode_transcript_entry(&row).unwrap();
    let path = store.transcript_path("torn-record").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let truncated = encoded.trim_end_matches('\n');
    fs::write(&path, truncated).unwrap();
    let error = store.next_sequence("torn-record").unwrap_err();
    assert_eq!(error.kind(), crate::TranscriptStoreErrorKind::InvalidState);
    assert!(
        error.message().contains("not newline-terminated"),
        "{}",
        error.message()
    );
    let _ = fs::remove_dir_all(root);
}

/// Produces an exact version7 fixture for independent legacy migration owners.
/// These callers supply unknown native epochs; removing the row8 tail must not
/// fabricate an original binding or shift any older ownership/steering fields.
fn pre_native_epoch_metadata(encoded: &str) -> String {
    let (encoded, budget) = encoded.rsplit_once('\t').unwrap();
    assert_eq!(budget, "null");
    let (prefix, epoch) = encoded.rsplit_once('\t').unwrap();
    assert_eq!(epoch, "null");
    prefix.replacen(
        "mez-agent-session-metadata/9",
        "mez-agent-session-metadata/7",
        1,
    )
}
