//! Async-runtime tests owned by persistence behavior.

use super::super::*;

/// Settled steering uses the actual ordered persistence worker and exact actor
/// acknowledgements. A failed first write retries after the destination recovers;
/// an already committed occurrence is replayed without a second durable row or
/// visible echo. Neither case reconstructs provider work.
#[tokio::test(flavor = "current_thread")]
async fn async_steering_persistence_worker_retries_without_repeating_promotion() {
    use mez_agent::transcript::{SteeringRecoveryReceipt, SteeringRecoveryStatus};
    for committed in [false, true] {
        let root = std::env::temp_dir().join(format!(
            "mez-steering-worker-{}",
            crate::storage::token_usage::new_token_usage_event_id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let mut service = test_service_with_event_log();
        service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        service.set_agent_transcript_store(store.clone());
        let conversation = service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .session_id
            .clone();
        let source = crate::storage::transcript::steering::Source {
            version: 1,
            conversation_id: conversation.clone(),
            receipt: SteeringRecoveryReceipt {
                occurrence: Default::default(),
                id: "worker-occurrence".into(),
                acceptance_order: 1,
                turn_id: Some("old-turn".into()),
                event_sequence: Some(1),
                display: "worker guidance".into(),
                status: SteeringRecoveryStatus::Admitted(7),
            },
        };
        service
            .append_settled_steering_source("%1", &source)
            .unwrap();
        let effects = service
            .drain_transcript_persistence_transition()
            .side_effects;
        let effect = effects
            .into_iter()
            .find(|effect| {
                matches!(
                    effect,
                    RuntimeSideEffect::PersistSteeringPresentation { .. }
                )
            })
            .unwrap();
        let RuntimeSideEffect::PersistSteeringPresentation { entry, path, .. } = &effect else {
            unreachable!();
        };
        if committed {
            store
                .append_presentation_many(std::slice::from_ref(entry))
                .unwrap();
        } else {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::create_dir(path).unwrap();
        }
        let path = path.clone();
        let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
            .build()
            .unwrap();
        let client = async {
            super::super::actor_fixture::settle_startup_retention(&handle).await;
            handle
                .queue_runtime_side_effects(vec![effect])
                .await
                .unwrap();
            let first = run_async_persistence_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 1,
                    drain_limit: 64,
                    idle_interval: Duration::from_millis(1),
                },
                |_, _| false,
            )
            .await
            .unwrap();
            if committed {
                assert_eq!(first.failed, 0);
            } else {
                assert_eq!(first.failed, 1);
                std::fs::remove_dir(&path).unwrap();
                let retry = run_async_persistence_side_effect_service(
                    &handle,
                    AsyncRuntimeSideEffectServiceConfig {
                        max_polls: 2,
                        drain_limit: 64,
                        idle_interval: Duration::from_millis(1),
                    },
                    |polls, _| polls >= 2,
                )
                .await
                .unwrap();
                assert_eq!(retry.failed, 0);
                assert!(retry.completed >= 1);
            }
            assert_eq!(
                store
                    .inspect_presentation(&conversation)
                    .unwrap()
                    .iter()
                    .filter(|entry| entry.source_content_type.as_deref()
                        == Some(crate::storage::transcript::steering::CONTENT_TYPE))
                    .count(),
                1
            );
            handle.shutdown().await.unwrap();
        };
        let ((), mut exit) = tokio::join!(client, actor.run());
        let text = exit
            .service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n");
        assert_eq!(text.matches("user> worker guidance").count(), 1, "{text}");
        exit.service
            .apply_pane_resize_completion_event("%1", Size::new(40, 24).unwrap())
            .unwrap();
        assert!(
            exit.service
                .take_agent_presentation_resize_work("%1")
                .unwrap()
                .is_some()
        );
        assert!(exit.service.pending_agent_provider_tasks().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// Waits for startup receipt admission before simulating worker loss or retry.
async fn wait_for_startup_receipts(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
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

/// A replacement persistence worker reconciles a committed transcript claim
/// whose first worker was lost before delivering its completion event.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_worker_recovers_lost_transcript_acknowledgment() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-transcript-worker-lost-ack-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "lost-ack".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted once".to_string(),
    };
    let path = store.transcript_path(&row.conversation_id).unwrap();
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path,
        batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()])
            .unwrap(),
    });
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        wait_for_startup_receipts(&handle, &store, 1).await;
        let abandoned = handle.drain_persistence_side_effects(1).await.unwrap();
        assert_eq!(abandoned.len(), 1);
        store.append_many(std::slice::from_ref(&row)).unwrap();
        drop(abandoned);

        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 2,
                drain_limit: 1,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 2,
        )
        .await
        .unwrap();
        assert_eq!(report.completed, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(store.inspect(&row.conversation_id).unwrap(), vec![row]);
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 0);
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// A live persistence worker retries an exact failed claim on its next poll,
/// before a later reserved sequence, after two local attempts have failed.
/// A stopped worker leaves its failed append receipt for a new process to
/// reconcile even when neither local attempt wrote a transcript row.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_worker_failed_receipt_replays_after_restart() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-transcript-worker-failed-restart-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "worker-failed-restart".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted before failed worker".to_string(),
    };
    store.fail_transcript_append_attempts(2);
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
        wait_for_startup_receipts(&handle, &store, 1).await;
        let abandoned = handle.drain_persistence_claims(1).await.unwrap();
        assert_eq!(abandoned.len(), 1);
        let claim_id = abandoned[0].1.expect("transcript append has a claim id");
        drop(abandoned);
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                drain_limit: 1,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 1);
        assert!(
            !store
                .transcript_path(&row.conversation_id)
                .unwrap()
                .exists()
        );
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![row.clone()]]
        );
        let receipt = root.join(format!(
            ".append-receipts/{}-{:020}-{:020}.json",
            row.conversation_id, row.sequence, claim_id
        ));
        assert!(
            receipt.is_file(),
            "worker must retain the exact claim receipt"
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let restarted = AgentTranscriptStore::new(root.clone());
    restarted.recover_append_receipts().unwrap();
    assert_eq!(restarted.inspect(&row.conversation_id).unwrap(), vec![row]);
    assert!(restarted.pending_append_receipts().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(root);
}

/// A lost worker after its first durable row leaves the exact claimed batch
/// recoverable without duplicating that prefix or dropping its missing suffix.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_worker_partial_claim_replays_after_restart() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-transcript-worker-partial-restart-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let first = TranscriptEntry {
        conversation_id: "partial-worker-restart".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "first accepted row".to_string(),
    };
    let second = TranscriptEntry {
        sequence: 2,
        content: "second accepted row".to_string(),
        ..first.clone()
    };
    let entries = vec![first.clone(), second.clone()];
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        path: store.transcript_path(&first.conversation_id).unwrap(),
        store: store.clone(),
        batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(entries.clone())
            .unwrap(),
    });
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        wait_for_startup_receipts(&handle, &store, 1).await;
        let abandoned = handle.drain_persistence_side_effects(1).await.unwrap();
        assert_eq!(abandoned.len(), 1);
        store.fail_transcript_append_after_first();
        assert!(store.append_many(&entries).is_err());
        assert_eq!(store.inspect(&first.conversation_id).unwrap(), vec![first]);
        drop(abandoned);
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let restarted = AgentTranscriptStore::new(root.clone());
    restarted.recover_append_receipts().unwrap();
    assert_eq!(restarted.inspect(&second.conversation_id).unwrap(), entries);
    assert!(restarted.pending_append_receipts().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(root);
}

/// A live persistence worker retries an exact failed claim on its next poll,
/// before a later reserved sequence, after two local attempts have failed.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_worker_recovers_after_two_transcript_failures() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-transcript-worker-recovery-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let row = TranscriptEntry {
        conversation_id: "worker-recovery".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "accepted".to_string(),
    };
    let path = store.transcript_path(&row.conversation_id).unwrap();
    store.fail_transcript_append_attempts(2);
    let mut service = test_service_with_event_log();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path,
        batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()])
            .unwrap(),
    });
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        wait_for_startup_receipts(&handle, &store, 1).await;
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 3,
                drain_limit: 1,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 3,
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 1);
        assert_eq!(report.completed, 1);
        assert_eq!(store.inspect(&row.conversation_id).unwrap(), vec![row]);
        assert_eq!(handle.recover_claimed_transcripts().await.unwrap(), 0);
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// A second batch stays unissued while its predecessor fails and retries.
/// Both original batches then commit in sequence without a follower failure.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_worker_recovers_dependent_transcript_batches() {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-transcript-dependent-recovery-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let first = TranscriptEntry {
        conversation_id: "dependent-recovery".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "turn-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        content: "first".to_string(),
    };
    let second = TranscriptEntry {
        sequence: 2,
        content: "second".to_string(),
        ..first.clone()
    };
    let path = store.transcript_path(&first.conversation_id).unwrap();
    store.fail_transcript_append_attempts(2);
    let mut service = test_service_with_event_log();
    for row in [&first, &second] {
        service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
            store: store.clone(),
            path: path.clone(),
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()])
                .unwrap(),
        });
    }
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        wait_for_startup_receipts(&handle, &store, 2).await;
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 3,
                drain_limit: 2,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 3,
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 1);
        assert_eq!(report.drained, 3);
        assert_eq!(report.completed, 2);
        assert_eq!(
            store.inspect("dependent-recovery").unwrap(),
            vec![first, second]
        );
        handle.shutdown().await.unwrap();
    };
    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that persistence side effects are owned by a concrete Tokio worker
/// instead of the actor. The worker writes the bytes and reports completion back
/// through typed event ingress so later audit, transcript, snapshot, and config
/// migrations can share the same boundary.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_side_effect_service_writes_bytes_and_reports_completion() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-persistence-complete-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("audit.jsonl");
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();

    let client = async {
        let queued = handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::Persist {
                target: PersistenceTarget::AuditLog,
                path: path.clone(),
                bytes: b"{\"event\":\"worker\"}\n".to_vec(),
                mode: PersistenceWriteMode::Append,
            }])
            .await
            .unwrap();
        assert_eq!(queued, 1);

        let report = run_async_persistence_side_effect_service(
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
        assert_eq!(report.drained, 1);
        assert_eq!(report.completed, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(report.bytes_written, 19);
        assert_eq!(report.submitted_events, 1);
        assert_eq!(report.applied_events, 1);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"event\":\"worker\"}\n"
        );
        let metrics = handle.metrics().await.unwrap();
        assert_eq!(
            metrics
                .phase_latency(AsyncRuntimeLatencyPhase::PersistenceOperation)
                .observations,
            1
        );
        assert_eq!(
            metrics
                .phase_latency(AsyncRuntimeLatencyPhase::PersistenceBatch)
                .observations,
            1
        );
        #[cfg(unix)]
        {
            assert_eq!(unix_mode(&root), 0o700);
            assert_eq!(unix_mode(&path), 0o600);
        }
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

/// Verifies the persistence worker claims its dedicated FIFO route without
/// scanning or consuming unrelated provider dispatch work in the compatibility
/// queue.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_drain_preserves_unrelated_provider_dispatch() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-persistence-route-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("route.jsonl");
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();

    let client = async {
        handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::DispatchAgentProvider {
                    agent_id: AgentId::opaque("agent-%1").unwrap(),
                    turn_id: "turn-persistence-route".to_string(),
                },
                RuntimeSideEffect::Persist {
                    target: PersistenceTarget::AuditLog,
                    path,
                    bytes: b"route\n".to_vec(),
                    mode: PersistenceWriteMode::Append,
                },
            ])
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
        assert_eq!(
            handle
                .drain_agent_provider_dispatch_side_effects(1)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::DispatchAgentProvider {
                agent_id: AgentId::opaque("agent-%1").unwrap(),
                turn_id: "turn-persistence-route".to_string(),
            }]
        );
        handle.shutdown().await.unwrap();
    };

    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies adjacent audit appends with one destination and retention policy
/// share a single durability and retention batch without losing per-record
/// completion accounting or chronological JSONL order.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_side_effect_service_batches_compatible_audit_appends() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-persistence-audit-batch-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let path = root.join("audit.jsonl");
    let retention = crate::security::audit::AuditRetentionPolicy {
        max_age_days: None,
        max_records: Some(2),
        max_bytes: None,
    };
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();

    let client = async {
        let effects = (1..=3)
            .map(|event_id| RuntimeSideEffect::PersistAuditLog {
                path: path.clone(),
                bytes: format!("{{\"event_id\":{event_id}}}\n").into_bytes(),
                retention: retention.clone(),
            })
            .collect();
        assert_eq!(handle.queue_runtime_side_effects(effects).await.unwrap(), 3);

        let report = run_async_persistence_side_effect_service(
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

        assert_eq!(report.drained, 3);
        assert_eq!(report.audit_batches, 1);
        assert_eq!(report.completed, 3);
        assert_eq!(report.failed, 0);
        assert_eq!(report.submitted_events, 3);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"event_id\":2}\n{\"event_id\":3}\n"
        );
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert!(exit.commands_processed >= 4);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies retention scheduling survives separate drain polls and only scans
/// initially and after the configured record threshold is crossed.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_side_effect_service_schedules_retention_across_drains() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-persistence-audit-schedule-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let path = root.join("audit.jsonl");
    let retention = crate::security::audit::AuditRetentionPolicy {
        max_age_days: None,
        max_records: Some(2),
        max_bytes: None,
    };
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();

    let client = async {
        let effects = (1..=3)
            .map(|event_id| RuntimeSideEffect::PersistAuditLog {
                path: path.clone(),
                bytes: format!("{{\"event_id\":{event_id}}}\n").into_bytes(),
                retention: retention.clone(),
            })
            .collect();
        assert_eq!(handle.queue_runtime_side_effects(effects).await.unwrap(), 3);

        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 4,
                drain_limit: 1,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 4,
        )
        .await
        .unwrap();

        assert_eq!(report.drained, 3);
        assert_eq!(report.audit_batches, 3);
        assert_eq!(report.audit_retention_runs, 2);
        assert_eq!(report.completed, 3);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"event_id\":2}\n{\"event_id\":3}\n"
        );
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert!(exit.commands_processed >= 4);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies durable provider usage is appended by the persistence worker and
/// reported through typed actor ingress instead of touching SQLite in actor
/// settlement.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_side_effect_service_appends_token_usage() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-token-usage-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let store = crate::storage::token_usage::TokenUsageStore::new(root.join("token-usage.sqlite"));
    store.initialize(100).unwrap();
    let event = crate::storage::token_usage::TokenUsageEvent {
        id: "provider-settlement-usage".to_string(),
        project: None,
        observed_at_unix_seconds: 100,
        model: mez_agent::ModelTokenUsageKey::new("openai", "gpt-test"),
        usage: mez_agent::ModelTokenUsage {
            input_tokens: 7,
            output_tokens: 3,
            ..Default::default()
        },
    };
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();

    let client = async {
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTokenUsage {
                store: store.clone(),
                event,
            }])
            .await
            .unwrap();
        let report = run_async_persistence_side_effect_service(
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

        assert_eq!(report.drained, 1);
        assert_eq!(report.completed, 1);
        assert_eq!(report.failed, 0);
        let totals = store.aggregate_windows(100, &[7]).unwrap();
        let key = mez_agent::ModelTokenUsageKey::new("openai", "gpt-test");
        assert_eq!(totals[&7][&key].input_tokens, 7);
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""target":"token_usage""#)
            && event.payload.contains(r#""state":"completed""#)
    }));
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies SQLite writer contention remains isolated to the blocking
/// persistence worker while the serialized actor continues serving lifecycle
/// heartbeats. Releasing the lock then allows the queued accounting append to
/// complete without losing the durable event.
#[tokio::test(flavor = "current_thread")]
async fn async_token_usage_lock_contention_does_not_block_actor_heartbeats() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-token-usage-lock-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let store = crate::storage::token_usage::TokenUsageStore::new(root.join("token-usage.sqlite"));
    store.initialize(100).unwrap();
    let lock = rusqlite::Connection::open(store.path()).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let event = crate::storage::token_usage::TokenUsageEvent {
        id: "provider-settlement-lock".to_string(),
        project: None,
        observed_at_unix_seconds: 100,
        model: mez_agent::ModelTokenUsageKey::new("openai", "gpt-test"),
        usage: mez_agent::ModelTokenUsage {
            input_tokens: 11,
            ..Default::default()
        },
    };
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();

    let client = async {
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTokenUsage {
                store: store.clone(),
                event,
            }])
            .await
            .unwrap();
        let worker = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 2,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 2,
        );
        let heartbeat = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let lifecycle =
                tokio::time::timeout(Duration::from_millis(50), handle.lifecycle_state())
                    .await
                    .expect("actor heartbeat must not wait for the SQLite writer lock")
                    .unwrap();
            lock.execute_batch("COMMIT").unwrap();
            lifecycle
        };

        let (report, lifecycle) = tokio::join!(worker, heartbeat);
        let report = report.unwrap();
        assert_eq!(lifecycle, RuntimeLifecycleState::Running);
        assert_eq!(report.completed, 1);
        assert_eq!(report.failed, 0);
        let totals = store.aggregate_windows(100, &[7]).unwrap();
        let key = mez_agent::ModelTokenUsageKey::new("openai", "gpt-test");
        assert_eq!(totals[&7][&key].input_tokens, 11);
        handle.shutdown().await.unwrap();
    };

    let ((), _exit) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that an idle persistence worker wakes on actor lifecycle
/// notifications before its bounded idle probe interval elapses. This covers
/// the shared side-effect worker wait primitive used by persistence, hooks,
/// render, client-output flushing, and generic side-effect drains.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn async_persistence_side_effect_service_wakes_on_lifecycle_change_without_idle_poll() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();

    let worker_handle = handle.clone();
    let shutdown_handle = handle.clone();
    let client = async move {
        let worker = tokio::spawn(async move {
            run_async_persistence_side_effect_service(
                &worker_handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: u64::MAX,
                    drain_limit: 8,
                    idle_interval: Duration::from_secs(60),
                },
                |_, state| {
                    matches!(
                        state,
                        RuntimeLifecycleState::Stopping
                            | RuntimeLifecycleState::Killed
                            | RuntimeLifecycleState::Failed
                    )
                },
            )
            .await
            .unwrap()
        });

        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(
            !worker.is_finished(),
            "idle persistence worker should not wake before its idle probe interval"
        );

        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Shutdown(ShutdownEvent {
            reason: "persistence lifecycle wake test".to_string(),
            force: true,
            failed: false,
        }));
        shutdown_handle.submit_runtime_events(batch).await.unwrap();
        let report = tokio::time::timeout(Duration::from_millis(250), worker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.polls, 1);
        assert_eq!(report.drained, 0);
        assert_eq!(report.terminal_state, RuntimeLifecycleState::Killed);
        shutdown_handle.shutdown().await.unwrap();
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert!(exit.commands_processed >= 3);
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that persistence write modes can preserve create-new semantics for
/// future snapshot and default-config migrations. The first create-new write
/// succeeds, the second conflicting write is reported as a typed persistence
/// failure, and the original private file contents remain intact.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_side_effect_service_honors_create_new_mode() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-persistence-create-new-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let path = root.join("config.toml");
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();

    let client = async {
        let queued = handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::Persist {
                    target: PersistenceTarget::Config,
                    path: path.clone(),
                    bytes: b"first\n".to_vec(),
                    mode: PersistenceWriteMode::CreateNew,
                },
                RuntimeSideEffect::Persist {
                    target: PersistenceTarget::Config,
                    path: path.clone(),
                    bytes: b"second\n".to_vec(),
                    mode: PersistenceWriteMode::CreateNew,
                },
            ])
            .await
            .unwrap();
        assert_eq!(queued, 2);

        let report = run_async_persistence_side_effect_service(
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
        assert_eq!(report.drained, 2);
        assert_eq!(report.completed, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(report.bytes_written, 6);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\n");
        #[cfg(unix)]
        {
            assert_eq!(unix_mode(&root), 0o700);
            assert_eq!(unix_mode(&path), 0o600);
        }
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
            && event.payload.contains(r#""target":"config""#)
            && event.payload.contains(r#""state":"completed""#)
    }));
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""worker":"async-persistence""#)
            && event.payload.contains(r#""target":"config""#)
            && event.payload.contains(r#""state":"failed""#)
    }));
    assert!(exit.commands_processed >= 4);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that persistence worker write failures become diagnostic runtime
/// events instead of crashing the worker or daemon supervisor. This keeps
/// latency-sensitive persistence paths debuggable while preserving actor
/// ownership of visible error state.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_side_effect_service_reports_failures_without_crashing() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-persistence-failed-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();

    let client = async {
        let queued = handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::Persist {
                target: PersistenceTarget::Config,
                path: root.clone(),
                bytes: b"will fail".to_vec(),
                mode: PersistenceWriteMode::Replace,
            }])
            .await
            .unwrap();
        assert_eq!(queued, 1);

        let report = run_async_persistence_side_effect_service(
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
        assert_eq!(report.drained, 1);
        assert_eq!(report.completed, 0);
        assert_eq!(report.failed, 1);
        assert_eq!(report.bytes_written, 0);
        assert_eq!(report.submitted_events, 1);
        assert_eq!(report.applied_events, 1);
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
            && event.payload.contains(r#""target":"config""#)
            && event.payload.contains(r#""state":"failed""#)
    }));
    assert!(exit.commands_processed >= 4);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies async persistence side effect service rejects config symlink destinations.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_side_effect_service_rejects_config_symlink_destinations() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-persistence-symlink-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let link_path = root.join("config.toml");
    let linked_target = root.join("linked-target.toml");
    std::os::unix::fs::symlink(&linked_target, &link_path).unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();

    let client = async {
        let queued = handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::Persist {
                target: PersistenceTarget::Config,
                path: link_path.clone(),
                bytes: b"secret = true\n".to_vec(),
                mode: PersistenceWriteMode::Replace,
            }])
            .await
            .unwrap();
        assert_eq!(queued, 1);

        let report = run_async_persistence_side_effect_service(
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
        assert_eq!(report.drained, 1);
        assert_eq!(report.completed, 0);
        assert_eq!(report.failed, 1);
        assert!(!linked_target.exists());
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
            && event.payload.contains(r#""target":"config""#)
            && event.payload.contains(r#""state":"failed""#)
    }));
    assert!(exit.commands_processed >= 4);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies adjacent presentation effects for one conversation are sequenced
/// and persisted as one ordered worker batch.
///
/// The actor supplies immutable unsequenced entries. Coalescing must stop at a
/// conversation boundary while preserving entry order and emitting one
/// persistence completion for the combined append.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_side_effect_service_batches_adjacent_presentations() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-presentation-batch-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_service_with_event_log();
    service.set_agent_transcript_store(store.clone());
    service.use_transcript_effect_adapter();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    for text in ["FIRSTWRITE", "SECONDWRITE"] {
        service
            .append_agent_assistant_text_to_terminal_buffer("%1", text)
            .unwrap();
    }
    let effects = service
        .drain_transcript_persistence_transition()
        .side_effects;
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        assert_eq!(handle.queue_runtime_side_effects(effects).await.unwrap(), 2);
        run_async_persistence_side_effect_service(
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

        // Startup retention shares this lane. Check this batch's rows and
        // actor settlement instead of aggregate worker outcome counters.
        let entries = store.inspect_presentation(&conversation).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].sequence, 1);
        assert_eq!(entries[0].source_text.as_deref(), Some("FIRSTWRITE"));
        assert_eq!(entries[1].sequence, 2);
        assert_eq!(entries[1].source_text.as_deref(), Some("SECONDWRITE"));
        handle.shutdown().await.unwrap();
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    let path = store.presentation_path(&conversation).unwrap();
    let settlements = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries)
        .into_iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).ok())
        .filter(|payload| {
            payload["worker"] == "async-persistence"
                && payload["target"] == "transcript"
                && payload["conversation_id"] == conversation.as_str()
                && payload["path"] == path.to_string_lossy().as_ref()
                && payload["state"] == "completed"
        })
        .collect::<Vec<_>>();
    assert_eq!(settlements.len(), 1, "one accepted coalesced settlement");
    assert_eq!(settlements[0]["entries"], 2);
    exit.service
        .apply_pane_resize_completion_event("%1", Size::new(40, 24).unwrap())
        .unwrap();
    assert!(
        exit.service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .is_some(),
        "both actor admissions must settle before canonical resize can run"
    );
    assert!(exit.commands_processed >= 4);
    let _ = std::fs::remove_dir_all(root);
}

/// The actual store append can finish before its exact actor acknowledgment.
#[tokio::test(flavor = "current_thread")]
async fn async_presentation_commit_waits_for_exact_ack_before_resize() {
    assert_presentation_commit_requires_ack(false).await;
}

/// Losing the writer's result supplies no evidence for metadata recovery.
#[tokio::test(flavor = "current_thread")]
async fn async_presentation_unknown_outcome_retains_row_and_fences_resize() {
    assert_presentation_commit_requires_ack(true).await;
}

/// Lose the actual ordered writer's success event before it reaches ingress.
/// Replacement must recover the original result, never replay the write.
#[tokio::test(flavor = "current_thread")]
async fn async_presentation_lost_ack_recovers_after_writer_replacement() {
    Box::pin(assert_presentation_lost_ack_recovers(false)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn async_recorded_presentation_lost_ack_recovers_after_record_retirement() {
    Box::pin(assert_presentation_lost_ack_recovers(true)).await;
}

async fn assert_presentation_lost_ack_recovers(recorded: bool) {
    use crate::host::async_runtime::side_effects::{
        WithheldPersistenceAck, run_persistence_with_withheld_ack_for_tests,
    };
    use crate::runtime::PersistenceEvent;
    use std::io::Write;

    let root = std::env::temp_dir().join(format!(
        "mez-presentation-lost-ack-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let store = if recorded {
        store
            .with_recorded_presentation()
            .unwrap()
            .with_presentation_compaction_threshold(1)
            .unwrap()
    } else {
        store
    };
    let mut service = test_service_with_event_log();
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    let path = store.presentation_path(&conversation).unwrap();
    let index = path.with_file_name("presentation-index.tsv");
    let mut archive = path.with_file_name("presentation.tsv.zst");
    let pending_record = path.with_file_name("presentation-append.pending");
    assert!(!archive.try_exists().unwrap());
    if recorded {
        // A sparse, valid skippable frame crosses the former whole-file cap
        // without introducing synthetic visible rows or allocating a large log.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::File::create(&archive).unwrap();
        let size = 64 * 1024 * 1024u32;
        file.write_all(&0x184D2A50u32.to_le_bytes()).unwrap();
        file.write_all(&size.to_le_bytes()).unwrap();
        file.set_len(u64::from(size) + 8).unwrap();
        file.sync_all().unwrap();
        drop(file);
        store.prepare_recorded_presentation(&conversation).unwrap();
        archive = path.with_file_name(format!("presentation-{:016x}.zst", size + 8));
    }
    let markdown = mez_agent::AGENT_OUTPUT_TEXT_MARKDOWN_CONTENT_TYPE;
    service
        .append_agent_assistant_content_to_terminal_buffer("%1", "**DURABLEPREFIX**", markdown)
        .unwrap();
    let prefix = std::fs::read(&path).unwrap();
    if recorded {
        // Neither the blocking result nor the join failure reaches the actor.
        // Only the receipt captured before publication survives.
        store.panic_after_presentation_append_for_tests();
    }
    service.use_transcript_effect_adapter();
    for marker in ["**LOSTACKFIRST**", "**LOSTACKSECOND**"] {
        service
            .append_agent_assistant_content_to_terminal_buffer("%1", marker, markdown)
            .unwrap();
    }
    let effects = service
        .drain_transcript_persistence_transition()
        .side_effects;
    let expected: Vec<_> = effects
        .iter()
        .filter_map(|effect| match effect {
            RuntimeSideEffect::PersistPresentationEntries {
                path: destination,
                attempt,
                entries,
                ..
            } if destination == &path => {
                assert_eq!(entries.len(), 1);
                Some((*attempt, entries[0].clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(expected.len(), 2);
    service
        .apply_pane_resize_completion_event("%1", Size::new(40, 24).unwrap())
        .unwrap();
    let lineage = service.agent_pane_screen_lineage("%1", &conversation);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let config = AsyncRuntimeSideEffectServiceConfig {
            max_polls: 1,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        };
        // Actor construction schedules a saved-session retention pass. Let
        // the normal writer settle startup work before submitting this batch.
        let startup = run_async_persistence_side_effect_service(&handle, config, |_, _| false)
            .await
            .unwrap();
        assert_eq!(startup.failed, 0);
        handle.queue_runtime_side_effects(effects).await.unwrap();
        let (send, lost) = tokio::sync::oneshot::channel();
        let report = run_persistence_with_withheld_ack_for_tests(
            &handle,
            config,
            WithheldPersistenceAck::Presentation,
            send,
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!(
            (report.drained, report.completed, report.failed),
            if recorded { (2, 0, 1) } else { (2, 1, 0) }
        );
        assert_eq!((report.submitted_events, report.applied_events), (0, 0));
        let PersistenceEvent::TranscriptClaim { outcome, .. } = lost.await.unwrap() else {
            panic!("expected an authenticated presentation batch");
        };
        let (conversation_id, destination, attempts, entries, bytes) = match *outcome {
            PersistenceEvent::PresentationCompleted {
                conversation_id,
                path,
                attempts,
                entries,
                bytes,
            } if !recorded => (conversation_id, path, attempts, entries, bytes),
            PersistenceEvent::PresentationFailed {
                conversation_id,
                path,
                attempts,
                entries,
                evidence: Some(_),
                stage: crate::runtime::PresentationAppendFailureStage::Uncertain,
                ..
            } if recorded => {
                let bytes = expected
                    .iter()
                    .enumerate()
                    .map(|(offset, (_, row))| {
                        let mut row = row.normalized_for_agent_log_wrap();
                        row.sequence = 2 + offset as u64;
                        row.encode_for_tests().unwrap().len() + 1
                    })
                    .sum();
                (conversation_id, path, attempts, entries, bytes)
            }
            other => panic!("unexpected withheld outcome: {other:?}"),
        };
        assert_eq!(conversation_id, conversation);
        assert_eq!(destination, path);
        assert_eq!(
            attempts,
            expected
                .iter()
                .map(|(attempt, _)| *attempt)
                .collect::<Vec<_>>()
        );
        assert_eq!(entries, expected.len());
        let committed = std::fs::read(&path).unwrap();
        let compressed = if recorded {
            // With this threshold the recorded writer compacts the old prefix
            // before issuing the next batch, but not the new batch itself.
            assert_eq!(committed.len(), bytes);
            Some(std::fs::read(&archive).unwrap())
        } else {
            assert!(committed.starts_with(&prefix));
            assert_eq!(committed.len() - prefix.len(), bytes);
            None
        };
        assert!(!pending_record.try_exists().unwrap());
        let frontier = std::fs::read(&index).unwrap();
        let replay = store.inspect_presentation(&conversation).unwrap();
        assert_eq!(replay.len(), 3);
        assert_eq!(replay[0].source_text.as_deref(), Some("**DURABLEPREFIX**"));
        for (((_, original), actual), sequence) in expected.iter().zip(&replay[1..]).zip(2..=3) {
            let mut normalized = original.normalized_for_agent_log_wrap();
            normalized.sequence = sequence;
            assert_eq!(&normalized, actual);
        }

        let replacement = run_async_persistence_side_effect_service(&handle, config, |_, _| false)
            .await
            .unwrap();
        assert_eq!(
            (
                replacement.drained,
                replacement.completed,
                replacement.failed
            ),
            (0, 0, 0)
        );
        assert_eq!(replacement.submitted_events, 0);
        crate::host::async_runtime::client::run_agent_presentation_resize_worker(
            &handle,
            "%1".into(),
            None,
        )
        .await;
        assert_eq!(std::fs::read(&path).unwrap(), committed);
        assert_eq!(std::fs::read(&index).unwrap(), frontier);
        if let Some(compressed) = compressed {
            assert_eq!(std::fs::read(&archive).unwrap(), compressed);
        }
        assert!(!pending_record.try_exists().unwrap());
        handle.shutdown().await.unwrap();
    };
    let ((), mut exit) = tokio::join!(Box::pin(client), Box::pin(actor.run()));
    // Recovery must actually release reconstruction, not just keep the old
    // visible screen intact while leaving the destination permanently busy.
    assert!(
        exit.service
            .agent_pane_screen_lineage("%1", &conversation)
            .unwrap()
            > lineage.unwrap()
    );
    assert!(
        exit.service
            .failed_static_presentation_rows_for_tests()
            .next()
            .is_none()
    );
    for (attempt, row) in expected {
        assert!(
            !exit
                .service
                .retains_in_flight_static_presentation_for_tests(attempt, &row, &path)
        );
    }
    assert!(
        exit.service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .is_none()
    );
    assert!(
        exit.service
            .claim_resize_presentation_index_recovery("%1")
            .is_none()
    );
    let text = exit
        .service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    for marker in ["DURABLEPREFIX", "LOSTACKFIRST", "LOSTACKSECOND"] {
        assert_eq!(text.matches(marker).count(), 1, "{text}");
    }
    if recorded {
        use crate::host::terminal::{CopyMode, CopySelectionFormat};
        use mez_mux::copy::CopyPosition;
        let screen = exit.service.agent_pane_screen("%1").unwrap();
        let mut copy = CopyMode::from_screen(screen, 18).unwrap();
        copy.set_agent_surface(true);
        let last = copy.line_count() - 1;
        let column = unicode_width::UnicodeWidthStr::width(copy.lines()[last].as_str());
        copy.select_range(
            CopyPosition { line: 0, column: 0 },
            CopyPosition { line: last, column },
        )
        .unwrap();
        let source = copy
            .copy_selection_with_format(CopySelectionFormat::Source)
            .unwrap();
        assert_eq!(
            source,
            "**DURABLEPREFIX**\n**LOSTACKFIRST**\n**LOSTACKSECOND**"
        );
        let rendered = copy.copy_selection().unwrap();
        for marker in ["DURABLEPREFIX", "LOSTACKFIRST", "LOSTACKSECOND"] {
            assert_eq!(rendered.matches(marker).count(), 1, "{rendered}");
        }
        let reopened = AgentTranscriptStore::new(&root)
            .inspect_presentation(&conversation)
            .unwrap();
        assert_eq!(
            reopened
                .iter()
                .map(|entry| entry.source_text.as_deref().unwrap())
                .collect::<Vec<_>>()
                .join("\n"),
            source
        );
    }
    drop(exit);
    std::fs::remove_dir_all(root).unwrap();
}

async fn assert_presentation_commit_requires_ack(unknown_outcome: bool) {
    use crate::runtime::{PersistenceEvent, PresentationAppendFailureStage};

    let root = std::env::temp_dir().join(format!(
        "mez-presentation-held-ack-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_service_with_event_log();
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "DURABLEPREFIX")
        .unwrap();
    service.use_transcript_effect_adapter();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "HELDACKTAIL")
        .unwrap();
    let effect = service
        .drain_transcript_persistence_transition()
        .side_effects
        .into_iter()
        .find(|effect| matches!(effect, RuntimeSideEffect::PersistPresentationEntries { .. }))
        .unwrap();
    let RuntimeSideEffect::PersistPresentationEntries {
        path,
        attempt,
        entries,
        ..
    } = &effect
    else {
        unreachable!();
    };
    let (path, attempt, entries) = (path.clone(), *attempt, entries.clone());
    assert_eq!(entries.len(), 1);
    service
        .apply_pane_resize_completion_event("%1", Size::new(40, 24).unwrap())
        .unwrap();
    let lineage = service.agent_pane_screen_lineage("%1", &conversation);

    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        super::super::actor_fixture::settle_startup_retention(&handle).await;
        handle
            .queue_runtime_side_effects(vec![effect])
            .await
            .unwrap();
        let mut offered = handle.drain_persistence_attempts(1).await.unwrap();
        let (
            RuntimeSideEffect::PersistPresentationEntries {
                entries: issued, ..
            },
            Some(witness),
        ) = offered.pop().expect("original presentation writer offer")
        else {
            panic!("expected a witnessed presentation append");
        };
        assert_eq!(issued, entries);
        // Use the same physical append as the ordered worker, but retain the
        // result here so the actor cannot infer completion from the disk image.
        let bytes = store
            .append_presentation_many_guarded_async(&issued, Some(witness.physical))
            .await
            .unwrap();
        let committed = std::fs::read(&path).unwrap();
        let replay = store.inspect_presentation(&conversation).unwrap();
        assert_eq!(replay.len(), 2);
        assert_eq!(replay[1].source_text.as_deref(), Some("HELDACKTAIL"));

        let witnessed = |outcome| PersistenceEvent::TranscriptClaim {
            claim_id: witness.claim_id,
            attempt: Some(witness.occurrence.clone()),
            outcome: Box::new(outcome),
        };
        let completion = |count| {
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::Persistence(witnessed(
                crate::runtime::PersistenceEvent::PresentationCompleted {
                    conversation_id: conversation.clone(),
                    path: path.clone(),
                    attempts: vec![attempt],
                    entries: count,
                    bytes,
                },
            )));
            batch
        };
        assert!(
            handle
                .take_agent_presentation_resize_work("%1".into())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            handle
                .submit_runtime_events(completion(2))
                .await
                .unwrap()
                .applied,
            0
        );
        assert!(
            handle
                .take_agent_presentation_resize_work("%1".into())
                .await
                .unwrap()
                .is_none()
        );
        if unknown_outcome {
            // Model the callback after loss of the writer's assignment and
            // commit evidence, even though the original append reached disk.
            let mut failure = RuntimeEventBatch::new();
            failure.push(RuntimeEvent::Persistence(witnessed(
                crate::runtime::PersistenceEvent::PresentationFailed {
                    conversation_id: conversation.clone(),
                    path: path.clone(),
                    attempts: vec![attempt],
                    entries: entries.len(),
                    stage: PresentationAppendFailureStage::Uncertain,
                    evidence: None,
                    error: "fixture: writer outcome unavailable".into(),
                },
            )));
            assert_eq!(
                handle.submit_runtime_events(failure).await.unwrap().applied,
                1
            );
        }
        assert_eq!(
            handle
                .submit_runtime_events(completion(1))
                .await
                .unwrap()
                .applied,
            usize::from(!unknown_outcome)
        );
        assert_eq!(
            handle
                .submit_runtime_events(completion(1))
                .await
                .unwrap()
                .applied,
            0
        );
        crate::host::async_runtime::client::run_agent_presentation_resize_worker(
            &handle,
            "%1".into(),
            None,
        )
        .await;
        assert_eq!(std::fs::read(&path).unwrap(), committed);
        handle.shutdown().await.unwrap();
    };
    let ((), exit) = tokio::join!(client, actor.run());
    let final_lineage = exit.service.agent_pane_screen_lineage("%1", &conversation);
    if unknown_outcome {
        assert_eq!(final_lineage, lineage);
        assert!(exit.service.ordinary_presentation_write_failed("%1"));
        assert!(
            exit.service
                .failed_static_presentation_index_for_tests(attempt)
                .is_none()
        );
        let mut retained = exit.service.failed_static_presentation_rows_for_tests();
        let (row, destination, stage) = retained.next().unwrap();
        assert_eq!(row, &entries[0]);
        assert_eq!(destination, path);
        assert_eq!(stage, PresentationAppendFailureStage::Uncertain);
        assert!(retained.next().is_none());
    } else {
        assert!(final_lineage > lineage);
    }
    let text = exit
        .service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(text.matches("HELDACKTAIL").count(), 1, "{text}");
    drop(exit);
    std::fs::remove_dir_all(root).unwrap();
}

/// The ordered worker must carry the live screen owner across coalescing and
/// failure so an older durable prefix cannot replace the accepted output.
#[tokio::test(flavor = "current_thread")]
async fn async_failed_presentation_batch_fences_live_resize() {
    Box::pin(assert_failed_presentation_batch_fences_live_resize(
        PresentationWriteFault::BeforeWrite,
    ))
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn async_recorded_presentation_prewrite_refusal_fences_live_resize() {
    Box::pin(assert_failed_presentation_batch_fences_live_resize(
        PresentationWriteFault::RecordedIndexTooLarge,
    ))
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn async_uncertain_presentation_batch_fences_live_resize() {
    Box::pin(assert_failed_presentation_batch_fences_live_resize(
        PresentationWriteFault::AfterWrite,
    ))
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn async_presentation_batch_refuses_mismatched_destination() {
    Box::pin(assert_failed_presentation_batch_fences_live_resize(
        PresentationWriteFault::DifferentStore,
    ))
    .await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PresentationWriteFault {
    BeforeWrite,
    RecordedIndexTooLarge,
    AfterWrite,
    TornWrite,
    LostWorkerResult,
    DifferentStore,
}

#[tokio::test(flavor = "current_thread")]
async fn async_presentation_worker_join_failure_retains_committed_batch() {
    Box::pin(assert_failed_presentation_batch_fences_live_resize(
        PresentationWriteFault::LostWorkerResult,
    ))
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn async_torn_presentation_batch_retains_both_rows_and_fences_resize() {
    Box::pin(assert_failed_presentation_batch_fences_live_resize(
        PresentationWriteFault::TornWrite,
    ))
    .await;
}

async fn assert_failed_presentation_batch_fences_live_resize(fault: PresentationWriteFault) {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;

    let after_write = fault == PresentationWriteFault::AfterWrite;
    let torn_write = fault == PresentationWriteFault::TornWrite;
    let lost_worker_result = fault == PresentationWriteFault::LostWorkerResult;
    let oversized_index = fault == PresentationWriteFault::RecordedIndexTooLarge;
    let assigned = after_write || torn_write;
    let uncertain = assigned || lost_worker_result;
    let root = std::env::temp_dir().join(format!(
        "mez-presentation-failure-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    std::fs::create_dir(&root).unwrap();
    let store = AgentTranscriptStore::new(root.clone());
    let store = if oversized_index {
        store.with_recorded_presentation_for_tests()
    } else {
        store
    };
    let mut service = test_service_with_event_log();
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "DURABLEPREFIX")
        .unwrap();
    let path = store.presentation_path(&conversation).unwrap();
    let prefix_bytes = std::fs::read(&path).unwrap();
    let original_metadata = std::fs::metadata(&path).unwrap();
    let other_store = AgentTranscriptStore::new(root.join("other-store"));
    let other_path = other_store.presentation_path(&conversation).unwrap();
    let backup = root.join("prefix-backup");
    // Obstruct index publication only after the rows have been written.
    let index_staging = path.with_file_name("presentation-index.tsv.pending");
    if after_write {
        std::fs::create_dir(&index_staging).unwrap();
    } else if fault == PresentationWriteFault::BeforeWrite {
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
    }
    let index_path = path.with_file_name("presentation-index.tsv");
    let healthy_index = std::fs::read(&index_path).unwrap();
    if oversized_index {
        let mut index = healthy_index.clone();
        index.resize(129, b' ');
        std::fs::write(&index_path, index).unwrap();
    }
    let original_index = std::fs::read(&index_path).unwrap();
    if torn_write {
        store.tear_next_presentation_batch_for_tests();
    } else if lost_worker_result {
        store.panic_after_presentation_append_for_tests();
    }
    service.use_transcript_effect_adapter();
    for text in ["FIRSTTAIL", "SECONDTAIL"] {
        service
            .append_agent_assistant_text_to_terminal_buffer("%1", text)
            .unwrap();
    }
    let mut effects = service
        .drain_transcript_persistence_transition()
        .side_effects;
    let expected_torn_batch = torn_write.then(|| {
        effects
            .iter()
            .filter_map(|effect| match effect {
                RuntimeSideEffect::PersistPresentationEntries { entries, .. } => Some(entries),
                _ => None,
            })
            .flatten()
            .zip(2..=3)
            .map(|(entry, sequence)| {
                let mut row = entry.normalized_for_agent_log_wrap();
                row.sequence = sequence;
                row.encode_for_tests().unwrap() + "\n"
            })
            .collect::<String>()
    });
    let ordered_attempts: Vec<_> = effects
        .iter()
        .filter_map(|effect| match effect {
            RuntimeSideEffect::PersistPresentationEntries {
                path: destination,
                attempt,
                ..
            } if destination == &path => Some(*attempt),
            _ => None,
        })
        .collect();
    assert_eq!(
        effects
            .iter()
            .filter(|effect| matches!(
                effect,
                RuntimeSideEffect::PersistPresentationEntries { path: destination, .. }
                    if destination == &path
            ))
            .count(),
        2
    );
    if fault == PresentationWriteFault::DifferentStore {
        // The service has already enrolled both original attempts. Change
        // only the worker's store, not the named path, entries, or attempts.
        for effect in &mut effects {
            if let RuntimeSideEffect::PersistPresentationEntries {
                store: destination,
                path: queued_path,
                ..
            } = effect
                && *queued_path == path
            {
                *destination = other_store.clone();
            }
        }
    }
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        super::super::actor_fixture::settle_startup_retention(&handle).await;
        handle.queue_runtime_side_effects(effects).await.unwrap();
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                drain_limit: 64,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        )
        .await
        .unwrap();
        handle.shutdown().await.unwrap();
        report
    };
    let (report, mut exit) = tokio::join!(client, actor.run());
    if after_write {
        std::fs::remove_dir(&index_staging).unwrap();
    } else if fault == PresentationWriteFault::BeforeWrite {
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
    }
    let original_bytes = std::fs::read(&path).unwrap();
    let other_exists = other_path.try_exists().unwrap();
    let mut durable = store.inspect_presentation(&conversation);
    let expected_stage = if uncertain { "uncertain" } else { "not_issued" };
    let failures: Vec<_> = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::SessionView)
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).ok())
        .filter(|event| {
            event["worker"] == "async-persistence"
                && event["target"] == "transcript"
                && event["state"] == "failed"
                && event["conversation_id"] == conversation.as_str()
                && event["path"] == path.to_str().unwrap()
        })
        .collect();
    let screen_fenced = exit.service.ordinary_presentation_write_failed("%1");
    exit.service
        .apply_pane_resize_completion_event("%1", Size::new(40, 24).unwrap())
        .unwrap();
    let work = exit
        .service
        .take_agent_presentation_resize_work("%1")
        .unwrap();
    let visible = exit
        .service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    if torn_write || lost_worker_result {
        assert!(
            exit.service
                .claim_resize_presentation_index_recovery("%1")
                .is_none()
        );
        assert_eq!(std::fs::read(&path).unwrap(), original_bytes);
        let frontier = std::fs::read(&index_path).unwrap();
        if lost_worker_result {
            assert_eq!(frontier, b"mez-presentation-frontier/1\t3\n");
        } else {
            assert_eq!(frontier, original_index);
        }
    }
    if oversized_index {
        assert_eq!(std::fs::read(&index_path).unwrap(), original_index);
        assert!(
            durable.is_err(),
            "a damaged sealed index must refuse replay"
        );
        let Some(crate::runtime::PresentationIndexRecoveryClaim::Ready(work)) =
            exit.service.claim_resize_presentation_index_recovery("%1")
        else {
            panic!("expected original unissued custody")
        };
        assert!(work.execute().is_none());
        assert_eq!(std::fs::read(&path).unwrap(), prefix_bytes);
        assert_eq!(std::fs::read(&index_path).unwrap(), original_index);
        std::fs::write(&index_path, healthy_index).unwrap();
        durable = store.inspect_presentation(&conversation);
        assert!(
            !path
                .with_file_name("presentation-append.pending")
                .try_exists()
                .unwrap()
        );
        assert!(
            exit.service
                .claim_resize_presentation_index_recovery("%1")
                .is_none()
        );
    }
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        !other_exists,
        "presentation was written to the mismatched store"
    );
    if !uncertain {
        assert_eq!(original_bytes, prefix_bytes);
    }
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0]["append_stage"], expected_stage);
    assert_eq!(failures[0]["entries"], 2);
    if oversized_index {
        assert_eq!(
            failures[0]["error"],
            "recorded presentation index exceeds the observation bound"
        );
    }
    let expected_failure = if assigned {
        let appended = original_bytes
            .strip_prefix(prefix_bytes.as_slice())
            .unwrap();
        let encoded = if let Some(expected) = &expected_torn_batch {
            let first_end = expected
                .as_bytes()
                .iter()
                .position(|byte| *byte == b'\n')
                .unwrap();
            assert_eq!(appended, &expected.as_bytes()[..first_end + 2]);
            expected.as_bytes()
        } else {
            appended
        };
        crate::runtime::PresentationAppendFailureStage::UncertainWithAssignment {
            first: 2,
            last: 3,
            placement: Some(mez_transcript_store::store::PresentationAppendPlacement {
                device: original_metadata.dev(),
                inode: original_metadata.ino(),
                tail_offset: original_metadata.len(),
                encoded_bytes: encoded.len(),
                encoded_sha256: Sha256::digest(encoded).into(),
            }),
        }
    } else if lost_worker_result {
        assert!(failures[0]["error"].as_str().is_some_and(|error| {
            error.contains("presentation persistence worker join failed")
                && error.contains("injected presentation worker panic after successful append")
        }));
        crate::runtime::PresentationAppendFailureStage::Uncertain
    } else {
        crate::runtime::PresentationAppendFailureStage::NotIssued
    };
    let retained: Vec<_> = exit
        .service
        .failed_static_presentation_rows_for_tests()
        .collect();
    assert_eq!(retained.len(), 2);
    for ((row, destination, failure), source) in
        retained.into_iter().zip(["FIRSTTAIL", "SECONDTAIL"])
    {
        assert_eq!(row.source_text.as_deref(), Some(source));
        assert_eq!(row.conversation_id, conversation);
        assert_eq!(destination, path);
        assert_eq!(failure, expected_failure);
    }
    let batches: Vec<_> = exit
        .service
        .failed_static_presentation_batches_for_tests()
        .collect();
    assert_eq!(batches.len(), ordered_attempts.len());
    let index = exit
        .service
        .failed_static_presentation_index_for_tests(ordered_attempts[0]);
    assert_eq!(index.is_some(), after_write);
    for (attempt, membership) in batches {
        assert!(ordered_attempts.contains(&attempt));
        assert_eq!(membership, Some(ordered_attempts.as_slice()));
        assert_eq!(
            exit.service
                .failed_static_presentation_index_for_tests(attempt),
            index
        );
    }
    assert_eq!(
        failures[0]["assigned_sequences"],
        if assigned {
            serde_json::json!([2, 3])
        } else {
            serde_json::Value::Null
        }
    );
    if fault == PresentationWriteFault::DifferentStore {
        assert_eq!(
            failures[0]["error"],
            "ordinary presentation write target changed"
        );
    }
    assert!(
        screen_fenced,
        "the actor must accept the coalesced failure, not just leave writes pending"
    );
    assert_eq!(
        report.failed, 1,
        "the adjacent writes coalesced before failure"
    );
    if torn_write {
        assert!(durable.is_err(), "a torn row cannot be replayed");
    } else {
        let durable = durable.unwrap();
        let sources: Vec<_> = durable
            .iter()
            .map(|row| row.source_text.as_deref())
            .collect();
        let expected: &[_] = if after_write || lost_worker_result {
            &[Some("DURABLEPREFIX"), Some("FIRSTTAIL"), Some("SECONDTAIL")]
        } else {
            &[Some("DURABLEPREFIX")]
        };
        assert_eq!(sources, expected);
    }
    assert!(work.is_none(), "failed batch must fence canonical replay");
    for marker in ["DURABLEPREFIX", "FIRSTTAIL", "SECONDTAIL"] {
        assert_eq!(visible.matches(marker).count(), 1, "{visible}");
    }
}

/// Join the real resize worker against the actor. Refusal must keep custody,
/// and merely calling the worker again must not retry an exhausted batch.
#[tokio::test(flavor = "current_thread")]
async fn async_presentation_batch_resize_settles_index_without_reappend() {
    Box::pin(assert_presentation_batch_resize_settles_without_reappend(
        false, false,
    ))
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn async_presentation_batch_resize_settles_record_without_reappend() {
    Box::pin(assert_presentation_batch_resize_settles_without_reappend(
        true, false,
    ))
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn recorded_presentation_poll_settles_parked_successor_without_resize() {
    let root = std::env::temp_dir().join(format!(
        "mez-parked-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    let store = AgentTranscriptStore::new(&root)
        .with_recorded_presentation()
        .unwrap();
    let mut service = test_service_with_event_log();
    service.set_agent_transcript_store(store.clone());
    let cid = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "BASE")
        .unwrap();
    let path = store.presentation_path(&cid).unwrap();
    let index = path.with_file_name("presentation-index.tsv");
    let healthy = std::fs::read(&index).unwrap();
    std::fs::write(&index, [b' '; 129]).unwrap();
    service.use_transcript_effect_adapter();
    for marker in ["ONE", "TWO"] {
        service
            .append_agent_assistant_text_to_terminal_buffer("%1", marker)
            .unwrap();
    }
    let effects = service
        .drain_transcript_persistence_transition()
        .side_effects;
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        super::super::actor_fixture::settle_startup_retention(&handle).await;
        handle.queue_runtime_side_effects(effects).await.unwrap();
        let config = AsyncRuntimeSideEffectServiceConfig {
            max_polls: 1,
            drain_limit: 1,
            idle_interval: Duration::from_millis(5),
        };
        for _ in 0..2 {
            let report = run_async_persistence_side_effect_service(&handle, config, |_, _| false)
                .await
                .unwrap();
            assert_eq!(report.failed, 1);
        }
        let repair = async {
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert_eq!(std::fs::read(&index).unwrap(), [b' '; 129]);
            std::fs::write(&index, healthy).unwrap();
        };
        let writer = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 200,
                ..config
            },
            |_, _| false,
        );
        let (result, ()) = tokio::join!(Box::pin(writer), repair);
        result.unwrap();
        handle.shutdown().await.unwrap();
    };
    let ((), exit) = tokio::join!(Box::pin(client), Box::pin(actor.run()));
    let rows = AgentTranscriptStore::new(&root)
        .inspect_presentation(&cid)
        .unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| r.source_text.as_deref())
            .collect::<Vec<_>>(),
        [Some("BASE"), Some("ONE"), Some("TWO")]
    );
    assert!(!exit.service.ordinary_presentation_write_failed("%1"));
}

#[tokio::test(flavor = "current_thread")]
async fn async_presentation_batch_resize_repairs_torn_record_without_reappend() {
    Box::pin(assert_presentation_batch_resize_settles_without_reappend(
        true, true,
    ))
    .await;
}

async fn assert_presentation_batch_resize_settles_without_reappend(recorded: bool, torn: bool) {
    use crate::host::async_runtime::client::run_agent_presentation_resize_worker;

    for (coalesced, repaired) in [(false, false), (false, true), (true, false), (true, true)] {
        if torn && !repaired {
            continue;
        }
        let root = std::env::temp_dir().join(format!(
            "mez-resize-settle-{}",
            crate::storage::token_usage::new_token_usage_event_id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let store = if recorded {
            store.with_recorded_presentation().unwrap()
        } else {
            store
        };
        let mut service = test_service_with_event_log();
        service.set_agent_transcript_store(store.clone());
        let conversation = service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap()
            .session_id
            .clone();
        service
            .append_agent_assistant_text_to_terminal_buffer("%1", "PREFIX")
            .unwrap();
        let tail = store.presentation_path(&conversation).unwrap();
        let index = tail.with_file_name("presentation-index.tsv");
        let obstruction = index.with_extension("tsv.pending");
        let pending_record = tail.with_file_name("presentation-append.pending");
        let stale = std::fs::read(&index).unwrap();
        let prefix = std::fs::read(&tail).unwrap();
        if torn {
            store.tear_next_presentation_batch_for_tests();
        } else {
            std::fs::create_dir(&obstruction).unwrap();
        }
        let markers: &[_] = if coalesced {
            service.use_transcript_effect_adapter();
            &["FIRSTTAIL", "SECONDTAIL"]
        } else {
            &["RECOVEREDTAIL"]
        };
        for marker in markers {
            service
                .append_agent_assistant_text_to_terminal_buffer("%1", marker)
                .unwrap();
        }
        let effects = service
            .drain_transcript_persistence_transition()
            .side_effects;
        let attempts: Vec<_> = effects
            .iter()
            .filter_map(|effect| match effect {
                RuntimeSideEffect::PersistPresentationEntries { attempt, .. } => Some(*attempt),
                _ => None,
            })
            .collect();
        assert_eq!(attempts.len(), if coalesced { 2 } else { 0 });
        assert!(
            service
                .apply_pane_resize_completion_event("%1", Size::new(40, 24).unwrap())
                .unwrap()
        );
        assert!(
            service
                .take_agent_presentation_resize_work("%1")
                .unwrap()
                .is_none()
        );
        let resized_lineage = service
            .agent_pane_screen_lineage("%1", &conversation)
            .unwrap();

        let expected_repaired_tail = torn.then(|| {
            let mut rows = if coalesced {
                effects
                    .iter()
                    .filter_map(|effect| match effect {
                        RuntimeSideEffect::PersistPresentationEntries { entries, .. } => {
                            Some(entries)
                        }
                        _ => None,
                    })
                    .flatten()
                    .cloned()
                    .collect::<Vec<_>>()
            } else {
                service
                    .failed_static_presentation_rows_for_tests()
                    .map(|(row, destination, _)| {
                        assert_eq!(destination, tail.as_path());
                        row.clone()
                    })
                    .collect()
            };
            assert_eq!(rows.len(), markers.len());
            let mut expected = prefix.clone();
            for (offset, row) in rows.drain(..).enumerate() {
                let mut row = row.normalized_for_agent_log_wrap();
                row.sequence = offset as u64 + 2;
                expected.extend_from_slice(row.encode_for_tests().unwrap().as_bytes());
                expected.push(b'\n');
            }
            expected
        });
        let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
            .build()
            .unwrap();
        let client = async {
            if coalesced {
                super::super::actor_fixture::settle_startup_retention(&handle).await;
                handle.queue_runtime_side_effects(effects).await.unwrap();
                let report = run_async_persistence_side_effect_service(
                    &handle,
                    AsyncRuntimeSideEffectServiceConfig {
                        max_polls: 1,
                        drain_limit: 64,
                        idle_interval: Duration::from_millis(1),
                    },
                    |_, _| false,
                )
                .await
                .unwrap();
                assert_eq!(report.failed, 1, "both writes must coalesce before failure");
                assert!(report.applied_events > 0);
            }
            assert_eq!(std::fs::read(&index).unwrap(), stale);
            let retained_record = recorded.then(|| std::fs::read(&pending_record).unwrap());
            assert!(
                handle
                    .take_agent_presentation_resize_work("%1".into())
                    .await
                    .unwrap()
                    .is_none()
            );
            let original = std::fs::read(&tail).unwrap();
            if torn {
                assert!(original.starts_with(&prefix));
                assert!(original.len() > prefix.len());
                assert!(!original.ends_with(b"\n"));
                assert!(store.inspect_presentation(&conversation).is_err());
            } else if repaired {
                std::fs::remove_dir(&obstruction).unwrap();
            }
            run_agent_presentation_resize_worker(&handle, "%1".into(), None).await;
            if !repaired {
                assert_eq!(std::fs::read(&index).unwrap(), stale);
                std::fs::remove_dir(&obstruction).unwrap();
            }
            let after_first = std::fs::read(&tail).unwrap();
            run_agent_presentation_resize_worker(&handle, "%1".into(), None).await;
            assert_eq!(std::fs::read(&tail).unwrap(), after_first);
            if recorded && !repaired {
                assert_eq!(
                    std::fs::read(&pending_record).unwrap(),
                    retained_record.unwrap()
                );
            } else {
                assert!(!pending_record.exists());
            }
            handle.shutdown().await.unwrap();
            original
        };
        let (original, mut exit) = tokio::join!(Box::pin(client), Box::pin(actor.run()));
        let actual = std::fs::read(&tail).unwrap();
        let frontier = std::fs::read(&index).unwrap();
        let durable = store.inspect_presentation(&conversation).unwrap();
        std::fs::remove_dir_all(&root).unwrap();

        if let Some(expected) = expected_repaired_tail {
            assert!(actual.starts_with(&original));
            assert!(actual.len() > original.len());
            assert_eq!(actual, expected);
        } else {
            assert_eq!(actual, original);
        }
        let recovered_frontier = format!("mez-presentation-frontier/1\t{}\n", markers.len() + 1);
        assert_eq!(
            frontier,
            if repaired {
                recovered_frontier.as_bytes()
            } else {
                &stale
            }
        );
        assert_eq!(
            exit.service.ordinary_presentation_write_failed("%1"),
            !repaired
        );
        assert_eq!(
            exit.service
                .failed_static_presentation_rows_for_tests()
                .count(),
            if repaired { 0 } else { markers.len() }
        );
        if coalesced && !repaired {
            assert_eq!(
                exit.service
                    .failed_static_presentation_batches_for_tests()
                    .collect::<Vec<_>>(),
                attempts
                    .iter()
                    .map(|attempt| (*attempt, Some(attempts.as_slice())))
                    .collect::<Vec<_>>(),
            );
        }
        let final_lineage = exit
            .service
            .agent_pane_screen_lineage("%1", &conversation)
            .unwrap();
        assert_eq!(final_lineage > resized_lineage, repaired);
        assert_eq!(
            durable
                .iter()
                .map(|row| row.source_text.as_deref())
                .collect::<Vec<_>>(),
            std::iter::once(Some("PREFIX"))
                .chain(markers.iter().copied().map(Some))
                .collect::<Vec<_>>()
        );
        let visible = exit
            .service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n");
        for marker in markers {
            assert_eq!(visible.matches(*marker).count(), 1, "{visible}");
        }
        assert!(
            exit.service
                .take_agent_presentation_resize_work("%1")
                .unwrap()
                .is_none()
        );
    }
}

/// A consumed resize dispatch waits for actual slot retirement, including
/// when the preceding recovery is dropped without a durable result.
#[tokio::test(flavor = "current_thread")]
async fn async_presentation_batch_resize_waits_for_recovery_slot() {
    use crate::host::async_runtime::client::run_agent_presentation_resize_worker;
    use crate::runtime::PresentationIndexRecoveryClaim;

    for complete_first in [false, true] {
        let root = std::env::temp_dir().join(format!(
            "mez-resize-contended-{}",
            crate::storage::token_usage::new_token_usage_event_id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let mut service = test_service_with_event_log();
        let primary = service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        let second = service
            .session_mut_for_tests()
            .split_active_pane(&primary, SplitDirection::Vertical)
            .unwrap();
        service.set_agent_transcript_store(store.clone());
        let panes = ["%1", second.as_str()];
        let histories = panes.map(|pane| {
            let conversation = service
                .agent_shell_store_mut()
                .enter_or_resume(pane)
                .unwrap()
                .session_id
                .clone();
            service
                .append_agent_assistant_text_to_terminal_buffer(pane, "PREFIX")
                .unwrap();
            let tail = store.presentation_path(&conversation).unwrap();
            let index = tail.with_file_name("presentation-index.tsv");
            let obstruction = index.with_extension("tsv.pending");
            std::fs::create_dir(&obstruction).unwrap();
            service
                .append_agent_assistant_text_to_terminal_buffer(pane, "RETAINEDTAIL")
                .unwrap();
            assert!(service.ordinary_presentation_write_failed(pane));
            assert!(
                service
                    .apply_pane_resize_completion_event(pane, Size::new(32, 24).unwrap())
                    .unwrap()
            );
            std::fs::remove_dir(&obstruction).unwrap();
            let bytes = std::fs::read(&tail).unwrap();
            let lineage = service
                .agent_pane_screen_lineage(pane, &conversation)
                .unwrap();
            (conversation, tail, index, bytes, lineage)
        });
        let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
            .build()
            .unwrap();
        let client = async {
            let Some(PresentationIndexRecoveryClaim::Ready(first)) = handle
                .claim_resize_presentation_index_recovery(panes[0].into())
                .await
                .unwrap()
            else {
                panic!("first pane did not reserve the recovery slot");
            };
            let (waiting, reached_slot) = tokio::sync::oneshot::channel();
            let worker =
                run_agent_presentation_resize_worker(&handle, panes[1].into(), Some(waiting));
            let release = async {
                reached_slot
                    .await
                    .expect("second pane must wait on the occupied slot");
                assert_eq!(
                    std::fs::read(&histories[1].2).unwrap(),
                    b"mez-presentation-frontier/1\t1\n"
                );
                if complete_first {
                    let completion = tokio::task::spawn_blocking(move || first.execute())
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(
                        handle
                            .adopt_resize_presentation_index_recovery(completion)
                            .await
                            .unwrap()
                    );
                } else {
                    drop(first);
                }
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(worker, release);
            })
            .await
            .unwrap();
            // Running A's worker cannot repeat its already-issued attempt.
            run_agent_presentation_resize_worker(&handle, panes[0].into(), None).await;
            handle.shutdown().await.unwrap();
        };
        let ((), exit) = tokio::join!(client, actor.run());
        for (i, (conversation, tail, index, bytes, lineage)) in histories.into_iter().enumerate() {
            let settled = i == 1 || complete_first;
            assert_eq!(std::fs::read(tail).unwrap(), bytes);
            assert_eq!(
                std::fs::read_to_string(index).unwrap(),
                format!(
                    "mez-presentation-frontier/1\t{}\n",
                    if settled { 2 } else { 1 }
                )
            );
            assert_eq!(
                exit.service.ordinary_presentation_write_failed(panes[i]),
                !settled
            );
            assert_eq!(
                exit.service
                    .agent_pane_screen_lineage(panes[i], &conversation)
                    .unwrap()
                    > lineage,
                settled
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// Two pending resizes can share the same failed physical batch. Once one
/// claim settles it, both panes need fresh projection work, not another write.
#[tokio::test(flavor = "current_thread")]
async fn async_presentation_batch_resize_wakes_shared_destination() {
    use crate::host::async_runtime::client::run_agent_presentation_resize_worker;
    use crate::runtime::PresentationIndexRecoveryClaim;

    let root = std::env::temp_dir().join(format!(
        "mez-resize-shared-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_service_with_event_log();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let second = service
        .session_mut_for_tests()
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .agent_shell_store_mut()
        .enter_or_resume(second.as_str())
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation(second.as_str(), &conversation, 0)
        .unwrap();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "PREFIX")
        .unwrap();
    let tail = store.presentation_path(&conversation).unwrap();
    let index = tail.with_file_name("presentation-index.tsv");
    let obstruction = index.with_extension("tsv.pending");
    std::fs::create_dir(&obstruction).unwrap();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "RETAINEDTAIL")
        .unwrap();
    std::fs::remove_dir(&obstruction).unwrap();
    // Both live panes see the same history; only the first owns the failed row.
    let screen = service.agent_pane_screen("%1").unwrap().clone();
    service.set_agent_pane_screen(second.as_str(), &conversation, screen);
    let panes = ["%1", second.as_str()];
    let lineages = panes.map(|pane| {
        assert!(
            service
                .apply_pane_resize_completion_event(pane, Size::new(32, 24).unwrap())
                .unwrap()
        );
        service
            .agent_pane_screen_lineage(pane, &conversation)
            .unwrap()
    });
    let bytes = std::fs::read(&tail).unwrap();

    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let Some(PresentationIndexRecoveryClaim::Ready(first)) = handle
            .claim_resize_presentation_index_recovery(panes[0].into())
            .await
            .unwrap()
        else {
            panic!("first pane did not reserve the recovery slot");
        };
        // Drain pre-existing dispatches so only adoption can queue the next ones.
        handle
            .drain_agent_provider_dispatch_side_effects(64)
            .await
            .unwrap();
        run_agent_presentation_resize_worker(&handle, panes[1].into(), None).await;
        assert_eq!(
            std::fs::read(&index).unwrap(),
            b"mez-presentation-frontier/1\t1\n"
        );
        let completion = tokio::task::spawn_blocking(move || first.execute())
            .await
            .unwrap()
            .unwrap();
        assert!(
            handle
                .adopt_resize_presentation_index_recovery(completion)
                .await
                .unwrap()
        );
        let dispatches = handle
            .drain_agent_provider_dispatch_side_effects(64)
            .await
            .unwrap();
        let mut awakened = Vec::new();
        for dispatch in dispatches {
            if let RuntimeSideEffect::DispatchAgentPresentationResize { pane_id, .. } = dispatch {
                run_agent_presentation_resize_worker(&handle, pane_id.clone(), None).await;
                awakened.push(pane_id);
            }
        }
        handle.shutdown().await.unwrap();
        awakened
    };
    let (awakened, exit) = tokio::join!(client, actor.run());
    let actual = std::fs::read(&tail).unwrap();
    let frontier = std::fs::read(&index).unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(awakened, panes);
    assert_eq!(actual, bytes);
    assert_eq!(frontier, b"mez-presentation-frontier/1\t2\n");
    for (pane, lineage) in panes.into_iter().zip(lineages) {
        assert!(
            exit.service
                .agent_pane_screen_lineage(pane, &conversation)
                .unwrap()
                > lineage
        );
        let text = exit
            .service
            .agent_pane_screen(pane)
            .unwrap()
            .normal_content_lines()
            .join("\n");
        assert_eq!(text.matches("RETAINEDTAIL").count(), 1, "{text}");
    }
}

/// Verifies saved-session archival executes on the blocking persistence worker
/// and returns a typed lifecycle completion through the actor event boundary.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_side_effect_service_archives_saved_sessions() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-session-archive-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "worker-archive".to_string(),
            sequence: 1,
            created_at_unix_seconds: 10,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-worker-archive".to_string(),
            agent_id: "agent-worker".to_string(),
            pane_id: "%9".to_string(),
            content: "archive on the persistence worker".to_string(),
        })
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();

    let client = async {
        assert_eq!(
            handle
                .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistSessionArchive {
                    store: store.clone(),
                    conversation_id: "worker-archive".to_string(),
                    operation: SessionArchiveOperation::Archive {
                        archived_at_unix_seconds: 20,
                    },
                }])
                .await
                .unwrap(),
            1
        );
        let report = run_async_persistence_side_effect_service(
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
        assert_eq!(report.drained, 1);
        assert_eq!(report.completed, 1);
        assert_eq!(report.failed, 0);
        assert!(report.bytes_written > 0);
        assert!(root.join("archived/worker-archive.tar.zst").is_file());
        assert!(!root.join("worker-archive").exists());
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""target":"session_archive""#)
            && event.payload.contains(r#""operation":"archive""#)
            && event.payload.contains(r#""state":"completed""#)
    }));
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies actor startup runs retention only after live durable bindings are
/// available, protects those conversations, and schedules the next daily pass.
#[tokio::test(flavor = "current_thread")]
async fn async_persistence_side_effect_service_enforces_saved_session_retention() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-session-retention-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let mut store = AgentTranscriptStore::new(root.clone());
    store
        .set_saved_session_retention_policy(
            crate::storage::transcript::SavedSessionRetentionPolicy {
                max_active_sessions: 10,
                retention_days: 1,
            },
        )
        .unwrap();
    for conversation_id in ["protected-old", "expired-old", "unsettled-old"] {
        store
            .append(&mez_agent::transcript::TranscriptEntry {
                conversation_id: conversation_id.to_string(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: mez_agent::transcript::TranscriptRole::User,
                turn_id: format!("turn-{conversation_id}"),
                agent_id: "agent-retention".to_string(),
                pane_id: "%9".to_string(),
                content: "old retained session".to_string(),
            })
            .unwrap();
    }
    let mut service = test_service_with_event_log();
    service.set_agent_transcript_store(store.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "protected-old", 1)
        .unwrap();
    // Capture the first retention pass before the original append enters
    // custody. Actor startup must hand off this pass, not replace its snapshot.
    assert!(
        service
            .queue_saved_session_retention_operation(200_000, true)
            .unwrap()
            .applied
    );
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "unsettled-old", 1)
        .unwrap();
    // Leave the catalog's old timestamp intact by failing after tail sync
    // but before index and catalog publication.
    let unsettled_tail = store.presentation_path("unsettled-old").unwrap();
    let obstruction = unsettled_tail.with_file_name("presentation-index.tsv.pending");
    std::fs::create_dir(&obstruction).unwrap();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "UNSETTLEDROW")
        .unwrap();
    assert_eq!(
        service.failed_static_presentation_rows_for_tests().count(),
        1
    );
    let unsettled_bytes = std::fs::read(&unsettled_tail).unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "protected-old", 1)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!(report.drained, 1);
        assert_eq!(report.completed, 1);
        assert_eq!(report.failed, 0);
        assert!(store.saved_session("protected-old").unwrap().is_some());
        assert!(store.saved_session("expired-old").unwrap().is_none());
        assert_eq!(
            std::fs::read(&unsettled_tail).expect("retention must preserve the owned destination"),
            unsettled_bytes
        );
        // Actor startup requested a follow-up pass while the first was queued.
        let rerun = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!(rerun.drained, 1);
        assert_eq!(rerun.completed, 1);
        assert_eq!(rerun.failed, 0);
        assert_eq!(std::fs::read(&unsettled_tail).unwrap(), unsettled_bytes);
        let timers = handle.drain_timer_side_effects(8).await.unwrap();
        let timer_key = match timers.as_slice() {
            [RuntimeSideEffect::ScheduleTimer { key, delay_ms }]
                if key.kind == RuntimeTimerKind::SavedSessionRetention
                    && *delay_ms == 24 * 60 * 60 * 1_000 =>
            {
                key.clone()
            }
            _ => panic!("missing daily retention timer: {timers:?}"),
        };
        let mut timer_batch = RuntimeEventBatch::new();
        timer_batch.push(RuntimeEvent::Timer(TimerEvent {
            now_ms: timer_key.generation,
            key: timer_key,
        }));
        let timer_report = handle.submit_runtime_events(timer_batch).await.unwrap();
        assert_eq!(timer_report.applied, 1);
        let periodic = run_async_persistence_side_effect_service(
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
        assert_eq!(periodic.drained, 1);
        assert_eq!(periodic.completed, 1);
        assert_eq!(periodic.failed, 0);
        assert_eq!(std::fs::read(&unsettled_tail).unwrap(), unsettled_bytes);
        assert!(matches!(
            handle.drain_timer_side_effects(8).await.unwrap().as_slice(),
            [RuntimeSideEffect::ScheduleTimer { key, delay_ms }]
                if key.kind == RuntimeTimerKind::SavedSessionRetention
                    && *delay_ms == 24 * 60 * 60 * 1_000
        ));
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(Box::pin(client), Box::pin(actor.run()));
    assert_eq!(
        exit.service
            .failed_static_presentation_rows_for_tests()
            .count(),
        1
    );
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(events.iter().any(|event| {
        event
            .payload
            .contains(r#""target":"saved_session_retention""#)
            && event.payload.contains(r#""deleted":1"#)
    }));
    let _ = std::fs::remove_dir_all(root);
}
