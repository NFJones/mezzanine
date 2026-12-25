//! Checked first-receipt refusal through the supervised native writer.

use super::*;

/// An exact checked archive proposal can be refused before publishing its
/// first receipt. The original joined patch owner sees the refusal, and a
/// replacement writer can settle a fresh independent row without retrying it.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_first_archive_receipt_refusal_reaches_original_owner() {
    Box::pin(qualify_first_archive_receipt_refusal(1, false)).await;
}

/// A shared proposal may include both joined actions or only the first. A
/// later join must still project its own facts, never restage a refused batch.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_first_archive_receipt_refusal_preserves_group() {
    for late in [false, true] {
        Box::pin(qualify_first_archive_receipt_refusal(2, late)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn filesystem_actor_loss_after_commit_is_not_local_refusal() {
    use crate::host::async_runtime::native_filesystem::{
        claim_and_start_native_filesystem_producer, observe_joined_filesystem_settlement,
        retain_joined_native_filesystem_outcome,
    };
    let (root, service, offers) = Box::pin(fixture(1)).await;
    let producer = offers[0].attempt().root_producer().unwrap();
    let (handle, actor) = actor(service);
    assert!(
        claim_and_start_native_filesystem_producer(handle.clone(), &producer)
            .await
            .unwrap()
    );
    let raw = retain_joined_native_filesystem_outcome(&handle, &producer)
        .await
        .unwrap()
        .unwrap();
    let service = finish(&handle, actor).await;
    assert!(
        observe_joined_filesystem_settlement(&handle, &producer)
            .await
            .is_err()
    );
    assert!(Arc::ptr_eq(
        &raw,
        &service
            .retained_native_filesystem_outcome(producer.attempt())
            .unwrap()
    ));
    assert!(producer.refusal_acknowledgement().unwrap().is_none());
    assert!(producer.transfer_acknowledgement().unwrap().is_none());
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        b"root-0\n"
    );
}

async fn qualify_first_archive_receipt_refusal(count: usize, late: bool) {
    use crate::host::async_runtime::native_filesystem::{
        claim_and_start_native_filesystem_producer, prepare_joined_native_filesystem_archive,
        project_joined_native_filesystem_facts,
    };
    use crate::host::async_runtime::{
        AsyncRuntimeSideEffectServiceConfig, run_async_persistence_side_effect_service,
    };
    use crate::storage::transcript::TranscriptAppendBatch;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (mut service, primary) = offline_service_fixture_with_config(|_, _, text| {
        assert!(text.contains("http://127.0.0.1:1/v1"));
        *text = text
            .replace("http://127.0.0.1:1/v1", &format!("http://{address}/v1"))
            .replace(
                "[agents]\n",
                "[agents]\nsession_title_policy=\"first_prompt\"\n",
            );
    });
    prepare_filesystem_fixture_directory(&mut service);
    let prepared = Box::pin(prepare_fixture_turn(
        service,
        &primary,
        "qualify filesystem root ownership",
    ))
    .await;
    let (root, service, offers, (primary, pane, sibling_conversation)) =
        Box::pin(filesystem_fixture_from_turn(
            prepared,
            count,
            async move |service, _root| {
                let pane = service
                    .split_pane_with_process(
                        &primary,
                        mez_mux::layout::SplitDirection::Vertical,
                        Some("cat >/dev/null"),
                    )
                    .unwrap()
                    .pane_id
                    .to_string();
                let conversation = service
                    .agent_shell_store_mut()
                    .enter_or_resume(&pane)
                    .unwrap()
                    .session_id
                    .clone();
                (primary, pane, conversation)
            },
            false,
            false,
        ))
        .await;
    let [turn] = service.agent_turn_ledger().turns() else {
        panic!("expected the original patch turn");
    };
    let original_pane = turn.pane_id.clone();
    let original_turn = turn.turn_id.clone();
    let conversation = turn.conversation_id.clone();
    let store = service.agent_turn_transcript_store(&turn.turn_id).unwrap();
    let path = store.transcript_path(&conversation).unwrap();
    // Keep normal retention ordering: this is an append to an existing
    // conversation, not a first save that queues store-wide retention.
    let prefix = TranscriptAppendBatch::owned_rows(vec![TranscriptEntry {
        conversation_id: conversation.clone(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "earlier-turn".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "earlier saved history".into(),
    }])
    .unwrap();
    store.commit_accounted_transcript_batch(&prefix, 1).unwrap();
    let mut sibling_prefix = prefix.entries()[0].clone();
    sibling_prefix.conversation_id = sibling_conversation.clone();
    sibling_prefix.pane_id = pane.clone();
    let sibling_prefix = TranscriptAppendBatch::owned_rows(vec![sibling_prefix]).unwrap();
    store
        .commit_accounted_transcript_batch(&sibling_prefix, 1)
        .unwrap();
    let attempt = offers[0].attempt().clone();
    let producer = attempt.root_producer().unwrap();
    let (handle, actor) = actor(service);
    let initial = crate::host::async_runtime::run_async_persistence_side_effect_service(
        &handle,
        crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
            max_polls: 64,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
        |_, _| true,
    )
    .await
    .unwrap();
    assert_eq!(initial.failed, 0);
    assert!(
        claim_and_start_native_filesystem_producer(handle.clone(), &producer)
            .await
            .unwrap()
    );

    // Finish the first physical mutation before a second patch can race
    // its directory preimage. Do not project either outcome yet.
    assert!(producer.observe().await.unwrap().is_some());
    let second = offers
        .get(1)
        .map(|offer| offer.attempt().root_producer().unwrap());
    if let Some(other) = &second {
        assert!(
            claim_and_start_native_filesystem_producer(handle.clone(), other)
                .await
                .unwrap()
        );
        // Commit the second patch, but control when the actor sees its join.
        assert!(other.observe().await.unwrap().is_some());
    }
    std::fs::create_dir_all(store.root().join(".append-receipts")).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let (entered, observe) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    store.gate_conversation_receipt_enumeration_for_tests(&conversation, entered, held);
    let joined = project_joined_native_filesystem_facts(&handle, &producer)
        .await
        .unwrap()
        .unwrap();
    if !late && let Some(other) = &second {
        project_joined_native_filesystem_facts(&handle, other)
            .await
            .unwrap()
            .unwrap();
    }
    let entered = tokio::task::spawn_blocking(move || observe.recv_timeout(Duration::from_secs(5)));
    let reached = tokio::time::timeout(Duration::from_secs(6), async {
        tokio::pin!(entered);
        // The patch queues same-conversation presentation writes before its
        // archive proposal. Let the production writer settle those dependencies.
        let mut writer = Box::pin(crate::host::async_runtime::run_async_persistence_side_effect_service(
            &handle,
            crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
                max_polls: 10_000,
                drain_limit: 64,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        ));
        loop {
            tokio::select! {
                result = &mut entered => break result.unwrap().is_ok(),
                report = &mut writer => panic!("writer ended before first archive admission: {report:?}"),
                result = prepare_joined_native_filesystem_archive(&handle, &producer) => {
                    // Checked source acceptance can precede receipt admission.
                    let _ = result.unwrap();
                    tokio::task::yield_now().await;
                }
            }
        }
    })
    .await;
    let queued = handle
        .inspect_queued_persistence_for_tests(64)
        .await
        .unwrap();
    if !matches!(reached, Ok(true)) {
        drop(release);
        let _ = finish(&handle, actor).await;
        panic!(
            "first receipt gate not reached; {} effects remain queued",
            queued.len()
        );
    }
    let proposal = queued
        .into_iter()
        .find_map(|effect| match effect {
            RuntimeSideEffect::PersistTranscriptEntries {
                path: target,
                batch,
                ..
            } if target == path => Some(batch),
            _ => None,
        })
        .expect("original archive proposal must remain queued");
    let frozen = proposal.entries().iter().rev().find_map(|row| {
        use mez_agent::transcript::{
            TranscriptContextEvent, TranscriptContextRecord, TranscriptSettlementAudit,
        };
        if let Some(audit) = TranscriptSettlementAudit::decode(&row.content).unwrap() {
            audit.validate_row(row).unwrap();
            return serde_json::from_str::<serde_json::Value>(audit.evidence())
                .unwrap()
                .get("completion_settlement")
                .cloned();
        }
        let record = TranscriptContextRecord::from_transcript_content(&row.content).unwrap()?;
        match record.event() {
            TranscriptContextEvent::ExecutionBlock {
                source: mez_agent::ContextSourceKind::CommittedEvidence,
                label,
                content,
                ..
            } if label == "completion settlement evidence v1" => {
                serde_json::from_str::<serde_json::Value>(content)
                    .unwrap()
                    .get("completion_settlement")
                    .cloned()
            }
            _ => None,
        }
    });
    // The checked source has already proposed these rows. Extend the private
    // fixture file now so its original admission sees different overlap.
    let original_bytes = match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("read original fixture archive: {error}"),
    };
    let mut bytes = original_bytes.clone().unwrap_or_default();
    let mut conflicting_row = proposal.entries()[0].clone();
    conflicting_row.created_at_unix_seconds ^= 1;
    bytes.extend(
        mez_transcript_store::encode_transcript_entry(&conflicting_row)
            .unwrap()
            .bytes(),
    );
    bytes.push(b'\n');
    std::fs::write(&path, &bytes).unwrap();
    release.send(()).unwrap();

    let refusal = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match prepare_joined_native_filesystem_archive(&handle, &producer).await {
                Err(error) => break error,
                Ok(_) => tokio::time::sleep(Duration::from_millis(1)).await,
            }
        }
    })
    .await;
    let refused_bytes = std::fs::read(&path);
    if let Some(other) = &second {
        use crate::host::async_runtime::native_filesystem::{
            JoinedFilesystemSettlement, observe_joined_filesystem_settlement,
        };
        let result = observe_joined_filesystem_settlement(&handle, other).await;
        assert!(
            matches!(result, Ok(JoinedFilesystemSettlement::RetainedArchiveAppendRefusal(ref error)) if error.transcript_receipt_overlap_observations() == Some((true, false))),
            "second producer lost group refusal (late={late})"
        );
        assert!(other.transfer_acknowledgement().unwrap().is_none());
        assert_eq!(
            std::fs::read(root.0.join("native-files/f1")).unwrap(),
            b"root-1\n"
        );
    }
    let phase = std::cell::Cell::new("original claim observation");
    let replacement = tokio::time::timeout(Duration::from_secs(5), async {
        let Ok(refusal) = &refusal else {
            return Err("first receipt refusal did not reach the original producer".into());
        };
        if refusal.transcript_receipt_overlap_observations() != Some((true, false)) {
            return Err(format!("unexpected receipt refusal: {refusal}"));
        }
        let original_claim = || handle.owns_transcript_claim_for_tests(proposal.clone(), path.clone());
        let before_recovery = original_claim().await.map_err(|e| e.to_string())?;
        // Remove only the fixture's injected conflict. If recovery reissues
        // the refused proposal, storage is now able to accept it.
        match &original_bytes {
            Some(original) => std::fs::write(&path, original),
            None => std::fs::remove_file(&path),
        }
        .map_err(|e| e.to_string())?;
        phase.set("explicit recovery");
        let recovered = handle.recover_claimed_transcripts().await.map_err(|e| e.to_string())?;
        let after_recovery = original_claim().await.map_err(|e| e.to_string())?;

        // Use a different conversation in the very same store. This is a
        // fresh append, not provider work already issued before the refusal.
        let sibling = TranscriptEntry {
            conversation_id: "fresh-after-native-receipt-refusal".into(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "fresh-turn".into(),
            agent_id: "agent-%2".into(),
            pane_id: "%2".into(),
            content: "independent writer progress".into(),
        };
        let sibling_path = store.transcript_path(&sibling.conversation_id).map_err(|e| e.to_string())?;
        let sibling_batch = TranscriptAppendBatch::owned_rows(vec![sibling.clone()]).map_err(|e| e.to_string())?;
        let sibling_claim = || handle.owns_transcript_claim_for_tests(sibling_batch.clone(), sibling_path.clone());
        phase.set("independent receipt admission");
        let admitted = handle.queue_service_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
            store: store.clone(),
            path: sibling_path.clone(),
            batch: sibling_batch.clone(),
        }).await.map_err(|e| e.to_string())?;
        let sibling_before = sibling_claim().await.map_err(|e| e.to_string())?;
        phase.set("replacement writer");
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                drain_limit: 1,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        ).await.map_err(|e| e.to_string())?;
        let sibling_after = sibling_claim().await.map_err(|e| e.to_string())?;
        let after_replacement = original_claim().await.map_err(|e| e.to_string())?;
        let durable_sibling = store.inspect(&sibling.conversation_id).map_err(|e| e.to_string())?;
        let unchanged_archive = match &original_bytes {
            Some(original) => std::fs::read(&path).is_ok_and(|current| &current == original),
            None => matches!(std::fs::metadata(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        };
        Ok((
            (before_recovery, recovered, after_recovery, after_replacement, unchanged_archive),
            (admitted, sibling_before, sibling_after, report),
            (durable_sibling, sibling),
        ))
    }).await;
    let queued_at_timeout = if replacement.is_err() {
        handle
            .inspect_queued_persistence_for_tests(64)
            .await
            .unwrap()
    } else {
        Vec::new()
    };
    let fresh_turn = if matches!(&replacement, Ok(Ok(_))) {
        Some(
            Box::pin(run_fresh_sibling_after_archive_refusal(
                &handle,
                &listener,
                primary.clone(),
                &pane,
                &sibling_conversation,
                &store,
            ))
            .await,
        )
    } else {
        None
    };
    if refusal.is_ok() {
        handle
            .execute_terminal_command(primary.clone(), format!("select-pane -t {original_pane}"))
            .await
            .unwrap();
        let stop = handle
            .execute_agent_shell_command(primary.clone(), "/stop".into())
            .await
            .unwrap();
        assert!(
            stop.contains("transcript receipt conflicts with durable contents"),
            "{stop}"
        );
        let new = handle
            .execute_agent_shell_command(primary, "/new".into())
            .await
            .unwrap();
        assert!(new.contains("agent turn is active"), "{new}");
    }
    let original_still_owned = handle
        .owns_transcript_claim_for_tests(proposal, path.clone())
        .await;
    let lifecycle = handle.lifecycle_state().await;
    let service = finish(&handle, actor).await;
    assert_eq!(lifecycle.unwrap(), RuntimeLifecycleState::Running);
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        b"root-0\n"
    );
    assert!(Arc::ptr_eq(
        &joined,
        &service
            .retained_native_filesystem_outcome(&attempt)
            .unwrap()
    ));
    assert!(producer.transfer_acknowledgement().unwrap().is_none());
    assert_eq!(refused_bytes.unwrap(), bytes);
    let evidence = service.completion_evidence_for_tests(&original_turn);
    let live = &evidence["completion_settlement"];
    let issued = live["issued_attempts"].as_array().unwrap();
    assert_eq!(issued.len(), count);
    for (index, occurrence) in issued.iter().enumerate() {
        assert_eq!(occurrence[0], format!("filesystem-{index}"));
    }
    assert_eq!(live["retained_delivery_ids"], live["issued_attempts"]);
    assert_eq!(live["context_committed_ids"], live["issued_attempts"]);
    let failures = live["required_failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["stage"], "filesystem_archive_append_refused");
    assert_eq!(failures[0]["action_id"], issued[0][0]);
    assert_eq!(failures[0]["attempt"], issued[0][1]);
    let frozen = frozen.expect("settlement evidence in original proposal");
    assert_eq!(frozen["group"], live["group"]);
    assert_eq!(frozen["issued_attempts"], live["issued_attempts"]);
    let expected = serde_json::json!(&issued[..if late { 1 } else { count }]);
    assert_eq!(frozen["context_committed_ids"], expected);
    assert_eq!(frozen["retained_delivery_ids"], expected);
    if let Some(other) = &second {
        assert!(Arc::ptr_eq(
            &other.joined_outcome().unwrap(),
            &service
                .retained_native_filesystem_outcome(other.attempt())
                .unwrap()
        ));
        assert!(other.transfer_acknowledgement().unwrap().is_none());
    }
    assert!(store.pending_append_receipts().unwrap().is_empty());
    let (original, independent, (durable, sibling)) = replacement
        .unwrap_or_else(|_| {
            let queue = queued_at_timeout
                .iter()
                .map(|effect| {
                    let debug = format!("{effect:?}");
                    debug
                        .split([' ', '{', '('])
                        .next()
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect::<Vec<_>>();
            panic!(
                "timed out before shutdown at {}; queued effects: {queue:?}",
                phase.get()
            )
        })
        .expect("exercise original receipt custody through replacement");
    assert_eq!(
        original,
        (true, 0, true, true, true),
        "original claim must stay held without changing its archive"
    );
    let (admitted, owned_before, owned_after, report) = independent;
    assert_eq!((admitted, owned_before, owned_after), (1, true, false));
    assert_eq!(
        (
            report.drained,
            report.completed,
            report.failed,
            report.applied_events
        ),
        (1, 1, 0, 1)
    );
    assert_eq!(durable, vec![sibling]);
    let fresh_turn = fresh_turn
        .unwrap()
        .expect("fresh sibling must settle before shutdown");
    assert!(original_still_owned.unwrap());
    assert_eq!(std::fs::read(&path).ok(), original_bytes);
    assert_eq!(
        service.agent_turn_ledger().turn(&fresh_turn).unwrap().state,
        mez_agent::AgentTurnState::Completed,
    );
    assert!(!service.completion_admission_is_inhibited());
}

async fn run_fresh_sibling_after_archive_refusal(
    handle: &AsyncRuntimeSessionHandle,
    listener: &tokio::net::TcpListener,
    primary: mez_core::ids::ClientId,
    pane: &str,
    conversation: &str,
    store: &crate::storage::transcript::AgentTranscriptStore,
) -> std::result::Result<String, String> {
    use super::super::super::request_validation::respond_to_compaction_fixture;
    use crate::host::async_runtime::{
        AsyncRuntimeService, AsyncRuntimeSideEffectServiceConfig,
        build_async_persistence_side_effect_service, build_async_runtime_timer_side_effect_service,
        supervise_async_runtime_services,
    };
    use futures_util::FutureExt;

    let config = AsyncRuntimeSideEffectServiceConfig {
        max_polls: 10_000,
        drain_limit: 64,
        idle_interval: Duration::from_millis(1),
    };
    let provider = crate::host::async_runtime::provider::build_async_agent_provider_service(
        "receipt-refusal-provider",
        handle.clone(),
        AsyncAgentProviderServiceConfig::new(1).unwrap(),
    )
    .unwrap();
    let persistence = build_async_persistence_side_effect_service(
        "receipt-refusal-persistence",
        handle.clone(),
        config,
    )
    .unwrap();
    let timer = build_async_runtime_timer_side_effect_service(
        "receipt-refusal-timer",
        handle.clone(),
        config,
        crate::runtime::current_unix_millis(),
    )
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut supervisor = tokio::spawn(supervise_async_runtime_services(
        vec![
            provider,
            persistence,
            timer,
            AsyncRuntimeService::new("fixture-primary", std::future::pending()),
        ],
        async move {
            let _ = stopped.await;
        },
    ));
    let phase = std::cell::Cell::new("sibling prompt");
    let observe = async {
        handle
            .execute_terminal_command(primary.clone(), format!("select-pane -t {pane}"))
            .await
            .map_err(|e| e.to_string())?;
        let reply = handle
            .execute_agent_shell_command(primary, "complete unaffected sibling".into())
            .await
            .map_err(|e| e.to_string())?;
        let response: serde_json::Value =
            serde_json::from_str(&reply).map_err(|e| e.to_string())?;
        let turn = response["turn"]["id"].as_str().ok_or(reply)?.to_owned();
        let path = store
            .transcript_path(conversation)
            .map_err(|e| e.to_string())?;
        let (entered, ready) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel();
        store.gate_conversation_receipt_enumeration_for_tests(conversation, entered, held);
        phase.set("sibling provider request");
        std::panic::AssertUnwindSafe(respond_to_compaction_fixture(listener, false))
            .catch_unwind()
            .await
            .map_err(|_| "unexpected loopback request or response I/O failure".to_owned())?;
        phase.set("sibling receipt admission");
        tokio::task::spawn_blocking(move || ready.recv_timeout(Duration::from_secs(4)))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let batch = handle
            .inspect_queued_persistence_for_tests(64)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::PersistTranscriptEntries {
                    path: target,
                    batch,
                    ..
                } if target == path
                    && batch.entries().iter().any(|row| {
                        row.turn_id == turn
                            && row.role == mez_agent::transcript::TranscriptRole::Assistant
                    }) =>
                {
                    Some(batch)
                }
                _ => None,
            })
            .ok_or("sibling receipt gate did not retain the original assistant proposal")?;
        let owns_claim = || handle.owns_transcript_claim_for_tests(batch.clone(), path.clone());
        if !owns_claim().await.map_err(|e| e.to_string())? {
            return Err("sibling append was not owned before releasing admission".into());
        }
        release.send(()).map_err(|e| e.to_string())?;
        phase.set("sibling durable result");
        loop {
            let rows = store.inspect(conversation).map_err(|e| e.to_string())?;
            if rows
                .iter()
                .filter(|row| {
                    row.turn_id == turn
                        && row.role == mez_agent::transcript::TranscriptRole::Assistant
                        && row.content.lines().last() == Some("healthy sibling completed")
                })
                .count()
                == 1
                && store
                    .pending_append_receipts()
                    .map_err(|e| e.to_string())?
                    .is_empty()
                && !owns_claim().await.map_err(|e| e.to_string())?
                && !handle
                    .agent_turn_is_running(&turn)
                    .await
                    .map_err(|e| e.to_string())?
            {
                return Ok(turn);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let progress = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = &mut supervisor => Err(format!("supervisor exited before sibling settlement: {result:?}")),
            result = observe => Ok(result),
        }
    }).await;
    let timed_out = if progress.is_err() {
        let effects = handle.inspect_queued_persistence_for_tests(64).await;
        let queue = effects.map(|effects| {
            effects
                .iter()
                .map(|effect| match effect {
                    RuntimeSideEffect::PersistTranscriptEntries { .. } => "transcript",
                    RuntimeSideEffect::PersistPresentationEntries { .. } => "presentation",
                    RuntimeSideEffect::PersistAgentSessionMetadata { .. } => "metadata",
                    RuntimeSideEffect::PersistSavedSessionRetention { .. } => "retention",
                    RuntimeSideEffect::SettleAgentProviderPersistence { .. } => "bookkeeping",
                    _ => "other",
                })
                .collect::<Vec<_>>()
        });
        Some(format!(
            "timed out at {}; queued effects: {queue:?}",
            phase.get()
        ))
    } else {
        None
    };
    let _ = stop.send(());
    let observed = match progress {
        Ok(Err(early_exit)) => return Err(early_exit),
        Ok(Ok(observed)) => observed,
        Err(_) => Err(timed_out.expect("timeout diagnostics")),
    };
    let joined = tokio::time::timeout(Duration::from_secs(10), &mut supervisor)
        .await
        .map_err(|_| "supervised services did not join after stop".to_owned())?
        .map_err(|error| error.to_string())?;
    observed.and_then(|turn| {
        // The sibling settled before Stop. The original patch still owes an
        // archive, so shutdown must not report an empty or successful drain.
        match joined {
            Err(error)
                if error.kind() == crate::error::MezErrorKind::Conflict
                    && error.message().contains("retains unarchived source") =>
            {
                Ok(turn)
            }
            result => Err(format!("unexpected supervised shutdown result: {result:?}")),
        }
    })
}
