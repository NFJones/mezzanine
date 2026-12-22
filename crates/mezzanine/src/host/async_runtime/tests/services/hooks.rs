//! Async-runtime tests owned by hooks behavior.

use super::super::*;

/// An offer taken before audit revocation does not authorize a later launch.
#[tokio::test(flavor = "current_thread")]
async fn async_hook_worker_does_not_launch_held_offer_after_audit_reload() {
    assert_held_hook_revocation(false, false).await;
}

/// A dropped delivery must not erase or replace the original revoked receipt.
#[tokio::test(flavor = "current_thread")]
async fn async_hook_worker_keeps_original_receipt_when_revoked_offer_is_dropped() {
    assert_held_hook_revocation(true, false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_keeps_revoked_hook_without_another_offer_poll() {
    assert_held_hook_revocation(true, true).await;
}

async fn assert_held_hook_revocation(drop_offer: bool, shutdown_now: bool) {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::host::async_runtime::side_effects::run_async_hook_worker_with_held_offer_for_tests;
    use crate::protocol::event::EventKind;

    let root = std::env::temp_dir().join(format!(
        "mez-held-hook-reload-{}",
        String::from(mez_agent::ContextBlockOccurrenceId::allocate())
    ));
    std::fs::create_dir(&root).unwrap();
    let config = root.join("config.toml");
    let marker = root.join("launched");
    let audit = root.join("audit.jsonl");
    let initial = format!(
        "[audit]\nenabled=true\nrequired=true\npath={}\n\
         [hooks.held]\nevent='client_attach'\nprogram='/bin/sh'\n\
         timeout_ms=1000\nargs=['-c', 'printf x >> \"$1\"', 'hook', {}]\n",
        serde_json::to_string(&audit).unwrap(),
        serde_json::to_string(&marker).unwrap(),
    );
    let revoked = initial.replace("enabled=true", "enabled=false");
    std::fs::write(&config, &initial).unwrap();
    let mut service = test_service_with_event_log();
    service.use_hook_effect_adapter();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".into(),
            path: Some(config.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: initial,
        }])
        .unwrap();
    let primary = service
        .attach_primary("held-hook-reload", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let offers = service.drain_program_hook_transition().side_effects;
    assert!(
        matches!(&offers[..], [RuntimeSideEffect::RunProgramHook { plan, .. }] if plan.hook_id == "held")
    );
    let hook_actions = || {
        std::fs::read_to_string(&audit)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|entry| entry["metadata"]["hook_id"] == "held")
            .map(|entry| entry["action"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(hook_actions(), ["runtime_lifecycle_program_hook_start"]);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        assert_eq!(handle.queue_runtime_side_effects(offers).await.unwrap(), 1);
        let (offer, worker) = if drop_offer {
            (
                Some(handle.offer_program_hook().await.unwrap().unwrap()),
                None,
            )
        } else {
            let worker_handle = handle.clone();
            let (held, observing) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            let worker = tokio::spawn(async move {
                run_async_hook_worker_with_held_offer_for_tests(&worker_handle, held, released)
                    .await
            });
            tokio::time::timeout(Duration::from_secs(5), observing)
                .await
                .unwrap()
                .unwrap();
            (None, Some((release, worker)))
        };
        assert!(!marker.exists());
        std::fs::write(&config, &revoked).unwrap();
        let reload = handle
            .handle_control_input_for_connection_with_snapshots(
                encode_control_body(r#"{"jsonrpc":"2.0","id":"held-reload","method":"config/reload","params":{"idempotency_key":"held-hook-reload"}}"#),
                4096,
                ControlConnectionState::trusted_existing_client(primary.clone()),
                crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&reload.output, 4096).unwrap();
        assert!(
            body.contains("audit logging is required but disabled")
                || body.contains(r#""operation":"reload""#),
            "{body}"
        );
        let dropped_receipt = offer.map(|offer| {
            let receipt = offer.receipt_for_test().unwrap();
            drop(offer);
            receipt
        });
        if shutdown_now {
            handle.shutdown().await.unwrap();
            return (dropped_receipt, revoked);
        }
        if let Some((release, worker)) = worker {
            release.send(()).unwrap();
            let report = tokio::time::timeout(Duration::from_secs(5), worker)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!((report.drained, report.completed, report.failed), (1, 0, 1));
            assert_eq!((report.submitted_events, report.applied_events), (1, 0));
        }
        assert!(handle.offer_program_hook().await.unwrap().is_none());
        assert!(
            !marker.exists(),
            "held hook launched after required audit was revoked"
        );
        // Restoration must use the writer, and cannot revive the revoked offer.
        let restored = revoked.replace("enabled=false", "enabled=true");
        std::fs::write(&config, &restored).unwrap();
        let restore = handle.handle_control_input_for_connection_with_snapshots(
                encode_control_body(r#"{"jsonrpc":"2.0","id":"held-restore","method":"config/reload","params":{"idempotency_key":"held-hook-restore"}}"#),
                4096,
                ControlConnectionState::trusted_existing_client(primary),
                crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
        );
        let writer = crate::host::async_runtime::run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 64,
                drain_limit: 64,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        );
        let (restore, writer) = tokio::join!(Box::pin(restore), Box::pin(writer));
        assert_eq!(writer.unwrap().failed, 0);
        let (body, _) = decode_control_frame(&restore.unwrap().output, 4096).unwrap();
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(response["id"], "held-restore");
        assert!(response.get("result").is_some(), "{body}");
        assert!(handle.offer_program_hook().await.unwrap().is_none());
        assert_eq!(
            handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        handle.shutdown().await.unwrap();
        (dropped_receipt, restored)
    };
    let ((dropped_receipt, restored), mut exit) =
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(Box::pin(client), Box::pin(actor.run()))
        })
        .await
        .unwrap();
    assert_eq!(exit.service.config_layers()[0].text, restored);
    assert!(
        exit.service
            .event_log()
            .unwrap()
            .replay_for(&EventAudience::SessionView)
            .iter()
            .any(|event| event.kind == EventKind::ConfigChanged)
    );
    let refusal = exit.service.refused_program_hook_for_test().cloned();
    let actions = hook_actions();
    let launched = marker.exists();
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        !launched,
        "held hook launched after required audit was revoked"
    );
    assert_eq!(actions, ["runtime_lifecycle_program_hook_start"]);
    let Some(AsyncHookEvent::ProgramLaunchRefused { receipt }) = refusal else {
        panic!("original offer has no retained launch refusal: {refusal:?}");
    };
    assert!(!receipt.is_adopted());
    if let Some(dropped_receipt) = dropped_receipt {
        assert_eq!(receipt, dropped_receipt);
    }
}

/// A prepared reply must not publish configuration after the caller detaches.
#[tokio::test(flavor = "current_thread")]
async fn config_reload_does_not_adopt_after_caller_detach() {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::storage::snapshot::SnapshotRepository;

    let root = std::env::temp_dir().join(format!(
        "mez-detached-reload-{}",
        String::from(mez_agent::ContextBlockOccurrenceId::allocate())
    ));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("config.toml");
    let initial = "[history]\nlines = 4\n";
    let candidate = "[history]\nlines = 9\n";
    std::fs::write(&path, initial).unwrap();
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut service = test_service_with_event_log();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".into(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: initial.into(),
        }])
        .unwrap();
    let size = Size::new(80, 24).unwrap();
    let caller = service
        .attach_primary("reload-caller", true, size, 120)
        .unwrap();
    let sibling = service
        .attach_primary("reload-sibling", true, size, 120)
        .unwrap();
    service.set_config_reload_preparation_probe_for_tests(started.clone(), release.clone());
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    std::fs::write(&path, candidate).unwrap();

    let client = async {
        let reload_handle = handle.clone();
        let reload_caller = caller.clone();
        let snapshots = SnapshotRepository::new(root.join("snapshots"));
        let reload = tokio::spawn(async move {
            reload_handle
                .handle_control_input_for_connection_with_snapshots(
                    encode_control_body(r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"detached-reload"}}"#),
                    4096,
                    ControlConnectionState::trusted_existing_client(reload_caller),
                    snapshots,
                )
                .await
                .unwrap()
        });
        started.notified().await;
        let duplicate = handle
            .handle_control_input_for_connection(
                encode_control_body(r#"{"jsonrpc":"2.0","id":"duplicate","method":"config/reload","params":{"idempotency_key":"detached-reload"}}"#),
                4096,
                ControlConnectionState::trusted_existing_client(caller.clone()),
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&duplicate.output, 4096).unwrap();
        let duplicate: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(duplicate["id"], "duplicate");
        assert_eq!(
            duplicate["error"]["message"],
            "idempotent request is still in progress"
        );
        let detach = handle
            .handle_control_input_for_connection(
                encode_control_body(&serde_json::json!({
                    "jsonrpc": "2.0", "id": "detach", "method": "client/detach",
                    "params": {"client_id": caller.as_str(), "idempotency_key": "detach-reload-caller"}
                }).to_string()),
                4096,
                ControlConnectionState::trusted_existing_client(sibling),
            )
            .await
            .unwrap();
        release.notify_one();
        let reload = reload.await.unwrap();
        let lifecycle = handle.lifecycle_state().await.unwrap();
        handle.shutdown().await.unwrap();
        (detach, reload, lifecycle)
    };
    let actor = std::pin::pin!(actor.run());
    let completed = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(client, actor)
    })
    .await;
    std::fs::remove_dir_all(root).unwrap();
    let ((detach, reload, lifecycle), exit) = completed.unwrap();
    let (detach_body, _) = decode_control_frame(&detach.output, 4096).unwrap();
    assert!(detach_body.contains(r#""detached":true"#), "{detach_body}");
    let (reload_body, _) = decode_control_frame(&reload.output, 4096).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&reload_body).unwrap();
    assert_eq!(reply["id"], "reload");
    assert_eq!(reply["error"]["message"], "control client is not attached");
    assert_eq!(lifecycle, RuntimeLifecycleState::Running);
    assert_eq!(exit.service.config_layers()[0].text, initial);
    assert_eq!(exit.service.terminal_history_limit(), 4);
}

/// The original reload-start record belongs to its old writer. A distinct
/// restoration waits for the new destination without retargeting that record.
#[tokio::test(flavor = "current_thread")]
async fn required_audit_reload_drains_start_record_to_original_destination() {
    assert_required_audit_reload_preserves_older_write(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn required_audit_reload_does_not_overtake_an_unsettled_older_write() {
    assert_required_audit_reload_preserves_older_write(true).await;
}

async fn assert_required_audit_reload_preserves_older_write(lose_predecessor: bool) {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::host::async_runtime::run_async_persistence_side_effect_service;

    let root = std::env::temp_dir().join(format!(
        "mez-audit-writer-reload-{}",
        String::from(mez_agent::ContextBlockOccurrenceId::allocate())
    ));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("config.toml");
    let original = root.join("original.jsonl");
    let replacement = root.join("replacement.jsonl");
    let restored = root.join("restored.jsonl");
    let layer_text = |enabled, destination: &std::path::Path| {
        format!(
            "[audit]\nenabled={enabled}\nrequired=true\npath={}\n",
            serde_json::to_string(destination).unwrap(),
        )
    };
    let initial = layer_text(true, &original);
    let revoked = layer_text(false, &replacement);
    std::fs::write(&path, &initial).unwrap();
    let mut service = test_service_with_event_log();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".into(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: initial,
        }])
        .unwrap();
    let primary = service
        .attach_primary("audit-writer-reload", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    std::fs::write(&path, &revoked).unwrap();

    let client = async {
        let reload = handle
            .handle_control_input_for_connection_with_snapshots(
                encode_control_body(r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"audit-writer-reload"}}"#),
                4096,
                ControlConnectionState::trusted_existing_client(primary.clone()),
                crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
            )
            .await
            .unwrap();
        let original_was_deferred = !original.exists();
        std::fs::write(&path, layer_text(true, &restored)).unwrap();
        let replay = handle
            .handle_control_input_for_connection_with_snapshots(
                encode_control_body(r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"audit-writer-reload"}}"#),
                4096,
                ControlConnectionState::trusted_existing_client(primary.clone()),
                crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
            )
            .await
            .unwrap();
        assert_eq!(replay.output, reload.output);
        assert!(!restored.exists());
        let predecessor = if lose_predecessor {
            let observation = handle.observe_ordered_audit_batch();
            let (drained, _) = handle
                .drain_ordered_persistence_attempts_observed(
                    64,
                    false,
                    false,
                    observation.witness(),
                )
                .await
                .unwrap();
            assert!(drained.iter().any(|(effect, _)| matches!(effect,
                RuntimeSideEffect::PersistAuditLog { path, .. } if path == &original)));
            Some((observation, drained))
        } else {
            None
        };
        let mut delivery = handle.side_effect_delivery_watcher();
        delivery.borrow_and_update();
        let restore = async {
            let response = handle.handle_control_input_for_connection_with_snapshots(
                encode_control_body(r#"{"jsonrpc":"2.0","id":"restore","method":"config/reload","params":{"idempotency_key":"audit-writer-restore"}}"#),
                4096,
                ControlConnectionState::trusted_existing_client(primary),
                crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
            )
            .await
            .unwrap();
            let bytes_at_reply = std::fs::read_to_string(&restored);
            let original_at_reply = std::fs::read_to_string(&original);
            (response, bytes_at_reply, original_at_reply)
        };
        let mut restore = Box::pin(restore);
        let ((restore, bytes_at_reply, original_at_reply), report) = if let Some((
            observation,
            drained,
        )) = predecessor
        {
            // The restore has entered the queue, but the older batch still
            // owns its original offer. Drop it without any subsequent ingress.
            tokio::select! {
                result = &mut restore => panic!("restoration replied before predecessor loss: {result:?}"),
                changed = delivery.changed() => changed.unwrap(),
            }
            let final_observation = handle.observe_ordered_audit_batch();
            let final_offer = handle
                .drain_ordered_persistence_attempts_observed(
                    64,
                    false,
                    true,
                    final_observation.witness(),
                )
                .await;
            drop(drained);
            drop(observation);
            let response = restore.await;
            let (attempts, finished) = final_offer.expect("a live predecessor is still pending");
            assert!(attempts.is_empty(), "restoration overtook its predecessor");
            assert!(!finished, "final drain discarded pending restoration");
            (response, None)
        } else {
            let writer = run_async_persistence_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 64,
                    drain_limit: 64,
                    idle_interval: Duration::from_millis(1),
                },
                |_, _| false,
            );
            let (result, report) = tokio::join!(restore, Box::pin(writer));
            (result, Some(report.unwrap()))
        };
        let lifecycle = handle.lifecycle_state().await;
        handle.shutdown().await.unwrap();
        (
            reload,
            restore,
            bytes_at_reply,
            original_at_reply,
            original_was_deferred,
            report,
            lifecycle,
        )
    };
    let completed = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(Box::pin(client), Box::pin(actor.run()))
    })
    .await;
    let bytes = std::fs::read_to_string(&original);
    let replacement_exists = replacement.exists();
    std::fs::remove_dir_all(root).unwrap();

    let (
        (
            reload,
            restore,
            bytes_at_reply,
            original_at_reply,
            original_was_deferred,
            report,
            lifecycle,
        ),
        exit,
    ) = completed.unwrap();
    let (body, _) = decode_control_frame(&reload.output, 4096).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["id"], "reload");
    assert_eq!(
        reply["error"]["message"],
        "audit logging is required but disabled"
    );
    let (body, _) = decode_control_frame(&restore.output, 4096).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["id"], "restore");
    if lose_predecessor {
        assert_eq!(
            reply["error"]["message"],
            "an earlier audit write has no proven outcome; restoration refused"
        );
        assert!(bytes.is_err());
        assert!(bytes_at_reply.is_err());
        assert!(original_at_reply.is_err());
        assert_eq!(exit.service.config_layers()[0].text, revoked);
        assert_eq!(lifecycle.unwrap(), RuntimeLifecycleState::Running);
        assert!(!replacement_exists);
        return;
    }
    assert!(reply.get("result").is_some(), "{body}");
    assert_eq!(
        exit.service.config_layers()[0].text,
        layer_text(true, &restored)
    );
    assert!(original_was_deferred);
    assert!(!replacement_exists);
    assert_eq!(lifecycle.unwrap(), RuntimeLifecycleState::Running);
    let report = report.unwrap();
    assert_eq!(report.failed, 0);
    assert_eq!(report.audit_batches, 2);
    let restored_record: serde_json::Value =
        serde_json::from_str(&bytes_at_reply.unwrap()).unwrap();
    assert_eq!(restored_record["event_type"], "configuration");
    assert_eq!(restored_record["action"], "reload");
    assert_eq!(restored_record["outcome"], "started");
    let bytes = original_at_reply.unwrap();
    let rows = bytes
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    let [record] = rows.as_slice() else {
        panic!("expected exactly one audit record on the original writer");
    };
    assert_eq!(record["event_type"], "configuration");
    assert_eq!(record["action"], "reload");
    assert_eq!(record["metadata"]["key"], "config/reload");
    assert_eq!(record["outcome"], "started");
}

/// An observer can disappear after the physical write, before joining it.
/// A replacement must receive that same work, and reads must remain available
/// without exposing the proposed policy while the join is outstanding.
#[tokio::test(flavor = "current_thread")]
async fn required_audit_reload_waits_for_original_worker_join() {
    for separate_bookkeeping in [false, true] {
        assert_audit_reload_waits_for_join(AuditReloadOutcome::Installed {
            separate_bookkeeping,
        })
        .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn required_audit_reload_leaves_policy_disabled_after_write_failure() {
    assert_audit_reload_waits_for_join(AuditReloadOutcome::WriteFailure).await;
}

#[tokio::test(flavor = "current_thread")]
async fn required_audit_reload_refuses_visible_record_after_directory_sync_failure() {
    assert_audit_reload_waits_for_join(AuditReloadOutcome::DirectorySyncFailure).await;
}

#[tokio::test(flavor = "current_thread")]
async fn required_audit_reload_joins_original_worker_on_shutdown() {
    assert_audit_reload_waits_for_join(AuditReloadOutcome::Shutdown).await;
}

#[tokio::test(flavor = "current_thread")]
async fn required_audit_reload_reports_joined_sync_failure_on_shutdown() {
    assert_audit_reload_waits_for_join(AuditReloadOutcome::ShutdownAfterSyncFailure).await;
}

#[tokio::test(flavor = "current_thread")]
async fn required_audit_reload_rechecks_original_caller_after_join() {
    assert_audit_reload_waits_for_join(AuditReloadOutcome::CallerDetached).await;
}

/// Exercise the deferred audit writer, not the synchronous service substitute.
#[tokio::test(flavor = "current_thread")]
async fn search_reload_caches_refusal_when_required_audit_write_fails() {
    assert_search_reload_caches_physical_failure(true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn plain_search_reload_caches_refusal_when_required_audit_write_fails() {
    assert_search_reload_caches_physical_failure(false).await;
}

async fn assert_search_reload_caches_physical_failure(snapshots: bool) {
    use crate::control::{decode_control_frame, encode_control_body};

    let root = std::env::temp_dir().join(format!(
        "mez-search-audit-{}",
        String::from(mez_agent::ContextBlockOccurrenceId::allocate())
    ));
    std::fs::create_dir(&root).unwrap();
    let config = root.join("config.toml");
    let old_audit = root.join("old.jsonl");
    let blocked = root.join("blocked.jsonl");
    std::fs::create_dir(&blocked).unwrap();
    let audit_config = |path: &std::path::Path| {
        format!(
            "[audit]\nrequired=true\nenabled=true\npath={}\n",
            serde_json::to_string(path).unwrap()
        )
    };
    let mut service = test_service_with_event_log();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".into(),
            path: Some(config.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: format!(
                "{}[search]\ndefault_profile='work'\n[search.profiles.work]\nbackend='duckduckgo'\n",
                audit_config(&old_audit)
            ),
        }])
        .unwrap();
    let primary = service
        .attach_primary("search-audit", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    std::fs::write(&config, audit_config(&blocked)).unwrap();
    let stop_writer = std::cell::Cell::new(false);
    let (writer_done, writer_report) = tokio::sync::oneshot::channel();
    let client = async {
        let rpc = || async {
            let input = encode_control_body(
                r#"{"jsonrpc":"2.0","id":"search","method":"config/reload","params":{"idempotency_key":"search-audit"}}"#,
            );
            let connection = ControlConnectionState::trusted_existing_client(primary.clone());
            if snapshots {
                handle
                    .handle_control_input_for_connection_with_snapshots(
                        input,
                        4096,
                        connection,
                        crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
                    )
                    .await
            } else {
                handle
                    .handle_control_input_for_connection(input, 4096, connection)
                    .await
            }
        };
        let first = rpc().await.unwrap();
        // A replay must use the original outcome rather than reread this file.
        std::fs::remove_file(&config).unwrap();
        let replay = rpc().await.unwrap();
        stop_writer.set(true);
        let report = writer_report.await.unwrap();
        handle.shutdown().await.unwrap();
        (first.output, replay.output, report)
    };
    let writer = async {
        let report = crate::host::async_runtime::run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: u64::MAX,
                drain_limit: 16,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| stop_writer.get(),
        )
        .await;
        writer_done.send(report).unwrap();
    };
    let ((first, replay, report), exit, ()) =
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(Box::pin(client), Box::pin(actor.run()), Box::pin(writer))
        })
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert!(report.unwrap().failed > 0, "audit write did not fail");
    let (body, _) = decode_control_frame(&first, 4096).unwrap();
    let result: serde_json::Value = serde_json::from_str(&body).unwrap();
    let ddg_enabled = exit.service.legacy_search_available_for_tests();
    assert!(
        result["error"].is_object() && !ddg_enabled,
        "failed audit must refuse the reload and preserve the named selection: ddg_enabled={ddg_enabled}, reply={result}"
    );
    assert_eq!(first, replay);
}

#[tokio::test(flavor = "current_thread")]
async fn search_reload_waits_for_both_original_audit_worker_joins() {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::security::audit::AuditAppendStatus;

    for (snapshots, cancel_pipelined, refusal) in [
        (false, false, None),
        (true, false, None),
        (false, true, None),
        (false, false, Some("malformed")),
        (true, false, Some("malformed")),
        (false, false, Some("disabled")),
        (true, false, Some("disabled")),
    ] {
        let root = std::env::temp_dir().join(format!(
            "mez-search-audit-join-{}",
            String::from(mez_agent::ContextBlockOccurrenceId::allocate())
        ));
        std::fs::create_dir(&root).unwrap();
        let config = root.join("config.toml");
        let audit = root.join("audit.jsonl");
        let candidate = format!(
            "[audit]\nrequired=true\nenabled=true\npath={}\n",
            serde_json::to_string(&audit).unwrap()
        );
        let mut service = test_service_with_event_log();
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "primary".into(),
                path: Some(config.clone()),
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: format!(
                    "{candidate}[agents]\nmax_concurrent_agents=1\n[permissions]\napproval_policy='ask'\n[search]\ndefault_profile='work'\n[search.profiles.work]\nbackend='duckduckgo'\n"
                ),
            }])
            .unwrap();
        assert!(!service.legacy_search_available_for_tests());
        let primary = service
            .attach_primary("search-audit-join", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
            .build()
            .unwrap();
        let on_disk = match refusal {
            Some("malformed") => format!("{candidate}[search\n"),
            Some("disabled") => candidate.replace("enabled=true", "enabled=false"),
            _ => format!(
                "{candidate}[agents]\nmax_concurrent_agents=2\n[permissions]\napproval_policy='full-access'\n"
            ),
        };
        std::fs::write(&config, on_disk).unwrap();
        let required_records = if refusal.is_some() { 2 } else { 3 };

        let client = async {
            let handle = &handle;
            let primary = &primary;
            let root = &root;
            let rpc = |pipelined| async move {
                let mut input = Vec::new();
                if pipelined {
                    // An ordinary first frame creates a new frame-local reply
                    // channel for the reload without detaching its client.
                    input.extend(encode_control_body(
                        r#"{"jsonrpc":"2.0","id":"read","method":"config/get","params":{"path":"audit.enabled"}}"#,
                    ));
                }
                input.extend(encode_control_body(
                    r#"{"jsonrpc":"2.0","id":"join","method":"config/reload","params":{"idempotency_key":"search-audit-join"}}"#,
                ));
                let connection = ControlConnectionState::trusted_existing_client(primary.clone());
                if snapshots {
                    handle
                        .handle_control_input_for_connection_with_snapshots(
                            input,
                            4096,
                            connection,
                            crate::storage::snapshot::SnapshotRepository::new(
                                root.join("snapshots"),
                            ),
                        )
                        .await
                } else {
                    handle
                        .handle_control_input_for_connection(input, 4096, connection)
                        .await
                }
            };
            let mut reload = Some(Box::pin(rpc(cancel_pipelined)));
            // Start and terminal refusal, or start, permission proposal and
            // prepared reload. Physical acceptance alone must not settle them.
            for records in 1..=required_records {
                let next_append = async {
                    loop {
                        let observation = handle.observe_ordered_audit_batch();
                        let (attempts, _) = handle
                            .drain_ordered_persistence_attempts_observed(
                                16,
                                false,
                                false,
                                observation.witness(),
                            )
                            .await
                            .unwrap();
                        if let [(RuntimeSideEffect::PersistTrackedAuditLog { work }, None)] =
                            attempts.as_slice()
                        {
                            return work.clone();
                        }
                        assert!(attempts.is_empty(), "unexpected audit offer: {attempts:?}");
                        tokio::task::yield_now().await;
                    }
                };
                let work = tokio::select! {
                    biased;
                    result = reload.as_mut().unwrap() => panic!("reload replied before audit offer {records}: {result:?}"),
                    work = next_append => work,
                };
                let receipt = work.receipt().unwrap();
                work.run_before_join_for_tests().await;
                assert!(matches!(receipt.status(), AuditAppendStatus::Accepted));
                assert!(!receipt.worker_joined());
                assert_eq!(
                    std::fs::read_to_string(&audit).unwrap().lines().count(),
                    records
                );
                tokio::select! {
                    biased;
                    result = reload.as_mut().unwrap() => panic!("reload replied before audit join {records}: {result:?}"),
                    result = handle.lifecycle_state() => assert_eq!(result.unwrap(), RuntimeLifecycleState::Running),
                }
                let read = handle.handle_control_input_for_connection(
                    encode_control_body(r#"{"jsonrpc":"2.0","id":"policy","method":"config/get","params":{"path":"permissions.approval_policy"}}"#),
                    4096,
                    ControlConnectionState::trusted_existing_client(primary.clone()),
                ).await.unwrap();
                let (body, _) = decode_control_frame(&read.output, 4096).unwrap();
                let policy: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(policy["result"]["value"], "ask", "{body}");
                if records == 1 {
                    let duplicate = rpc(false).await.unwrap();
                    let (body, _) = decode_control_frame(&duplicate.output, 4096).unwrap();
                    let pending: serde_json::Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(
                        pending["error"]["message"],
                        "idempotent request is still in progress"
                    );
                }
                if cancel_pipelined && records == 3 {
                    drop(reload.take());
                }
                work.execute_owned().await.unwrap();
                assert!(receipt.worker_joined());
            }
            std::fs::remove_file(&config).unwrap();
            let first = match reload {
                Some(reload) => reload.await.unwrap().output,
                None => {
                    // Let the actor process the completed join before replay.
                    handle.lifecycle_state().await.unwrap();
                    rpc(false).await.unwrap().output
                }
            };
            let (body, _) = decode_control_frame(&first, 4096).unwrap();
            let result: serde_json::Value = serde_json::from_str(&body).unwrap();
            if cancel_pipelined {
                assert_eq!(
                    result["error"]["message"], "audit restoration caller or runtime has closed",
                    "{body}"
                );
            } else if refusal == Some("disabled") {
                assert_eq!(
                    result["error"]["message"], "audit logging is required but disabled",
                    "{body}"
                );
            } else if refusal.is_some() {
                assert!(result["error"].is_object(), "{body}");
            } else {
                assert_eq!(result["result"]["applied"], true, "{body}");
            }
            assert_eq!(rpc(false).await.unwrap().output, first);
            assert_eq!(
                std::fs::read_to_string(&audit).unwrap().lines().count(),
                required_records
            );
            handle.shutdown().await.unwrap();
        };
        let (_, exit) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(Box::pin(client), Box::pin(actor.run()))
        })
        .await
        .unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            exit.service.legacy_search_available_for_tests(),
            !cancel_pipelined && refusal.is_none()
        );
        assert_eq!(
            exit.service
                .agent_scheduler()
                .snapshot()
                .max_concurrent_agents,
            if cancel_pipelined || refusal.is_some() {
                1
            } else {
                2
            },
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuditReloadOutcome {
    Installed { separate_bookkeeping: bool },
    WriteFailure,
    DirectorySyncFailure,
    Shutdown,
    ShutdownAfterSyncFailure,
    CallerDetached,
}

async fn assert_audit_reload_waits_for_join(outcome: AuditReloadOutcome) {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::security::audit::AuditAppendStatus;
    use crate::storage::transcript::{AgentTranscriptStore, TranscriptAppendBatch};
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let installed = matches!(outcome, AuditReloadOutcome::Installed { .. });
    let separate_bookkeeping = matches!(
        outcome,
        AuditReloadOutcome::Installed {
            separate_bookkeeping: true
        }
    );
    let fail_write = outcome == AuditReloadOutcome::WriteFailure;
    let fail_sync = matches!(
        outcome,
        AuditReloadOutcome::DirectorySyncFailure | AuditReloadOutcome::ShutdownAfterSyncFailure
    );

    let root = std::env::temp_dir().join(format!(
        "mez-audit-reload-join-{}",
        String::from(mez_agent::ContextBlockOccurrenceId::allocate())
    ));
    std::fs::create_dir(&root).unwrap();
    let config = root.join("config.toml");
    let audit = root.join("audit.jsonl");
    let disabled = format!(
        "[audit]\nrequired=true\nenabled=false\npath={}\n",
        serde_json::to_string(&audit).unwrap()
    );
    std::fs::write(&config, &disabled).unwrap();
    let mut service = test_service_with_event_log();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".into(),
            path: Some(config.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: disabled.clone(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("audit-reload-join", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let sibling = service
        .attach_primary(
            "audit-reload-sibling",
            true,
            Size::new(80, 24).unwrap(),
            120,
        )
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let enabled = disabled.replace("enabled=false", "enabled=true");

    let client = async {
        let rpc = |body| {
            handle.handle_control_input_for_connection_with_snapshots(
                encode_control_body(body),
                4096,
                ControlConnectionState::trusted_existing_client(primary.clone()),
                crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
            )
        };
        let parse = |output: &[u8]| {
            let (body, _) = decode_control_frame(output, 4096).unwrap();
            serde_json::from_str::<serde_json::Value>(&body).unwrap()
        };
        std::fs::write(&config, format!("{enabled}\n[history]\nlines=7\n")).unwrap();
        let mixed = rpc(r#"{"jsonrpc":"2.0","id":"mixed","method":"config/reload","params":{"idempotency_key":"mixed"}}"#).await.unwrap();
        assert_eq!(
            parse(&mixed.output)["error"]["message"],
            "audit logging is required but disabled"
        );
        assert!(!audit.exists());

        if fail_write {
            // A directory at the configured file path makes the real append fail.
            std::fs::create_dir(&audit).unwrap();
        }
        std::fs::write(&config, &enabled).unwrap();
        let replay = rpc(r#"{"jsonrpc":"2.0","id":"mixed","method":"config/reload","params":{"idempotency_key":"mixed"}}"#).await.unwrap();
        assert_eq!(replay.output, mixed.output);
        let mut restore = Box::pin(rpc(
            r#"{"jsonrpc":"2.0","id":"restore","method":"config/reload","params":{"idempotency_key":"restore"}}"#,
        ));
        let first_offer = async {
            loop {
                let observation = handle.observe_ordered_audit_batch();
                let (attempts, _) = handle
                    .drain_ordered_persistence_attempts_observed(
                        16,
                        false,
                        false,
                        observation.witness(),
                    )
                    .await
                    .unwrap();
                for (effect, _) in attempts {
                    if let RuntimeSideEffect::PersistTrackedAuditLog { work } = effect {
                        return work;
                    }
                }
                tokio::task::yield_now().await;
            }
        };
        let append = tokio::select! {
            result = &mut restore => panic!("reload replied before persistence: {result:?}"),
            append = first_offer => append,
        };
        let receipt = append.receipt().unwrap();
        if fail_sync {
            append.fail_directory_sync_for_tests();
        }
        append.run_before_join_for_tests().await;
        let bytes = if fail_write {
            assert!(matches!(
                receipt.status(),
                AuditAppendStatus::ReturnedFailure(_)
            ));
            assert!(audit.is_dir());
            // Removing the obstacle would let an incorrect retry succeed.
            std::fs::remove_dir(&audit).unwrap();
            None
        } else {
            if fail_sync {
                assert!(
                    matches!(receipt.status(), AuditAppendStatus::ReturnedFailure(error)
                    if error.message().contains("injected restore directory sync failure"))
                );
            } else {
                assert!(matches!(receipt.status(), AuditAppendStatus::Accepted));
            }
            Some(std::fs::read(&audit).unwrap())
        };
        assert!(!receipt.worker_joined());
        drop(append);

        let read = rpc(
            r#"{"jsonrpc":"2.0","id":"policy","method":"config/get","params":{"path":"audit.enabled"}}"#,
        );
        let state = tokio::select! {
            biased;
            result = &mut restore => panic!("reload replied without join: {result:?}"),
            result = read => result.unwrap(),
        };
        assert_eq!(parse(&state.output)["result"]["value"], false);
        let later = if installed {
            let store = AgentTranscriptStore::new(root.join("transcripts"));
            let row = TranscriptEntry {
                conversation_id: "after-audit-restore".into(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: TranscriptRole::User,
                turn_id: "after-audit-restore-turn".into(),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: "persist after restoration joins".into(),
            };
            let path = store.transcript_path(&row.conversation_id).unwrap();
            let batch = TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
            assert_eq!(
                handle
                    .queue_service_transcript_for_tests(
                        RuntimeSideEffect::PersistTranscriptEntries {
                            store: store.clone(),
                            path: path.clone(),
                            batch: batch.clone(),
                        }
                    )
                    .await
                    .unwrap(),
                1
            );
            assert!(
                store
                    .has_unsettled_append_receipts(&row.conversation_id)
                    .unwrap()
            );
            assert!(handle.drain_parallel_append(false).await.unwrap().is_none());
            assert!(
                handle
                    .drain_persistence_attempts(16)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(!path.exists());
            assert!(!receipt.worker_joined());
            Some((store, row, batch, path))
        } else {
            None
        };
        if matches!(
            outcome,
            AuditReloadOutcome::Shutdown | AuditReloadOutcome::ShutdownAfterSyncFailure
        ) {
            handle.shutdown().await.unwrap();
            assert!(receipt.worker_joined(), "shutdown acknowledged before join");
            let error = restore.await.unwrap_err();
            if fail_sync {
                assert!(
                    error
                        .message()
                        .contains("injected restore directory sync failure"),
                    "{error}"
                );
            }
            assert_eq!(std::fs::read(&audit).unwrap(), bytes.unwrap());
            return;
        }
        if outcome == AuditReloadOutcome::CallerDetached {
            let detach = handle
                .handle_control_input_for_connection(
                    encode_control_body(&serde_json::json!({
                        "jsonrpc": "2.0", "id": "detach", "method": "client/detach",
                        "params": {"client_id": primary.as_str(), "idempotency_key": "detach-restorer"}
                    }).to_string()),
                    4096,
                    ControlConnectionState::trusted_existing_client(sibling),
                )
                .await
                .unwrap();
            assert_eq!(parse(&detach.output)["result"]["detached"], true);
        }
        let observation = handle.observe_ordered_audit_batch();
        let (attempts, _) = handle
            .drain_ordered_persistence_attempts_observed(
                16,
                separate_bookkeeping,
                false,
                observation.witness(),
            )
            .await
            .unwrap();
        let [(RuntimeSideEffect::PersistTrackedAuditLog { work }, None)] = attempts.as_slice()
        else {
            panic!("expected the original restoration as the only replacement offer");
        };
        assert_eq!(work.receipt().unwrap(), receipt);
        work.execute_owned().await.unwrap();
        assert!(receipt.worker_joined());
        // No callback: the actor must observe the join itself.
        let response = restore.await.unwrap();
        let result = parse(&response.output);
        assert_eq!(result["id"], "restore");
        if fail_write || fail_sync {
            std::fs::write(&config, &disabled).unwrap();
            let replay = rpc(r#"{"jsonrpc":"2.0","id":"restore","method":"config/reload","params":{"idempotency_key":"restore"}}"#).await.unwrap();
            assert_eq!(replay.output, response.output);
        }
        if let Some(bytes) = bytes {
            if outcome == AuditReloadOutcome::CallerDetached {
                assert_eq!(result["error"]["message"], "control client is not attached");
            } else if outcome == AuditReloadOutcome::DirectorySyncFailure {
                assert!(
                    result["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("injected restore directory sync failure")
                );
            } else {
                assert!(result.get("result").is_some(), "{result}");
            }
            assert_eq!(std::fs::read(&audit).unwrap(), bytes);
        } else {
            assert!(result.get("error").is_some(), "{result}");
            assert!(!audit.exists());
        }
        if let Some((store, row, batch, path)) = later {
            assert!(
                !path.exists(),
                "writer offered the later append before adoption"
            );
            let report = crate::host::async_runtime::run_async_persistence_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 64,
                    drain_limit: 16,
                    idle_interval: Duration::from_millis(1),
                },
                |_, _| false,
            )
            .await
            .unwrap();
            assert_eq!(report.completed, 1);
            assert_eq!(report.failed, 0);
            assert_eq!(store.inspect(&row.conversation_id).unwrap(), vec![row]);
            assert!(store.pending_append_receipts().unwrap().is_empty());
            assert!(
                !handle
                    .owns_transcript_claim_for_tests(batch, path)
                    .await
                    .unwrap()
            );
        }
        handle.shutdown().await.unwrap();
    };
    let ((), exit) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(Box::pin(client), Box::pin(actor.run()))
    })
    .await
    .unwrap();
    assert_eq!(
        exit.service.config_layers()[0].text,
        if installed { enabled } else { disabled }
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// Hold an admitted hook across a live reload of required audit policy.
#[tokio::test(flavor = "current_thread")]
async fn async_hook_worker_survives_required_audit_reload() {
    Box::pin(qualify_hook_reload(false)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn completed_hook_survives_interrupted_delivery_during_reload() {
    Box::pin(qualify_hook_reload(true)).await;
}

async fn qualify_hook_reload(interrupt: bool) {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::host::async_runtime::build_async_persistence_side_effect_service;
    use crate::host::async_runtime::side_effects::run_async_hook_worker_with_event_observer_for_tests;
    use crate::protocol::event::EventKind;
    use crate::storage::transcript::TranscriptAppendBatch;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-hook-audit-{}",
        String::from(mez_agent::ContextBlockOccurrenceId::allocate())
    ));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("config.toml");
    let started = root.join("started");
    let release = root.join("release");
    let audit = root.join("audit.jsonl");
    let initial = format!(
        "[agents]\nrouting=false\ndefault_provider='local-chat'\ndefault_model_profile='default'\n\
         [providers.local-chat]\nkind='openai-compatible'\nbase_url='http://127.0.0.1:1/v1'\nmodels=['test-model']\ndefault_model='test-model'\n\
         [model_profiles.default]\nprovider='local-chat'\nmodel='test-model'\n\
         [audit]\nenabled=true\nrequired=true\npath={}\n\
         [hooks.held]\nevent='client_attach'\nprogram='/bin/sh'\n\
         timeout_ms=10000\nargs=['-c', 'printf x >> \"$1\"; while [ ! -e \"$2\" ]; do sleep 0.01; done; printf y >> \"$1\"; exit 7', 'hook', {}, {}]\n",
        serde_json::to_string(&audit).unwrap(),
        serde_json::to_string(&started).unwrap(),
        serde_json::to_string(&release).unwrap(),
    );
    std::fs::write(&path, &initial).unwrap();
    let mut service = test_service_with_event_log();
    service.use_hook_effect_adapter();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".into(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: initial.clone(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("audit-reload", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    // The attachment happened before actor ownership. Transfer its original
    // offer through the actor's normal side-effect admission before polling.
    let offers = service.drain_program_hook_transition().side_effects;
    assert!(
        matches!(&offers[..], [RuntimeSideEffect::RunProgramHook { plan, .. }] if plan.hook_id == "held")
    );
    let mut later_hook = offers[0].clone();
    if let RuntimeSideEffect::RunProgramHook { plan, .. } = &mut later_hook {
        plan.hook_id = "later-hook".into();
    }
    #[cfg(target_os = "linux")]
    let (sibling, sibling_work, sibling_store, sibling_cid) = {
        service.set_auth_store(crate::security::auth::AuthStore::new(
            crate::security::auth::AuthPaths::under_config_root(&root.join("auth")),
        ));
        service.set_agent_transcript_store(AgentTranscriptStore::new(root.join("sibling-store")));
        service
            .start_initial_pane_process(Some("cat >/dev/null"))
            .unwrap();
        let (turn, effect) = Box::pin(crate::host::async_runtime::prepare_audited_sibling(
            &mut service,
            &root,
        ))
        .await;
        let store = service.agent_turn_transcript_store(&turn).unwrap();
        let cid = service
            .agent_turn_ledger()
            .turn(&turn)
            .unwrap()
            .conversation_id
            .clone();
        // The sibling has its own already-written provider audit. Restore the
        // configured writer before the original attach hook is offered.
        service
            .replace_config_layers(service.config_layers().to_vec())
            .unwrap();
        (turn, effect, store, cid)
    };
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let store = AgentTranscriptStore::new(root.join("transcripts"));
    let row = TranscriptEntry {
        conversation_id: "independent-hook-reload".into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::User,
        turn_id: "independent-turn".into(),
        agent_id: "agent-independent".into(),
        pane_id: "%independent".into(),
        content: "independent row after hook refusal".into(),
    };
    let client = async {
        assert_eq!(handle.queue_runtime_side_effects(offers).await.unwrap(), 1);
        let worker_handle = handle.clone();
        let (hook_report, observed) = tokio::sync::oneshot::channel();
        let (hook_event, original_event) = tokio::sync::oneshot::channel();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let hook = AsyncRuntimeService::new_auxiliary("hook-reload", async move {
            let report = if interrupt {
                crate::host::async_runtime::side_effects::interrupt_hook_delivery_for_tests(
                    &worker_handle,
                    hook_event,
                )
                .await?
            } else {
                run_async_hook_worker_with_event_observer_for_tests(
                    &worker_handle,
                    AsyncRuntimeSideEffectServiceConfig {
                        max_polls: 2,
                        drain_limit: 1,
                        idle_interval: Duration::from_millis(1),
                    },
                    hook_event,
                )
                .await?
            };
            let units = report.completed;
            let _ = hook_report.send(report);
            Ok(AsyncRuntimeServiceExit::completed(units))
        });
        let writer = build_async_persistence_side_effect_service(
            "hook-reload-writer",
            handle.clone(),
            AsyncRuntimeSideEffectServiceConfig::default(),
        )
        .unwrap();
        let primary_service = AsyncRuntimeService::new("hook-reload-primary", async move {
            let _ = stopped.await;
            Ok(AsyncRuntimeServiceExit::completed(0))
        });
        let supervisor_handle = handle.clone();
        let mut supervision = tokio::spawn(async move {
            let result = supervise_async_runtime_services(
                vec![hook, writer, primary_service],
                std::future::pending(),
            )
            .await;
            let _ = supervisor_handle.shutdown().await;
            result
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let revoked = initial.replace("enabled=true", "enabled=false");
        assert!(handle.offer_program_hook().await.unwrap().is_none());
        std::fs::write(&path, &revoked).unwrap();
        let reload = handle.handle_control_input_for_connection_with_snapshots(
            encode_control_body(r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"hook-audit-reload"}}"#),
            4096,
            ControlConnectionState::trusted_existing_client(primary.clone()),
            crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
        ).await.unwrap();
        let (body, _) = decode_control_frame(&reload.output, 4096).unwrap();
        // The reload can commit its candidate before its final required audit
        // refuses. ConfigChanged and the installed layers prove adoption below.
        assert!(
            body.contains("audit logging is required but disabled")
                || body.contains(r#""operation":"reload""#),
            "{body}"
        );
        std::fs::write(&release, b"go").unwrap();
        let report = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = &mut supervision => panic!("supervision ended during hook refusal: {result:?}"),
                report = observed => report.expect("hook worker did not return a report"),
            }
        }).await.unwrap();
        let original = original_event.await.unwrap();
        let AsyncHookEvent::ProgramCompleted { receipt, .. } = &original else {
            panic!("expected the original hook completion: {original:?}");
        };
        assert!(!receipt.is_adopted());
        // No duplicate may supply the missing outcome. Observe it over live
        // control before delivering any copy of the worker's result.
        let reply = handle
            .handle_control_input_for_connection_with_snapshots(
                encode_control_body(
                    r#"{"jsonrpc":"2.0","id":"refusal","method":"event/list","params":{}}"#,
                ),
                16384,
                ControlConnectionState::trusted_existing_client(primary.clone()),
                crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&reply.output, 16384).unwrap();
        let events: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            events["result"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["object"]["hook_audit_refused"] == true)
                .count(),
            1,
            "missing original refusal before redelivery"
        );
        // Duplicate callback delivery is not authority to rerun the hook or
        // attempt its required audit again.
        for _ in 0..2 {
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::Hook(original.clone()));
            let ingress = handle.submit_runtime_events(batch).await.unwrap();
            assert_eq!(ingress.accepted, 1);
            assert_eq!(ingress.applied, 0);
            assert!(!receipt.is_adopted());
        }
        // Only settle an already-authorized response, never issue fresh
        // inference against the unavailable required writer.
        #[cfg(target_os = "linux")]
        {
            assert!(handle.agent_turn_is_running(&sibling).await.unwrap());
            assert_eq!(
                handle
                    .queue_runtime_side_effects(vec![sibling_work])
                    .await
                    .unwrap(),
                1
            );
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if !handle.agent_turn_is_running(&sibling).await.unwrap()
                        && let Ok(rows) = sibling_store.inspect(&sibling_cid)
                        && rows
                            .iter()
                            .filter(|row| {
                                row.turn_id == sibling
                                    && row.role == TranscriptRole::Assistant
                                    && row.content.contains("healthy sibling completed")
                            })
                            .count()
                            == 1
                        && sibling_store.pending_append_receipts().unwrap().is_empty()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("sibling must settle while audit remains disabled");
        }
        // Submit a separate conversation's storage work only after the hook
        // result was delivered. No new audit obligation is delegated here.
        let transcript_path = store.transcript_path(&row.conversation_id).unwrap();
        let append = TranscriptAppendBatch::owned_rows(vec![row.clone()]).unwrap();
        assert_eq!(
            handle
                .queue_service_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
                    path: transcript_path.clone(),
                    store: store.clone(),
                    batch: append.clone(),
                })
                .await
                .unwrap(),
            1
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let written = match store.inspect(&row.conversation_id) {
                    Ok(rows) => rows == [row.clone()],
                    Err(error)
                        if error.kind()
                            == mez_transcript_store::TranscriptStoreErrorKind::NotFound =>
                    {
                        false
                    }
                    Err(error) => panic!("could not inspect independent transcript: {error}"),
                };
                if written && store.pending_append_receipts().unwrap().is_empty() {
                    // Reading the event through the running actor cannot race
                    // ahead of the reducer that handled the writer's callback.
                    let reply = handle.handle_control_input_for_connection_with_snapshots(
                        encode_control_body(r#"{"jsonrpc":"2.0","id":"append-events","method":"event/list","params":{}}"#),
                        16384,
                        ControlConnectionState::trusted_existing_client(primary.clone()),
                        crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
                    ).await.unwrap();
                    let (body, _) = decode_control_frame(&reply.output, 16384).unwrap();
                    let response: serde_json::Value = serde_json::from_str(&body).unwrap();
                    let events = response["result"]["events"]
                        .as_array()
                        .unwrap_or_else(|| panic!("event/list did not return events: {body}"));
                    let completions = events.iter().filter(|event| {
                        let record = &event["object"];
                        event["kind"] == "diagnostic"
                            && record["worker"] == "async-persistence"
                            && record["target"] == "transcript"
                            && record["conversation_id"] == row.conversation_id.as_str()
                            && record["path"] == transcript_path.to_str().unwrap()
                            && record["state"] == "completed"
                            && record["bytes"].as_u64().is_some_and(|bytes| bytes > 0)
                    }).count();
                    if completions > 0 {
                        assert_eq!(completions, 1);
                        assert!(!handle
                            .owns_transcript_claim_for_tests(append.clone(), transcript_path.clone())
                            .await
                            .unwrap());
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            handle
                .queue_runtime_side_effects(vec![later_hook])
                .await
                .unwrap(),
            1
        );
        assert!(handle.offer_program_hook().await.unwrap().is_none());
        assert_eq!(
            handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        let agents = handle
            .handle_control_input_for_connection_with_snapshots(
                encode_control_body(
                    r#"{"jsonrpc":"2.0","id":"agents","method":"agent/list","params":{}}"#,
                ),
                4096,
                ControlConnectionState::trusted_existing_client(primary.clone()),
                crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&agents.output, 4096).unwrap();
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(response["id"], "agents");
        assert!(response.get("result").is_some(), "{body}");
        // Restoration authorizes new audit writes, not replay of the refused
        // hook launch or the already executed hook's refused completion.
        std::fs::write(&path, &initial).unwrap();
        let reenable = handle.handle_control_input_for_connection_with_snapshots(
            encode_control_body(r#"{"jsonrpc":"2.0","id":"reenable","method":"config/reload","params":{"idempotency_key":"hook-audit-reenable"}}"#),
            4096,
            ControlConnectionState::trusted_existing_client(primary),
            crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
        ).await.unwrap();
        let (body, _) = decode_control_frame(&reenable.output, 4096).unwrap();
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(response["id"], "reenable");
        assert!(response.get("result").is_some(), "{body}");
        let mut duplicate = RuntimeEventBatch::new();
        duplicate.push(RuntimeEvent::Hook(original.clone()));
        let ingress = handle.submit_runtime_events(duplicate).await.unwrap();
        assert_eq!(ingress.applied, 0);
        assert!(!receipt.is_adopted());
        assert!(handle.offer_program_hook().await.unwrap().is_none());
        assert!(!supervision.is_finished());
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), supervision)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        (report, receipt.clone())
    };
    let ((report, original_receipt), mut exit) =
        tokio::join!(Box::pin(client), Box::pin(actor.run()));
    #[cfg(target_os = "linux")]
    {
        exit.service.terminate_all_pane_processes().unwrap();
        assert_eq!(
            exit.service
                .agent_turn_ledger()
                .turn(&sibling)
                .unwrap()
                .state,
            mez_agent::AgentTurnState::Completed
        );
    }
    assert_eq!(exit.service.config_layers()[0].text, initial);
    assert!(matches!(
        exit.service.refused_program_hook_for_test(),
        Some(AsyncHookEvent::ProgramCompleted { receipt, plan, result, .. })
            if *receipt == original_receipt && !receipt.is_adopted() && plan.hook_id == "held"
                && result.hook_id == "held" && result.exit_code == Some(7)
    ));
    assert!(
        exit.service
            .event_log()
            .unwrap()
            .replay_for(&EventAudience::SessionView)
            .iter()
            .any(|event| event.kind == EventKind::ConfigChanged)
    );
    assert_eq!(
        exit.service
            .event_log()
            .unwrap()
            .replay_for(&EventAudience::SessionView)
            .iter()
            .filter(|event| event.payload == r#"{"hook_audit_refused":true}"#)
            .count(),
        1,
    );
    assert_eq!(std::fs::read(&started).unwrap(), b"xy");
    let records: Vec<_> = std::fs::read_to_string(&audit)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect();
    assert_eq!(
        records
            .iter()
            .filter(
                |entry| entry["action"] == "runtime_lifecycle_program_hook_start"
                    && entry["metadata"]["hook_id"] == "held"
            )
            .count(),
        1,
    );
    assert!(
        !records
            .iter()
            .any(|entry| entry["action"] == "runtime_lifecycle_program_hook")
    );
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(report.polls, if interrupt { 1 } else { 2 });
    assert_eq!(report.completed, 1);
    assert_eq!(report.submitted_events, usize::from(!interrupt));
    assert_eq!(report.applied_events, 0);
}

/// Adopt a failed legacy plan under the production event cap, then process
/// another hook through the same worker and actor.
#[tokio::test(flavor = "current_thread")]
async fn async_hook_worker_survives_oversized_failure_diagnostic() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();
    let exact_id = "ordinary\u{0008}hook";
    let client = async {
        for (hook_id, command, on_failure) in [
            ("x".repeat(4096), "exit 7", HookOnFailure::Ignore),
            ("\u{0001}".repeat(1000), "exit 7", HookOnFailure::Warn),
            (exact_id.into(), "exit 7", HookOnFailure::Warn),
            ("sibling".into(), "exit 0", HookOnFailure::Ignore),
        ] {
            handle
                .queue_runtime_side_effects(vec![RuntimeSideEffect::RunProgramHook {
                    plan: Box::new(HookExecutionPlan {
                        hook_id,
                        event: HookEvent::ClientDetach,
                        run_in_focused_shell: false,
                        target_pane_id: None,
                        blocks_on_shell_availability: false,
                        program: Some("/bin/sh".into()),
                        args: vec!["-c".into(), command.into()],
                        shell_command: None,
                        event_payload_json: "{}".into(),
                        timeout_ms: 1_000,
                        on_failure,
                    }),
                    triggering_event_completed: true,
                    continuation: None,
                }])
                .await
                .unwrap();
        }
        let report = run_async_hook_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 5,
                drain_limit: 1,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 5,
        )
        .await;
        assert_eq!(
            handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        handle.shutdown().await.unwrap();
        report
    };
    let (report, exit) = tokio::join!(client, actor.run());
    let report = report.unwrap();
    assert_eq!(report.completed, 4);
    assert_eq!(report.applied_events, 4);
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::SessionView);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.payload == r#"{"details_omitted":true}"#)
            .count(),
        2
    );
    let failure = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).ok())
        .find(|payload| payload["hook_id"] == exact_id)
        .expect("ordinary failure retains its details");
    assert_eq!(failure["failure_kind"], "ExitNonZero");
    assert_eq!(failure["on_failure"], "Warn");
}

/// Verifies that program hook side effects are executed by the async hook
/// worker and reported back through typed actor events. This keeps lifecycle
/// hook process latency out of the actor while preserving ordered runtime
/// application of hook results.
#[tokio::test(flavor = "current_thread")]
async fn async_hook_side_effect_service_executes_program_hooks() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-hook-complete-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let payload_path = root.join("payload.json");
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();

    let client = async {
        let queued = handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::RunProgramHook {
                plan: Box::new(HookExecutionPlan {
                    hook_id: "async-hook".to_string(),
                    event: HookEvent::ClientDetach,
                    run_in_focused_shell: false,
                    target_pane_id: None,
                    blocks_on_shell_availability: false,
                    program: Some("/bin/sh".to_string()),
                    args: vec![
                        "-c".to_string(),
                        "cat > \"$1\"".to_string(),
                        "hook".to_string(),
                        payload_path.display().to_string(),
                    ],
                    shell_command: None,
                    event_payload_json: r#"{"client_id":"primary"}"#.to_string(),
                    timeout_ms: 1_000,
                    on_failure: HookOnFailure::Warn,
                }),
                triggering_event_completed: true,
                continuation: None,
            }])
            .await
            .unwrap();
        assert_eq!(queued, 1);

        let report = run_async_hook_side_effect_service(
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
        assert_eq!(report.submitted_events, 1);
        assert_eq!(report.applied_events, 1);
        assert_eq!(
            std::fs::read_to_string(&payload_path).unwrap(),
            r#"{"client_id":"primary"}"#
        );
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert!(exit.commands_processed >= 4);
    let _ = std::fs::remove_dir_all(root);
}

/// Losing an issued worker is not proof of cancellation. Losing the actor
/// instead must fail delivery, not acknowledge an unobserved result.
#[tokio::test(flavor = "current_thread")]
async fn hook_delivery_distinguishes_worker_loss_from_actor_loss() {
    for lose_actor in [false, true] {
        let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
            .build()
            .unwrap();
        let client = async {
            handle
                .queue_runtime_side_effects(vec![RuntimeSideEffect::RunProgramHook {
                    plan: Box::new(HookExecutionPlan {
                        hook_id: "lost-worker".into(),
                        event: HookEvent::ClientDetach,
                        run_in_focused_shell: false,
                        target_pane_id: None,
                        blocks_on_shell_availability: false,
                        program: Some("/bin/true".into()),
                        args: vec![],
                        shell_command: None,
                        event_payload_json: "{}".into(),
                        timeout_ms: 1000,
                        on_failure: HookOnFailure::Warn,
                    }),
                    triggering_event_completed: true,
                    continuation: None,
                }])
                .await
                .unwrap();
            let mut offer = handle.offer_program_hook().await.unwrap().unwrap();
            let mut delivery = offer.take_delivery();
            let (receipt, _) = offer.begin().unwrap();
            delivery.issued(receipt.clone());
            if lose_actor {
                handle.shutdown().await.unwrap();
                assert!(
                    delivery
                        .publish(AsyncHookEvent::ProgramCancelled {
                            receipt: receipt.clone()
                        })
                        .is_err()
                );
            } else {
                drop(delivery);
                assert!(handle.offer_program_hook().await.unwrap().is_none());
                handle.shutdown().await.unwrap();
            }
            receipt
        };
        let (original, mut exit) = tokio::join!(Box::pin(client), Box::pin(actor.run()));
        assert!(!original.is_adopted());
        assert!(matches!(exit.service.refused_program_hook_for_test(),
            Some(AsyncHookEvent::ProgramRetirementUnproven {receipt, ..}) if *receipt == original));
    }
}

/// Real required hook completion: queued bytes, a visible line and a joined
/// append are distinct. Neither a duplicate nor shutdown may retry a write.
#[tokio::test(flavor = "current_thread")]
async fn required_hook_waits_for_exact_physical_join() {
    use crate::host::async_runtime::side_effects::run_async_hook_worker_with_event_observer_for_tests;
    use crate::security::audit::AuditAppendStatus;
    #[derive(Clone, Copy, PartialEq)]
    enum Boundary {
        Joined,
        DuplicateAtJoin,
        LateReceiptFailure,
        ReconciliationFailure,
        ConcurrentCleanupFailure,
        SyncFailure,
        ShutdownQueued,
        ShutdownEntered,
        ShutdownFailed,
    }
    use Boundary::*;
    for boundary in [
        Joined,
        DuplicateAtJoin,
        LateReceiptFailure,
        ReconciliationFailure,
        ConcurrentCleanupFailure,
        SyncFailure,
        ShutdownQueued,
        ShutdownEntered,
        ShutdownFailed,
    ] {
        let fail_sync = matches!(boundary, SyncFailure | ShutdownFailed);
        let root = std::env::temp_dir().join(format!(
            "mez-hook-join-{}",
            String::from(mez_agent::ContextBlockOccurrenceId::allocate())
        ));
        std::fs::create_dir(&root).unwrap();
        let audit = root.join("audit.jsonl");
        let mut service = test_service_with_event_log();
        service.use_hook_effect_adapter();
        service.replace_config_layers(vec![ConfigLayer {
            name: "primary".into(), path: Some(root.join("config.toml")),
            format: ConfigFormat::Toml, scope: ConfigScope::Primary, trusted: true,
            text: format!("[audit]\nenabled=true\nrequired=true\npath={}\n[hooks.joined]\nevent='client_attach'\nprogram='/bin/true'\n", serde_json::to_string(&audit).unwrap()),
        }]).unwrap();
        service
            .attach_primary("joined-hook", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        let offers = service.drain_program_hook_transition().side_effects;
        let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
            .build()
            .unwrap();
        actor.side_effect_routes.overflow_joined_hook_for_test = matches!(
            boundary,
            ReconciliationFailure | ConcurrentCleanupFailure | DuplicateAtJoin | LateReceiptFailure
        );
        let (selected, selected_rx) = tokio::sync::oneshot::channel();
        let (resume, resume_rx) = tokio::sync::oneshot::channel();
        if boundary == DuplicateAtJoin {
            actor.side_effect_routes.hold_duplicate_for_test = Some((selected, resume_rx));
        }
        let (release, predecessor) = tokio::sync::oneshot::channel();
        if boundary == LateReceiptFailure {
            use crate::storage::transcript::TranscriptAppendBatch;
            use mez_agent::transcript::{TranscriptEntry, TranscriptRole};
            // Force a real admission refusal only after shutdown closes ingress.
            actor.transcript_receipt_predecessor = Some(predecessor);
            actor.side_effect_routes.joined_hook_transcript_for_test =
                Some(RuntimeSideEffect::PersistTranscriptEntries {
                    store: AgentTranscriptStore::new(root.clone()),
                    path: root.join("wrong-target"),
                    batch: TranscriptAppendBatch::owned_rows(vec![TranscriptEntry {
                        conversation_id: "conversation-hook".into(),
                        sequence: 1,
                        created_at_unix_seconds: 1,
                        role: TranscriptRole::User,
                        turn_id: "turn-1".into(),
                        agent_id: "agent-%1".into(),
                        pane_id: "%1".into(),
                        content: "hook receipt".into(),
                    }])
                    .unwrap(),
                });
        }
        if boundary == ConcurrentCleanupFailure {
            actor.message_state.shutdown_storage_error =
                Some(crate::MezError::conflict("fixture storage failure"));
            // The actor reports a failed receipt task only at final join, after
            // the message shutdown reply. No transcript I/O is issued here.
            let worker = tokio::spawn(std::future::pending::<()>());
            worker.abort();
            actor.transcript_receipt_workers.push(worker);
        }
        let client = async {
            assert_eq!(handle.queue_runtime_side_effects(offers).await.unwrap(), 1);
            let (observer, observed) = tokio::sync::oneshot::channel();
            let report = run_async_hook_worker_with_event_observer_for_tests(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 1,
                    drain_limit: 1,
                    idle_interval: Duration::from_millis(1),
                },
                observer,
            )
            .await
            .unwrap();
            let event = observed.await.unwrap();
            let AsyncHookEvent::ProgramCompleted { receipt, .. } = &event else {
                panic!("expected actual child result")
            };
            assert!(!receipt.is_adopted(), "queued hook audit is not acceptance");
            assert_eq!(report.applied_events, 0);
            let observation = handle.observe_ordered_audit_batch();
            let (attempts, _) = handle
                .drain_ordered_persistence_attempts_observed(
                    16,
                    false,
                    false,
                    observation.witness(),
                )
                .await
                .unwrap();
            let work = attempts
                .into_iter()
                .find_map(|(effect, _)| match effect {
                    RuntimeSideEffect::PersistTrackedAuditLog { work } => Some(work),
                    _ => None,
                })
                .expect("required hook work");
            let physical = work.receipt().unwrap();
            if boundary == ShutdownQueued {
                let before = std::fs::read(&audit).unwrap();
                handle.shutdown().await.unwrap();
                assert!(!receipt.is_adopted());
                assert!(matches!(physical.status(), AuditAppendStatus::Failed(_)));
                assert!(work.execute_owned().await.is_err());
                assert_eq!(std::fs::read(&audit).unwrap(), before);
                return event;
            }
            if fail_sync {
                work.fail_directory_sync_for_tests();
            }
            work.run_before_join_for_tests().await;
            let bytes = std::fs::read(&audit).unwrap();
            assert!(!physical.worker_joined());
            if boundary == DuplicateAtJoin {
                // Hold an already selected duplicate between the loop poll and
                // event application. No caller remains to collect its reply.
                use crate::host::async_runtime::{
                    AsyncRuntimeRequest, AsyncRuntimeRequestEnvelope,
                };
                let mut batch = RuntimeEventBatch::new();
                batch.push(RuntimeEvent::Hook(event.clone()));
                let (reply, ignored) = tokio::sync::oneshot::channel();
                drop(ignored);
                handle
                    .sender
                    .send(AsyncRuntimeRequestEnvelope::new(
                        AsyncRuntimeRequest::SubmitRuntimeEvents {
                            batch,
                            release_reader_on_history_fence: false,
                            reply,
                        },
                    ))
                    .await
                    .unwrap();
                selected_rx.await.unwrap();
                work.execute_owned().await.unwrap();
                observation.finish();
                resume.send(()).unwrap();
                let error = handle.shutdown().await.unwrap_err();
                assert!(error.message().contains("consumed=1"), "{error:?}");
                assert!(receipt.is_adopted());
                assert_eq!(std::fs::read(&audit).unwrap(), bytes);
                return event;
            }
            if matches!(boundary, ShutdownEntered | ShutdownFailed) {
                let result = handle.shutdown().await;
                if fail_sync {
                    assert!(
                        result
                            .unwrap_err()
                            .message()
                            .contains("directory sync failure")
                    );
                } else {
                    result.unwrap();
                }
                assert!(physical.worker_joined());
                assert!(!receipt.is_adopted());
                assert_eq!(
                    matches!(physical.status(), AuditAppendStatus::ReturnedFailure(_)),
                    fail_sync
                );
                assert!(!work.execute_owned().await.unwrap().1);
                assert_eq!(std::fs::read(&audit).unwrap(), bytes);
                return event;
            }
            for joined in [false, true] {
                if joined {
                    work.execute_owned().await.unwrap();
                    observation.finish();
                }
                assert_eq!(
                    handle.lifecycle_state().await.unwrap(),
                    RuntimeLifecycleState::Running
                );
                let mut batch = RuntimeEventBatch::new();
                batch.push(RuntimeEvent::Hook(event.clone()));
                assert_eq!(
                    handle.submit_runtime_events(batch).await.unwrap().applied,
                    0
                );
                assert_eq!(receipt.is_adopted(), joined && !fail_sync);
            }
            assert_eq!(std::fs::read(&audit).unwrap(), bytes);
            if boundary == ConcurrentCleanupFailure {
                // No offer poll: shutdown is the sole observer of the consumed reply.
                let error = handle.shutdown().await.unwrap_err();
                assert!(error.message().contains("fixture storage failure"));
                assert!(error.message().contains("consumed=1"), "{error:?}");
                assert_eq!(std::fs::read(&audit).unwrap(), bytes);
                return event;
            }
            if boundary == LateReceiptFailure {
                assert!(handle.offer_program_hook().await.unwrap().is_none());
                let error = handle.shutdown().await.unwrap_err();
                release.send(()).unwrap();
                assert!(error.message().contains("consumed=1"), "{error:?}");
                return event;
            }
            if boundary == ReconciliationFailure {
                let error = handle.offer_program_hook().await.unwrap_err();
                assert!(error.message().contains("consumed=1"), "{error:?}");
                assert_eq!(
                    handle.shutdown().await.unwrap_err().message(),
                    error.message()
                );
                assert_eq!(std::fs::read(&audit).unwrap(), bytes);
                return event;
            }
            let result = handle.shutdown().await;
            if fail_sync {
                assert!(
                    result
                        .unwrap_err()
                        .message()
                        .contains("directory sync failure")
                );
            } else {
                result.unwrap();
            }
            event
        };
        let (event, mut exit) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(Box::pin(client), Box::pin(actor.run()))
        })
        .await
        .unwrap();
        if boundary == LateReceiptFailure {
            let error = exit.shutdown_result.as_ref().unwrap().as_ref().unwrap_err();
            assert!(error.message().contains("consumed=1"), "{error:?}");
            assert!(
                error
                    .message()
                    .contains("ordinary transcript receipt target changed"),
                "{error:?}"
            );
        }
        if fail_sync {
            let error = exit.shutdown_result.as_ref().unwrap().as_ref().unwrap_err();
            assert!(
                error.message().contains("directory sync failure"),
                "{error:?}"
            );
        }
        if boundary == ConcurrentCleanupFailure {
            let error = exit.shutdown_result.unwrap().unwrap_err();
            assert!(error.message().contains("fixture storage failure"));
            assert!(error.message().contains("consumed=1"));
            assert!(
                error
                    .message()
                    .contains("transcript receipt admission task did not exit normally"),
                "{error:?}"
            );
        }
        assert_eq!(
            exit.service.refused_program_hook_for_test(),
            (!matches!(
                boundary,
                Joined
                    | ReconciliationFailure
                    | ConcurrentCleanupFailure
                    | DuplicateAtJoin
                    | LateReceiptFailure
            ))
            .then_some(&event)
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// Verifies the hook worker claims its dedicated FIFO route without scanning
/// or consuming unrelated provider dispatch work from the compatibility queue.
#[tokio::test(flavor = "current_thread")]
async fn async_hook_drain_preserves_unrelated_provider_dispatch() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();

    let client = async {
        handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::DispatchAgentProvider {
                    agent_id: AgentId::opaque("agent-%1").unwrap(),
                    turn_id: "turn-hook-route".to_string(),
                },
                RuntimeSideEffect::RunProgramHook {
                    plan: Box::new(HookExecutionPlan {
                        hook_id: "hook-route".to_string(),
                        event: HookEvent::ClientDetach,
                        run_in_focused_shell: false,
                        target_pane_id: None,
                        blocks_on_shell_availability: false,
                        program: Some("true".to_string()),
                        args: Vec::new(),
                        shell_command: None,
                        event_payload_json: "{}".to_string(),
                        timeout_ms: 1_000,
                        on_failure: HookOnFailure::Warn,
                    }),
                    triggering_event_completed: true,
                    continuation: None,
                },
            ])
            .await
            .unwrap();

        let offer = handle.offer_program_hook().await.unwrap().unwrap();
        assert!(handle.offer_program_hook().await.unwrap().is_none());
        // A dropped reply leaves an unstarted offer, not permission to replay
        // a child. The next poll gets the exact original queued plan.
        drop(offer);
        let offer = handle.offer_program_hook().await.unwrap().unwrap();
        let (receipt, effect) = offer.begin().unwrap();
        assert!(
            matches!(&effect, RuntimeSideEffect::RunProgramHook { plan, .. } if plan.hook_id == "hook-route")
        );
        // The second poll is not empty simply because no other work exists.
        handle
            .queue_runtime_side_effects(vec![effect.clone()])
            .await
            .unwrap();
        assert!(handle.offer_program_hook().await.unwrap().is_none());
        let mut stale = RuntimeEventBatch::new();
        stale.push(RuntimeEvent::Hook(AsyncHookEvent::ProgramCancelled {
            receipt: Default::default(),
        }));
        let ingress = handle.submit_runtime_events(stale).await.unwrap();
        assert_eq!(ingress.applied, 0);
        assert!(!receipt.is_adopted());
        assert!(handle.offer_program_hook().await.unwrap().is_none());
        // A failed wait is not a cancellation acknowledgement. Retain the
        // first diagnostic and let unrelated work continue through the actor.
        for error in ["original wait error", "duplicate wait error"] {
            let mut unproven = RuntimeEventBatch::new();
            unproven.push(RuntimeEvent::Hook(
                AsyncHookEvent::ProgramRetirementUnproven {
                    receipt: receipt.clone(),
                    error: error.into(),
                },
            ));
            assert_eq!(
                handle
                    .submit_runtime_events(unproven)
                    .await
                    .unwrap()
                    .applied,
                0
            );
        }
        let mut cancellation = RuntimeEventBatch::new();
        cancellation.push(RuntimeEvent::Hook(AsyncHookEvent::ProgramCancelled {
            receipt: receipt.clone(),
        }));
        assert_eq!(
            handle
                .submit_runtime_events(cancellation)
                .await
                .unwrap()
                .applied,
            0
        );
        assert!(!receipt.is_adopted());
        assert!(handle.offer_program_hook().await.unwrap().is_none());
        assert_eq!(
            handle.drain_hook_side_effects(1).await.unwrap(),
            vec![effect]
        );
        assert_eq!(
            handle
                .drain_agent_provider_dispatch_side_effects(1)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::DispatchAgentProvider {
                agent_id: AgentId::opaque("agent-%1").unwrap(),
                turn_id: "turn-hook-route".to_string(),
            }]
        );
        assert_eq!(
            handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        handle.shutdown().await.unwrap();
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert!(matches!(
        exit.service.refused_program_hook_for_test(),
        Some(AsyncHookEvent::ProgramRetirementUnproven { error, .. })
            if error == "original wait error"
    ));
}

/// Verifies a slow program hook executes outside serialized actor ownership.
///
/// A lifecycle-state heartbeat must complete while the hook worker is still
/// waiting on the child. If hook execution moves back into actor application,
/// this bounded heartbeat times out behind the slow subprocess.
#[tokio::test(flavor = "current_thread")]
async fn async_hook_worker_does_not_block_actor_heartbeats() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();

    let client = async {
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::RunProgramHook {
                plan: Box::new(HookExecutionPlan {
                    hook_id: "slow-hook".to_string(),
                    event: HookEvent::ClientDetach,
                    run_in_focused_shell: false,
                    target_pane_id: None,
                    blocks_on_shell_availability: false,
                    program: Some("/bin/sh".to_string()),
                    args: vec!["-c".to_string(), "sleep 0.2".to_string()],
                    shell_command: None,
                    event_payload_json: "{}".to_string(),
                    timeout_ms: 1_000,
                    on_failure: HookOnFailure::Warn,
                }),
                triggering_event_completed: true,
                continuation: None,
            }])
            .await
            .unwrap();
        let worker_handle = handle.clone();
        let worker = async move {
            run_async_hook_side_effect_service(
                &worker_handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 2,
                    drain_limit: 8,
                    idle_interval: Duration::from_millis(1),
                },
                |polls, _| polls >= 2,
            )
            .await
            .unwrap()
        };
        let heartbeat = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            tokio::time::timeout(Duration::from_millis(50), handle.lifecycle_state())
                .await
                .expect("actor heartbeat should not wait for program hook completion")
                .unwrap()
        };

        let (report, lifecycle) = tokio::join!(worker, heartbeat);

        assert_eq!(lifecycle, RuntimeLifecycleState::Running);
        assert_eq!(report.completed, 1);
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert!(exit.commands_processed >= 5);
}
