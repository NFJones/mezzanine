//! Saved-fork storage ownership across the actual actor and command supervisor.
//!
//! Owned synthetic history and managed fixture shells exercise blocking source
//! acquisition, responsive control, actor adoption and durable binding recovery.
//! No provider requests, credentials or historical actions are executed.

use super::super::*;
use crate::control_client::{decode_control_frame, encode_control_body};
use crate::host::async_runtime::run_async_agent_command_service;

/// The real supervisor aborts auxiliary services on explicit cancellation,
/// last-primary completion, and primary error. Its report must wait for the
/// separately retained fork owner, not detach a blocking task when aborting the
/// command wrapper. The source lease stays held until supervision has returned.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_saved_fork_supervisor_observes_retirement_on_all_exit_paths() {
    for mode in [
        "shutdown",
        "last-primary",
        "error",
        "published",
        "draining",
        "failed-draining",
    ] {
        let root =
            std::env::temp_dir().join(format!("mez-fork-supervision-{}", rand::random::<u64>()));
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        store
            .append(&mez_agent::transcript::TranscriptEntry {
                conversation_id: "supervised-source".into(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: mez_agent::transcript::TranscriptRole::User,
                turn_id: "owned-turn".into(),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: "owned source".into(),
            })
            .unwrap();
        let mut service = test_service();
        service.set_agent_transcript_store(store.clone());
        let primary = service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        service
            .start_initial_pane_process(Some("cat >/dev/null"))
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        service
            .agent_shell_store_mut()
            .bind_conversation("%1", "supervised-source", 1)
            .unwrap();
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        service.set_deferred_agent_command_probe_for_tests(started.clone(), release.clone());
        let source_lock = if matches!(mode, "published" | "draining" | "failed-draining") {
            None
        } else {
            Some(
                store
                    .lock_presentation_snapshot("supervised-source")
                    .unwrap()
                    .0,
            )
        };
        let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
            .build()
            .unwrap();
        let client = async {
            let command_service =
                crate::host::async_runtime::provider::build_async_agent_command_service(
                    "commands",
                    handle.clone(),
                    AsyncAgentProviderServiceConfig::new(2)
                        .unwrap()
                        .with_idle_interval(Duration::from_millis(5))
                        .unwrap(),
                )
                .unwrap();
            let retirement = command_service.saved_fork_retirement.clone().unwrap();
            let publication_gate = matches!(mode, "published" | "draining" | "failed-draining")
                .then(|| retirement.gate_publication_for_tests());
            let (primary_tx, primary_rx) = tokio::sync::oneshot::channel();
            let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
            let primary_service = AsyncRuntimeService::new("owned-primary", async move {
                primary_rx.await.unwrap();
                if mode == "error" {
                    Err(MezError::invalid_state("owned primary failure"))
                } else {
                    Ok(AsyncRuntimeServiceExit::completed(1))
                }
            });
            let supervisor = tokio::spawn(supervise_async_runtime_services(
                vec![primary_service, command_service],
                async move {
                    let _ = cancel_rx.await;
                },
            ));
            handle
                .apply_attached_terminal_step_plan(
                    primary.clone(),
                    AttachedTerminalClientStepPlan {
                        actions: vec![TerminalClientLoopAction::ForwardToPane(
                            b"/fork supervised-target\r".to_vec(),
                        )],
                        output_lines: Vec::new(),
                        output_line_style_spans: Vec::new(),
                        input_hangup: false,
                        output_hangup: false,
                        error_roles: Vec::new(),
                    },
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), started.notified())
                .await
                .unwrap();
            release.notify_one();
            tokio::time::timeout(Duration::from_secs(2), started.notified())
                .await
                .unwrap();
            assert_eq!(retirement.retained_workers_for_tests(), 1);
            if let Some((published, _)) = &publication_gate {
                tokio::time::timeout(Duration::from_secs(2), published.notified())
                    .await
                    .unwrap();
                assert!(root.join("supervised-target").is_dir());
                if matches!(mode, "draining" | "failed-draining") {
                    if mode == "failed-draining" {
                        retirement.fail_worker_for_tests();
                    } else {
                        retirement.request_stop();
                    }
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while !retirement.draining_for_tests() {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                }
            }
            if matches!(
                mode,
                "shutdown" | "published" | "draining" | "failed-draining"
            ) {
                cancel_tx.send(()).unwrap();
            } else {
                primary_tx.send(()).unwrap();
            }
            if let Some((_, release)) = publication_gate {
                let takeover = tokio::time::timeout(
                    Duration::from_secs(2),
                    retirement.wait_for_takeover_for_tests(),
                )
                .await;
                let premature = supervisor.is_finished();
                // Release even on a failed phase assertion so the fixture never
                // strands an owned blocking producer behind its own test gate.
                release.notify_one();
                takeover.expect("supervisor must causally take exact worker ownership");
                assert!(
                    !premature,
                    "supervisor must wait for the gated publication owner"
                );
                assert_eq!(
                    retirement.retained_workers_for_tests(),
                    0,
                    "supervisor must have taken exact worker ownership before release"
                );
            }
            let result = tokio::time::timeout(Duration::from_secs(2), supervisor)
                .await
                .expect("supervisor must cancel held acquisition and observe true retirement")
                .unwrap();
            if mode == "failed-draining" {
                assert!(
                    result
                        .unwrap_err()
                        .message()
                        .contains("owned consumed worker failure")
                );
            } else if mode == "error" {
                assert!(
                    result
                        .unwrap_err()
                        .message()
                        .contains("owned primary failure")
                );
            } else {
                let report = result.unwrap();
                assert_eq!(report.shutdown_requested, mode != "last-primary");
                assert!(
                    report
                        .services
                        .iter()
                        .any(|service| service.name == "commands")
                );
            }
            assert_eq!(retirement.retained_workers_for_tests(), 0);
            assert!(!root.join("supervised-target").exists());
            drop(source_lock);
            assert!(store.saved_session("supervised-target").unwrap().is_none());
            assert_eq!(store.inspect("supervised-source").unwrap().len(), 1);
            handle.shutdown().await.unwrap();
        };
        let ((), mut exit) = tokio::join!(client, actor.run());
        exit.service.terminate_all_pane_processes().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// Stopping the real command service during source-lock acquisition requests
/// fork cancellation and observes its wrapper through actual blocking retirement.
/// The fixture keeps the source locked until the service returns: shutdown must
/// not depend on a successful copy or leave a delayed target writer behind.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_saved_fork_stop_retires_blocked_publication_owner() {
    blocked_saved_fork_retirement().await;
}

/// Advance the actual execution timeout, not the actor settlement timeout.
/// Keep the original blocking task behind a retirement gate after cancellation
/// so the supervisor must demonstrate that it owns the join, not just the reply.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_saved_fork_deadline_observes_blocked_owner_retirement() {
    use futures_util::FutureExt;
    use std::sync::atomic::Ordering::{Acquire, Release};
    use tokio::time::{Instant, advance, pause, resume};

    struct ReleaseOnDrop<'a>(&'a tokio::sync::Notify);
    impl Drop for ReleaseOnDrop<'_> {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    let root = std::env::temp_dir().join(format!("mez-fork-deadline-{}", rand::random::<u64>()));
    std::fs::create_dir(&root).unwrap();
    let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
    let source = "stop-source";
    let target = "stop-target";
    store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: source.into(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "fixture-turn".into(),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: "owned source".into(),
        })
        .unwrap();
    store
        .save_compaction_epoch(source, 1, "owned summary")
        .unwrap();
    let entries = store.inspect(source).unwrap();
    let epoch = store.compaction_epoch(source).unwrap();
    let mut service = test_service();
    service.set_agent_transcript_store(store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", source, 1)
        .unwrap();
    let (source_lock, _, _) = store.lock_presentation_snapshot(source).unwrap();
    let contention = store.observe_fork_lock_contention_for_tests(source);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let command_service = crate::host::async_runtime::provider::build_async_agent_command_service(
        "commands",
        handle.clone(),
        AsyncAgentProviderServiceConfig::new(1).unwrap(),
    )
    .unwrap();
    let retirement = command_service.saved_fork_retirement.clone().unwrap();
    let probe = retirement.observe_deadline_for_tests();

    let client = async {
        // A real-time watchdog also inhibits Tokio's idle auto-advance even
        // before the fork starts and after it retires (Tokio's blocking pool).
        let (done, watchdog) = std::sync::mpsc::channel::<()>();
        let mut watchdog = tokio::task::spawn_blocking(move || {
            let _ = watchdog.recv_timeout(Duration::from_secs(10));
        });
        let (stop, cancelled) = tokio::sync::oneshot::channel();
        let mut supervisor = tokio::spawn(supervise_async_runtime_services(
            vec![command_service],
            async move {
                let _ = cancelled.await;
            },
        ));
        let mut supervisor_observed = false;
        pause();
        let scenario = async {
            let source_lock = source_lock;
            let release = ReleaseOnDrop(&probe.release_blocking);
            handle
                .apply_attached_terminal_step_plan(
                    primary,
                    AttachedTerminalClientStepPlan {
                        actions: vec![TerminalClientLoopAction::ForwardToPane(
                            b"/fork stop-target\r".to_vec(),
                        )],
                        output_lines: Vec::new(),
                        output_line_style_spans: Vec::new(),
                        input_hangup: false,
                        output_hangup: false,
                        error_roles: Vec::new(),
                    },
                )
                .await
                .unwrap();
            probe.registered.notified().await;
            let registered = probe.registration.lock().unwrap().take().unwrap();
            let deadline = registered.deadline;
            assert_eq!(deadline - registered.armed_at, Duration::from_secs(120));
            tokio::task::spawn_blocking(move || contention.recv_timeout(Duration::from_secs(5)))
                .await
                .unwrap()
                .expect("original worker must contend on the held source flock");

            let margin = Duration::from_millis(10);
            advance(deadline - Instant::now() - margin).await;
            // Advancing the clock does not itself poll a still-pending timer.
            // Ask its owning task to poll the same Timeout at this instant.
            probe.repoll_requested.store(true, Release);
            probe.repoll.wake();
            probe.still_pending.notified().await;
            assert_eq!(Instant::now(), deadline - margin);
            let settled = probe.settled.notified();
            tokio::pin!(settled);
            tokio::select! {
                biased;
                _ = &mut settled => panic!("fork settled before execution deadline"),
                _ = std::future::ready(()) => {}
            }
            assert!(!registered.cancelled.load(Acquire));
            assert_eq!(retirement.retained_workers_for_tests(), 1);
            assert!(!supervisor.is_finished());
            assert!(!root.join(target).exists());

            advance(margin * 2).await;
            settled.await;
            assert!(
                registered.cancelled.load(Acquire),
                "timeout must cancel the exact fork before requesting service stop"
            );
            probe.blocking_done.notified().await;
            assert!(
                probe.acquisition_cancelled.load(Acquire),
                "the original worker must report storage cancellation"
            );
            assert_eq!(
                Instant::now(),
                deadline + margin,
                "do not advance the settlement clock"
            );
            let view = handle
                .render_client_view(
                    ClientViewRole::Primary,
                    Size::new(80, 24).unwrap(),
                    TerminalClientLoopConfig::default(),
                )
                .await
                .unwrap()
                .unwrap()
                .lines
                .join("\n");
            assert!(view.contains("exceeded its"));
            assert!(!view.contains("forked=true"));
            assert!(!root.join(target).exists());
            stop.send(()).unwrap();
            tokio::select! {
                biased;
                _ = &mut supervisor => {
                    supervisor_observed = true;
                    panic!("supervisor returned before the original blocking owner retired");
                }
                _ = retirement.wait_for_takeover_for_tests() => {}
            }
            assert!(!supervisor.is_finished());
            assert!(!probe.joined.load(Acquire));
            drop(release);
            let report = (&mut supervisor).await;
            supervisor_observed = true;
            let report = report.unwrap().unwrap();
            assert!(report.shutdown_requested);
            assert!(
                probe.joined.load(Acquire),
                "supervisor must observe the original blocking join"
            );
            assert_eq!(retirement.retained_workers_for_tests(), 0);
            assert!(!root.join(target).exists());
            drop(source_lock);
            assert!(store.saved_session(target).unwrap().is_none());
            assert_eq!(store.inspect(source).unwrap(), entries);
            assert_eq!(store.compaction_epoch(source).unwrap(), epoch);
        };
        let outcome = tokio::select! {
            outcome = std::panic::AssertUnwindSafe(scenario).catch_unwind() => Some(outcome),
            _ = &mut watchdog => None,
        };
        resume();
        drop(done);
        if outcome.is_some() {
            watchdog.await.unwrap();
        }
        // On failure, dropping the scenario releases the source and the
        // blocking gate and closes the stop sender. Keep actor ingress alive
        // while the supervisor performs ordinary retirement.
        if !supervisor_observed
            && tokio::time::timeout(Duration::from_secs(5), &mut supervisor)
                .await
                .is_err()
        {
            supervisor.abort();
            let _ = supervisor.await;
        }
        handle.shutdown().await.unwrap();
        outcome
    };
    let (outcome, mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
    std::fs::remove_dir_all(root).unwrap();
    if let Err(panic) = outcome.expect("saved fork scenario exceeded the real watchdog") {
        std::panic::resume_unwind(panic);
    }
}

/// Runs explicit-stop retirement with an owned source lease.
/// The source remains locked until both supervisor and its fork owner have exited.
async fn blocked_saved_fork_retirement() {
    let root = std::env::temp_dir().join(format!("mez-fork-stop-{}", rand::random::<u64>()));
    let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
    store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "stop-source".into(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "fixture-turn".into(),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: "owned source".into(),
        })
        .unwrap();
    store
        .save_compaction_epoch("stop-source", 1, "owned summary")
        .unwrap();
    let mut service = test_service();
    service.set_agent_transcript_store(store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "stop-source", 1)
        .unwrap();
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    service.set_deferred_agent_command_probe_for_tests(started.clone(), release.clone());
    let (source_lock, _, _) = store.lock_presentation_snapshot("stop-source").unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let client = async {
        let worker_handle = handle.clone();
        let worker_stop = stop.clone();
        let worker = tokio::spawn(async move {
            run_async_agent_command_service(
                &worker_handle,
                AsyncAgentProviderServiceConfig::new(1)
                    .unwrap()
                    .with_idle_interval(Duration::from_millis(5))
                    .unwrap(),
                move |_, _| worker_stop.load(std::sync::atomic::Ordering::Acquire),
            )
            .await
        });
        handle
            .apply_attached_terminal_step_plan(
                primary.clone(),
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(
                        b"/fork stop-target\r".to_vec(),
                    )],
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        release.notify_one();
        stop.store(true, std::sync::atomic::Ordering::Release);
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .expect("stop must cancel and observe lock acquisition without releasing source")
            .unwrap()
            .unwrap();
        assert!(!root.join("stop-target").exists());
        drop(source_lock);
        let view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!view.lines.join("\n").contains("forked=true"));
        assert_eq!(store.inspect("stop-source").unwrap().len(), 1);
        assert!(store.saved_session("stop-target").unwrap().is_none());
        handle.shutdown().await.unwrap();
    };
    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// A held source lease blocks the real command worker, not the actor. The actual
/// supervisor must publish/adopt the inherited epoch, settle the projected result
/// and queue binding persistence without recursively locking its target lease.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_saved_fork_store_lock_keeps_control_responsive_and_checkpoints() {
    let root = std::env::temp_dir().join(format!("mez-actor-saved-fork-{}", rand::random::<u64>()));
    let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
    for sequence in 1..=100 {
        store
            .append(&mez_agent::transcript::TranscriptEntry {
                conversation_id: "actor-source".into(),
                sequence,
                created_at_unix_seconds: sequence,
                role: mez_agent::transcript::TranscriptRole::User,
                turn_id: format!("turn-{sequence}"),
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                content: format!("row-{sequence}"),
            })
            .unwrap();
    }
    store
        .save_compaction_epoch("actor-source", 80, "actor saved summary")
        .unwrap();
    let mut service = test_service();
    service.set_agent_transcript_store(store.clone());
    let session_id = service.session().id.to_string();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "actor-source", 100)
        .unwrap();
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    service.set_deferred_agent_command_probe_for_tests(started.clone(), release.clone());
    let (source_lock, _, _) = store.lock_presentation_snapshot("actor-source").unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let client = async {
        let worker_handle = handle.clone();
        let worker_stop = stop.clone();
        let worker = tokio::spawn(async move {
            run_async_agent_command_service(
                &worker_handle,
                AsyncAgentProviderServiceConfig::new(1)
                    .unwrap()
                    .with_idle_interval(Duration::from_millis(5))
                    .unwrap(),
                move |_, state| {
                    worker_stop.load(std::sync::atomic::Ordering::Acquire)
                        || matches!(state, RuntimeLifecycleState::Stopping)
                },
            )
            .await
        });
        let input = encode_control_body(
            r#"{"jsonrpc":"2.0","id":"actor-fork","method":"agent/shell/command","params":{"idempotency_key":"actor-fork-once","input":"/fork actor-target"}}"#,
        );
        let first = handle
            .handle_control_input_for_connection(
                input.clone(),
                4096,
                ControlConnectionState::trusted_existing_client(primary.clone()),
            )
            .await
            .unwrap();
        let (acknowledgment, _) = decode_control_frame(&first.output, 4096).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&acknowledgment).unwrap()["result"],
            serde_json::json!({"pane_id":"%1", "input":"/fork actor-target", "kind":"mutated", "command":"fork", "body":null, "turn":null})
        );
        let duplicate = handle
            .handle_control_input_for_connection(input.clone(), 4096, first.connection)
            .await
            .unwrap();
        assert_eq!(
            decode_control_frame(&duplicate.output, 4096).unwrap().0,
            acknowledgment
        );
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        release.notify_one();
        let view = tokio::time::timeout(
            Duration::from_secs(2),
            handle.render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            ),
        )
        .await
        .expect("held store lock must not block actor control")
        .unwrap()
        .unwrap();
        assert!(view.lines.join("\n").contains("command running"));
        assert!(!root.join("actor-target").exists());
        drop(source_lock);
        let mut checkpoints = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                for effect in handle.drain_runtime_side_effects(128).await.unwrap() {
                    if let RuntimeSideEffect::PersistAgentSessionMetadata { .. } = &effect {
                        checkpoints.push(effect);
                    }
                }
                if checkpoints.iter().any(|effect| {
                    matches!(effect,
                    RuntimeSideEffect::PersistAgentSessionMetadata { records, .. }
                        if records.iter().any(|record| record.conversation_id == "actor-target"))
                }) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual supervisor adoption must settle without target-lock recursion");
        let mut persisted = false;
        for effect in checkpoints {
            if let RuntimeSideEffect::PersistAgentSessionMetadata {
                store,
                mezzanine_session_id,
                records,
                ..
            } = effect
            {
                persisted |= records
                    .iter()
                    .any(|record| record.conversation_id == "actor-target");
                tokio::task::spawn_blocking(move || {
                    store.save_agent_session_metadata_checkpoint(&mezzanine_session_id, &records)
                })
                .await
                .unwrap()
                .unwrap();
            }
        }
        assert!(
            persisted,
            "adopted target binding must queue its own checkpoint"
        );
        let reopened = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        assert!(
            reopened
                .load_agent_session_metadata(&session_id)
                .unwrap()
                .iter()
                .any(|metadata| metadata.conversation_id == "actor-target")
        );
        assert_eq!(
            reopened
                .compaction_epoch("actor-target")
                .unwrap()
                .unwrap()
                .through_sequence,
            80
        );
        assert_eq!(reopened.inspect("actor-target").unwrap().len(), 100);
        let mut last_view = String::new();
        let completion = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let view = handle
                    .render_client_view(
                        ClientViewRole::Primary,
                        Size::new(80, 24).unwrap(),
                        TerminalClientLoopConfig::default(),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                last_view = view.lines.join("\n");
                if last_view.contains(
                    "forked 100 transcript entries from %1 into %2; conversation actor-target.",
                ) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(
            completion.is_ok(),
            "control completion missing from source view: {last_view}"
        );
        let completed_retry = handle
            .handle_control_input_for_connection(input, 4096, duplicate.connection)
            .await
            .unwrap();
        assert_eq!(
            decode_control_frame(&completed_retry.output, 4096)
                .unwrap()
                .0,
            acknowledgment
        );
        stop.store(true, std::sync::atomic::Ordering::Release);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), worker)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                >= 1
        );
        handle.shutdown().await.unwrap();
    };
    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
