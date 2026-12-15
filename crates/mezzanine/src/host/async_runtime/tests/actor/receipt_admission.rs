//! Native-free receipt admission race coverage through the actor persistence FIFO.
//!
//! Only the in-memory session/actor and real temporary-file persistence worker
//! run here. The isolated projection constructor disables editor/environment
//! discovery and global terminal policy; no pane process, provider, external
//! action, socket listener or other effect service is started. Every channel
//! wait is bounded and all workers finish before temporary-store cleanup.

use super::super::*;
use crate::test_support::runtime::SessionFixture;
use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

struct ReceiptTestRoot(std::path::PathBuf);

impl ReceiptTestRoot {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "mez-receipt-saturation-{:032x}",
            rand::random::<u128>()
        ));
        std::fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for ReceiptTestRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Builds one valid immutable receipt row without provider or live pane state.
fn row(conversation_id: &str) -> TranscriptEntry {
    TranscriptEntry {
        conversation_id: conversation_id.into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "exact accepted row".into(),
    }
}

/// B receives its real durable admission reply while A holds its scan lease.
/// A's next row must still wait, and no RAW append is implied by either reply.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_admits_independent_receipt_while_original_scan_is_held() {
    use crate::storage::transcript::TranscriptAppendBatch;

    let root = std::env::temp_dir().join(format!(
        "mez-receipt-lanes-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    std::fs::create_dir_all(root.join(".append-receipts")).unwrap();
    let store = AgentTranscriptStore::new(root.clone());
    let a = row("conversation-a");
    let b = row("conversation-b");
    let follower = TranscriptEntry {
        sequence: 2,
        ..a.clone()
    };
    let effect = |row: &TranscriptEntry| RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: store.transcript_path(&row.conversation_id).unwrap(),
        batch: TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap(),
    };
    let mut service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    service.queue_transcript_for_tests(effect(&a));
    let (observed, entered) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    store.gate_conversation_receipt_enumeration_for_tests(&a.conversation_id, observed, resume);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5)))
            .await
            .unwrap()
            .unwrap();
        let mut dependent = Box::pin(handle.queue_runtime_side_effects(vec![effect(&follower)]));
        let mut independent = Box::pin(handle.queue_runtime_side_effects(vec![effect(&b)]));
        let before_release = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                biased;
                result = &mut dependent => (true, result),
                result = &mut independent => (false, result),
            }
        })
        .await;
        let b_receipt = matches!(&before_release, Ok((false, Ok(1))))
            .then(|| store.has_unsettled_append_receipts(&b.conversation_id));
        let b_raw = store.transcript_path(&b.conversation_id).unwrap().exists();
        let metrics_before_release = handle.metrics().await.unwrap();
        release.send(()).unwrap();
        let follower_reply = match &before_release {
            Ok((true, _)) => None,
            _ => Some(dependent.await),
        };
        if !matches!(&before_release, Ok((false, _))) {
            let _ = independent.await;
        }
        handle.shutdown().await.unwrap();
        (
            before_release,
            b_receipt,
            b_raw,
            follower_reply,
            metrics_before_release,
        )
    };
    let ((before_release, b_receipt, b_raw, follower_reply, metrics_before_release), _) =
        tokio::join!(client, actor.run());
    let pending = store.pending_append_receipts();
    std::fs::remove_dir_all(root).unwrap();
    assert!(matches!(before_release, Ok((false, Ok(1)))));
    assert!(b_receipt.unwrap().unwrap());
    assert!(!b_raw);
    use crate::host::async_runtime::AsyncRuntimeLatencyPhase as Phase;
    for phase in [
        Phase::TranscriptReceiptDependencyWait,
        Phase::TranscriptReceiptBlocking,
    ] {
        assert_eq!(metrics_before_release.phase_latency(phase).observations, 1);
    }
    assert_eq!(follower_reply.unwrap().unwrap(), 1);
    assert_eq!(pending.unwrap(), vec![vec![a], vec![follower], vec![b]]);
}

/// A producer reply covers the full submission, but B can commit while A's
/// receipt is held. A's next row must still wait for its predecessor.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_mixed_submission_releases_independent_write_before_reply() {
    assert_mixed_submission_releases_independent_write(false, 2).await;
}

/// An audit after both owners must not serialize their receipt admission.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_mixed_submission_with_trailing_audit() {
    assert_mixed_submission_releases_independent_write(true, 2).await;
}

/// A busy lane with four proposals still counts as one owner, not four.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_mixed_submission_counts_owners_not_effects() {
    assert_mixed_submission_releases_independent_write(true, 4).await;
}

async fn assert_mixed_submission_releases_independent_write(trailing_audit: bool, a_rows: u64) {
    use crate::host::async_runtime::side_effects::{
        WithheldPersistenceAck, run_persistence_with_withheld_ack_for_tests,
    };
    use crate::runtime::PersistenceEvent;
    use crate::storage::transcript::TranscriptAppendBatch;

    let root = std::env::temp_dir().join(format!(
        "mez-mixed-receipts-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let store = AgentTranscriptStore::new(&root);
    let a = row("mixed-a");
    let a_path = store.transcript_path(&a.conversation_id).unwrap();
    let lane_a: Vec<_> = (1..=a_rows)
        .map(|sequence| TranscriptEntry {
            sequence,
            ..a.clone()
        })
        .collect();
    let b = row("mixed-b");
    let b_path = store.transcript_path(&b.conversation_id).unwrap();
    let b_batch = TranscriptAppendBatch::owned_rows(vec![b.clone()]).unwrap();
    let effect = |row: &TranscriptEntry| RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: store.transcript_path(&row.conversation_id).unwrap(),
        batch: TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap(),
    };
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    // Provision the directory so the gate observes A's conversation scan.
    std::fs::create_dir(root.join(".append-receipts")).unwrap();
    let (observed, entered) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    store.gate_conversation_receipt_enumeration_for_tests(&a.conversation_id, observed, resume);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let audit_path = root.join("audit.jsonl");
    let audit_bytes = b"{\"event\":\"after-receipts\"}\n";
    let client = async {
        let mut effects: Vec<_> = lane_a.iter().map(effect).collect();
        effects.push(RuntimeSideEffect::PersistTranscriptEntries {
            store: store.clone(),
            path: b_path.clone(),
            batch: b_batch.clone(),
        });
        if trailing_audit {
            effects.push(RuntimeSideEffect::PersistAuditLog {
                path: audit_path.clone(),
                bytes: audit_bytes.to_vec(),
                retention: crate::security::audit::AuditRetentionPolicy::default(),
            });
        }
        let mut producer = Box::pin(handle.queue_runtime_side_effects(effects));
        let stop = std::cell::Cell::new(false);
        let (send, mut ack) = tokio::sync::oneshot::channel();
        let writer = run_persistence_with_withheld_ack_for_tests(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 10_000,
                idle_interval: Duration::from_millis(1),
                ..Default::default()
            },
            WithheldPersistenceAck::Transcript,
            send,
            |_, _| stop.get(),
        );
        let observe = async {
            let first_success = async {
                tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5)))
                    .await
                    .unwrap()
                    .unwrap();
                (&mut ack).await.unwrap()
            };
            let (event, early) = tokio::select! {
                biased;
                result = &mut producer => (None, Some(result)),
                result = tokio::time::timeout(Duration::from_secs(6), first_success) => (result.ok(), None),
            };
            let before_release = if let Some(event) = event {
                let is_b = matches!(&event, PersistenceEvent::TranscriptClaim { outcome, .. }
                    if matches!(outcome.as_ref(), PersistenceEvent::TranscriptCompleted { batch, path, .. }
                        if batch == &b_batch && path == &b_path));
                let owned_before_ack = handle
                    .owns_transcript_claim_for_tests(b_batch.clone(), b_path.clone())
                    .await
                    .unwrap();
                let mut events = RuntimeEventBatch::new();
                events.push(RuntimeEvent::Persistence(event));
                handle.submit_runtime_events(events).await.unwrap();
                let owned_after_ack = handle
                    .owns_transcript_claim_for_tests(b_batch.clone(), b_path.clone())
                    .await
                    .unwrap();
                let metrics = handle.metrics().await.unwrap();
                Some((
                    is_b,
                    owned_before_ack,
                    owned_after_ack,
                    store.inspect(&b.conversation_id).unwrap(),
                    store.has_unsettled_append_receipts(&b.conversation_id).unwrap(),
                    a_path.exists(),
                    audit_path.exists(),
                    metrics.persistence_queue_head.map(|(_, state)| state),
                    metrics.phase_latency(
                        crate::host::async_runtime::AsyncRuntimeLatencyPhase::TranscriptReceiptBlocking,
                    ).observations,
                ))
            } else {
                None
            };
            // Check again now that B's original writer event has been adopted.
            let early = match early {
                Some(result) => Some(result),
                None => match futures_util::poll!(producer.as_mut()) {
                    std::task::Poll::Ready(result) => Some(result),
                    std::task::Poll::Pending => None,
                },
            };
            let _ = release.send(());
            if before_release.is_none() {
                // Keep the failure path joined even if the first write only
                // becomes possible after releasing A.
                let event = tokio::time::timeout(Duration::from_secs(5), ack)
                    .await
                    .expect("writer did not complete after releasing A")
                    .unwrap();
                let mut events = RuntimeEventBatch::new();
                events.push(RuntimeEvent::Persistence(event));
                handle.submit_runtime_events(events).await.unwrap();
            }
            let replied_early = early.is_some();
            let result = match early {
                Some(result) => result,
                None => producer.await,
            };
            stop.set(true);
            (before_release, replied_early, result)
        };
        let (report, observation) = tokio::join!(writer, observe);
        handle.shutdown().await.unwrap();
        (report, observation)
    };
    let ((report, (before_release, replied_early, reply)), _) =
        tokio::join!(Box::pin(client), Box::pin(actor.run()));
    assert_eq!(
        reply.unwrap(),
        lane_a.len() + 1 + usize::from(trailing_audit)
    );
    assert_eq!(
        report.unwrap().completed,
        a_rows + 1 + u64::from(trailing_audit)
    );
    if trailing_audit {
        assert_eq!(std::fs::read(audit_path).unwrap(), audit_bytes);
    }
    assert_eq!(store.inspect(&a.conversation_id).unwrap(), lane_a);
    assert!(
        !replied_early,
        "producer replied before A's receipt was released"
    );
    assert_eq!(
        before_release.expect("B must settle before A's receipt scan is released"),
        (
            true,
            true,
            false,
            vec![b],
            false,
            false,
            false,
            Some("receipt_pending"),
            1
        ),
    );
}

/// A returned physical admission slot is available to an independent owner
/// even when the other workers and their original receipts remain held.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_reuses_one_slot_while_other_workers_are_held() {
    use crate::host::async_runtime::actor::receipt_frontier::MAX_OWNERS;
    use crate::storage::transcript::TranscriptAppendBatch;

    let scratch = ReceiptTestRoot::new();
    let root = &scratch.0;
    std::fs::create_dir(root.join(".append-receipts")).unwrap();
    let store = AgentTranscriptStore::new(root);
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    actor.transcript_receipt_slots =
        std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_OWNERS + 1));
    let client = async {
        let effect = |entry: &TranscriptEntry| RuntimeSideEffect::PersistTranscriptEntries {
            store: store.clone(),
            path: store.transcript_path(&entry.conversation_id).unwrap(),
            batch: TranscriptAppendBatch::owned_rows(vec![entry.clone()]).unwrap(),
        };
        let mut incumbents = Vec::new();
        for i in 0..MAX_OWNERS {
            let entry = row(&format!("incumbent-{i}"));
            let (observed, entered) = std::sync::mpsc::channel();
            let (release, resume) = std::sync::mpsc::channel();
            store.gate_conversation_receipt_enumeration_for_tests(
                &entry.conversation_id,
                observed,
                resume,
            );
            let mut submit = Box::pin(handle.queue_runtime_side_effects(vec![effect(&entry)]));
            tokio::select! {
                result = &mut submit => panic!("incumbent returned before its gate: {result:?}"),
                result = tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(3))) => result.unwrap().unwrap(),
            }
            incumbents.push((release, submit, entry));
        }

        let sibling = row("overflow-sibling");
        let sibling_path = store.transcript_path(&sibling.conversation_id).unwrap();
        let sibling_batch = TranscriptAppendBatch::owned_rows(vec![sibling.clone()]).unwrap();
        let mut submit = Box::pin(handle.queue_runtime_side_effects(vec![
            RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: sibling_path.clone(),
                batch: sibling_batch.clone(),
            },
        ]));
        assert!(futures_util::poll!(submit.as_mut()).is_pending());
        // The metrics request is behind the submission in the actor inbox.
        handle.metrics().await.unwrap();
        let refused = row("descriptor-capacity-refusal");
        let capacity = tokio::time::timeout(
            Duration::from_secs(2),
            handle.queue_runtime_side_effects(vec![effect(&refused)]),
        )
        .await;
        let (release, returned, _) = incumbents.pop().unwrap();
        release.send(()).unwrap();
        assert_eq!(returned.await.unwrap(), 1);
        let before_release = tokio::time::timeout(Duration::from_secs(3), async {
            assert_eq!((&mut submit).await.unwrap(), 1);
            let report = run_async_persistence_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 2,
                    drain_limit: 1,
                    ..Default::default()
                },
                |_, _| false,
            )
            .await
            .unwrap();
            assert_eq!((report.completed, report.failed), (2, 0));
            assert_eq!(store.inspect(&sibling.conversation_id).unwrap(), [sibling]);
            assert!(
                !handle
                    .owns_transcript_claim_for_tests(sibling_batch, sibling_path)
                    .await
                    .unwrap()
            );
            for (_, submit, entry) in &mut incumbents {
                assert!(futures_util::poll!(submit.as_mut()).is_pending());
                assert!(
                    !store
                        .transcript_path(&entry.conversation_id)
                        .unwrap()
                        .exists()
                );
            }
        })
        .await;

        for (release, _, _) in &incumbents {
            release.send(()).unwrap();
        }
        for (_, submit, _) in incumbents {
            assert_eq!(submit.await.unwrap(), 1);
        }
        handle.shutdown().await.unwrap();
        assert!(
            capacity
                .expect("descriptor refusal must not wait for a worker")
                .unwrap_err()
                .is_transcript_receipt_capacity_refusal()
        );
        assert!(
            !store
                .has_unsettled_append_receipts(&refused.conversation_id)
                .unwrap()
        );
        before_release
    };
    let (before_release, _) = tokio::join!(Box::pin(client), Box::pin(actor.run()));
    before_release
        .expect("one returned receipt slot must let the sibling settle while the others are held");
}

/// Free physical slots must remain useful after exactly one full scan window
/// of permanent refusals. The original journals and claims stay retained.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_writer_progress_at_parked_claim_scan_limit() {
    use crate::host::async_runtime::actor::routes::BOOKKEEPING_SCAN_LIMIT;
    use crate::storage::transcript::TranscriptAppendBatch;

    let scratch = ReceiptTestRoot::new();
    let root = &scratch.0;
    let store = AgentTranscriptStore::new(root);
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let submit = |name: &str| {
            let entry = row(name);
            let batch = TranscriptAppendBatch::owned_rows(vec![entry]).unwrap();
            let path = store.transcript_path(name).unwrap();
            let admitted = handle.queue_runtime_side_effects(vec![
                RuntimeSideEffect::PersistTranscriptEntries {
                    store: store.clone(),
                    path: path.clone(),
                    batch: batch.clone(),
                },
            ]);
            async move {
                assert_eq!(admitted.await.unwrap(), 1);
                (batch, path)
            }
        };
        let drain_one = || {
            run_async_persistence_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 1,
                    drain_limit: 1,
                    ..Default::default()
                },
                |_, _| false,
            )
        };
        let mut originals = Vec::new();
        for i in 0..BOOKKEEPING_SCAN_LIMIT {
            let name = format!("parked-{i}");
            let (batch, path) = submit(&name).await;
            let journal = std::fs::read_dir(root.join(".append-receipts"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(&format!("{name}-"))
                })
                .unwrap();
            let bytes = std::fs::read(&journal).unwrap();
            let original = root.join(format!("original-{i}"));
            std::fs::rename(&journal, &original).unwrap();
            std::fs::write(&journal, &bytes).unwrap();
            let refusal = drain_one().await.unwrap();
            assert_eq!(
                (refusal.drained, refusal.completed, refusal.failed),
                (1, 0, 1)
            );
            originals.push((batch, path, journal, original, bytes));
        }
        let (sibling_batch, sibling_path) = submit("after-parked-claims").await;
        let sibling = drain_one().await.unwrap();
        assert_eq!(
            (sibling.drained, sibling.completed, sibling.failed),
            (1, 1, 0)
        );
        assert_eq!(
            store.inspect("after-parked-claims").unwrap(),
            [row("after-parked-claims")]
        );
        assert!(
            !handle
                .owns_transcript_claim_for_tests(sibling_batch, sibling_path)
                .await
                .unwrap()
        );
        assert!(
            !store
                .has_unsettled_append_receipts("after-parked-claims")
                .unwrap()
        );
        for (batch, path, journal, original, bytes) in originals {
            assert!(!path.exists());
            assert!(
                !root
                    .join(batch.conversation_id())
                    .join("row-origins.sqlite3")
                    .exists()
            );
            assert!(
                handle
                    .owns_transcript_claim_for_tests(batch, path)
                    .await
                    .unwrap()
            );
            assert_eq!(std::fs::read(journal).unwrap(), bytes);
            assert_eq!(std::fs::read(original).unwrap(), bytes);
        }
        handle.shutdown().await.unwrap();
    };
    tokio::join!(Box::pin(client), Box::pin(actor.run()));
}

/// A successful admission names the original journal, not a byte-identical
/// replacement installed at that path before the live writer starts.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_live_writer_does_not_consume_replacement_journal() {
    assert_live_receipt_identity(ReceiptIdentityChange::ReplacedJournal).await;
}

#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_live_writer_does_not_recreate_missing_journal() {
    assert_live_receipt_identity(ReceiptIdentityChange::MissingJournal).await;
}

#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_live_writer_does_not_consume_replacement_root() {
    assert_live_receipt_identity(ReceiptIdentityChange::ReplacedRoot).await;
}

#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_live_writer_does_not_recreate_missing_root() {
    assert_live_receipt_identity(ReceiptIdentityChange::MissingRoot).await;
}

enum ReceiptIdentityChange {
    ReplacedJournal,
    MissingJournal,
    ReplacedRoot,
    MissingRoot,
}

/// A replaced journal is local to its original conversation. Once the real
/// writer reports that refusal, a sibling can commit without repairing it.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_independent_write_passes_refused_journal() {
    assert_live_receipt_identity_with_sibling(ReceiptIdentityChange::ReplacedJournal, true).await;
}

async fn assert_live_receipt_identity(change: ReceiptIdentityChange) {
    assert_live_receipt_identity_with_sibling(change, false).await;
}

async fn assert_live_receipt_identity_with_sibling(
    change: ReceiptIdentityChange,
    queue_sibling: bool,
) {
    use crate::storage::transcript::TranscriptAppendBatch;

    let scratch = std::env::temp_dir().join(format!(
        "mez-receipt-replacement-{:032x}",
        rand::random::<u128>()
    ));
    let root = scratch.join("store");
    std::fs::create_dir_all(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(scratch.clone());
    let store = AgentTranscriptStore::new(&root);
    let original_row = row("replaced-admission");
    let sibling = row("independent-admission");
    let batch = TranscriptAppendBatch::owned_rows(vec![original_row.clone()]).unwrap();
    let path = store
        .transcript_path(&original_row.conversation_id)
        .unwrap();
    let placement =
        std::path::PathBuf::from(&original_row.conversation_id).join("row-origins.sqlite3");
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        assert_eq!(
            handle
                .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                    store: store.clone(),
                    path: path.clone(),
                    batch: batch.clone(),
                }])
                .await
                .unwrap(),
            1,
        );
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![original_row.clone()]]
        );
        let mut journals = std::fs::read_dir(root.join(".append-receipts")).unwrap();
        let journal = journals.next().unwrap().unwrap().path();
        assert!(journals.next().is_none());
        let bytes = std::fs::read(&journal).unwrap();
        let original = if matches!(
            change,
            ReceiptIdentityChange::ReplacedRoot | ReceiptIdentityChange::MissingRoot
        ) {
            let moved_root = scratch.join("original-root");
            std::fs::rename(&root, &moved_root).unwrap();
            if matches!(change, ReceiptIdentityChange::ReplacedRoot) {
                std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
            }
            moved_root.join(journal.strip_prefix(&root).unwrap())
        } else {
            let original = scratch.join("original-journal");
            std::fs::rename(&journal, &original).unwrap();
            original
        };
        if matches!(
            change,
            ReceiptIdentityChange::ReplacedJournal | ReceiptIdentityChange::ReplacedRoot
        ) {
            std::fs::write(&journal, &bytes).unwrap();
        }

        let sibling_path = store.transcript_path(&sibling.conversation_id).unwrap();
        let sibling_batch = TranscriptAppendBatch::owned_rows(vec![sibling.clone()]).unwrap();
        if queue_sibling {
            assert_eq!(
                handle
                    .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                        store: store.clone(),
                        path: sibling_path.clone(),
                        batch: sibling_batch.clone(),
                    }])
                    .await
                    .unwrap(),
                1,
            );
            assert!(!sibling_path.exists());
        }

        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: if queue_sibling { 3 } else { 1 },
                // The writer must submit the refused head's outcome to the
                // actor before it can offer another physical append.
                drain_limit: 1,
                ..Default::default()
            },
            |_, _| false,
        )
        .await
        .unwrap();
        if queue_sibling {
            assert!(
                root.join(&sibling.conversation_id)
                    .join("row-origins.sqlite3")
                    .is_file()
            );
            assert_eq!(store.inspect(&sibling.conversation_id).unwrap(), [sibling]);
            assert!(
                !handle
                    .owns_transcript_claim_for_tests(sibling_batch, sibling_path)
                    .await
                    .unwrap()
            );
            assert_eq!(
                store.pending_append_receipts().unwrap(),
                vec![vec![original_row]]
            );
        }
        let retained = handle
            .owns_transcript_claim_for_tests(batch, path.clone())
            .await
            .unwrap();
        handle.shutdown().await.unwrap();
        (report, retained, journal, original, bytes)
    };
    let ((report, retained, journal, original, bytes), _) =
        tokio::join!(Box::pin(client), Box::pin(actor.run()));
    let completed = u64::from(queue_sibling);
    assert_eq!(
        (report.drained, report.completed, report.failed),
        (1 + completed, completed, 1)
    );
    if queue_sibling {
        assert_eq!(report.submitted_events, 2);
    }
    assert!(retained);
    assert!(!path.exists());
    assert!(!root.join(&placement).try_exists().unwrap());
    assert_eq!(std::fs::read(original).unwrap(), bytes);
    if matches!(
        change,
        ReceiptIdentityChange::MissingJournal | ReceiptIdentityChange::MissingRoot
    ) {
        assert!(!journal.try_exists().unwrap());
    } else {
        assert_eq!(std::fs::read(journal).unwrap(), bytes);
    }
    if matches!(change, ReceiptIdentityChange::MissingRoot) {
        assert!(!root.try_exists().unwrap(), "the writer recreated the root");
    }
    if matches!(
        change,
        ReceiptIdentityChange::ReplacedRoot | ReceiptIdentityChange::MissingRoot
    ) {
        assert!(
            !scratch
                .join("original-root")
                .join(&placement)
                .try_exists()
                .unwrap()
        );
        assert!(
            !scratch
                .join("original-root")
                .join(path.strip_prefix(&root).unwrap())
                .exists()
        );
    }
}

/// Capacity is charged until actor settlement, not merely until receipt sync.
/// A producer with no writer running gets a refusal instead of waiting for one.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_capacity_refuses_before_sync_and_reuses_settled_slot() {
    assert_receipt_capacity_reuse(false, false).await;
}

/// A history fence cannot make capacity refusal depend on an unstarted writer.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_capacity_refuses_behind_queued_retention() {
    assert_receipt_capacity_reuse(false, true).await;
}

/// A service proposal has already transferred custody. Once a slot returns,
/// the same writer must finish the retained append without a second submission.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_writer_resumes_capacity_held_service_claim() {
    assert_receipt_capacity_reuse(true, false).await;
}

/// A refusal behind retention must leave the exact service proposal recoverable.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_service_refuses_capacity_behind_queued_retention() {
    assert_receipt_capacity_reuse(true, true).await;
}

/// Neither proposal can start before retention, and only one can reserve a slot.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_direct_group_refuses_capacity_behind_queued_retention() {
    use crate::storage::transcript::TranscriptAppendBatch;

    let root = std::env::temp_dir().join(format!(
        "mez-receipt-group-capacity-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let store = AgentTranscriptStore::new(&root);
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    actor.transcript_receipt_slots = slots.clone();
    let a = row("group-capacity-a");
    let b = row("group-capacity-b");
    let effect = |entry: &TranscriptEntry| RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: store.transcript_path(&entry.conversation_id).unwrap(),
        batch: TranscriptAppendBatch::owned_rows(vec![entry.clone()]).unwrap(),
    };
    let client = async {
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistSavedSessionRetention {
                store: store.clone(),
                now_unix_seconds: 1,
                protected_conversation_ids: Default::default(),
                schedule_next: false,
            }])
            .await
            .unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            handle.queue_runtime_side_effects(vec![effect(&a), effect(&b)]),
        )
        .await
        .expect("group refusal must not wait for a writer")
        .unwrap_err();
        assert_eq!(
            error.message(),
            "live transcript receipt capacity unavailable"
        );
        assert_eq!(slots.available_permits(), 1);
        assert!(store.pending_append_receipts().unwrap().is_empty());
        let report =
            run_async_persistence_side_effect_service(&handle, Default::default(), |_, _| true)
                .await
                .unwrap();
        assert_eq!((report.completed, report.failed), (1, 0));
        for row in [&a, &b] {
            assert!(
                !store
                    .transcript_path(&row.conversation_id)
                    .unwrap()
                    .exists()
            );
        }
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(Box::pin(client), Box::pin(actor.run()));
}

async fn assert_receipt_capacity_reuse(service_owned: bool, retention_fence: bool) {
    use crate::storage::transcript::TranscriptAppendBatch;

    let root = std::env::temp_dir().join(format!(
        "mez-receipt-capacity-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let store = AgentTranscriptStore::new(&root);
    let first = row("capacity-first");
    let next = row("capacity-next");
    let effect = |entry: &TranscriptEntry| RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: store.transcript_path(&entry.conversation_id).unwrap(),
        batch: TranscriptAppendBatch::owned_rows(vec![entry.clone()]).unwrap(),
    };
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    actor.transcript_receipt_slots = slots.clone();
    let client = async {
        let admit = |effect| handle.queue_runtime_side_effects(vec![effect]);
        let writer = || {
            run_async_persistence_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 1,
                    ..Default::default()
                },
                |_, _| false,
            )
        };
        assert_eq!(admit(effect(&first)).await.unwrap(), 1);
        assert_eq!(slots.available_permits(), 0);
        if retention_fence {
            assert_eq!(
                admit(RuntimeSideEffect::PersistSavedSessionRetention {
                    store: store.clone(),
                    now_unix_seconds: 1,
                    protected_conversation_ids: [first.conversation_id.clone()].into(),
                    schedule_next: false,
                })
                .await
                .unwrap(),
                1
            );
        }
        let refusal = tokio::time::timeout(Duration::from_secs(5), async {
            if service_owned {
                handle
                    .queue_service_transcript_for_tests(effect(&next))
                    .await
            } else {
                admit(effect(&next)).await
            }
        })
        .await
        .expect("receipt capacity must not wait for an unstarted writer")
        .unwrap_err();
        assert_eq!(refusal.kind(), crate::error::MezErrorKind::Conflict);
        assert_eq!(
            refusal.message(),
            "live transcript receipt capacity unavailable"
        );
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            [vec![first.clone()]]
        );
        assert!(
            !store
                .transcript_path(&next.conversation_id)
                .unwrap()
                .exists()
        );
        if service_owned {
            let report = run_async_persistence_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 64,
                    idle_interval: Duration::from_millis(1),
                    ..Default::default()
                },
                |_, _| true,
            )
            .await
            .expect("one writer should drain both original claims");
            assert_eq!(
                (report.completed, report.failed),
                (2 + u64::from(retention_fence), 0)
            );
        } else {
            let report = writer().await.unwrap();
            assert_eq!((report.completed, report.failed), (1, 0));
            assert_eq!(slots.available_permits(), 1);
            if retention_fence {
                let report = writer().await.unwrap();
                assert_eq!((report.completed, report.failed), (1, 0));
            }
            assert_eq!(admit(effect(&next)).await.unwrap(), 1);
            let report = writer().await.unwrap();
            assert_eq!((report.completed, report.failed), (1, 0));
        }
        assert_eq!(slots.available_permits(), 1);
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(Box::pin(client), Box::pin(actor.run()));
    assert_eq!(store.inspect(&first.conversation_id).unwrap(), [first]);
    assert_eq!(store.inspect(&next.conversation_id).unwrap(), [next]);
    assert!(store.pending_append_receipts().unwrap().is_empty());
}

/// Replacement startup cannot redispatch an in-flight capacity retry or open
/// another journal once the original retry has handed over its selection.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_replacement_does_not_repeat_capacity_retry() {
    use crate::storage::transcript::TranscriptAppendBatch;

    let root = std::env::temp_dir().join(format!(
        "mez-receipt-replacement-capacity-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir_all(root.join(".append-receipts")).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let store = AgentTranscriptStore::new(&root);
    let row = row("capacity-replacement");
    let batch = TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    actor.transcript_receipt_slots = slots.clone();
    let client = async {
        let refusal = handle
            .queue_service_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: path.clone(),
                batch: batch.clone(),
            })
            .await
            .unwrap_err();
        assert!(refusal.is_transcript_receipt_capacity_refusal());
        let (observed, entered) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        store.gate_conversation_receipt_enumeration_for_tests(
            &row.conversation_id,
            observed,
            resume,
        );
        slots.add_permits(2);
        handle.start_transcript_writer().await.unwrap();
        assert!(handle.drain_parallel_append(false).await.unwrap().is_none());
        tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5)))
            .await
            .unwrap()
            .unwrap();
        handle.start_transcript_writer().await.unwrap();
        assert_eq!(slots.available_permits(), 1);
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !handle
                .has_ready_transcript_append_for_tests(1, |entry| {
                    entry.conversation_id == "capacity-replacement"
                })
                .await
                .unwrap()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the original retry callback must still own admission");

        let mut journals = std::fs::read_dir(root.join(".append-receipts")).unwrap();
        let journal = journals.next().unwrap().unwrap().path();
        assert!(journals.next().is_none());
        let original = root.join("original-journal");
        let bytes = std::fs::read(&journal).unwrap();
        std::fs::rename(&journal, &original).unwrap();
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                ..Default::default()
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!((report.drained, report.completed, report.failed), (1, 0, 1));
        assert!(
            handle
                .owns_transcript_claim_for_tests(batch, path.clone())
                .await
                .unwrap()
        );
        assert_eq!(slots.available_permits(), 2);
        assert!(!journal.exists());
        assert!(!path.exists());
        assert_eq!(std::fs::read(original).unwrap(), bytes);
        handle.shutdown().await.unwrap();
    };
    tokio::join!(Box::pin(client), Box::pin(actor.run()));
}

/// The fallback must recheck lateral eligibility after a receipt becomes
/// ready, not turn that receipt into a serial write that stalls its sibling.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_late_ready_fallback_keeps_sibling_writer_live() {
    use crate::host::async_runtime::side_effects::run_persistence_with_fallback_gate_for_tests;
    use crate::storage::transcript::TranscriptAppendBatch;

    let root = std::env::temp_dir().join(format!(
        "mez-receipt-late-ready-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir_all(root.join(".append-receipts")).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let store = AgentTranscriptStore::new(&root);
    let a = row("late-ready-a");
    let b = row("late-ready-b");
    let effect = |row: &TranscriptEntry| RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: store.transcript_path(&row.conversation_id).unwrap(),
        batch: TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap(),
    };
    let b_path = store.transcript_path(&b.conversation_id).unwrap();
    let b_batch = TranscriptAppendBatch::owned_rows(vec![b.clone()]).unwrap();
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let (observed, entered) = std::sync::mpsc::channel();
        let (release_admission, resume) = std::sync::mpsc::channel();
        store.gate_conversation_receipt_enumeration_for_tests(&a.conversation_id, observed, resume);
        let mut submit_a = Box::pin(handle.queue_runtime_side_effects(vec![effect(&a)]));
        tokio::select! {
            result = &mut submit_a => panic!("A admission unexpectedly returned: {result:?}"),
            result = tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5))) => {
                result.unwrap().unwrap();
            }
        }

        let (entered, fallback) = tokio::sync::oneshot::channel();
        let (release_fallback, resume) = tokio::sync::oneshot::channel();
        let stop = std::cell::Cell::new(false);
        let writer = run_persistence_with_fallback_gate_for_tests(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 10_000,
                idle_interval: Duration::from_millis(1),
                ..Default::default()
            },
            (entered, resume),
            |_, _| stop.get(),
        );
        let drive = async {
            fallback.await.unwrap();
            release_admission.send(()).unwrap();
            assert_eq!(submit_a.await.unwrap(), 1);

            let (observed, entered) = std::sync::mpsc::channel();
            let (release_write, resume) = std::sync::mpsc::channel();
            store.gate_conversation_receipt_enumeration_for_tests(
                &a.conversation_id,
                observed,
                resume,
            );
            release_fallback.send(()).unwrap();
            tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5)))
                .await
                .unwrap()
                .unwrap();

            let before_release = tokio::time::timeout(Duration::from_secs(3), async {
                assert_eq!(
                    handle
                        .queue_runtime_side_effects(vec![effect(&b)])
                        .await
                        .unwrap(),
                    1
                );
                loop {
                    if b_path.exists()
                        && !handle
                            .owns_transcript_claim_for_tests(b_batch.clone(), b_path.clone())
                            .await
                            .unwrap()
                    {
                        break store.inspect(&b.conversation_id).unwrap();
                    }
                    // Direct claims can retire without a service event.
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await;
            release_write.send(()).unwrap();
            stop.set(true);
            before_release
        };
        let (report, before_release) = tokio::join!(writer, drive);
        handle.shutdown().await.unwrap();
        (report.unwrap(), before_release)
    };
    let ((report, before_release), _) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(Box::pin(client), Box::pin(actor.run()))
    })
    .await
    .unwrap();
    assert_eq!(before_release.expect("B must settle while A writes"), [b]);
    assert_eq!((report.completed, report.failed), (2, 0));
    assert_eq!(store.inspect(&a.conversation_id).unwrap(), [a]);
    assert!(store.pending_append_receipts().unwrap().is_empty());
}

/// Archive and restore of the original conversation must precede a later
/// admission that would otherwise repair its pending row-origin rewrite.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_waits_for_archive_before_recovering_history() {
    assert_receipt_waits_for_archive(false).await;
}

/// Dropping the original writer's offer before execution must leave the
/// archive ahead of restore and the recovery-capable receipt behind both.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_replacement_restores_unstarted_archive_offer() {
    assert_receipt_waits_for_archive(true).await;
}

async fn assert_receipt_waits_for_archive(drop_original_offer: bool) {
    use crate::host::async_runtime::side_effects::{
        WithheldPersistenceAck, run_persistence_with_withheld_ack_for_tests,
    };
    use crate::runtime::PersistenceEvent;
    use crate::storage::transcript::TranscriptAppendBatch;

    let root = std::env::temp_dir().join(format!(
        "mez-receipt-archive-order-{:032x}",
        rand::random::<u128>()
    ));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let store = AgentTranscriptStore::new(&root);
    let first = row("archive-rewrite");
    let next = TranscriptEntry {
        sequence: 2,
        ..first.clone()
    };
    store.append(&first).unwrap();
    store
        .stage_uninstalled_row_origins_rewrite_for_tests(&first.conversation_id)
        .unwrap();
    let origins = root
        .join(&first.conversation_id)
        .join("row-origins.sqlite3");
    let original_placement = std::fs::read(&origins).unwrap();
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let archive = |operation| RuntimeSideEffect::PersistSessionArchive {
            store: store.clone(),
            conversation_id: first.conversation_id.clone(),
            operation,
        };
        assert_eq!(
            handle
                .queue_runtime_side_effects(vec![
                    archive(crate::runtime::SessionArchiveOperation::Archive {
                        archived_at_unix_seconds: 20,
                    }),
                    archive(crate::runtime::SessionArchiveOperation::Restore),
                ])
                .await
                .unwrap(),
            2
        );
        let mut submission = Box::pin(handle.queue_runtime_side_effects(vec![
            RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: store.transcript_path(&first.conversation_id).unwrap(),
                batch: TranscriptAppendBatch::owned_rows(vec![next.clone()]).unwrap(),
            },
        ]));
        // Observe the original reply with the ordered writer explicitly not
        // started. Only the negative observation is bounded by time.
        let early = tokio::time::timeout(Duration::from_millis(250), &mut submission).await;
        let placement_unchanged = std::fs::read(&origins).unwrap() == original_placement;
        let report = if early.is_err() {
            if drop_original_offer {
                let (offers, drained) = handle
                    .drain_ordered_persistence_attempts(1, false, false)
                    .await
                    .unwrap();
                assert!(!drained);
                assert!(matches!(
                    offers.as_slice(),
                    [(
                        RuntimeSideEffect::PersistSessionArchive {
                            operation: crate::runtime::SessionArchiveOperation::Archive { .. },
                            ..
                        },
                        Some(_)
                    )]
                ));
                drop(offers);
                assert!(std::fs::read(&origins).unwrap() == original_placement);
            }
            let stop = std::cell::Cell::new(false);
            let (send, ack) = tokio::sync::oneshot::channel();
            let writer = run_persistence_with_withheld_ack_for_tests(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 10_000,
                    idle_interval: Duration::from_millis(1),
                    ..Default::default()
                },
                WithheldPersistenceAck::Restore,
                send,
                |_, _| stop.get(),
            );
            let (report, reply) = tokio::join!(writer, async {
                let event = ack.await.unwrap();
                let PersistenceEvent::TranscriptClaim {
                    claim_id, outcome, ..
                } = &event
                else {
                    panic!("restore did not return a claimed result");
                };
                let mut stale = RuntimeEventBatch::new();
                stale.push(RuntimeEvent::Persistence(
                    PersistenceEvent::TranscriptClaim {
                        claim_id: *claim_id,
                        attempt: Some(std::sync::Arc::new(())),
                        outcome: outcome.clone(),
                    },
                ));
                handle.submit_runtime_events(stale).await.unwrap();
                let other = row("archive-independent");
                let admit_other = handle.queue_runtime_side_effects(vec![
                    RuntimeSideEffect::PersistTranscriptEntries {
                        store: store.clone(),
                        path: store.transcript_path(&other.conversation_id).unwrap(),
                        batch: TranscriptAppendBatch::owned_rows(vec![other]).unwrap(),
                    },
                ]);
                tokio::select! {
                    biased;
                    result = &mut submission => panic!("receipt crossed the unobserved restore: {result:?}"),
                    result = admit_other => assert_eq!(result.unwrap(), 1),
                }
                assert!(
                    !store
                        .has_unsettled_append_receipts(&first.conversation_id)
                        .unwrap()
                );
                let mut observed = RuntimeEventBatch::new();
                observed.push(RuntimeEvent::Persistence(event));
                handle.submit_runtime_events(observed).await.unwrap();
                let reply = submission.await;
                stop.set(true);
                reply
            });
            assert_eq!(reply.unwrap(), 1);
            Some(report.unwrap())
        } else {
            None
        };
        handle.shutdown().await.unwrap();
        (early, placement_unchanged, report)
    };
    let ((early, placement_unchanged, report), _) =
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(Box::pin(client), Box::pin(actor.run()))
        })
        .await
        .unwrap();
    assert!(
        placement_unchanged,
        "receipt repaired the queued archive's source"
    );
    assert!(
        early.is_err(),
        "receipt acknowledged before archive and restore: {early:?}"
    );
    let report = report.unwrap();
    assert_eq!((report.completed, report.failed), (4, 0));
    assert_eq!(
        store.inspect(&first.conversation_id).unwrap(),
        [first, next]
    );
    assert!(store.pending_append_receipts().unwrap().is_empty());
}

/// A later receipt cannot repair a conversation before an earlier retention
/// pass decides whether to retain or delete it.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_waits_for_retention_before_recovering_history() {
    use crate::storage::transcript::{SavedSessionRetentionPolicy, TranscriptAppendBatch};

    let root = std::env::temp_dir().join(format!(
        "mez-retention-rewrite-{:032x}",
        rand::random::<u128>()
    ));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let mut store = AgentTranscriptStore::new(&root);
    store
        .set_saved_session_retention_policy(SavedSessionRetentionPolicy {
            max_active_sessions: 10,
            retention_days: 1,
        })
        .unwrap();
    let first = row("retention-rewrite");
    let next = TranscriptEntry {
        sequence: 2,
        ..first.clone()
    };
    store.append(&first).unwrap();
    store
        .stage_uninstalled_row_origins_rewrite_for_tests(&first.conversation_id)
        .unwrap();
    let path = store.transcript_path(&first.conversation_id).unwrap();
    let origins = root
        .join(&first.conversation_id)
        .join("row-origins.sqlite3");
    let original_placement = std::fs::read(&origins).unwrap();
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        assert_eq!(
            handle
                .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistSavedSessionRetention {
                    store: store.clone(),
                    now_unix_seconds: 200_000,
                    protected_conversation_ids: Default::default(),
                    schedule_next: false,
                }])
                .await
                .unwrap(),
            1
        );
        let mut submission = Box::pin(handle.queue_runtime_side_effects(vec![
            RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: path.clone(),
                batch: TranscriptAppendBatch::owned_rows(vec![next]).unwrap(),
            },
        ]));
        let early = tokio::time::timeout(Duration::from_millis(250), &mut submission).await;
        assert!(std::fs::read(&origins).unwrap() == original_placement);
        assert!(
            early.is_err(),
            "receipt ran before queued retention: {early:?}"
        );
        let stop = std::cell::Cell::new(false);
        let writer = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 10_000,
                idle_interval: Duration::from_millis(1),
                ..Default::default()
            },
            |_, _| stop.get(),
        );
        let (report, reply) = tokio::join!(writer, async {
            let reply = submission.await;
            stop.set(true);
            reply
        });
        // Retention deleted the original row, so sequence two cannot start a
        // new history or leave a recoverable append behind.
        assert!(reply.is_err());
        assert_eq!(
            (report.as_ref().unwrap().completed, report.unwrap().failed),
            (1, 0)
        );
        handle.shutdown().await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(Box::pin(client), Box::pin(actor.run()))
    })
    .await
    .unwrap();
    assert!(!path.exists());
    assert!(store.pending_append_receipts().unwrap().is_empty());
}

/// Shutdown joins issued work but neither issues nor waits for an admission
/// behind an archive when no writer is present to deliver its result.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_shutdown_with_unissued_archive_follower() {
    use crate::storage::transcript::TranscriptAppendBatch;

    let root = std::env::temp_dir().join(format!(
        "mez-receipt-archive-exit-{:032x}",
        rand::random::<u128>()
    ));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let store = AgentTranscriptStore::new(&root);
    let first = row("archive-exit");
    let next = TranscriptEntry {
        sequence: 2,
        ..first.clone()
    };
    store.append(&first).unwrap();
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let mut submission = Box::pin(handle.queue_runtime_side_effects(vec![
            RuntimeSideEffect::PersistSessionArchive {
                store: store.clone(),
                conversation_id: first.conversation_id.clone(),
                operation: crate::runtime::SessionArchiveOperation::Delete,
            },
            RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: store.transcript_path(&first.conversation_id).unwrap(),
                batch: TranscriptAppendBatch::owned_rows(vec![next]).unwrap(),
            },
        ]));
        assert!(
            tokio::time::timeout(Duration::from_millis(250), &mut submission)
                .await
                .is_err()
        );
        handle.shutdown().await.unwrap();
        assert!(submission.await.is_err());
    };
    let ((), exit) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(Box::pin(client), Box::pin(actor.run()))
    })
    .await
    .unwrap();
    assert!(exit.shutdown_result.unwrap().is_err());
    assert_eq!(store.inspect(&first.conversation_id).unwrap(), [first]);
    assert!(store.pending_append_receipts().unwrap().is_empty());
}

/// A refused earlier receipt must retain the capacity it needs for explicit
/// recovery. A later append cannot take that slot while fenced by an audit.
#[tokio::test(flavor = "current_thread")]
async fn receipt_admission_failed_service_claim_keeps_recovery_capacity() {
    use crate::storage::transcript::TranscriptAppendBatch;

    let root = std::env::temp_dir().join(format!(
        "mez-receipt-retry-slot-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let store = AgentTranscriptStore::new(&root);
    let first = row("retry-slot-first");
    let next = row("retry-slot-next");
    let effect = |entry: &TranscriptEntry| RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: store.transcript_path(&entry.conversation_id).unwrap(),
        batch: TranscriptAppendBatch::owned_rows(vec![entry.clone()]).unwrap(),
    };
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    actor.transcript_receipt_slots = slots.clone();
    let client = async {
        let receipts = root.join(".append-receipts");
        std::fs::write(&receipts, b"not a directory").unwrap();
        let refused = handle
            .queue_service_transcript_for_tests(effect(&first))
            .await
            .unwrap_err();
        assert!(!refused.is_transcript_receipt_capacity_refusal());
        std::fs::remove_file(&receipts).unwrap();
        std::fs::create_dir(&receipts).unwrap();

        let audit = root.join("audit.jsonl");
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::Persist {
                target: PersistenceTarget::AuditLog,
                path: audit.clone(),
                bytes: b"ordered\n".to_vec(),
                mode: PersistenceWriteMode::Append,
            }])
            .await
            .unwrap();
        let later = handle
            .queue_service_transcript_for_tests(effect(&next))
            .await;
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 64,
                idle_interval: Duration::from_millis(1),
                ..Default::default()
            },
            |_, _| true,
        )
        .await;
        handle.shutdown().await.unwrap();
        (later, report, audit)
    };
    let ((later, report, audit), _) = tokio::join!(Box::pin(client), Box::pin(actor.run()));
    assert!(later.unwrap_err().is_transcript_receipt_capacity_refusal());
    let report = report.expect("the earlier claim must have capacity for recovery");
    assert_eq!((report.completed, report.failed), (3, 0));
    assert_eq!(slots.available_permits(), 1);
    assert_eq!(std::fs::read(audit).unwrap(), b"ordered\n");
    assert_eq!(store.inspect(&first.conversation_id).unwrap(), [first]);
    assert_eq!(store.inspect(&next.conversation_id).unwrap(), [next]);
    assert!(store.pending_append_receipts().unwrap().is_empty());
}

/// Shutdown can acknowledge closed ingress before the held worker joins. A
/// lost group reply is not acceptance; the exact synced receipts own recovery.
#[tokio::test(flavor = "current_thread")]
async fn mixed_receipt_admission_joins_held_worker_before_reopen() {
    use crate::storage::transcript::TranscriptAppendBatch;

    let root =
        std::env::temp_dir().join(format!("mez-mixed-reopen-{:032x}", rand::random::<u128>()));
    std::fs::create_dir_all(root.join(".append-receipts")).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let store = AgentTranscriptStore::new(&root);
    let a = row("reopen-a");
    let b = row("reopen-b");
    let effects = [&a, &b]
        .into_iter()
        .map(|row| RuntimeSideEffect::PersistTranscriptEntries {
            store: store.clone(),
            path: store.transcript_path(&row.conversation_id).unwrap(),
            batch: TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap(),
        })
        .collect();
    let service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    let (observed, entered) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    store.gate_conversation_receipt_enumeration_for_tests(&a.conversation_id, observed, resume);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let mut actor_run = Box::pin(actor.run());
    let mut producer = Box::pin(handle.queue_runtime_side_effects(effects));
    let close_ingress = async {
        tokio::select! {
            biased;
            result = &mut producer => panic!("producer replied with A held: {result:?}"),
            observed = tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5))) => {
                observed.unwrap().unwrap();
            }
        }
        handle.shutdown().await.unwrap();
    };
    let pending_at_shutdown = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(6), close_ingress) => {
            result.unwrap();
            true
        }
        _ = &mut actor_run => false,
    };
    assert!(
        pending_at_shutdown,
        "actor exited before the held receipt worker joined"
    );
    assert!(futures_util::poll!(actor_run.as_mut()).is_pending());
    release.send(()).unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(5), actor_run)
        .await
        .unwrap();
    exit.shutdown_result.unwrap().unwrap();
    assert!(producer.await.is_err());
    drop(exit.service);
    drop(handle);
    drop(store);

    let reopened = AgentTranscriptStore::new(&root);
    assert_eq!(
        reopened.pending_append_receipts().unwrap(),
        vec![vec![a.clone()], vec![b.clone()]]
    );
    assert!(
        !reopened
            .transcript_path(&a.conversation_id)
            .unwrap()
            .exists()
    );
    assert!(
        !reopened
            .transcript_path(&b.conversation_id)
            .unwrap()
            .exists()
    );
    reopened.recover_append_receipts().unwrap();
    reopened.recover_append_receipts().unwrap();
    assert_eq!(reopened.inspect(&a.conversation_id).unwrap(), [a]);
    assert_eq!(reopened.inspect(&b.conversation_id).unwrap(), [b]);
    assert!(reopened.pending_append_receipts().unwrap().is_empty());
}

/// A service-owned A append holds the global FIFO while its receipt is being
/// admitted. Force B's independent durable receipt to retire after A enumerates
/// it; an unrelated sentinel queued behind A must stay fenced before release,
/// then the real worker must commit A once and drain that sentinel in order.
/// No explicit failed-admission recovery, FIFO bypass or effect replay is used.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_receipt_retirement_does_not_stall_unrelated_persistence() {
    let root = std::env::temp_dir().join(format!(
        "mez-receipt-admission-fifo-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let a = row("conversation-a");
    let b = row("conversation-b");
    store
        .accept_append_receipt(std::slice::from_ref(&b), 1)
        .unwrap();
    store.append(&b).unwrap();
    let mut service = RuntimeSessionService::for_agent_presentation_projection(
        SessionFixture::new().build(),
        root.join("unused.sock"),
        1,
        crate::runtime::RuntimePresentationSettings::default(),
        1_000,
        100,
    )
    .unwrap();
    assert!(service.pane_processes().is_empty());
    assert!(service.pending_agent_provider_tasks().is_empty());
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        path: store.transcript_path(&a.conversation_id).unwrap(),
        store: store.clone(),
        batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![a.clone()])
            .unwrap(),
    });
    let (observed_tx, observed_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    store.gate_next_receipt_enumeration_for_tests(observed_tx, resume_rx);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let sentinel = root.join("unrelated-audit.jsonl");
    let client = async {
        tokio::task::spawn_blocking(move || observed_rx.recv_timeout(Duration::from_secs(5)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            handle
                .queue_runtime_side_effects(vec![RuntimeSideEffect::Persist {
                    target: PersistenceTarget::AuditLog,
                    path: sentinel.clone(),
                    bytes: b"unrelated persistence\n".to_vec(),
                    mode: PersistenceWriteMode::Append,
                }])
                .await
                .unwrap(),
            1
        );
        assert!(handle.drain_persistence_claims(8).await.unwrap().is_empty());
        assert!(!sentinel.exists());
        assert!(!store.transcript_path(&a.conversation_id).unwrap().exists());
        tokio::task::spawn_blocking({
            let root = root.clone();
            let b = b.clone();
            move || AgentTranscriptStore::new(root).settle_append_receipt(&[b], 1)
        })
        .await
        .unwrap()
        .unwrap();
        let mut receipt_watcher = handle.side_effect_delivery_watcher();
        resume_tx.send(()).unwrap();

        // Worker startup can retry failed service-owned admission. Prove the
        // original admission created A's exact receipt before invoking any
        // retry-capable worker, otherwise historical ENOENT could self-repair.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if store.pending_append_receipts().unwrap() == vec![vec![a.clone()]] {
                    break;
                }
                receipt_watcher.changed().await.unwrap();
            }
        })
        .await
        .expect("original A receipt admission must succeed without recovery");

        let mut observed_a_before_sentinel = false;
        let report = tokio::time::timeout(
            Duration::from_secs(5),
            run_async_persistence_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 10_000,
                    drain_limit: 1,
                    idle_interval: Duration::from_millis(1),
                },
                |_, _| {
                    if sentinel.exists() {
                        true
                    } else {
                        observed_a_before_sentinel |= store.inspect(&a.conversation_id).is_ok();
                        false
                    }
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            observed_a_before_sentinel,
            "A must commit before the later sentinel"
        );
        assert_eq!(report.drained, 2);
        assert_eq!(report.completed, 2);
        assert_eq!(report.failed, 0);
        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"unrelated persistence\n"
        );
        assert_eq!(store.inspect(&a.conversation_id).unwrap(), vec![a.clone()]);
        assert_eq!(store.inspect(&b.conversation_id).unwrap(), vec![b.clone()]);
        assert!(store.pending_append_receipts().unwrap().is_empty());
        assert!(handle.drain_persistence_claims(8).await.unwrap().is_empty());
        handle.shutdown().await.unwrap();
    };
    let ((), exit) = tokio::join!(client, actor.run());
    assert!(exit.service.pane_processes().is_empty());
    assert!(exit.service.pending_agent_provider_tasks().is_empty());
    drop(exit);
    drop(handle);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}
