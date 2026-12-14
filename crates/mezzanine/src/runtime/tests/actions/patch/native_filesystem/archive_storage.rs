//! Actual actor and root producer gates for original physical archive evidence.
//!
//! These tests run the descriptor worker and ordinary ordered persistence service.
//! A logical source, a physical prefix seal and producer release remain distinct.
use super::async_producer::ActorFixture;
use super::*;
use crate::host::async_runtime::native_filesystem::{
    claim_and_start_native_filesystem_producer, observe_joined_filesystem_settlement,
    prepare_joined_native_filesystem_archive, seal_joined_native_filesystem_archive,
};
use crate::host::async_runtime::{
    AsyncRuntimeSideEffectServiceConfig, run_async_persistence_side_effect_service,
};
use crate::runtime::native_filesystem::NativeFilesystemArchiveAcceptance;
use crate::runtime::processes::native_filesystem_producer::NativeFilesystemProducer;
use std::time::Duration;

/// Waits for actual off-actor bookkeeping rather than manufacturing admission.
pub(super) async fn checked(
    actor: &ActorFixture,
    producer: &NativeFilesystemProducer,
) -> NativeFilesystemArchiveAcceptance {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(source) = prepare_joined_native_filesystem_archive(&actor.handle, producer)
                .await
                .unwrap()
            {
                settle_archive_presentation_prefix(actor).await;
                return source;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap()
}

/// Settles only presentation predecessors, leaving the archive append for its test.
async fn settle_archive_presentation_prefix(actor: &ActorFixture) {
    use crate::runtime::RuntimeSideEffect;

    loop {
        let head = actor
            .handle
            .inspect_queued_persistence_for_tests(1)
            .await
            .unwrap();
        match head.as_slice() {
            [RuntimeSideEffect::PersistPresentationEntries { .. }] => {
                let report = run_async_persistence_side_effect_service(
                    &actor.handle,
                    AsyncRuntimeSideEffectServiceConfig {
                        max_polls: 1,
                        drain_limit: 1,
                        ..Default::default()
                    },
                    |_, _| false,
                )
                .await
                .unwrap();
                assert_eq!((report.drained, report.completed, report.failed), (1, 1, 0));
            }
            [RuntimeSideEffect::PersistTranscriptEntries { .. }] => {
                match actor.handle.metrics().await.unwrap().persistence_queue_head {
                    Some((_, "receipt_pending")) => tokio::task::yield_now().await,
                    Some((_, "queued")) => return,
                    state => panic!("original archive receipt not ready: {state:?}"),
                }
            }
            _ => return,
        }
    }
}

/// Drives the real durable journal/append/settle lane before physical verification.
pub(super) async fn persist(actor: &ActorFixture) {
    let report = run_async_persistence_side_effect_service(
        &actor.handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: 2,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
        |polls, _| polls >= 2,
    )
    .await
    .unwrap();
    assert_eq!(report.failed, 0);
}

/// Uses the actual writer and diverts its first successful transcript callback.
async fn write_archive_with_lost_callback(
    actor: &ActorFixture,
) -> crate::runtime::PersistenceEvent {
    use crate::host::async_runtime::{
        WithheldPersistenceAck, run_persistence_with_withheld_ack_for_tests,
    };
    let (send, lost) = tokio::sync::oneshot::channel();
    let report = run_persistence_with_withheld_ack_for_tests(
        &actor.handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: 2,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
        WithheldPersistenceAck::Transcript,
        send,
        |_, _| false,
    )
    .await
    .unwrap();
    assert_eq!(report.failed, 0);
    lost.await.unwrap()
}

/// Saved logical admission cannot substitute for physical rows or observed join.
/// The real writer unblocks the original root-held verifier; a lookalike producer
/// with identical attempt labels cannot register that source. Lost storage replies
/// leave the actor's actual gate and raw outcome retained and continuation blocked.
#[tokio::test(flavor = "current_thread")]
async fn native_filesystem_physical_archive_requires_real_writer_and_root_join() {
    let mut fixture = Fixture::with_transcript_store("archive");
    let store = fixture.service.agent_transcript_store().unwrap().clone();
    let conversation = fixture.turn.conversation_id.clone();
    let path = store.transcript_path(&conversation).unwrap();
    let prefix_bytes = read_archive_bytes_if_present(&path);
    let mut expected_rows = if prefix_bytes.is_some() {
        store.inspect(&conversation).unwrap()
    } else {
        Vec::new()
    };
    fixture.service.persistence.enable_transcript_adapter();
    let attempt = fixture.queue();
    let producer = NativeFilesystemProducer::new(attempt.clone());
    let actor = ActorFixture::with_startup_retention(fixture).await;
    assert!(
        claim_and_start_native_filesystem_producer(actor.handle.clone(), &producer)
            .await
            .unwrap()
    );
    let source = checked(&actor, &producer).await;
    let lookalike = NativeFilesystemProducer::new(attempt.clone());
    assert!(lookalike.register_archive_worker(&source).is_err());
    assert!(
        actor
            .handle
            .observe_native_filesystem_archive_storage(source.clone())
            .await
            .unwrap()
            .is_none()
    );
    let receipt = producer.register_archive_worker(&source).unwrap().unwrap();
    assert!(receipt.observe().await.unwrap().is_none());
    assert!(!receipt.observed().unwrap().unwrap());
    let pending = store.pending_append_receipts().unwrap();
    assert_eq!(
        pending.len(),
        1,
        "the original archive append must be admitted"
    );
    expected_rows.extend(pending[0].iter().cloned());

    // A compatibility drain supplies a claim ID but no physical attempt. It
    // cannot settle or permanently block the actual checked archive owner.
    use crate::runtime::{PersistenceEvent, RuntimeEvent, RuntimeEventBatch, RuntimeSideEffect};
    let claims = actor.handle.drain_persistence_claims(64).await.unwrap();
    let (batch, claim_id) = claims
        .into_iter()
        .find_map(|(effect, claim)| match effect {
            RuntimeSideEffect::PersistTranscriptEntries {
                path: target,
                batch,
                ..
            } if target == path => Some((batch, claim.unwrap())),
            _ => None,
        })
        .unwrap();
    for outcome in [
        PersistenceEvent::TranscriptCompleted {
            conversation_id: conversation.clone(),
            first_sequence: batch.first_sequence(),
            batch: batch.clone(),
            path: path.clone(),
            bytes: 0,
        },
        PersistenceEvent::TranscriptFailed {
            conversation_id: conversation.clone(),
            first_sequence: batch.first_sequence(),
            batch: batch.clone(),
            path: path.clone(),
            error: "unqualified compatibility failure".into(),
            evidence: None,
            retryable: false,
        },
    ] {
        for event in [
            outcome.clone(),
            PersistenceEvent::TranscriptClaim {
                claim_id,
                attempt: None,
                outcome: Box::new(outcome),
            },
        ] {
            let mut events = RuntimeEventBatch::new();
            events.push(RuntimeEvent::Persistence(event));
            assert_eq!(
                actor
                    .handle
                    .submit_runtime_events(events)
                    .await
                    .unwrap()
                    .applied,
                0
            );
        }
    }
    assert_eq!(actor.handle.recover_claimed_transcripts().await.unwrap(), 1);

    // Both physical attempts in the first writer dispatch fail before adding
    // rows. The original verifier must remain waiting, not accept storage.
    store.fail_transcript_append_attempts(2);
    let failed = run_async_persistence_side_effect_service(
        &actor.handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: 1,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
        |_, _| false,
    )
    .await
    .unwrap();
    assert_eq!(failed.failed, 1);
    assert_eq!(read_archive_bytes_if_present(&path), prefix_bytes);
    assert_eq!(store.pending_append_receipts().unwrap(), pending);
    assert!(matches!(
        observe_joined_filesystem_settlement(&actor.handle, &producer)
            .await
            .unwrap(),
        crate::host::async_runtime::native_filesystem::JoinedFilesystemSettlement::Pending
    ));
    assert!(producer.transfer_acknowledgement().unwrap().is_none());

    // Let the original physical writer commit and retire its disk receipt,
    // but keep the real callback outside the actor until recovery requeues it.
    let lost = write_archive_with_lost_callback(&actor).await;
    assert!(
        matches!(&lost, PersistenceEvent::TranscriptClaim { outcome, .. }
        if matches!(outcome.as_ref(), PersistenceEvent::TranscriptCompleted { path: target, bytes, .. }
            if target == &path && *bytes > 0))
    );
    assert_eq!(store.inspect(&conversation).unwrap(), expected_rows);
    assert!(store.pending_append_receipts().unwrap().is_empty());
    assert!(producer.transfer_acknowledgement().unwrap().is_none());
    let committed_bytes = fs::read(&path).unwrap();
    assert_eq!(actor.handle.recover_claimed_transcripts().await.unwrap(), 1);
    let mut delayed = RuntimeEventBatch::new();
    delayed.push(RuntimeEvent::Persistence(lost));
    assert_eq!(
        actor
            .handle
            .submit_runtime_events(delayed)
            .await
            .unwrap()
            .applied,
        0
    );

    persist(&actor).await;
    assert_eq!(fs::read(&path).unwrap(), committed_bytes);
    assert_eq!(store.inspect(&conversation).unwrap(), expected_rows);
    assert!(store.pending_append_receipts().unwrap().is_empty());
    let settled = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(settled) = seal_joined_native_filesystem_archive(&actor.handle, &producer)
                .await
                .unwrap()
            {
                break settled;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(receipt.observed().unwrap().unwrap());
    assert!(
        actor
            .handle
            .validate_native_filesystem_archive_settlement(settled.clone())
            .await
            .unwrap()
    );
    let mut lost = Box::pin(
        actor
            .handle
            .observe_native_filesystem_archive_storage(source),
    );
    assert!(futures_util::poll!(lost.as_mut()).is_pending());
    drop(lost);
    let mut fixture = actor.finish().await;
    assert!(
        fixture
            .service
            .native_filesystem_archive_settlement_is_current(&settled)
    );
    assert!(Arc::ptr_eq(
        &producer.observe().await.unwrap().unwrap(),
        &fixture
            .service
            .retained_native_filesystem_outcome(&attempt)
            .unwrap()
    ));
    assert!(
        !fixture
            .service
            .completion_provider_continuation_ready(&fixture.turn.turn_id)
    );
}

fn read_archive_bytes_if_present(path: &std::path::Path) -> Option<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("read fixture archive: {error}"),
    }
}

/// Original no-save policy has an explicit storage destination and never starts
/// a fake synchronization worker, while original raw/group custody remains held.
#[tokio::test(flavor = "current_thread")]
async fn native_filesystem_physical_archive_no_save_has_no_worker() {
    let mut fixture = Fixture::new();
    let attempt = fixture.queue();
    let producer = NativeFilesystemProducer::new(attempt.clone());
    let actor = ActorFixture::new(fixture);
    assert!(
        claim_and_start_native_filesystem_producer(actor.handle.clone(), &producer)
            .await
            .unwrap()
    );
    let settled = seal_joined_native_filesystem_archive(&actor.handle, &producer)
        .await
        .unwrap()
        .unwrap();
    assert!(producer.archive_worker().unwrap().is_none());
    let mut fixture = actor.finish().await;
    assert!(
        fixture
            .service
            .native_filesystem_archive_settlement_is_current(&settled)
    );
    assert!(
        fixture
            .service
            .retained_native_filesystem_outcome(&attempt)
            .is_some()
    );
    assert!(
        !fixture
            .service
            .completion_provider_continuation_ready(&fixture.turn.turn_id)
    );
}

/// A valid but different durable row must park only the original producer.
#[tokio::test(flavor = "current_thread")]
async fn native_filesystem_physical_archive_mismatch_is_retained_locally() {
    use crate::host::async_runtime::native_filesystem::JoinedFilesystemSettlement;

    let mut fixture = Fixture::with_transcript_store("archive");
    let store = fixture.service.agent_transcript_store().unwrap().clone();
    let conversation = fixture.turn.conversation_id.clone();
    let path = store.transcript_path(&conversation).unwrap();
    fixture.service.persistence.enable_transcript_adapter();
    let attempt = fixture.queue();
    let producer = NativeFilesystemProducer::new(attempt.clone());
    let actor = ActorFixture::with_startup_retention(fixture).await;
    assert!(
        claim_and_start_native_filesystem_producer(actor.handle.clone(), &producer)
            .await
            .unwrap()
    );
    let source = checked(&actor, &producer).await;
    let receipt = producer.register_archive_worker(&source).unwrap().unwrap();
    persist(&actor).await;
    let mut rows = store.inspect(&conversation).unwrap();
    rows[0].created_at_unix_seconds ^= 1;
    let changed = rows
        .iter()
        .map(|row| {
            format!(
                "{}\n",
                mez_transcript_store::encode_transcript_entry(row).unwrap()
            )
        })
        .collect::<String>();
    fs::write(&path, changed.as_bytes()).unwrap();

    for _ in 0..2 {
        let result = observe_joined_filesystem_settlement(&actor.handle, &producer).await;
        let Ok(JoinedFilesystemSettlement::RetainedArchivePrefixMismatch(error)) = result else {
            panic!(
                "the exact joined prefix mismatch must be retained locally: {:?}",
                result.err()
            );
        };
        assert!(error.is_verified_transcript_prefix_mismatch());
        assert_eq!(
            error.message(),
            receipt.observed().unwrap().unwrap_err().message()
        );
    }
    let fixture = actor.finish().await;
    assert!(!fixture.service.completion_admission_is_inhibited());
    assert!(
        fixture
            .service
            .ensure_completion_required_gates_ready(&fixture.turn.turn_id)
            .is_err()
    );
    assert!(producer.transfer_acknowledgement().unwrap().is_none());
    assert!(Arc::ptr_eq(
        &producer.joined_outcome().unwrap(),
        &fixture
            .service
            .retained_native_filesystem_outcome(&attempt)
            .unwrap()
    ));
    assert_eq!(fs::read(path).unwrap(), changed.as_bytes());
}

/// The real writer can refuse an admitted receipt on a qualified overlap.
/// Its failure is not a verifier result, a disk ACK, or permission to retry.
#[tokio::test(flavor = "current_thread")]
async fn native_filesystem_writer_overlap_refusal_retains_original_owner() {
    qualify_native_filesystem_writer_overlap(PriorWrite::None, false).await;
}

/// A later refusal before RAW reconciliation cannot erase an earlier partial write.
#[tokio::test(flavor = "current_thread")]
async fn native_filesystem_writer_overlap_after_partial_write_is_not_local_refusal() {
    qualify_native_filesystem_writer_overlap(PriorWrite::ObservedPartial, false).await;
}

/// A lost callback adds RAW uncertainty but cannot supply a first writer error.
#[tokio::test(flavor = "current_thread")]
async fn native_filesystem_writer_overlap_after_lost_callback_is_not_local_refusal() {
    qualify_native_filesystem_writer_overlap(PriorWrite::UnobservedCommit, false).await;
}

/// A persistent writer fault stops redispatch without releasing the original
/// joined producer, admitted receipt or required archive gate.
#[tokio::test(flavor = "current_thread")]
async fn native_filesystem_writer_exhaustion_preserves_original_owner() {
    let mut fixture = Fixture::with_transcript_store("archive");
    let store = fixture.service.agent_transcript_store().unwrap().clone();
    let path = store
        .transcript_path(&fixture.turn.conversation_id)
        .unwrap();
    let before = read_archive_bytes_if_present(&path);
    fixture.service.persistence.enable_transcript_adapter();
    let attempt = fixture.queue();
    let producer = NativeFilesystemProducer::new(attempt.clone());
    let actor = ActorFixture::with_startup_retention(fixture).await;
    assert!(
        claim_and_start_native_filesystem_producer(actor.handle.clone(), &producer)
            .await
            .unwrap()
    );
    let source = checked(&actor, &producer).await;
    let receipt = producer.register_archive_worker(&source).unwrap().unwrap();
    assert!(receipt.observe().await.unwrap().is_none());
    let pending = store.pending_append_receipts().unwrap();
    assert_eq!(pending.len(), 1);

    store.fail_transcript_append_attempts(u8::MAX);
    let report = run_async_persistence_side_effect_service(
        &actor.handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: 6,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
        |_, _| false,
    )
    .await
    .unwrap();
    assert_eq!(report.failed, 3);
    for _ in 0..2 {
        let Err(error) = observe_joined_filesystem_settlement(&actor.handle, &producer).await
        else {
            panic!("exhaustion must surface as a required gate failure");
        };
        assert!(
            error
                .message()
                .contains("injected consecutive transcript append failure")
        );
    }
    assert_eq!(actor.handle.recover_claimed_transcripts().await.unwrap(), 0);
    assert!(!receipt.observed().unwrap().unwrap());
    assert!(producer.transfer_acknowledgement().unwrap().is_none());
    assert_eq!(store.pending_append_receipts().unwrap(), pending);
    assert_eq!(read_archive_bytes_if_present(&path), before);
    let fixture = actor.finish().await;
    assert!(fixture.service.completion_admission_is_inhibited());
    assert!(Arc::ptr_eq(
        &producer.joined_outcome().unwrap(),
        &fixture
            .service
            .retained_native_filesystem_outcome(&attempt)
            .unwrap()
    ));
}

/// Stop must report the original refusal without restaging the archive or
/// escalating it. A new conversation remains fenced by the active binding.
#[tokio::test(flavor = "current_thread")]
async fn native_filesystem_writer_overlap_refusal_stays_local_on_stop() {
    qualify_native_filesystem_writer_overlap(PriorWrite::None, true).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PriorWrite {
    None,
    ObservedPartial,
    UnobservedCommit,
}

async fn qualify_native_filesystem_writer_overlap(prior_write: PriorWrite, stop_and_new: bool) {
    use crate::host::async_runtime::native_filesystem::JoinedFilesystemSettlement;

    let mut fixture = Fixture::with_transcript_store("archive");
    let primary = stop_and_new.then(|| {
        fixture
            .service
            .attach_primary(
                "archive-refusal-control",
                true,
                mez_mux::layout::Size::new(80, 24).unwrap(),
                120,
            )
            .unwrap()
    });
    let store = fixture.service.agent_transcript_store().unwrap().clone();
    let conversation = fixture.turn.conversation_id.clone();
    let path = store.transcript_path(&conversation).unwrap();
    fixture.service.persistence.enable_transcript_adapter();
    let attempt = fixture.queue();
    let producer = NativeFilesystemProducer::new(attempt.clone());
    let actor = ActorFixture::with_startup_retention(fixture).await;
    assert!(
        claim_and_start_native_filesystem_producer(actor.handle.clone(), &producer)
            .await
            .unwrap()
    );
    let source = checked(&actor, &producer).await;
    let receipt = producer.register_archive_worker(&source).unwrap().unwrap();
    assert!(receipt.observe().await.unwrap().is_none());
    let pending = store.pending_append_receipts().unwrap();
    assert_eq!(pending.len(), 1);
    let mut rows = read_archive_bytes_if_present(&path)
        .map_or_else(Vec::new, |_| store.inspect(&conversation).unwrap());
    let prefix_len = rows.len();
    if prior_write == PriorWrite::ObservedPartial {
        store.fail_transcript_append_attempts(1);
        store.fail_transcript_append_after_first();
        let report = run_async_persistence_side_effect_service(
            &actor.handle,
            AsyncRuntimeSideEffectServiceConfig {
                // Observe the first failed write before the writer can retry.
                max_polls: 1,
                drain_limit: 64,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 1);
        assert_eq!(
            store.inspect(&conversation).unwrap()[prefix_len],
            pending[0][0]
        );
        assert_eq!(store.pending_append_receipts().unwrap(), pending);
    }
    rows.extend(pending[0].iter().cloned());
    let expected_receipts = if prior_write == PriorWrite::UnobservedCommit {
        let _lost = write_archive_with_lost_callback(&actor).await;
        assert_eq!(store.inspect(&conversation).unwrap(), rows);
        assert!(store.pending_append_receipts().unwrap().is_empty());
        assert_eq!(actor.handle.recover_claimed_transcripts().await.unwrap(), 1);
        Vec::new()
    } else {
        pending
    };
    rows[prefix_len].created_at_unix_seconds ^= 1;
    let changed = rows
        .iter()
        .map(|row| {
            format!(
                "{}\n",
                mez_transcript_store::encode_transcript_entry(row).unwrap()
            )
        })
        .collect::<String>();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, &changed).unwrap();

    let report = run_async_persistence_side_effect_service(
        &actor.handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: 2,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
        |_, _| false,
    )
    .await
    .unwrap();
    assert_eq!(report.failed, 1);
    for observation in 0..2 {
        if observation == 1
            && let Some(primary) = &primary
        {
            let stop = actor
                .handle
                .execute_agent_shell_command(primary.clone(), "/stop".into())
                .await
                .unwrap();
            assert!(
                stop.contains("transcript receipt conflicts with durable contents"),
                "{stop}"
            );
            let reply = actor
                .handle
                .execute_agent_shell_command(primary.clone(), "/new".into())
                .await
                .unwrap();
            let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(reply["kind"], "display", "{reply}");
            assert_eq!(reply["command"], "new", "{reply}");
            assert!(
                reply["body"]
                    .as_str()
                    .unwrap()
                    .contains("agent turn is active"),
                "{reply}"
            );
        }
        let result = observe_joined_filesystem_settlement(&actor.handle, &producer).await;
        let error = match (prior_write != PriorWrite::None, result) {
            (false, Ok(JoinedFilesystemSettlement::RetainedArchiveAppendRefusal(error)))
            | (true, Err(error)) => error,
            _ => panic!("unexpected joined writer settlement disposition"),
        };
        if prior_write == PriorWrite::ObservedPartial {
            let message = error.message();
            let first = message
                .find("injected consecutive transcript append failure")
                .unwrap_or_else(|| panic!("first write failure was lost: {message}"));
            let retry = message
                .find("injected transcript append failure after first commit")
                .unwrap_or_else(|| panic!("partial write failure was lost: {message}"));
            assert!(first < retry, "{message}");
            assert!(
                !message.contains("transcript receipt conflicts"),
                "{message}"
            );
        } else if prior_write == PriorWrite::UnobservedCommit {
            assert_eq!(
                error.message(),
                "terminal transcript append failed: transcript receipt conflicts with durable contents"
            );
        } else {
            assert_eq!(
                error.message(),
                "transcript receipt conflicts with durable contents"
            );
        }
    }
    assert!(!receipt.observed().unwrap().unwrap());
    assert!(producer.transfer_acknowledgement().unwrap().is_none());
    assert_eq!(store.pending_append_receipts().unwrap(), expected_receipts);
    assert_eq!(fs::read(path).unwrap(), changed.as_bytes());
    assert_eq!(actor.handle.recover_claimed_transcripts().await.unwrap(), 0);
    let fixture = actor.finish().await;
    if stop_and_new {
        let original = fixture.service.agent_shell_store().get("%1").unwrap();
        assert_eq!(original.session_id, conversation);
        assert_eq!(
            original.running_turn_id.as_deref(),
            Some(fixture.turn.turn_id.as_str())
        );
    }
    assert_eq!(
        fixture.service.completion_admission_is_inhibited(),
        prior_write != PriorWrite::None
    );
    assert!(
        fixture
            .service
            .ensure_completion_required_gates_ready(&fixture.turn.turn_id)
            .is_err()
    );
    assert!(Arc::ptr_eq(
        &producer.joined_outcome().unwrap(),
        &fixture
            .service
            .retained_native_filesystem_outcome(&attempt)
            .unwrap()
    ));
}

/// Corrupting the real original RAW prefix after ordinary persistence fails the
/// genuine verifier. Repeated observers retain the first failure and original
/// raw effect instead of minting storage acceptance or replaying the mutation.
#[tokio::test(flavor = "current_thread")]
async fn native_filesystem_physical_archive_corruption_preserves_first_error() {
    qualify_unclassified_archive_failure(false).await;
}

/// A real verifier panic must remain a bridge error, not a qualified local
/// refusal or an acknowledgement for a patch whose effects already committed.
#[tokio::test(flavor = "current_thread")]
async fn native_filesystem_physical_archive_worker_panic_remains_unqualified() {
    qualify_unclassified_archive_failure(true).await;
}

async fn qualify_unclassified_archive_failure(panic_worker: bool) {
    let mut fixture = Fixture::with_transcript_store("archive");
    let store = fixture.service.agent_transcript_store().unwrap().clone();
    let path = store
        .transcript_path(&fixture.turn.conversation_id)
        .unwrap();
    fixture.service.persistence.enable_transcript_adapter();
    let attempt = fixture.queue();
    let producer = NativeFilesystemProducer::new(attempt.clone());
    let actor = ActorFixture::with_startup_retention(fixture).await;
    assert!(
        claim_and_start_native_filesystem_producer(actor.handle.clone(), &producer)
            .await
            .unwrap()
    );
    let source = checked(&actor, &producer).await;
    let receipt = producer.register_archive_worker(&source).unwrap().unwrap();
    persist(&actor).await;
    if panic_worker {
        receipt.panic_for_tests("archive-test-panic-payload".into());
    } else {
        fs::write(path, b"corrupt original prefix\n").unwrap();
    }
    let first = observe_joined_filesystem_settlement(&actor.handle, &producer).await;
    let second = observe_joined_filesystem_settlement(&actor.handle, &producer).await;
    let fixture = actor.finish().await;
    let (Err(first), Err(second)) = (first, second) else {
        panic!("an unqualified archive failure must remain a settlement bridge error");
    };
    let original = receipt.observed().unwrap().unwrap_err();
    for error in [&first, &second] {
        assert_eq!(error.kind(), original.kind());
        assert_eq!(error.message(), original.message());
    }
    if panic_worker {
        assert!(
            first
                .message()
                .contains("physical source verification worker failed")
        );
        assert!(!first.message().contains("archive-test-panic-payload"));
    } else {
        assert!(
            first
                .message()
                .contains("verify original archive RAW prefix")
        );
    }
    assert!(producer.transfer_acknowledgement().unwrap().is_none());
    assert!(Arc::ptr_eq(
        &producer.joined_outcome().unwrap(),
        &fixture
            .service
            .retained_native_filesystem_outcome(&attempt)
            .unwrap(),
    ));
    assert!(
        !fixture
            .service
            .completion_provider_continuation_ready(&fixture.turn.turn_id)
    );
}

/// Cancellation of the bridge observer cannot detach the actual physical worker
/// from root/actor ownership. A replacement observer collects the same join and
/// can accept only its original seal, without another descriptor mutation.
#[tokio::test(flavor = "current_thread")]
async fn native_filesystem_physical_archive_cancelled_bridge_retains_join() {
    let mut fixture = Fixture::with_transcript_store("archive");
    fixture.service.persistence.enable_transcript_adapter();
    let attempt = fixture.queue();
    let producer = NativeFilesystemProducer::new(attempt.clone());
    let actor = ActorFixture::with_startup_retention(fixture).await;
    assert!(
        claim_and_start_native_filesystem_producer(actor.handle.clone(), &producer)
            .await
            .unwrap()
    );
    let source = checked(&actor, &producer).await;
    let receipt = producer.register_archive_worker(&source).unwrap().unwrap();
    persist(&actor).await;
    let entered = Arc::new(std::sync::Barrier::new(2));
    let release = Arc::new(std::sync::Barrier::new(2));
    receipt.block_for_tests(entered.clone(), release.clone());
    let observer = tokio::spawn({
        let handle = actor.handle.clone();
        let producer = producer.clone();
        async move { seal_joined_native_filesystem_archive(&handle, &producer).await }
    });
    tokio::task::spawn_blocking(move || entered.wait())
        .await
        .unwrap();
    observer.abort();
    let cancelled = observer.await;
    let replaceable = receipt.close_for_replacement();
    release.wait();
    assert!(cancelled.unwrap_err().is_cancelled());
    assert!(!replaceable.unwrap());
    let settled = seal_joined_native_filesystem_archive(&actor.handle, &producer)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(producer.archive_worker().unwrap().unwrap().1, receipt);
    assert!(receipt.close_for_replacement().unwrap());
    let mut fixture = actor.finish().await;
    assert!(
        fixture
            .service
            .native_filesystem_archive_settlement_is_current(&settled)
    );
    assert!(
        fixture
            .service
            .retained_native_filesystem_outcome(&attempt)
            .is_some()
    );
}
