//! Async-runtime tests owned by persistence behavior.

use super::super::*;
use crate::host::async_runtime::AsyncRuntimeSessionHandle;
use crate::runtime::RuntimeRegistryUpdatePlan;
use crate::security::project::{ProjectTrustStore, TrustDecision};

/// Waits for the off-actor startup receipt callback rather than assuming the
/// constructor's queued transcript has already passed its durable gate.
async fn wait_for_startup_transcript_receipts(
    handle: &AsyncRuntimeSessionHandle,
    store: &AgentTranscriptStore,
    count: usize,
) {
    let mut watcher = handle.side_effect_delivery_watcher();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if store.pending_append_receipts().unwrap().len() == count {
                break;
            }
            watcher.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
}

/// A real actor admission and persistence worker must carry one original batch
/// through its typed claim/outcome and cold model-context composition. Equal raw
/// assistant text remains distinct, pending ownership retires, and source bytes
/// and roles are preserved without a paid provider or physical shell process.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_ordinary_batch_preserves_identity_through_worker_and_cold_context() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};
    let root = std::env::temp_dir().join(format!(
        "mez-ordinary-batch-worker-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let store = AgentTranscriptStore::new(&root);
    let rows = (1..=2)
        .map(|sequence| TranscriptEntry {
            conversation_id: "ordinary-worker".into(),
            sequence,
            created_at_unix_seconds: 1,
            role: TranscriptRole::Assistant,
            turn_id: "original-turn".into(),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: "equal original worker 雪 {\"code\":[1,2,3]}".into(),
        })
        .collect::<Vec<_>>();
    let original =
        crate::storage::transcript::TranscriptAppendBatch::owned_rows(rows.clone()).unwrap();
    let origins = original.row_accounting().unwrap().origins().clone();
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        path: store.transcript_path(original.conversation_id()).unwrap(),
        store: store.clone(),
        batch: original.clone(),
    });
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        wait_for_startup_transcript_receipts(&handle, &store, 1).await;
        let report = tokio::time::timeout(
            Duration::from_secs(10),
            run_async_persistence_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 10_000,
                    drain_limit: 1,
                    idle_interval: Duration::from_millis(1),
                },
                |_, _| store.pending_append_receipts().unwrap().is_empty(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(report.completed, 1);
        assert_eq!(report.failed, 0);
        assert!(report.bytes_written > 0);
        assert!(handle.drain_persistence_claims(8).await.unwrap().is_empty());
        handle.shutdown().await.unwrap();
    };
    let ((), mut exit) = tokio::join!(client, actor.run());
    assert_eq!(store.inspect(original.conversation_id()).unwrap(), rows);
    let raw = std::fs::read(store.transcript_path(original.conversation_id()).unwrap()).unwrap();
    let cold = AgentTranscriptStore::new(&root);
    exit.service.set_agent_transcript_store(cold);
    exit.service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    exit.service
        .agent_shell_store_mut()
        .bind_conversation("%1", original.conversation_id(), 2)
        .unwrap();
    assert!(exit.service.check_agent_history_admission("%1").is_ok());
    for _ in 0..2 {
        let context = exit
            .service
            .agent_context_for_pane_prompt("%1", "continue", 100)
            .unwrap();
        let inherited = context
            .chronology()
            .iter()
            .filter(|event| {
                event.block().source == mez_agent::ContextSourceKind::TranscriptAssistant
            })
            .map(|event| event.record().occurrence_id())
            .collect::<Vec<_>>();
        assert_eq!(inherited, origins.values().copied().collect::<Vec<_>>());
        assert_ne!(inherited[0], inherited[1]);
    }
    assert_eq!(
        std::fs::read(store.transcript_path(original.conversation_id()).unwrap()).unwrap(),
        raw
    );
    assert!(exit.service.pane_processes().is_empty());
    drop(exit);
    drop(handle);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

/// A worker dispatch can make two store calls against one receipt. The actor
/// must observe both failure stages without retiring that receipt.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_ordinary_write_observes_both_failure_stages() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!("mez-append-stages-{}", rand::random::<u128>()));
    let store = AgentTranscriptStore::new(&root);
    let row = TranscriptEntry {
        conversation_id: "failure-stages".into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::Assistant,
        turn_id: "turn-1".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "original accepted row".into(),
    };
    let batch =
        crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: path.clone(),
        batch,
    });
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        wait_for_startup_transcript_receipts(&handle, &store, 1).await;
        store.fail_transcript_append_attempts(1);
        store.fail_transcript_append_after_first();
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                drain_limit: 1,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        )
        .await;
        // Both calls in the next dispatch fail before RAW. That must not erase
        // the possible effects from the previous dispatch of this claim.
        store.fail_transcript_append_attempts(2);
        let next_report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                drain_limit: 1,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        )
        .await;
        handle.shutdown().await.unwrap();
        [report, next_report]
    };
    let (reports, exit) = tokio::join!(client, actor.run());
    let persisted = store.inspect(&row.conversation_id).unwrap();
    let receipts = store.pending_append_receipts().unwrap();
    let observed = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries)
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).ok())
        .filter(|event| event["target"] == "transcript" && event["state"] == "failed")
        .collect::<Vec<_>>();
    drop(exit);
    drop(handle);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();

    for report in reports {
        let report = report.unwrap();
        assert_eq!(report.failed, 1);
        assert_eq!(report.completed, 0);
        assert_eq!(report.applied_events, 1);
    }
    assert_eq!(persisted, vec![row.clone()]);
    assert_eq!(receipts, vec![vec![row]]);
    assert_eq!(observed.len(), 2);
    assert_eq!(
        observed[0]["write_evidence"],
        "Store { first: Some(BeforeRawReconciliation), retry: Some(Some(RawReconciliation)), recovered_prior_history: false }"
    );
    let diagnostic = observed[0]["error"].as_str().unwrap();
    let first = diagnostic
        .find("injected consecutive transcript append failure")
        .unwrap();
    let retry = diagnostic
        .find("injected transcript append failure after first commit")
        .unwrap();
    assert!(
        first < retry,
        "original fault must precede retry: {diagnostic}"
    );
    assert_eq!(observed[0]["prior_raw_possible"], false);
    assert_eq!(
        observed[1]["write_evidence"],
        "Store { first: Some(BeforeRawReconciliation), retry: Some(Some(BeforeRawReconciliation)), recovered_prior_history: false }"
    );
    assert_eq!(observed[1]["prior_raw_possible"], true);
}

/// Startup holds service-owned transcript work until its receipt has synced;
/// a replacement store can recover it without a persistence worker drain.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_construction_journals_before_worker_drain() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-actor-initial-receipt-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "initial-receipt".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted before actor".to_string(),
    };
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        path: store.transcript_path(&row.conversation_id).unwrap(),
        store: store.clone(),
        batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()])
            .unwrap(),
    });
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    assert!(store.pending_append_receipts().unwrap().is_empty());
    let client = async {
        wait_for_startup_transcript_receipts(&handle, &store, 1).await;
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![row.clone()]]
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    AgentTranscriptStore::new(root.clone())
        .recover_append_receipts()
        .unwrap();
    assert_eq!(store.inspect(&row.conversation_id).unwrap(), vec![row]);
    let _ = std::fs::remove_dir_all(root);
}

/// Shutdown closes ingress promptly, but the actor cannot return its service
/// until the original receipt task has joined, even without callback adoption.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_exit_joins_held_transcript_receipt_admission() {
    use crate::storage::transcript::TranscriptAppendBatch;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!("mez-receipt-exit-{}", rand::random::<u64>()));
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(root.join(".append-receipts")).unwrap();
    let store = AgentTranscriptStore::new(&root);
    let row = TranscriptEntry {
        conversation_id: "held-at-exit".into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "original startup receipt".into(),
    };
    let mut service = test_service_with_event_log();
    let path = store.transcript_path(&row.conversation_id).unwrap();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        path: path.clone(),
        store: store.clone(),
        batch: TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap(),
    });
    let (observed, entered) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    store.gate_next_receipt_enumeration_for_tests(observed, held);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let mut run = Box::pin(actor.run());
    let close = async {
        tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5)))
            .await
            .unwrap()
            .unwrap();
        handle.shutdown().await.unwrap();
    };
    let early_exit = tokio::select! {
        biased;
        exit = &mut run => Some(exit),
        () = close => None,
    };
    let exited_before_release = early_exit.is_some();
    release.send(()).unwrap();
    let exit = match early_exit {
        Some(exit) => exit,
        None => tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap(),
    };
    let receipts = store.pending_append_receipts().unwrap();
    let raw_exists = path.exists();
    drop(exit);
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        !exited_before_release,
        "actor returned while receipt worker was held"
    );
    assert_eq!(receipts, vec![vec![row]]);
    assert!(!raw_exists, "receipt admission alone must not append RAW");
}

/// A final drain must wait for an in-flight admission even when the first
/// drain cannot offer any persistence work.
#[tokio::test(flavor = "current_thread")]
async fn async_writer_final_drain_waits_for_held_transcript_admission() {
    assert_final_drain_waits_for_transcript(false).await;
}

/// A final drain that has issued an append must join its physical worker and
/// adopt the original result before reporting success.
#[tokio::test(flavor = "current_thread")]
async fn async_writer_final_drain_waits_for_held_transcript_write() {
    assert_final_drain_waits_for_transcript(true).await;
}

async fn assert_final_drain_waits_for_transcript(hold_write: bool) {
    use crate::host::async_runtime::{
        AsyncRuntimeService, AsyncRuntimeServiceSupervisor,
        build_async_persistence_side_effect_service,
    };
    use crate::storage::transcript::TranscriptAppendBatch;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!("mez-writer-exit-{}", rand::random::<u64>()));
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(root.join(".append-receipts")).unwrap();
    let store = AgentTranscriptStore::new(&root);
    let row = TranscriptEntry {
        conversation_id: "held-at-final-drain".into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "original final drain receipt".into(),
    };
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let batch = TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        path: path.clone(),
        store: store.clone(),
        batch: batch.clone(),
    });
    let (observed, entered) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let mut gate = Some((observed, held));
    if !hold_write {
        let (observed, held) = gate.take().unwrap();
        store.gate_conversation_receipt_enumeration_for_tests(&row.conversation_id, observed, held);
    }
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let mut entered =
            tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5)));
        if hold_write {
            wait_for_startup_transcript_receipts(&handle, &store, 1).await;
            let (observed, held) = gate.take().unwrap();
            store.gate_conversation_receipt_enumeration_for_tests(
                &row.conversation_id,
                observed,
                held,
            );
        } else {
            (&mut entered).await.unwrap().unwrap();
        }
        let (on_retry, retry) = tokio::sync::oneshot::channel();
        let mut on_retry = Some(on_retry);
        let config = AsyncRuntimeSideEffectServiceConfig {
            max_polls: u64::MAX,
            drain_limit: 8,
            idle_interval: Duration::from_millis(1),
        };
        let mut writer = Box::pin(async {
            if hold_write {
                // Stop the supervised wrappers without stopping actor ingress.
                // The supervisor must still reconcile the original writer join.
                let writer = build_async_persistence_side_effect_service(
                    "held-transcript-writer",
                    handle.clone(),
                    config,
                )
                .unwrap();
                let driver = writer.persistence_retirement.as_ref().unwrap().clone();
                let primary = AsyncRuntimeService::new("primary", std::future::pending());
                let supervisor = AsyncRuntimeServiceSupervisor::new(vec![writer, primary]).unwrap();
                let supervision = supervisor.run_until_shutdown(async {}).await?;
                assert!(supervision.shutdown_requested);
                let report = driver.retire().await?;
                assert_eq!(
                    supervision
                        .services
                        .iter()
                        .find(|s| s.name == "held-transcript-writer")
                        .unwrap()
                        .exit
                        .work_units,
                    report.completed + report.failed,
                );
                return Ok(report);
            }
            run_async_persistence_side_effect_service(&handle, config, move |polls, _| {
                if polls > 0
                    && let Some(on_retry) = on_retry.take()
                {
                    let _ = on_retry.send(());
                }
                true
            })
            .await
        });
        let early_exit = tokio::select! {
            biased;
            report = &mut writer => Some(report),
            entered = &mut entered, if hold_write => {
                entered.unwrap().unwrap();
                None
            }
            retry = retry, if !hold_write => {
                retry.unwrap();
                None
            }
        };
        release.send(()).unwrap();
        let waited = early_exit.is_none();
        let report = match early_exit {
            Some(report) => report,
            None => tokio::time::timeout(Duration::from_secs(5), writer)
                .await
                .expect("original final drain did not finish after release"),
        };
        let retained = handle
            .owns_transcript_claim_for_tests(batch, path)
            .await
            .unwrap();
        handle.shutdown().await.unwrap();
        (waited, report, retained)
    };
    let ((waited, report, retained), exit) = tokio::join!(client, actor.run());
    let rows = store.inspect(&row.conversation_id);
    let receipts = store.pending_append_receipts();
    drop(exit);
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        waited,
        "writer retired before the original receipt was released"
    );
    let report = report.unwrap();
    assert_eq!(
        (report.completed, report.failed, report.applied_events),
        (1, 0, 1)
    );
    assert!(!retained);
    assert_eq!(rows.unwrap(), vec![row]);
    assert!(receipts.unwrap().is_empty());
}

/// A failed final drain is not an empty drain. Joining the old driver again
/// observes the original error; only a replacement may recover the proposal.
#[tokio::test(flavor = "current_thread")]
async fn async_writer_final_drain_reports_retained_receipt_refusal() {
    assert_final_drain_retains_failed_transcript(false).await;
}

/// An admitted receipt survives an ongoing retryable write failure at shutdown.
#[tokio::test(flavor = "current_thread")]
async fn async_writer_final_drain_bounds_retryable_transcript_failure() {
    assert_final_drain_retains_failed_transcript(true).await;
}

async fn assert_final_drain_retains_failed_transcript(admit_first: bool) {
    use crate::host::async_runtime::persistence_retirement::PersistenceServiceRetirement;
    use crate::storage::transcript::TranscriptAppendBatch;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!("mez-writer-refusal-{}", rand::random::<u64>()));
    std::fs::create_dir(&root).unwrap();
    let namespace = root.join(".append-receipts");
    if !admit_first {
        std::fs::write(&namespace, b"not a receipt directory").unwrap();
    }
    let store = AgentTranscriptStore::new(&root);
    let row = TranscriptEntry {
        conversation_id: "refused-at-final-drain".into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "original refused receipt".into(),
    };
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let batch = TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    let client = async {
        let config = AsyncRuntimeSideEffectServiceConfig {
            max_polls: u64::MAX,
            drain_limit: 8,
            idle_interval: Duration::from_millis(1),
        };
        let admitted = handle
            .queue_service_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
                path: path.clone(),
                store: store.clone(),
                batch: batch.clone(),
            })
            .await;
        let receipt = if admit_first {
            assert_eq!(admitted.unwrap(), 1);
            let receipt = std::fs::read_dir(&namespace)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let bytes = std::fs::read(&receipt).unwrap();
            store.fail_transcript_append_attempts(u8::MAX);
            Some((receipt, bytes))
        } else {
            assert!(admitted.is_err());
            None
        };
        let driver = PersistenceServiceRetirement::new(handle.clone(), config);
        let error = tokio::time::timeout(Duration::from_secs(5), driver.retire())
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.message().contains("unresolved retained work"));
        assert!(!path.exists());
        assert!(
            handle
                .owns_transcript_claim_for_tests(batch.clone(), path.clone())
                .await
                .unwrap()
        );

        if let Some((receipt, bytes)) = receipt {
            assert_eq!(std::fs::read(receipt).unwrap(), bytes);
            store.fail_transcript_append_attempts(0);
        } else {
            std::fs::remove_file(&namespace).unwrap();
        }
        assert_eq!(
            driver.retire().await.unwrap_err().message(),
            error.message()
        );
        assert!(!path.exists());
        let replacement = PersistenceServiceRetirement::new(handle.clone(), config);
        let report = tokio::time::timeout(Duration::from_secs(5), replacement.retire())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (report.completed, report.failed, report.applied_events),
            (1, 0, 1)
        );
        assert!(
            !handle
                .owns_transcript_claim_for_tests(batch, path)
                .await
                .unwrap()
        );
        handle.shutdown().await.unwrap();
    };
    let ((), exit) = tokio::join!(client, actor.run());
    drop(exit);
    assert_eq!(store.inspect(&row.conversation_id).unwrap(), vec![row]);
    assert!(store.pending_append_receipts().unwrap().is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

/// RAW can be synced while the catalog is unavailable, but an append is not
/// complete until the required shared publication and original receipt settle.
#[tokio::test(flavor = "current_thread")]
async fn async_writer_retains_transcript_during_shared_catalog_contention() {
    use crate::storage::transcript::TranscriptAppendBatch;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};
    use rustix::fs::{FlockOperation, flock};

    struct TestRoot(std::path::PathBuf);
    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let path = std::env::temp_dir().join(format!("mez-catalog-hold-{}", rand::random::<u64>()));
    std::fs::create_dir(&path).unwrap();
    let root = TestRoot(path);
    let store = AgentTranscriptStore::new(&root.0);
    store.initialize(1).unwrap();
    let row = TranscriptEntry {
        conversation_id: "shared-catalog-barrier".into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "original catalog-bound append".into(),
    };
    let batch = TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    let client = async {
        assert_eq!(
            handle
                .queue_service_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
                    path: path.clone(),
                    store: store.clone(),
                    batch: batch.clone(),
                })
                .await
                .unwrap(),
            1
        );
        let receipt = std::fs::read_dir(root.0.join(".append-receipts"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let admitted = std::fs::read(&receipt).unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.0.join(".catalog-migration.lock"))
            .unwrap();
        // Candidate lookup uses shared ownership; the required upsert does not.
        flock(&lock, FlockOperation::LockShared).unwrap();
        let config = AsyncRuntimeSideEffectServiceConfig {
            max_polls: 1,
            drain_limit: 8,
            idle_interval: Duration::from_millis(1),
        };
        let report = run_async_persistence_side_effect_service(&handle, config, |_, _| false)
            .await
            .unwrap();
        assert_eq!(
            (report.completed, report.failed, report.applied_events),
            (0, 1, 1)
        );
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(
            store.inspect(&row.conversation_id).unwrap(),
            vec![row.clone()]
        );
        assert!(
            store
                .catalog_saved_session(&row.conversation_id)
                .unwrap()
                .is_none()
        );
        assert_eq!(std::fs::read(&receipt).unwrap(), admitted);
        assert!(
            handle
                .owns_transcript_claim_for_tests(batch.clone(), path.clone())
                .await
                .unwrap()
        );
        drop(lock);

        let report = run_async_persistence_side_effect_service(&handle, config, |_, _| false)
            .await
            .unwrap();
        assert_eq!(
            (report.completed, report.failed, report.applied_events),
            (1, 0, 1)
        );
        assert_eq!(report.bytes_written, 0, "retry must not append RAW again");
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        assert!(!receipt.exists());
        assert!(
            !handle
                .owns_transcript_claim_for_tests(batch, path)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .catalog_saved_session(&row.conversation_id)
                .unwrap()
                .unwrap()
                .summary
                .entries,
            1
        );
        handle.shutdown().await.unwrap();
    };
    let ((), exit) = tokio::join!(client, actor.run());
    drop(exit);
}

/// Direct actor admission must journal the accepted append before replying,
/// even when the persistence worker has not drained it.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_transcript_admission_journals_before_reply() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-actor-preworker-receipt-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "preworker-test".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted before worker".to_string(),
    };
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    let client = async {
        assert_eq!(
            handle
                .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                    store: store.clone(),
                    path,
                    batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                        row.clone()
                    ])
                    .unwrap(),
                }])
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![row.clone()]]
        );
        assert!(
            !store
                .transcript_path(&row.conversation_id)
                .unwrap()
                .exists()
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// Cancelling a caller after actor enqueue must not cancel the actor-owned
/// receipt sync or strand its held persistence claim.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_cancelled_transcript_producer_does_not_strand_claim() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-actor-cancelled-receipt-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "cancelled-receipt".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted".to_string(),
    };
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    let client = async {
        let mut watcher = handle.side_effect_delivery_watcher();
        let producer_handle = handle.clone();
        let producer_store = store.clone();
        let producer_row = row.clone();
        let cancelled = tokio::spawn(async move {
            producer_handle
                .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                    path: producer_store
                        .transcript_path(&producer_row.conversation_id)
                        .unwrap(),
                    store: producer_store,
                    batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                        producer_row,
                    ])
                    .unwrap(),
                }])
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), watcher.changed())
            .await
            .unwrap()
            .unwrap();
        cancelled.abort();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if store.pending_append_receipts().unwrap() == vec![vec![row.clone()]] {
                    break;
                }
                watcher.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(handle.drain_persistence_claims(1).await.unwrap().len(), 1);
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// A terminal step that drains service-owned transcript work must not reply
/// before the exact append receipt is durable.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_terminal_step_journals_service_transcript_before_reply() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-terminal-step-receipt-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "terminal-step-receipt".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted through terminal step".to_string(),
    };
    let mut service = test_service_with_event_log();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    actor
        .service
        .queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
            path: store.transcript_path(&row.conversation_id).unwrap(),
            store: store.clone(),
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()])
                .unwrap(),
        });
    let client = async {
        handle
            .apply_attached_terminal_step_plan(
                primary,
                AttachedTerminalClientStepPlan {
                    actions: Vec::new(),
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![row.clone()]]
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// Event ingress must not acknowledge service-owned transcript rows until
/// their exact receipt is durable, even without a persistence worker drain.
/// A later non-transcript control frame cannot acknowledge an earlier frame
/// whose service-owned append receipt was rejected.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn async_actor_multiframe_control_rejects_earlier_failed_receipt() {
    use crate::control::encode_control_body;
    use crate::storage::snapshot::SnapshotRepository;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};
    use std::os::unix::fs::symlink;

    let root = std::env::temp_dir().join(format!(
        "mez-multiframe-receipt-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let outside = root.with_extension("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    symlink(&outside, root.join(".append-receipts")).unwrap();
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "multiframe-receipt".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "must not acknowledge".to_string(),
    };
    let mut service = test_service_with_event_log();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    actor
        .service
        .queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
            path: store.transcript_path(&row.conversation_id).unwrap(),
            store: store.clone(),
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                .unwrap(),
        });
    let client = async {
        let mut input = encode_control_body(
            r#"{"jsonrpc":"2.0","id":"first","method":"session/get","params":{}}"#,
        );
        input.extend_from_slice(&encode_control_body(
            r#"{"jsonrpc":"2.0","id":"last","method":"snapshot/list","params":{}}"#,
        ));
        assert!(
            handle
                .handle_control_input_for_connection_with_snapshots(
                    input,
                    4096,
                    ControlConnectionState::trusted_existing_client(primary),
                    SnapshotRepository::new(root.join("snapshots")),
                )
                .await
                .is_err()
        );
        assert!(handle.drain_persistence_claims(1).await.unwrap().is_empty());
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(outside);
}

/// Receipt completion must not await a full interactive lane while holding
/// the actor: urgent shutdown remains serviceable until continuation admission.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_receipt_continuation_does_not_block_urgent_shutdown() {
    use crate::control::encode_control_body;
    use crate::host::async_runtime::actor_types::{
        AsyncRuntimeRequest, AsyncRuntimeRequestEnvelope, TranscriptReceiptReply,
    };
    use crate::storage::snapshot::SnapshotRepository;

    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .config(AsyncRuntimeActorConfig {
            command_buffer: 4,
            ..AsyncRuntimeActorConfig::default()
        })
        .build()
        .unwrap();
    let sender = actor.sender.clone();
    let interactive_permit = sender
        .interactive_admission
        .clone()
        .acquire_owned()
        .await
        .unwrap();
    let mut receipt_completion = handle.side_effect_delivery_watcher();
    receipt_completion.borrow_and_update();
    let (reply, _response) = tokio::sync::oneshot::channel();
    let continuation = AsyncRuntimeRequest::HandleControlInputWithSnapshots {
        input: encode_control_body(
            r#"{"jsonrpc":"2.0","id":"next","method":"session/get","params":{}}"#,
        ),
        output_prefix: Vec::new(),
        consumed_prefix: 0,
        record_metrics: false,
        max_content_length: 4096,
        connection: ControlConnectionState::new(true, true),
        snapshots: SnapshotRepository::new(std::env::temp_dir().join("mez-full-lane-continuation")),
        reply,
    };
    sender
        .send(AsyncRuntimeRequestEnvelope::new(
            AsyncRuntimeRequest::CompleteTranscriptReceipts {
                results: Vec::new(),
                dispatch: None,
                elapsed_ms: None,
                reply: TranscriptReceiptReply::ControlContinuation(Box::new(continuation)),
            },
        ))
        .await
        .unwrap();
    let client = async {
        // Receipt completion publishes this revision before dispatching the
        // continuation. Keep the interactive permit held across shutdown.
        tokio::time::timeout(Duration::from_secs(5), receipt_completion.changed())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle.shutdown())
            .await
            .unwrap()
            .unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    drop(interactive_permit);
}

/// Event ingress must not acknowledge service-owned transcript rows until
/// their exact receipt is durable, even without a persistence worker drain.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_event_admission_journals_service_transcript_before_reply() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-actor-event-receipt-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "event-receipt".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted through event".to_string(),
    };
    let row_append =
        crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    actor
        .service
        .queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
            path: store.transcript_path(&row.conversation_id).unwrap(),
            store: store.clone(),
            batch: row_append.clone(),
        });
    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptFailed {
                conversation_id: row.conversation_id.clone(),
                first_sequence: row.sequence,
                batch: row_append.clone(),
                path: store.transcript_path(&row.conversation_id).unwrap(),
                error: "unclaimed".to_string(),
                evidence: None,
                retryable: true,
            },
        ));
        handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![row.clone()]]
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// Consecutive accepted batches cannot overtake one another while receipt
/// writes run off-actor; both replies require durable recovery evidence.
/// A rejected startup receipt retains the service-owned sequence and can be
/// resynced when the persistence worker explicitly recovers after repair.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn async_actor_recovers_service_receipt_after_admission_failure() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};
    use std::os::unix::fs::symlink;

    let root = std::env::temp_dir().join(format!(
        "mez-service-receipt-retry-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let outside = root.with_extension("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    symlink(&outside, root.join(".append-receipts")).unwrap();
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "service-receipt-retry".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "retained after failed admission".to_string(),
    };
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        path: store.transcript_path(&row.conversation_id).unwrap(),
        store: store.clone(),
        batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()])
            .unwrap(),
    });
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let mut watcher = handle.side_effect_delivery_watcher();
        watcher.borrow_and_update();
        tokio::time::timeout(Duration::from_secs(5), watcher.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(handle.drain_persistence_claims(1).await.unwrap().is_empty());
        std::fs::remove_file(root.join(".append-receipts")).unwrap();
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 1);
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![row.clone()]]
        );
        assert_eq!(handle.drain_persistence_claims(1).await.unwrap().len(), 1);
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    AgentTranscriptStore::new(root.clone())
        .recover_append_receipts()
        .unwrap();
    assert_eq!(store.inspect(&row.conversation_id).unwrap(), vec![row]);
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(outside);
}

/// Consecutive accepted batches cannot overtake one another while receipt
/// writes run off-actor; both replies require durable recovery evidence.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_journals_consecutive_transcript_admissions_in_order() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-actor-ordered-receipts-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let rows = (1..=2)
        .map(|sequence| TranscriptEntry {
            conversation_id: "ordered-receipts".to_string(),
            sequence,
            created_at_unix_seconds: sequence,
            role: TranscriptRole::User,
            turn_id: format!("turn-{sequence}"),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: format!("row {sequence}"),
        })
        .collect::<Vec<_>>();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    let client = async {
        let first =
            handle.queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                path: store.transcript_path("ordered-receipts").unwrap(),
                store: store.clone(),
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                    rows[0].clone(),
                ])
                .unwrap(),
            }]);
        let second =
            handle.queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                path: store.transcript_path("ordered-receipts").unwrap(),
                store: store.clone(),
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                    rows[1].clone(),
                ])
                .unwrap(),
            }]);
        let (first, second) = tokio::join!(first, second);
        assert_eq!(first.unwrap(), 1);
        assert_eq!(second.unwrap(), 1);
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![rows[0].clone()], vec![rows[1].clone()]]
        );
        assert!(!store.transcript_path("ordered-receipts").unwrap().exists());
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// Retry pacing must not delay adoption of a sibling already on the blocking pool.
#[tokio::test(flavor = "current_thread")]
async fn async_writer_adopts_issued_sibling_during_retry_backoff() {
    use crate::storage::transcript::TranscriptAppendBatch;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    struct TestRoot(std::path::PathBuf);
    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let path = std::env::temp_dir().join(format!("mez-append-backoff-{}", rand::random::<u64>()));
    std::fs::create_dir(&path).unwrap();
    let root = TestRoot(path);
    let store = AgentTranscriptStore::new(&root.0);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    let client = async {
        let mut admitted = Vec::new();
        for cid in ["retrying", "in-flight-sibling"] {
            let row = TranscriptEntry {
                conversation_id: cid.into(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: TranscriptRole::User,
                turn_id: "turn-1".into(),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: "original backoff fixture".into(),
            };
            let batch = TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
            let path = store.transcript_path(cid).unwrap();
            assert_eq!(
                handle
                    .queue_service_transcript_for_tests(
                        RuntimeSideEffect::PersistTranscriptEntries {
                            store: store.clone(),
                            path: path.clone(),
                            batch: batch.clone(),
                        },
                    )
                    .await
                    .unwrap(),
                1
            );
            admitted.push((row, path, batch));
        }
        let [(a, a_path, a_batch), (b, b_path, b_batch)] = &admitted[..] else {
            unreachable!("exactly two original appends")
        };
        // This store has one inventory gate slot. Hold B's actual lease until
        // A consumes the first gate and we can install B's gate safely. Allow
        // transient contention during setup, before either writer is offered.
        let b_lease = std::fs::File::open(
            root.0
                .join(".conversation-locks")
                .join(format!("{}.lock", b.conversation_id)),
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rustix::fs::flock(
                    &b_lease,
                    rustix::fs::FlockOperation::NonBlockingLockExclusive,
                ) {
                    Ok(()) => break,
                    Err(rustix::io::Errno::WOULDBLOCK | rustix::io::Errno::INTR) => {
                        tokio::task::yield_now().await;
                    }
                    Err(error) => panic!("could not acquire sibling fixture lease: {error}"),
                }
            }
        })
        .await
        .expect("sibling fixture lease must become available before writer startup");
        let gate = |cid: &str| {
            let (observed, entered) = std::sync::mpsc::channel();
            let (release, held) = std::sync::mpsc::channel();
            store.gate_conversation_receipt_enumeration_for_tests(cid, observed, held);
            let entered = tokio::task::spawn_blocking(move || {
                entered.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            (entered, release)
        };
        let (a_entered, release_a) = gate(&a.conversation_id);
        // Both physical offers fit; the original A retry is left for a replacement.
        let config = AsyncRuntimeSideEffectServiceConfig {
            max_polls: 2,
            drain_limit: 2,
            idle_interval: Duration::from_secs(30),
        };
        let drive = async {
            a_entered.await.unwrap();
            let (b_entered, release_b) = gate(&b.conversation_id);
            drop(b_lease);
            b_entered.await.unwrap();
            store.fail_transcript_append_attempts(2);
            let mut events = handle.event_delivery_watcher();
            events.borrow_and_update();
            release_a.send(()).unwrap();
            events.changed().await.unwrap();
            // A is the only possible writer event so far. Its two physical
            // calls failed; B has not passed receipt inventory yet.
            assert!(!a_path.exists());
            assert!(!b_path.exists());
            release_b.send(()).unwrap();
            loop {
                events.borrow_and_update();
                if !handle
                    .owns_transcript_claim_for_tests(b_batch.clone(), b_path.clone())
                    .await
                    .unwrap()
                {
                    break;
                }
                events.changed().await.unwrap();
            }
            assert_eq!(store.inspect(&b.conversation_id).unwrap(), vec![b.clone()]);
            assert_eq!(
                store.pending_append_receipts().unwrap(),
                vec![vec![a.clone()]]
            );
            assert!(
                handle
                    .owns_transcript_claim_for_tests(a_batch.clone(), a_path.clone())
                    .await
                    .unwrap()
            );
            // Only now let the writer's finite-budget exit pacing finish.
            tokio::time::pause();
            tokio::time::advance(config.idle_interval).await;
            tokio::time::resume();
        };
        let writer = run_async_persistence_side_effect_service(&handle, config, |_, _| false);
        let (report, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(writer, drive)
        })
        .await
        .expect("sibling must settle before retry backoff expires");
        let report = report.unwrap();
        assert_eq!(
            (report.completed, report.failed, report.applied_events),
            (1, 1, 2)
        );

        let recovery = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                idle_interval: Duration::from_millis(1),
                ..config
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!((recovery.completed, recovery.failed), (1, 0));
        assert_eq!(store.inspect(&a.conversation_id).unwrap(), vec![a.clone()]);
        assert!(store.pending_append_receipts().unwrap().is_empty());
        assert!(
            !handle
                .owns_transcript_claim_for_tests(a_batch.clone(), a_path.clone())
                .await
                .unwrap()
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
}

/// A held receipt for one conversation must not prevent a second conversation
/// in the same store from durably appending through the real writer.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_independent_transcript_appends_during_held_receipt_admission() {
    independent_transcript_append_while_held(false, false, false).await;
}

/// Startup must not make another retained retry wait for the first retry's
/// physical receipt inventory.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn async_actor_independent_transcript_appends_during_held_startup_retry() {
    independent_transcript_append_while_held(false, false, true).await;
}

/// Once every receipt is durable, a blocked writer for A must not stall B.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_independent_transcript_appends_during_held_write() {
    independent_transcript_append_while_held(true, false, false).await;
}

/// Dropping the writer's future must not drop ownership of its blocking write.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_cancelled_transcript_writer_retains_physical_claim() {
    independent_transcript_append_while_held(true, true, false).await;
}

async fn independent_transcript_append_while_held(
    hold_write: bool,
    cancel_writer: bool,
    retry_on_start: bool,
) {
    use crate::storage::transcript::TranscriptAppendBatch;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    struct TestRoot(std::path::PathBuf);
    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let path = std::env::temp_dir().join(format!("mez-held-receipt-{}", rand::random::<u64>()));
    std::fs::create_dir(&path).unwrap();
    let root = TestRoot(path);
    let store = AgentTranscriptStore::new(&root.0);
    std::fs::create_dir(root.0.join(".append-receipts")).unwrap();
    let row = |conversation_id: &str, sequence| TranscriptEntry {
        conversation_id: conversation_id.into(),
        sequence,
        created_at_unix_seconds: sequence,
        role: TranscriptRole::User,
        turn_id: format!("turn-{sequence}"),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: format!("{conversation_id} row {sequence}"),
    };
    let a = row("receipt-held", 1);
    let follower = row("receipt-held", 2);
    let b = row("receipt-independent", 1);
    let c = row("receipt-after-audit", 1);
    let a_batch = TranscriptAppendBatch::owned_rows(vec![a.clone()]).unwrap();
    let b_batch = TranscriptAppendBatch::owned_rows(vec![b.clone()]).unwrap();
    let effect = |row: &TranscriptEntry| RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: store.transcript_path(&row.conversation_id).unwrap(),
        batch: if row == &a {
            a_batch.clone()
        } else if row == &b {
            b_batch.clone()
        } else {
            TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap()
        },
    };
    let (observed, entered) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let mut barrier = Some((observed, held));
    let mut service = test_service_with_event_log();
    if !hold_write && !retry_on_start {
        let (observed, held) = barrier.take().unwrap();
        store.gate_conversation_receipt_enumeration_for_tests(&a.conversation_id, observed, held);
        service.queue_transcript_for_tests(effect(&a));
    }
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        if retry_on_start {
            // An invalid receipt namespace produces a real pre-publication
            // refusal and keeps the service-owned claim for writer startup.
            let receipts = root.0.join(".append-receipts");
            std::fs::remove_dir(&receipts).unwrap();
            std::fs::write(&receipts, b"not a receipt directory").unwrap();
            for row in [&a, &b] {
                assert!(
                    handle
                        .queue_service_transcript_for_tests(effect(row))
                        .await
                        .is_err()
                );
            }
            let RuntimeSideEffect::PersistTranscriptEntries { batch, path, .. } = effect(&a) else {
                unreachable!();
            };
            assert!(
                handle
                    .owns_transcript_claim_for_tests(batch, path.clone())
                    .await
                    .unwrap()
            );
            assert!(!path.exists());
            std::fs::remove_file(&receipts).unwrap();
            std::fs::create_dir(&receipts).unwrap();
            let (observed, held) = barrier.take().unwrap();
            store.gate_conversation_receipt_enumeration_for_tests(
                &a.conversation_id,
                observed,
                held,
            );
        }
        if hold_write {
            for row in [&a, &follower, &b] {
                assert_eq!(
                    handle
                        .queue_service_transcript_for_tests(effect(row))
                        .await
                        .unwrap(),
                    1
                );
            }
            assert_eq!(store.pending_append_receipts().unwrap().len(), 3);
            let (observed, held) = barrier.take().unwrap();
            store.gate_conversation_receipt_enumeration_for_tests(
                &a.conversation_id,
                observed,
                held,
            );
            if cancel_writer {
                let config = AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 10_000,
                    // This control isolates the dropped writer's original
                    // reservation; the other cases cover concurrent siblings.
                    drain_limit: 1,
                    idle_interval: Duration::from_millis(1),
                };
                let mut writer = Box::pin(run_async_persistence_side_effect_service(
                    &handle,
                    config,
                    |_, _| false,
                ));
                tokio::select! {
                    observed = tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5))) => {
                        observed.unwrap().unwrap();
                    }
                    report = &mut writer => panic!("writer retired before reaching the storage gate: {report:?}"),
                }
                drop(writer);
                let refused = handle.start_transcript_writer().await;
                let held_path = store.transcript_path(&a.conversation_id).unwrap();
                let appeared_while_held = held_path.exists();
                release.send(()).unwrap();
                assert_eq!(
                    refused.unwrap_err().kind(),
                    crate::error::MezErrorKind::Conflict
                );
                assert!(!appeared_while_held);
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        match handle.start_transcript_writer().await {
                            Ok(()) => break,
                            Err(error) if error.kind() == crate::error::MezErrorKind::Conflict => {
                                tokio::time::sleep(Duration::from_millis(1)).await;
                            }
                            Err(error) => panic!("unexpected writer recovery error: {error}"),
                        }
                    }
                })
                .await
                .expect("original blocking append did not release its reservation");
                assert_eq!(store.inspect(&a.conversation_id).unwrap(), vec![a.clone()]);
                assert!(
                    handle
                        .owns_transcript_claim_for_tests(a_batch.clone(), held_path.clone())
                        .await
                        .unwrap()
                );
                let committed = std::fs::read(&held_path).unwrap();
                let report = run_async_persistence_side_effect_service(&handle, config, |_, _| {
                    store.pending_append_receipts().unwrap().is_empty()
                })
                .await
                .unwrap();
                assert_eq!(report.completed, 3);
                assert_eq!(report.failed, 0);
                assert_eq!(report.applied_events, 3);
                assert!(
                    !handle
                        .owns_transcript_claim_for_tests(a_batch.clone(), held_path.clone())
                        .await
                        .unwrap()
                );
                assert!(std::fs::read(&held_path).unwrap().starts_with(&committed));
                assert_eq!(
                    store.inspect(&a.conversation_id).unwrap(),
                    vec![a.clone(), follower.clone()]
                );
                assert_eq!(store.inspect(&b.conversation_id).unwrap(), vec![b.clone()]);
                handle.shutdown().await.unwrap();
                return;
            }
        }
        let entered =
            tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5)));
        let writer_gate = if hold_write || retry_on_start {
            Some(entered)
        } else {
            // The next gate belongs to A, not either newly queued producer.
            entered.await.unwrap().unwrap();
            None
        };
        let stop = std::cell::Cell::new(false);
        let audit_path = root.0.join("held-append-barrier.jsonl");
        let writer = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 10_000,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| stop.get(),
        );
        let drive = async {
            if let Some(gate) = writer_gate {
                gate.await.unwrap().unwrap();
            }
            let submit = async {
                if retry_on_start {
                    assert_eq!(
                        handle
                            .queue_service_transcript_for_tests(effect(&follower))
                            .await
                            .unwrap(),
                        1
                    );
                } else if !hold_write {
                    let (dependent, independent) = tokio::join!(
                        handle.queue_service_transcript_for_tests(effect(&follower)),
                        handle.queue_service_transcript_for_tests(effect(&b)),
                    );
                    assert_eq!(dependent.unwrap(), 1);
                    assert_eq!(independent.unwrap(), 1);
                }
            };
            let observe = async {
                let b_path = store.transcript_path(&b.conversation_id).unwrap();
                let mut events = handle.event_delivery_watcher();
                let progress = tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        events.borrow_and_update();
                        // A revision only wakes us. The fresh store and exact
                        // immutable batch/path identify which claim retired.
                        if b_path.exists()
                            && !handle
                                .owns_transcript_claim_for_tests(b_batch.clone(), b_path.clone())
                                .await
                                .unwrap()
                        {
                            break (
                                store.inspect(&b.conversation_id).unwrap(),
                                store
                                    .has_unsettled_append_receipts(&b.conversation_id)
                                    .unwrap(),
                            );
                        }
                        events.changed().await.unwrap();
                    }
                })
                .await;
                // Queue the shared barrier after B has had a chance to
                // complete. Control must still answer while A is held.
                assert_eq!(
                    handle
                        .queue_runtime_side_effects(vec![RuntimeSideEffect::Persist {
                            target: PersistenceTarget::AuditLog,
                            path: audit_path.clone(),
                            bytes: b"ordered audit\n".to_vec(),
                            mode: PersistenceWriteMode::Append,
                        }])
                        .await
                        .unwrap(),
                    1
                );
                let c_path = store.transcript_path(&c.conversation_id).unwrap();
                assert_eq!(
                    handle
                        .queue_service_transcript_for_tests(effect(&c))
                        .await
                        .unwrap(),
                    1
                );
                assert!(
                    store
                        .has_unsettled_append_receipts(&c.conversation_id)
                        .unwrap()
                );
                let a_appeared = store.transcript_path(&a.conversation_id).unwrap().exists();
                let b_appeared = b_path.exists();
                let audit_appeared = audit_path.exists();
                let c_appeared = c_path.exists();
                release.send(()).unwrap();
                (progress, a_appeared, b_appeared, audit_appeared, c_appeared)
            };
            let ((), result) = tokio::join!(submit, observe);
            stop.set(true);
            result
        };
        let (report, (progress, a_appeared, b_appeared, audit_appeared, c_appeared)) =
            tokio::join!(writer, drive);
        handle.shutdown().await.unwrap();
        let report = report.unwrap();
        assert_eq!(report.completed, 5);
        assert_eq!(report.failed, 0);
        assert_eq!(
            store.inspect(&a.conversation_id).unwrap(),
            vec![a.clone(), follower.clone()]
        );
        assert_eq!(store.inspect(&b.conversation_id).unwrap(), vec![b.clone()]);
        assert_eq!(store.inspect(&c.conversation_id).unwrap(), vec![c.clone()]);
        assert!(store.pending_append_receipts().unwrap().is_empty());
        assert!(!a_appeared, "held conversation reached disk before release");
        assert!(!audit_appeared, "audit overtook the held append");
        assert!(!c_appeared, "later append overtook audit");
        assert_eq!(std::fs::read(&audit_path).unwrap(), b"ordered audit\n");
        let (rows, unsettled) = progress.unwrap_or_else(|error| {
            panic!(
                "independent append was not adopted before release (hold_write={hold_write}, B RAW appeared={b_appeared}): {error}"
            )
        });
        assert_eq!(rows, vec![b.clone()]);
        assert!(!unsettled, "independent store receipt was not retired");
    };
    let ((), _) = tokio::join!(client, actor.run());
}

/// A replacement worker must recover the exact claimed batch ahead of later
/// queued writes, then retire it only after its matching completion.
/// A rejected receipt directory must fail the producer reply and leave no
/// transcript effect for the persistence worker to execute.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn async_actor_rejects_unjournaled_transcript_admission() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};
    use std::os::unix::fs::symlink;

    let root = std::env::temp_dir().join(format!(
        "mez-actor-rejected-receipt-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let outside = root.with_extension("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    symlink(&outside, root.join(".append-receipts")).unwrap();
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "rejected-receipt".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "do not append".to_string(),
    };
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    let client = async {
        assert!(
            handle
                .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                    path: store.transcript_path(&row.conversation_id).unwrap(),
                    store: store.clone(),
                    batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                        row.clone()
                    ])
                    .unwrap(),
                }])
                .await
                .is_err()
        );
        assert!(handle.drain_persistence_claims(1).await.unwrap().is_empty());
        assert!(
            !store
                .transcript_path(&row.conversation_id)
                .unwrap()
                .exists()
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(outside);
}

/// A mismatched destination cannot create a receipt or reach the writer.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_rejects_mismatched_ordinary_transcript_destination() {
    use crate::storage::transcript::TranscriptAppendBatch;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!("mez-append-target-{}", rand::random::<u64>()));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "original".into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "must stay at the original destination".into(),
    };
    let batch = TranscriptAppendBatch::owned_rows(vec![row]).unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    let client = async {
        let result = handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                path: store.transcript_path("other").unwrap(),
                store: store.clone(),
                batch,
            }])
            .await;
        let claims = handle.drain_persistence_attempts(1).await.unwrap();
        handle.shutdown().await.unwrap();
        (result, claims)
    };
    let ((result, claims), _) = tokio::join!(client, actor.run());
    let receipts = store.pending_append_receipts().unwrap();
    let original_exists = store.transcript_path("original").unwrap().exists();
    let other_exists = store.transcript_path("other").unwrap().exists();
    if root.exists() {
        std::fs::remove_dir_all(root).unwrap();
    }
    assert_eq!(
        result.unwrap_err().kind(),
        crate::error::MezErrorKind::InvalidArgs
    );
    assert!(claims.is_empty());
    assert!(receipts.is_empty());
    assert!(!original_exists && !other_exists);
}

/// A later receipt with a sequence gap rejects submission without losing
/// the earlier durable receipt or preventing its exact worker claim.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_mixed_receipt_failure_preserves_accepted_prefix() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-actor-mixed-receipts-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let rows = (1..=2)
        .map(|sequence| TranscriptEntry {
            conversation_id: "mixed-receipts".to_string(),
            sequence,
            created_at_unix_seconds: sequence,
            role: TranscriptRole::User,
            turn_id: format!("turn-{sequence}"),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: format!("row {sequence}"),
        })
        .collect::<Vec<_>>();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    let client = async {
        assert!(
            handle
                .queue_runtime_side_effects(vec![
                    RuntimeSideEffect::PersistTranscriptEntries {
                        path: store.transcript_path("mixed-receipts").unwrap(),
                        store: store.clone(),
                        batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                            rows[0].clone()
                        ])
                        .unwrap(),
                    },
                    RuntimeSideEffect::PersistTranscriptEntries {
                        path: store.transcript_path("mixed-receipts").unwrap(),
                        store: store.clone(),
                        batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                            TranscriptEntry {
                                sequence: 3,
                                ..rows[1].clone()
                            }
                        ])
                        .unwrap(),
                    },
                ])
                .await
                .is_err()
        );
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![rows[0].clone()]]
        );
        let claims = handle.drain_persistence_claims(2).await.unwrap();
        assert_eq!(claims.len(), 1);
        assert!(
            matches!(&claims[0].0, RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. } if entries.entries() == std::slice::from_ref(&rows[0]))
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    AgentTranscriptStore::new(root.clone())
        .recover_append_receipts()
        .unwrap();
    assert_eq!(
        store.inspect("mixed-receipts").unwrap(),
        vec![rows[0].clone()]
    );
    let _ = std::fs::remove_dir_all(root);
}

/// A replacement worker must recover the exact claimed batch ahead of later
/// queued writes, then retire it only after its matching completion.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_recovers_unacknowledged_transcript_before_later_work() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-async-transcript-restart-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let path = store.transcript_path("restart-test").unwrap();
    let row = TranscriptEntry {
        conversation_id: "restart-test".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted".to_string(),
    };
    let row_append =
        crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: path.clone(),
        batch: row_append.clone(),
    });
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        wait_for_startup_transcript_receipts(&handle, &store, 1).await;
        let mut unclaimed_failure = RuntimeEventBatch::new();
        unclaimed_failure.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptFailed {
                conversation_id: row.conversation_id.clone(),
                first_sequence: row.sequence,
                batch: row_append.clone(),
                path: path.clone(),
                error: "unclaimed failure".to_string(),
                evidence: None,
                retryable: true,
            },
        ));
        assert_eq!(
            handle
                .submit_runtime_events(unclaimed_failure)
                .await
                .unwrap()
                .applied,
            0
        );
        let mut unclaimed_permanent_failure = RuntimeEventBatch::new();
        unclaimed_permanent_failure.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptFailed {
                conversation_id: row.conversation_id.clone(),
                first_sequence: row.sequence,
                batch: row_append.clone(),
                path: path.clone(),
                error: "unclaimed permanent failure".to_string(),
                evidence: None,
                retryable: false,
            },
        ));
        assert_eq!(
            handle
                .submit_runtime_events(unclaimed_permanent_failure)
                .await
                .unwrap()
                .applied,
            0
        );
        let mut queued_only = RuntimeEventBatch::new();
        queued_only.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptCompleted {
                conversation_id: row.conversation_id.clone(),
                first_sequence: row.sequence,
                batch: row_append.clone(),
                path: path.clone(),
                bytes: 1,
            },
        ));
        assert_eq!(
            handle
                .submit_runtime_events(queued_only)
                .await
                .unwrap()
                .applied,
            0
        );
        let claimed = handle.drain_persistence_side_effects(1).await.unwrap();
        assert_eq!(claimed.len(), 1);
        let mut wrong_path = RuntimeEventBatch::new();
        wrong_path.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptCompleted {
                conversation_id: row.conversation_id.clone(),
                first_sequence: row.sequence,
                batch: row_append.clone(),
                path: path.with_extension("wrong"),
                bytes: 1,
            },
        ));
        assert_eq!(
            handle
                .submit_runtime_events(wrong_path)
                .await
                .unwrap()
                .applied,
            0
        );
        let mut wrong_path_failure = RuntimeEventBatch::new();
        wrong_path_failure.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptFailed {
                conversation_id: row.conversation_id.clone(),
                first_sequence: row.sequence,
                batch: row_append.clone(),
                path: path.with_extension("wrong"),
                error: "foreign destination".to_string(),
                evidence: None,
                retryable: false,
            },
        ));
        assert_eq!(
            handle
                .submit_runtime_events(wrong_path_failure)
                .await
                .unwrap()
                .applied,
            0
        );
        store.append_many(std::slice::from_ref(&row)).unwrap();
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: path.clone(),
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                    TranscriptEntry {
                        sequence: 2,
                        ..row.clone()
                    },
                ])
                .unwrap(),
            }])
            .await
            .unwrap();
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 1);
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 0);
        let replay = handle.drain_persistence_side_effects(2).await.unwrap();
        assert_eq!(replay.len(), 2);
        assert!(
            matches!(&replay[0], RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. } if entries.entries() == std::slice::from_ref(&row))
        );
        assert!(
            matches!(&replay[1], RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. } if entries.first_sequence() == 2)
        );
        store.append_many(std::slice::from_ref(&row)).unwrap();
        let mut malformed = RuntimeEventBatch::new();
        malformed.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptCompleted {
                conversation_id: row.conversation_id.clone(),
                first_sequence: 2,
                batch: row_append.clone(),
                path: path.clone(),
                bytes: 0,
            },
        ));
        handle.submit_runtime_events(malformed).await.unwrap();
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 2);
        let mut events = RuntimeEventBatch::new();
        events.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptCompleted {
                conversation_id: row.conversation_id.clone(),
                first_sequence: 1,
                batch: row_append.clone(),
                path,
                bytes: 0,
            },
        ));
        handle.submit_runtime_events(events).await.unwrap();
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 0);
        let remaining = handle.drain_persistence_side_effects(2).await.unwrap();
        assert!(
            matches!(remaining.as_slice(), [RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. }] if entries.first_sequence() == 2)
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// A recovered claim retains its own queue position ahead of a later identical
/// append; settling the old claim cannot discard the new batch.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_recovered_claim_preserves_later_identical_append() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-recovered-identical-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "recovered-identical".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted".to_string(),
    };
    let row_append =
        crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: path.clone(),
        batch: row_append.clone(),
    });
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        wait_for_startup_transcript_receipts(&handle, &store, 1).await;
        assert_eq!(
            handle
                .drain_persistence_side_effects(1)
                .await
                .unwrap()
                .len(),
            1
        );
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: path.clone(),
                batch: row_append.clone(),
            }])
            .await
            .unwrap();
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 1);
        let replay = handle.drain_persistence_side_effects(1).await.unwrap();
        assert!(
            matches!(replay.as_slice(), [RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. }] if entries.entries() == std::slice::from_ref(&row))
        );
        store.append_many(std::slice::from_ref(&row)).unwrap();
        let mut events = RuntimeEventBatch::new();
        events.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptCompleted {
                conversation_id: row.conversation_id.clone(),
                first_sequence: row.sequence,
                batch: row_append.clone(),
                path,
                bytes: 0,
            },
        ));
        assert_eq!(
            handle.submit_runtime_events(events).await.unwrap().applied,
            1
        );
        let remaining = handle.drain_persistence_side_effects(1).await.unwrap();
        assert!(
            matches!(remaining.as_slice(), [RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. }] if entries.entries() == std::slice::from_ref(&row))
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// Settling a claimed batch must leave a later identical unclaimed batch in
/// the ordered persistence route.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_completion_preserves_queued_identical_transcript() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-transcript-queued-identical-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "queued-identical".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted".to_string(),
    };
    let row_append =
        crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: path.clone(),
        batch: row_append.clone(),
    });
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        wait_for_startup_transcript_receipts(&handle, &store, 1).await;
        assert_eq!(
            handle
                .drain_persistence_side_effects(1)
                .await
                .unwrap()
                .len(),
            1
        );
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: path.clone(),
                batch: row_append.clone(),
            }])
            .await
            .unwrap();
        store.append_many(std::slice::from_ref(&row)).unwrap();
        let mut events = RuntimeEventBatch::new();
        events.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptCompleted {
                conversation_id: row.conversation_id.clone(),
                first_sequence: row.sequence,
                batch: row_append.clone(),
                path,
                bytes: 0,
            },
        ));
        assert_eq!(
            handle.submit_runtime_events(events).await.unwrap().applied,
            1
        );
        let remaining = handle.drain_persistence_side_effects(1).await.unwrap();
        assert!(
            matches!(remaining.as_slice(), [RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. }] if entries.entries() == std::slice::from_ref(&row))
        );
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 1);
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// Two physical claims of one original proposal need independent replays; a
/// second recovery request must not add another copy of either claim.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_recovers_two_fresh_identical_transcript_claims() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-two-identical-claims-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "two-identical-claims".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted".to_string(),
    };
    let row_append =
        crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let effect = RuntimeSideEffect::PersistTranscriptEntries {
        path: store.transcript_path(&row.conversation_id).unwrap(),
        store: store.clone(),
        batch: row_append.clone(),
    };
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(effect.clone());
    service.queue_transcript_for_tests(effect.clone());
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        wait_for_startup_transcript_receipts(&handle, &store, 2).await;
        let claimed = handle.drain_persistence_claims(2).await.unwrap();
        assert_eq!(claimed.len(), 2);
        let first_id = claimed[0].1.unwrap();
        let second_id = claimed[1].1.unwrap();
        assert_ne!(first_id, second_id);
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 2);
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 0);
        store.append_many(std::slice::from_ref(&row)).unwrap();
        let mut events = RuntimeEventBatch::new();
        events.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptClaim {
                claim_id: first_id,
                attempt: None,
                outcome: Box::new(crate::runtime::PersistenceEvent::TranscriptCompleted {
                    conversation_id: row.conversation_id.clone(),
                    first_sequence: row.sequence,
                    batch: row_append.clone(),
                    path: store.transcript_path(&row.conversation_id).unwrap(),
                    bytes: 0,
                }),
            },
        ));
        for invalid_id in [0, first_id.wrapping_add(second_id).wrapping_add(1)] {
            let mut invalid = events.clone();
            if let RuntimeEvent::Persistence(crate::runtime::PersistenceEvent::TranscriptClaim {
                claim_id,
                ..
            }) = &mut invalid.events[0]
            {
                *claim_id = invalid_id;
            }
            assert_eq!(
                handle.submit_runtime_events(invalid).await.unwrap().applied,
                0
            );
        }
        let stale_completion = events.clone();
        assert_eq!(
            handle.submit_runtime_events(events).await.unwrap().applied,
            1
        );
        assert_eq!(
            handle
                .submit_runtime_events(stale_completion)
                .await
                .unwrap()
                .applied,
            0,
            "a duplicate outcome must not settle the other identical claim"
        );
        let replay = handle.drain_persistence_claims(2).await.unwrap();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1, Some(second_id));
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 1);
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// A live worker failure must requeue its exact claimed write before later
/// reserved sequences rather than waiting for a worker restart.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_requeues_failed_transcript_before_later_work() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-async-transcript-failed-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let path = store.transcript_path("failure-test").unwrap();
    let first = TranscriptEntry {
        conversation_id: "failure-test".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted".to_string(),
    };
    let first_append =
        crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![first.clone()]).unwrap();
    let second = TranscriptEntry {
        sequence: 2,
        ..first.clone()
    };
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    let client = async {
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: path.clone(),
                batch: first_append.clone(),
            }])
            .await
            .unwrap();
        assert_eq!(
            handle
                .drain_persistence_side_effects(1)
                .await
                .unwrap()
                .len(),
            1
        );
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: path.clone(),
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                    second.clone(),
                ])
                .unwrap(),
            }])
            .await
            .unwrap();
        let mut events = RuntimeEventBatch::new();
        events.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptFailed {
                conversation_id: first.conversation_id.clone(),
                first_sequence: 1,
                batch: first_append.clone(),
                path: path.clone(),
                error: "transient".to_string(),
                evidence: None,
                retryable: true,
            },
        ));
        handle.submit_runtime_events(events).await.unwrap();
        let replay = handle.drain_persistence_side_effects(2).await.unwrap();
        assert!(matches!(replay.as_slice(),
            [RuntimeSideEffect::PersistTranscriptEntries { batch: old, .. }, RuntimeSideEffect::PersistTranscriptEntries { batch: new, .. }]
            if old.entries() == std::slice::from_ref(&first) && new.entries() == std::slice::from_ref(&second)));
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// A permanent conflict remains visible as an uncertain claim but cannot
/// immediately replay the same incompatible append through the live worker.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_does_not_requeue_permanent_transcript_failure() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-transcript-permanent-failure-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "permanent-failure".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted".to_string(),
    };
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    let client = async {
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                store,
                path: path.clone(),
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                    row.clone(),
                ])
                .unwrap(),
            }])
            .await
            .unwrap();
        assert_eq!(
            handle
                .drain_persistence_side_effects(1)
                .await
                .unwrap()
                .len(),
            1
        );
        let mut events = RuntimeEventBatch::new();
        events.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptFailed {
                conversation_id: row.conversation_id.clone(),
                first_sequence: 1,
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                    .unwrap(),
                path,
                error: "conflicting durable row".to_string(),
                evidence: None,
                retryable: false,
            },
        ));
        handle.submit_runtime_events(events).await.unwrap();
        assert!(
            handle
                .drain_persistence_side_effects(1)
                .await
                .unwrap()
                .is_empty()
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// Permanently rejecting one of two identical claimed appends must not suppress
/// the other claim's replacement-worker replay.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_permanent_failure_preserves_other_identical_claim() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-identical-permanent-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "identical-permanent".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted".to_string(),
    };
    let row_append =
        crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let effect = RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: path.clone(),
        batch: row_append.clone(),
    };
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(effect.clone());
    service.queue_transcript_for_tests(effect);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        wait_for_startup_transcript_receipts(&handle, &store, 2).await;
        let claims = handle.drain_persistence_attempts(2).await.unwrap();
        assert_eq!(claims.len(), 2);
        let first = claims[0].1.as_ref().unwrap();
        let second = claims[1].1.as_ref().unwrap();
        let (first_id, second_id) = (first.claim_id, second.claim_id);
        let first_occurrence = first.occurrence.clone();
        let second_occurrence = second.occurrence.clone();
        let first_reservation = first.physical.clone();
        assert_ne!(first_id, second_id);
        assert_eq!(
            handle
                .recover_claimed_transcripts()
                .await
                .unwrap_err()
                .kind(),
            crate::error::MezErrorKind::Conflict
        );
        drop(claims);
        let mut retry = RuntimeEventBatch::new();
        retry.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptClaim {
                claim_id: second_id,
                attempt: Some(second_occurrence.clone()),
                outcome: Box::new(crate::runtime::PersistenceEvent::TranscriptFailed {
                    conversation_id: row.conversation_id.clone(),
                    first_sequence: row.sequence,
                    batch: row_append.clone(),
                    path: path.clone(),
                    error: "retryable write failure".to_string(),
                    evidence: None,
                    retryable: true,
                }),
            },
        ));
        let mut malformed = retry.clone();
        let RuntimeEvent::Persistence(crate::runtime::PersistenceEvent::TranscriptClaim {
            outcome,
            ..
        }) = &mut malformed.events[0]
        else {
            unreachable!("expected the original tagged failure");
        };
        let crate::runtime::PersistenceEvent::TranscriptFailed { first_sequence, .. } =
            outcome.as_mut()
        else {
            unreachable!("expected a failed transcript append");
        };
        *first_sequence += 1;
        assert_eq!(
            handle
                .submit_runtime_events(malformed)
                .await
                .unwrap()
                .applied,
            0
        );
        // A copied token and equal receipt data still cannot replace the
        // immutable proposal. Rejection must not consume the real attempt.
        let mut reconstructed = retry.clone();
        let RuntimeEvent::Persistence(crate::runtime::PersistenceEvent::TranscriptClaim {
            outcome,
            ..
        }) = &mut reconstructed.events[0]
        else {
            unreachable!("expected the original tagged failure");
        };
        let crate::runtime::PersistenceEvent::TranscriptFailed { batch, .. } = outcome.as_mut()
        else {
            unreachable!("expected a failed transcript append");
        };
        let substitute =
            crate::storage::transcript::TranscriptAppendBatch::rows(batch.entries().to_vec())
                .unwrap()
                .with_row_accounting(batch.row_accounting().unwrap().clone())
                .unwrap();
        assert_eq!(*batch, substitute);
        *batch = substitute;
        assert_eq!(
            handle
                .submit_runtime_events(reconstructed)
                .await
                .unwrap()
                .applied,
            0
        );
        assert_eq!(
            handle
                .submit_runtime_events(retry.clone())
                .await
                .unwrap()
                .applied,
            1
        );
        assert!(
            handle
                .drain_persistence_side_effects(2)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(handle.drain_persistence_claims(2).await.unwrap().is_empty());
        let retried = handle.drain_persistence_attempts(2).await.unwrap();
        assert_eq!(retried.len(), 1, "live retry reissued a sibling claim");
        let replacement = retried[0].1.as_ref().unwrap();
        assert_eq!(replacement.claim_id, second_id);
        assert!(!std::sync::Arc::ptr_eq(
            &second_occurrence,
            &replacement.occurrence
        ));
        assert_eq!(
            handle.submit_runtime_events(retry).await.unwrap().applied,
            0
        );
        assert!(
            handle
                .drain_persistence_attempts(2)
                .await
                .unwrap()
                .is_empty()
        );
        let mut events = RuntimeEventBatch::new();
        events.push(RuntimeEvent::Persistence(
            crate::runtime::PersistenceEvent::TranscriptClaim {
                claim_id: first_id,
                attempt: Some(first_occurrence),
                outcome: Box::new(crate::runtime::PersistenceEvent::TranscriptFailed {
                    conversation_id: row.conversation_id.clone(),
                    first_sequence: row.sequence,
                    batch: row_append.clone(),
                    path,
                    error: "permanent conflict".to_string(),
                    evidence: None,
                    retryable: false,
                }),
            },
        ));
        let duplicate_failure = events.clone();
        let mut foreign_failure = events.clone();
        if let RuntimeEvent::Persistence(crate::runtime::PersistenceEvent::TranscriptClaim {
            claim_id,
            ..
        }) = &mut foreign_failure.events[0]
        {
            *claim_id = second_id.wrapping_add(1);
        }
        assert_eq!(
            handle
                .submit_runtime_events(foreign_failure)
                .await
                .unwrap()
                .applied,
            0
        );
        drop(first_reservation);
        handle.submit_runtime_events(events).await.unwrap();
        assert_eq!(
            handle
                .submit_runtime_events(duplicate_failure)
                .await
                .unwrap()
                .applied,
            0
        );
        assert_eq!(
            handle
                .recover_claimed_transcripts()
                .await
                .unwrap_err()
                .kind(),
            crate::error::MezErrorKind::Conflict
        );
        drop(retried);
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 1);
        assert!(
            handle
                .drain_persistence_side_effects(2)
                .await
                .unwrap()
                .is_empty()
        );
        let replay = handle.drain_persistence_attempts(2).await.unwrap();
        assert!(
            matches!(replay.as_slice(), [(RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. }, Some(attempt))] if entries.entries() == std::slice::from_ref(&row) && attempt.claim_id == second_id)
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// Permanent transcript failures stay blocked when another claim is retried,
/// regardless of which failure event arrives first in an actor batch.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_mixed_transcript_failures_do_not_replay_permanent_claim() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    for permanent_first in [true, false] {
        let root = std::env::temp_dir().join(format!(
            "mez-transcript-mixed-failure-{}-{permanent_first}",
            std::process::id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let first = TranscriptEntry {
            conversation_id: "mixed-failure".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "original".to_string(),
        };
        let second = TranscriptEntry {
            sequence: 2,
            ..first.clone()
        };
        let first_proposal =
            crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![first.clone()])
                .unwrap();
        let second_proposal =
            crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![second.clone()])
                .unwrap();
        let path = store.transcript_path(&first.conversation_id).unwrap();
        let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
            .build()
            .unwrap();
        let client = async {
            handle
                .queue_runtime_side_effects(
                    [first_proposal.clone(), second_proposal.clone()]
                        .into_iter()
                        .map(|batch| RuntimeSideEffect::PersistTranscriptEntries {
                            store: store.clone(),
                            path: path.clone(),
                            batch,
                        })
                        .collect(),
                )
                .await
                .unwrap();
            assert_eq!(
                handle
                    .drain_persistence_side_effects(2)
                    .await
                    .unwrap()
                    .len(),
                2
            );
            let failure = |batch: crate::storage::transcript::TranscriptAppendBatch, retryable| {
                RuntimeEvent::Persistence(crate::runtime::PersistenceEvent::TranscriptFailed {
                    conversation_id: batch.conversation_id().to_string(),
                    first_sequence: batch.first_sequence(),
                    batch,
                    path: path.clone(),
                    error: "test failure".to_string(),
                    evidence: None,
                    retryable,
                })
            };
            let mut events = RuntimeEventBatch::new();
            if permanent_first {
                events.push(failure(first_proposal.clone(), false));
                events.push(failure(second_proposal.clone(), true));
            } else {
                events.push(failure(second_proposal.clone(), true));
                events.push(failure(first_proposal.clone(), false));
            }
            handle.submit_runtime_events(events).await.unwrap();
            let replay = handle.drain_persistence_side_effects(4).await.unwrap();
            assert!(
                matches!(replay.as_slice(), [RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. }] if entries.entries() == std::slice::from_ref(&second))
            );
            assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 1);
            let recovered = handle.drain_persistence_side_effects(4).await.unwrap();
            assert!(
                matches!(recovered.as_slice(), [RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. }] if entries.entries() == std::slice::from_ref(&second))
            );
            handle.shutdown().await.unwrap();
        };
        let ((), _) = tokio::join!(client, actor.run());
        let _ = std::fs::remove_dir_all(root);
    }
}

/// Verifies durable persistence work has independent admission from the
/// bounded transient side-effect queue. A persistence burst must remain
/// drainable rather than causing its already-applied producer to fail.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_admits_persistence_backlog_beyond_transient_queue_capacity() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-persistence-backlog-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .config(AsyncRuntimeActorConfig {
            side_effect_buffer: 2,
            ..AsyncRuntimeActorConfig::default()
        })
        .build()
        .unwrap();

    let client = async {
        let effects = (0..5)
            .map(|index| RuntimeSideEffect::Persist {
                target: PersistenceTarget::AuditLog,
                path: root.join("audit.jsonl"),
                bytes: format!("{{\"index\":{index}}}\n").into_bytes(),
                mode: PersistenceWriteMode::Append,
            })
            .collect::<Vec<_>>();
        assert_eq!(handle.queue_runtime_side_effects(effects).await.unwrap(), 5);

        let drained = handle.drain_persistence_side_effects(8).await.unwrap();
        assert_eq!(drained.len(), 5);
        assert!(drained.iter().all(|effect| matches!(
            effect,
            RuntimeSideEffect::Persist {
                target: PersistenceTarget::AuditLog,
                ..
            }
        )));
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.metrics.runtime_side_effects_queued, 5);
    assert_eq!(exit.metrics.runtime_side_effects_drained, 5);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that registry persistence side effects are coalesced before queue
/// capacity is checked. Registry writes describe the latest discoverable
/// session state, so a burst only needs the newest pending update for that
/// session rather than a queue entry per intermediate state.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_coalesces_registry_persistence_before_capacity_check() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-registry-coalesce-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let registry = SessionRegistry::new(root.clone(), current_effective_uid());
    let mut service = test_service();
    service.set_session_registry(registry.clone());
    let update = service.registry_update_plan();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .config(AsyncRuntimeActorConfig {
            side_effect_buffer: 2,
            ..AsyncRuntimeActorConfig::default()
        })
        .build()
        .unwrap();

    let client = async {
        let queued = handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::PersistRegistry {
                    registry: registry.clone(),
                    update: update.clone(),
                },
                RuntimeSideEffect::PersistRegistry {
                    registry: registry.clone(),
                    update: update.clone(),
                },
                RuntimeSideEffect::PersistRegistry { registry, update },
            ])
            .await
            .unwrap();
        assert_eq!(queued, 3);

        let effects = handle.drain_persistence_side_effects(8).await.unwrap();
        assert_eq!(effects.len(), 1);
        assert!(
            matches!(effects[0], RuntimeSideEffect::PersistRegistry { .. }),
            "{effects:?}"
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.metrics.runtime_side_effects_queued, 1);
    assert_eq!(exit.metrics.runtime_side_effects_drained, 1);
    assert_eq!(exit.metrics.render_invalidations_coalesced, 2);
    assert_eq!(exit.metrics.side_effect_queue_high_water, 1);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that a registry update arriving after the prior update has entered
/// the routed persistence lane replaces that pending work. This keeps a busy
/// provider stream from filling the shared effect queue with stale snapshots.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_coalesces_routed_registry_persistence_across_enqueue_calls() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-routed-registry-coalesce-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let registry = SessionRegistry::new(root.clone(), current_effective_uid());
    let mut service = test_service();
    service.set_session_registry(registry.clone());
    let initial_update = service.registry_update_plan();
    let RuntimeRegistryUpdatePlan::Upsert(record) = &initial_update else {
        panic!("live test service must create a registry upsert");
    };
    let expected_session_id = record.session_id.clone();
    let replacement_update = RuntimeRegistryUpdatePlan::Remove {
        session_id: expected_session_id.clone(),
    };
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .config(AsyncRuntimeActorConfig {
            side_effect_buffer: 1,
            ..AsyncRuntimeActorConfig::default()
        })
        .build()
        .unwrap();

    let client = async {
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistRegistry {
                registry: registry.clone(),
                update: initial_update,
            }])
            .await
            .unwrap();
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistRegistry {
                registry,
                update: replacement_update.clone(),
            }])
            .await
            .unwrap();

        let effects = handle.drain_persistence_side_effects(8).await.unwrap();
        assert_eq!(effects.len(), 1);
        assert!(matches!(
            effects.as_slice(),
            [RuntimeSideEffect::PersistRegistry {
                update: RuntimeRegistryUpdatePlan::Remove { session_id },
                ..
            }] if session_id == &expected_session_id
        ));
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.metrics.runtime_side_effects_queued, 1);
    assert_eq!(exit.metrics.runtime_side_effects_drained, 1);
    assert_eq!(exit.metrics.render_invalidations_coalesced, 1);
    assert_eq!(exit.metrics.side_effect_queue_high_water, 1);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that raw pane-output bursts do not enqueue registry persistence.
/// Pane output changes the terminal screen and event stream, but it does not
/// change the discoverable session registry record; persisting after every PTY
/// read can overflow the bounded side-effect queue during high-volume output.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_does_not_persist_registry_for_pane_output_bursts() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-registry-output-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let registry = SessionRegistry::new(root.clone(), current_effective_uid());
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    service.set_session_registry(registry);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .config(AsyncRuntimeActorConfig {
            side_effect_buffer: 2,
            ..AsyncRuntimeActorConfig::default()
        })
        .build()
        .unwrap();

    let client = async {
        for index in 0..128 {
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::Pane(PaneEvent::Output {
                pane_id: "%1".to_string(),
                bytes: format!("burst-output-{index}\n").into_bytes(),
            }));
            let report = handle.submit_runtime_events(batch).await.unwrap();
            assert_eq!(report.accepted, 1);
            assert_eq!(report.applied, 1);
            assert_eq!(report.side_effects, 1);
        }

        let persistence = handle.drain_persistence_side_effects(8).await.unwrap();
        assert!(
            persistence.is_empty(),
            "pane output should not queue registry persistence: {persistence:?}"
        );
        let render = handle.drain_render_side_effects(8).await.unwrap();
        assert_eq!(
            render,
            vec![RuntimeSideEffect::RenderClient {
                client_id: primary,
                reason: RenderInvalidationReason::PaneOutput,
            }]
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.metrics.side_effect_queue_high_water, 1);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that actor-applied runtime events refresh the session registry
/// by queuing a persistence-worker side effect rather than writing from inside
/// the actor. Daemon discovery must see sessions whose state changes through
/// typed events, and persistence-completion diagnostics must not recursively
/// enqueue another registry write.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_persists_registry_after_applied_runtime_events() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-registry-event-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let registry = SessionRegistry::new(root.clone(), current_effective_uid());
    let mut service = test_service();
    service.set_session_registry(registry.clone());
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Process(ProcessEvent::Spawned {
            pane_id: "%1".to_string(),
            pid: Some(42),
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(report.side_effects, 1);

        let persistence = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 3,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!(persistence.drained, 1);
        assert_eq!(persistence.completed, 1);
        assert_eq!(persistence.failed, 0);
        assert_eq!(persistence.submitted_events, 1);
        assert_eq!(persistence.applied_events, 1);
        assert_eq!(registry.list().unwrap().len(), 1);
        assert!(
            handle
                .drain_persistence_side_effects(8)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert!(exit.commands_processed >= 3);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that audit records created through actor-owned runtime commands are
/// queued for the persistence worker instead of written from inside the actor.
/// The command still mutates policy state immediately, while the audit JSONL
/// append is drained through the target-specific persistence path.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_defers_audit_writes_to_persistence_worker() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-audit-defer-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let audit_path = root.join("audit.jsonl");
    let mut service = test_service_with_event_log();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_audit_log(crate::security::audit::AuditLog::new(
        crate::security::audit::AuditConfig {
            enabled: true,
            path: audit_path.clone(),
            hash_chain: true,
            required: true,
        },
    ));
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let response = handle
            .execute_agent_shell_command(primary, "/approval full-access".to_string())
            .await
            .unwrap();
        assert!(response.contains("changed=true"), "{response}");
        assert!(!audit_path.exists());

        let persistence = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 2,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 2,
        )
        .await
        .unwrap();
        assert_eq!(persistence.drained, 1);
        assert_eq!(persistence.completed, 1);
        assert_eq!(persistence.failed, 0);
        assert_eq!(persistence.submitted_events, 1);
        assert_eq!(persistence.applied_events, 1);

        let audit = std::fs::read_to_string(&audit_path).unwrap();
        assert!(audit.contains(r#""event_type":"permission""#), "{audit}");
        assert!(
            audit.contains(r#""permission_id":"permissions.approval_policy""#),
            "{audit}"
        );
        assert!(audit.contains(r#""hash":"#), "{audit}");
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""worker":"async-persistence""#)
            && event.payload.contains(r#""target":"audit_log""#)
            && event.payload.contains(r#""state":"completed""#)
    }));
    assert!(exit.commands_processed >= 4);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that file-backed pane pipes start and append output through the
/// persistence worker in the async actor path. This keeps both `pipe-pane -o`
/// setup and later pane-output application from blocking on file I/O while
/// preserving the existing user behavior.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_defers_file_pane_pipe_writes_to_persistence_worker() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-pane-pipe-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("pane.log");
    let mut service = test_service_with_event_log();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let started = handle
            .execute_terminal_command(primary, format!("pipe-pane -o {}", path.display()))
            .await
            .unwrap();
        assert!(started.contains("pipe=started"), "{started}");
        assert!(
            !path.exists(),
            "async actor should not create file-backed pipe output before persistence worker drains"
        );

        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: b"pipe-async\n".to_vec(),
        }));
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert!(report.side_effects >= 1);

        let persistence = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 2,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 2,
        )
        .await
        .unwrap();
        assert_eq!(persistence.drained, 1);
        assert_eq!(persistence.completed, 1);
        assert_eq!(persistence.failed, 0);
        assert_eq!(persistence.submitted_events, 1);
        assert_eq!(persistence.applied_events, 1);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("pipe-async")
        );
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""worker":"async-persistence""#)
            && event.payload.contains(r#""target":"pane_pipe""#)
            && event.payload.contains(r#""state":"completed""#)
    }));
    assert!(exit.commands_processed >= 4);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that file-backed pane pipe persistence failures stop the active
/// pipe through the actor. A failed async append otherwise leaves runtime state
/// believing that pane output is still being captured even though subsequent
/// writes will continue to fail.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_stops_file_pane_pipe_after_persistence_failure() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-pane-pipe-failed-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("pane.log");
    let mut service = test_service_with_event_log();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let started = service
        .execute_terminal_command(&primary, &format!("pipe-pane -o {}", path.display()))
        .unwrap();
    assert!(started.contains("pipe=started"), "{started}");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: b"pipe-fail\n".to_vec(),
        }));
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert!(report.side_effects >= 1);

        let persistence = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 2,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 2,
        )
        .await
        .unwrap();
        assert_eq!(persistence.drained, 1);
        assert_eq!(persistence.completed, 0);
        assert_eq!(persistence.failed, 1);
        assert_eq!(persistence.submitted_events, 1);
        assert_eq!(persistence.applied_events, 1);
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""worker":"async-persistence""#)
            && event.payload.contains(r#""target":"pane_pipe""#)
            && event.payload.contains(r#""state":"failed""#)
    }));
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""pipe":"stopped""#)
            && event.payload.contains(r#""reason":"persistence-failed""#)
    }));
    assert_eq!(exit.service.active_pane_pipe_display(), "active_pipes=0");
    assert!(exit.commands_processed >= 4);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that command-backed pane pipes are checked by actor-owned timers
/// after accepted pane output. The command writer can fail after `write_output`
/// has already accepted bytes into its bounded queue; bounded health-timer
/// polling makes that asynchronous failure visible and stops the active pipe
/// without requiring a later pane-output write or an explicit `pipe-pane --stop`.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_stops_command_pane_pipe_after_health_timer() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-command-pane-pipe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let script = root.join("pipe-command.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nhead -c 1 >/dev/null\nsleep 0.02\nexit 7\n",
    )
    .unwrap();
    let mut service = test_service_with_event_log();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let started = service
        .execute_terminal_command(&primary, &format!("pipe-pane /bin/sh {}", script.display()))
        .unwrap();
    assert!(started.contains("pipe=started"), "{started}");
    assert!(started.contains("mode=command"), "{started}");
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: b"pipe-command-health\n".to_vec(),
        }));
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert!(report.side_effects >= 1);

        let timers = tokio::time::timeout(
            Duration::from_secs(2),
            run_async_runtime_timer_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 20,
                    drain_limit: 8,
                    idle_interval: Duration::from_millis(1),
                },
                1_000,
                |polls, _| polls >= 20,
            ),
        )
        .await
        .expect("command pane-pipe health checks should complete within two seconds")
        .unwrap();
        assert!(timers.drained >= 1, "{timers:?}");
        assert!(timers.fired >= 1, "{timers:?}");
        assert!(timers.submitted_events >= 1, "{timers:?}");
        assert!(timers.applied_events >= 1, "{timers:?}");
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""pipe":"stopped""#)
            && event.payload.contains(r#""mode":"command""#)
            && event.payload.contains(r#""reason":"command-failed""#)
    }));
    assert_eq!(exit.service.active_pane_pipe_display(), "active_pipes=0");
    assert!(exit.commands_processed >= 4);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that actor-owned command-backed pane pipes receive a health timer
/// as soon as the terminal command starts the pipe and reschedule that health
/// check while the pipe command is still active. This protects command pipe
/// lifecycle cleanup from depending on unrelated pane output and keeps quick
/// exits or deferred startup failures discoverable through timer ingress.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn async_actor_schedules_command_pane_pipe_health_after_start() {
    let mut service = test_service_with_event_log();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let started = handle
            .execute_terminal_command(primary.clone(), "pipe-pane cat >/dev/null".to_string())
            .await
            .unwrap();
        assert!(started.contains("pipe=started"), "{started}");
        assert!(started.contains("mode=command"), "{started}");

        let effects = handle.drain_timer_side_effects(8).await.unwrap();
        assert_eq!(effects.len(), 1, "{effects:?}");
        let first_key = match &effects[0] {
            RuntimeSideEffect::ScheduleTimer { key, delay_ms } => {
                assert_eq!(key.kind, RuntimeTimerKind::PanePipeHealth);
                assert_eq!(key.owner_id, "%1");
                assert_eq!(*delay_ms, 50);
                key.clone()
            }
            other => panic!("expected pane-pipe health timer, got {other:?}"),
        };

        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Timer(TimerEvent {
            key: first_key.clone(),
            now_ms: 1_060,
        }));
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 0);
        assert_eq!(report.side_effects, 1);

        let effects = handle.drain_timer_side_effects(8).await.unwrap();
        assert_eq!(effects.len(), 1, "{effects:?}");
        let second_key = match &effects[0] {
            RuntimeSideEffect::ScheduleTimer { key, delay_ms } => {
                assert_eq!(key.kind, RuntimeTimerKind::PanePipeHealth);
                assert_eq!(key.owner_id, "%1");
                assert_eq!(*delay_ms, 50);
                key.clone()
            }
            other => panic!("expected rescheduled pane-pipe health timer, got {other:?}"),
        };
        assert!(second_key.generation > first_key.generation);

        let stopped = handle
            .execute_terminal_command(primary, "pipe-pane --stop".to_string())
            .await
            .unwrap();
        assert!(stopped.contains("pipe=stopped"), "{stopped}");
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.service.active_pane_pipe_display(), "active_pipes=0");
    assert!(exit.commands_processed >= 4);
}

/// Verifies that project-scoped approval persistence updates runtime policy
/// immediately while deferring the project config file write to the persistence
/// worker. This covers the approval workflow's config-producing path and
/// prevents actor-owned control requests from writing `.mezzanine/config.toml`
/// inline.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_defers_project_approval_config_to_persistence_worker() {
    use crate::control::{decode_control_frame, encode_control_body};

    let root = std::env::temp_dir().join(format!(
        "mez-async-project-approval-config-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let project_config = root.join(".mezzanine/config.toml");
    let mut trust_store = ProjectTrustStore::default();
    trust_store
        .decide_at(
            root.clone(),
            TrustDecision::Trusted,
            Some(root.join(".git")),
            1,
        )
        .unwrap();
    let mut service = test_service();
    service.set_project_trust_store(trust_store, None);
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 10)
        .unwrap();
    let started = service.start_initial_pane_process(Some("cat")).unwrap();
    service
        .apply_pane_foreground_process_event(
            started.pane_id.clone(),
            "cat",
            started.primary_pid,
            Some(root.to_string_lossy().to_string()),
        )
        .unwrap();
    let approval_id = service
        .queue_blocked_approval(mez_agent::permissions::BlockedApprovalRequest {
            id: String::new(),
            requesting_agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            parent_agent_chain: vec!["agent-%1".to_string()],
            action_kind: "shell_command".to_string(),
            action_summary: "mez-test-command --flag".to_string(),
            declared_effects: vec!["unknown command effects".to_string()],
            matched_rules: vec!["default.prompt".to_string()],
            read_scopes: Vec::new(),
            write_scopes: Vec::new(),
            cooperation_mode: None,
            created_at_unix_seconds: None,
            decided_at_unix_seconds: None,
            decided_by_client_id: None,
            state: mez_agent::permissions::BlockedApprovalState::Pending,
            decision: None,
            redirect_instruction: None,
        })
        .unwrap();
    let deny_id = service
        .queue_blocked_approval(mez_agent::permissions::BlockedApprovalRequest {
            id: String::new(),
            requesting_agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            parent_agent_chain: vec!["agent-%1".to_string()],
            action_kind: "shell_command".to_string(),
            action_summary: "mez-test-command --delete".to_string(),
            declared_effects: vec!["unknown command effects".to_string()],
            matched_rules: vec!["default.prompt".to_string()],
            read_scopes: Vec::new(),
            write_scopes: Vec::new(),
            cooperation_mode: None,
            created_at_unix_seconds: None,
            decided_at_unix_seconds: None,
            decided_by_client_id: None,
            state: mez_agent::permissions::BlockedApprovalState::Pending,
            decision: None,
            redirect_instruction: None,
        })
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let input = encode_control_body(&format!(
            r#"{{"jsonrpc":"2.0","id":"allow-project","method":"approval/decide","params":{{"approval_id":"{}","decision":"approve","scope":{{"persistence":"project"}},"idempotency_key":"allow-project"}}}}"#,
            approval_id
        ));
        let result = handle
            .handle_control_input_for_connection(
                input,
                4096,
                ControlConnectionState::trusted_existing_client(primary.clone()),
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&result.output, 4096).unwrap();
        assert!(body.contains(r#""state":"approved""#), "{body}");
        let input = encode_control_body(&format!(
            r#"{{"jsonrpc":"2.0","id":"deny-project","method":"approval/decide","params":{{"approval_id":"{}","decision":"disapprove","scope":{{"persistence":"project"}},"idempotency_key":"deny-project"}}}}"#,
            deny_id
        ));
        let result = handle
            .handle_control_input_for_connection(
                input,
                4096,
                ControlConnectionState::trusted_existing_client(primary),
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&result.output, 4096).unwrap();
        assert!(body.contains(r#""state":"disapproved""#), "{body}");
        assert!(
            !project_config.exists(),
            "async actor should not write project config before persistence worker drains"
        );

        let persistence = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 2,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 2,
        )
        .await
        .unwrap();
        assert_eq!(persistence.drained, 2);
        assert_eq!(persistence.completed, 2);
        assert_eq!(persistence.failed, 0);
        assert!(persistence.bytes_written > 0);

        let config_text = std::fs::read_to_string(&project_config).unwrap();
        assert!(config_text.contains(r#"match = "exact_sha256""#));
        assert!(config_text.contains(r#"decision = "allow""#));
        assert!(config_text.contains(r#"decision = "deny""#));
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert_eq!(
        exit.service
            .permission_policy()
            .evaluate_shell_command("mez-test-command --flag"),
        mez_agent::RuleDecision::Allow
    );
    assert_eq!(
        exit.service
            .permission_policy()
            .evaluate_shell_command("mez-test-command --delete"),
        mez_agent::RuleDecision::Forbid
    );
    assert!(exit.commands_processed >= 4);
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that runtime `config/set` requests which target the user-private
/// config file update actor-owned runtime configuration immediately while
/// deferring the actual file replacement to the async persistence worker. This
/// prevents actor-owned control requests from performing inline config writes
/// while preserving the user-visible live reload semantics of the command.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_defers_user_config_mutation_to_persistence_worker() {
    use crate::control::{decode_control_frame, encode_control_body};

    let root = std::env::temp_dir().join(format!(
        "mez-async-user-config-mutation-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let config_root = root.join("config");
    let config_path = config_root.join("config.toml");
    std::fs::create_dir_all(&config_root).unwrap();
    std::fs::write(&config_path, "[history]\nlines = 10\n").unwrap();

    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 10)
        .unwrap();
    service.set_config_root(config_root);
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(config_path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: std::fs::read_to_string(&config_path).unwrap(),
        }])
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let config_path_json = serde_json::to_string(&config_path.to_string_lossy()).unwrap();
        let input = encode_control_body(&format!(
            r#"{{"jsonrpc":"2.0","id":"user-config-set","method":"config/set","params":{{"path":"history.lines","value":7,"persist":{{"scope":"user","path":{config_path_json}}},"idempotency_key":"user-config-set"}}}}"#
        ));
        let result = handle
            .handle_control_input_for_connection(
                input,
                4096,
                ControlConnectionState::trusted_existing_client(primary),
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&result.output, 4096).unwrap();
        assert!(body.contains(r#""applied":true"#), "{body}");
        assert!(body.contains(r#""persisted":true"#), "{body}");
        assert!(
            std::fs::read_to_string(&config_path)
                .unwrap()
                .contains("lines = 10"),
            "async actor should not replace the user config file before the persistence worker drains"
        );

        let persistence = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 2,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 2,
        )
        .await
        .unwrap();
        assert_eq!(persistence.drained, 1);
        assert_eq!(persistence.completed, 1);
        assert_eq!(persistence.failed, 0);
        assert!(persistence.bytes_written > 0);
        assert!(
            std::fs::read_to_string(&config_path)
                .unwrap()
                .contains("lines = 7")
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.service.terminal_history_limit(), 7);
    assert!(exit.commands_processed >= 3);
    let _ = std::fs::remove_dir_all(root);
}
