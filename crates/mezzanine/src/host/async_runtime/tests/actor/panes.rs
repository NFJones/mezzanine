//! Async-runtime tests owned by panes behavior.

use super::super::*;

/// Verifies that a typed pane-output runtime event is applied by the actor using
/// the same terminal-screen, OSC, shell-transaction, event-log, and title-update
/// machinery as the legacy polling path. This closes the first production gap
/// between the async pane driver boundary and visible runtime state.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_applies_pane_output_events_to_rendered_view() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: b"event-output\n".to_vec(),
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(report.families, vec!["pane"]);

        let view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            view.lines.iter().any(|line| line.contains("event-output")),
            "{:?}",
            view.lines
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.commands_processed, 3);
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies pane output and queued I/O are fenced by the exact process
/// generation after async ownership begins.
///
/// A replacement process can reuse the same pane id while the prior worker is
/// still draining. Output from a stale generation must not mutate the current
/// screen, and one generation must not consume another generation's input or
/// termination effects.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_fences_stale_pane_process_generations() {
    let mut service = test_service();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut processes = handle
            .take_running_pane_process_instances_for_adapter(8)
            .await
            .unwrap();
        let (current, mut process) = processes.pop().unwrap();
        let stale = PaneProcessInstance {
            pane_id: current.pane_id.clone(),
            generation: current.generation.saturating_add(1),
        };

        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::PaneProcess {
            instance: stale.clone(),
            event: PaneProcessEvent::Pane(PaneEvent::Output {
                pane_id: stale.pane_id.clone(),
                bytes: b"stale-generation-output\n".to_vec(),
            }),
        });
        batch.push(RuntimeEvent::PaneProcess {
            instance: current.clone(),
            event: PaneProcessEvent::Pane(PaneEvent::Output {
                pane_id: current.pane_id.clone(),
                bytes: b"current-generation-output\n".to_vec(),
            }),
        });
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 2);
        assert_eq!(report.applied, 1);
        let metrics = handle.metrics().await.unwrap();
        assert_eq!(metrics.runtime_event_reconciliation_passes, 0);
        assert_eq!(metrics.runtime_event_global_reconciliation_skipped, 1);

        handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::PaneProcessIo {
                    instance: stale.clone(),
                    effect: PaneProcessIoEffect::Terminate { force: true },
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: current.clone(),
                    effect: PaneProcessIoEffect::WriteInput {
                        bytes: b"current-input".to_vec(),
                    },
                },
            ])
            .await
            .unwrap();
        assert_eq!(
            handle
                .drain_pane_process_io_side_effects(current.clone(), 8)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::PaneProcessIo {
                instance: current.clone(),
                effect: PaneProcessIoEffect::WriteInput {
                    bytes: b"current-input".to_vec(),
                },
            }]
        );
        assert_eq!(
            handle
                .drain_pane_process_io_side_effects(stale.clone(), 8)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::PaneProcessIo {
                instance: stale,
                effect: PaneProcessIoEffect::Terminate { force: true },
            }]
        );

        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        let _ = process.terminate(Duration::from_millis(10));
        current.pane_id
    };

    let (pane_id, mut exit) = tokio::join!(client, actor.run());
    let content = exit
        .service
        .pane_screen(&pane_id)
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(content.contains("current-generation-output"), "{content:?}");
    assert!(!content.contains("stale-generation-output"), "{content:?}");
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that foreground process metadata from an async pane worker updates
/// pane title state through the actor. This protects automatic title refresh
/// after live PTY ownership has moved out of the synchronous manager.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_applies_foreground_process_metadata_to_pane_title() {
    let mut service = test_service_with_event_log();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    service
        .start_initial_pane_process(Some("sleep 30"))
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::ForegroundProcess {
            pane_id: "%1".to_string(),
            process_name: "vim".to_string(),
            process_group_id: 4242,
            current_working_directory: Some("/tmp/mez-async-title".to_string()),
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(report.families, vec!["pane"]);
        assert!(
            report.side_effects > 0,
            "title changes should invalidate rendered pane frames"
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    let window = exit.service.session().active_window().unwrap();
    assert_eq!(window.active_pane().title, "vim");
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries)
        .iter()
        .map(|event| event.payload.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(events.contains(r#""title":"vim""#), "{events}");
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that typed process-exit events close the pane through the actor
/// using the same session, registry, event-log, pane-pipe, and agent-turn
/// cleanup path as the legacy process polling loop. Async process watchers need
/// this path before pane lifecycle polling can be removed from daemon ticks.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_applies_process_exit_events_to_session_state() {
    let mut service = test_service();
    service.start_initial_pane_process(Some("cat")).unwrap();
    let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
    let pid = process.primary_pid();
    let token = mez_mux::process::process_start_token_for_pid(pid).unwrap();
    let status = process.terminate(Duration::from_millis(10)).unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Process(ProcessEvent::Exited {
            pane_id: "%1".to_string(),
            primary_pid: None,
            exit_code: status.code,
            signal: status.signal.map(|signal| signal.to_string()),
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(report.families, vec!["process"]);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Killed
        );
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.commands_processed, 2);
    assert!(exit.service.session().windows().is_empty());
    assert_ne!(
        mez_mux::process::process_start_token_for_pid(pid),
        Some(token)
    );
}

/// Verifies that typed process-spawn events initialize pane lifecycle state
/// through the actor instead of remaining accepted-only bookkeeping. Live async
/// pane ownership will emit this event after a process handle is created, so
/// clients need the normal pane-start lifecycle event and redraw invalidation.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_applies_process_spawn_events_to_event_log() {
    let mut service = test_service_with_event_log();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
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
        assert_eq!(
            handle.drain_runtime_side_effects(8).await.unwrap(),
            vec![RuntimeSideEffect::RenderClient {
                client_id: primary,
                reason: RenderInvalidationReason::FullRedraw,
            }]
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), exit) = tokio::join!(client, actor.run());
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""process_state":"running""#)
            && event.payload.contains(r#""primary_pid":42"#)
    }));
    assert_eq!(exit.commands_processed, 3);
}

/// Verifies that process watcher failures are applied as diagnostic runtime
/// events instead of being silently accepted and dropped. Async pane wait,
/// resize, write, or termination tasks need this path so failures can be
/// replayed to clients and inspected after the worker that observed them exits.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_applies_process_failure_events_to_event_log() {
    let mut service = test_service_with_event_log();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Process(ProcessEvent::Failed {
            pane_id: "%1".to_string(),
            error: "wait task failed".to_string(),
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(report.side_effects, 1);
        let _ = handle.drain_runtime_side_effects(8).await.unwrap();
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""process_state":"failed""#)
            && event.payload.contains("wait task failed")
    }));
    assert_eq!(exit.commands_processed, 3);
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that pane I/O completion events from the async driver are applied
/// through the actor instead of being treated as accepted-only bookkeeping.
/// Write failures must become replayable diagnostics, and resize completions
/// must update retained terminal state and lifecycle output for attached
/// clients.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_applies_pane_io_completion_events_to_event_log() {
    let mut service = test_service_with_event_log();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::WriteFailed {
            pane_id: "%1".to_string(),
            error: "broken pipe".to_string(),
        }));
        batch.push(RuntimeEvent::Pane(PaneEvent::Resized {
            pane_id: "%1".to_string(),
            size: Size::new(100, 30).unwrap(),
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 2);
        assert_eq!(report.applied, 2);
        assert_eq!(report.side_effects, 2);
        assert_eq!(handle.drain_runtime_side_effects(8).await.unwrap().len(), 1);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""pane_io":"write_failed""#)
            && event.payload.contains("broken pipe")
    }));
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""pty_resize":"applied""#)
            && event.payload.contains(r#""columns":100"#)
            && event.payload.contains(r#""rows":30"#)
    }));
    assert_eq!(exit.commands_processed, 3);
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that primary-client detach only changes attachment lifecycle when
/// pane processes have moved to async workers. This protects detachable daemon
/// sessions from treating the loss of the foreground client as a pane shutdown
/// request after process ownership leaves the synchronous manager.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_primary_detach_retains_worker_owned_panes() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut processes = handle
            .take_running_pane_processes_for_adapter(8)
            .await
            .unwrap();
        assert_eq!(processes.len(), 1);
        let (pane_id, mut process) = processes.pop().unwrap();

        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Client(ClientEvent::Disconnected {
            client_id: primary.clone(),
            reason: "primary fd closed".to_string(),
        }));
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(
            handle
                .drain_pane_io_side_effects(pane_id.as_str(), 8)
                .await
                .unwrap(),
            Vec::<RuntimeSideEffect>::new()
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Detached
        );
        let _ = process.terminate(Duration::from_millis(10));
        pane_id
    };

    let (pane_id, exit) = tokio::join!(client, actor.run());
    assert_eq!(
        exit.service.lifecycle_state(),
        RuntimeLifecycleState::Detached
    );
    assert!(
        exit.service.pane_process_is_adapter_owned(&pane_id),
        "detaching the primary client must not release async worker ownership"
    );
}

/// Verifies that a primary control attach resizes pane geometry even when the
/// initial pane process has already moved to an async worker. Default `mez`
/// launch starts a background daemon, the pane supervisor can claim the shell
/// before the foreground attach initializes, and the first agent prompt must
/// still render at the live terminal bottom rather than the daemon's bootstrap
/// 80x24 size.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_control_initialize_resizes_worker_owned_initial_pane() {
    use crate::control::{decode_control_frame, encode_control_body};

    let mut service = test_service();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut processes = handle
            .take_running_pane_processes_for_adapter(8)
            .await
            .unwrap();
        assert_eq!(processes.len(), 1);
        let (_pane_id, mut process) = processes.pop().unwrap();
        let mut connection = ControlConnectionState::new(true, true);
        let initialize = encode_control_body(
            r#"{"jsonrpc":"2.0","id":"init","method":"control/initialize","params":{"requested_role":"primary","requested_version":2,"client_name":"mez-cli","client":{"name":"mez-cli","interactive":true,"terminal":{"columns":100,"rows":40,"term":"xterm-256color"}}}}"#,
        );

        let result = handle
            .handle_control_input_for_connection(initialize, 1024 * 1024, connection.clone())
            .await
            .unwrap();
        connection = result.connection;
        let (body, _) = decode_control_frame(&result.output, 1024 * 1024).unwrap();
        assert!(body.contains(r#""granted_role":"primary""#), "{body}");
        let show = encode_control_body(
            r#"{"jsonrpc":"2.0","id":"show","method":"agent/shell/show","params":{"target":{"pane_id":"%1"},"idempotency_key":"show-agent"}}"#,
        );
        let show_result = handle
            .handle_control_input_for_connection(show, 1024 * 1024, connection.clone())
            .await
            .unwrap();
        connection = show_result.connection;
        let (show_body, _) = decode_control_frame(&show_result.output, 1024 * 1024).unwrap();
        assert!(show_body.contains(r#""visible":true"#), "{show_body}");
        let primary = connection.caller_client_id().unwrap().clone();
        let frame = handle
            .render_client_frame(
                primary,
                ClientViewRole::Primary,
                Size::new(100, 40).unwrap(),
                TerminalClientLoopConfig::default(),
                true,
            )
            .await
            .unwrap();
        let view = frame.view.unwrap();
        assert_eq!(view.authoritative_size, Size::new(100, 40).unwrap());
        let region = view.agent_prompt_region.unwrap();
        assert_eq!(region.rows, 38);
        let prompt_row = view
            .lines
            .iter()
            .rposition(|line| line.contains("⟩"))
            .unwrap();
        assert_eq!(prompt_row, 37);
        assert_eq!(view.cursor_row, prompt_row);
        assert!(view.lines[prompt_row + 1].contains("enter send"));
        let effects = handle.drain_pane_io_side_effects("%1", 8).await.unwrap();
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                RuntimeSideEffect::ResizePane {
                    pane_id,
                    size,
                } if pane_id == "%1" && *size == Size::new(100, 38).unwrap()
            )),
            "{effects:?}"
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        assert!(connection.caller_client_id().is_some());
        let _ = process.terminate(Duration::from_millis(10));
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(
        exit.service.session().authoritative_size,
        Size::new(100, 40).unwrap()
    );
}

/// Verifies that forced supervisor shutdown crosses the async pane ownership
/// boundary. When a pane process is worker-owned, the runtime actor must queue
/// a termination side effect for the worker instead of assuming the
/// compatibility process manager can terminate the PTY directly.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_forced_shutdown_terminates_worker_owned_panes() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .detach_primary(&primary, Size::new(80, 24).unwrap())
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut processes = handle
            .take_running_pane_processes_for_adapter(8)
            .await
            .unwrap();
        assert_eq!(processes.len(), 1);
        let (pane_id, mut process) = processes.pop().unwrap();

        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Shutdown(ShutdownEvent {
            reason: "forced async shutdown".to_string(),
            force: true,
            failed: false,
        }));
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(
            handle
                .drain_pane_io_side_effects(pane_id.as_str(), 8)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::TerminatePane {
                pane_id: pane_id.clone(),
                force: true,
            }]
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Killed
        );
        let _ = process.terminate(Duration::from_millis(10));
        pane_id
    };

    let (pane_id, exit) = tokio::join!(client, actor.run());
    assert_eq!(
        exit.service.lifecycle_state(),
        RuntimeLifecycleState::Killed
    );
    assert!(
        exit.service.pane_process_is_adapter_owned(&pane_id),
        "forced shutdown must retain the terminating process generation until its exit settles"
    );
    assert!(exit.service.session().windows().is_empty());
}

/// Verifies that pane input produced by the compatibility terminal-step path is
/// converted into actor side effects after a pane has been handed to an async
/// process owner. This protects older control-socket attach calls while the
/// production foreground path moves to fully deferred pane I/O.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_drains_service_deferred_input_after_pane_handoff() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut processes = handle
            .take_running_pane_process_instances_for_adapter(8)
            .await
            .unwrap();
        assert_eq!(processes.len(), 1);
        let (instance, mut process) = processes.pop().unwrap();
        let step = AttachedTerminalClientStepPlan {
            actions: vec![TerminalClientLoopAction::ForwardToPane(b"hello\n".to_vec())],
            output_lines: Vec::new(),
            output_line_style_spans: Vec::new(),
            input_hangup: false,
            output_hangup: false,
            error_roles: Vec::new(),
        };
        let application = handle
            .apply_attached_terminal_step_plan(primary, step)
            .await
            .unwrap();
        assert_eq!(application.forwarded_bytes, 6);
        assert_eq!(
            handle
                .drain_pane_process_io_side_effects(instance.clone(), 8)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::PaneProcessIo {
                instance,
                effect: PaneProcessIoEffect::WriteInput {
                    bytes: b"hello\n".to_vec(),
                },
            }]
        );
        let _ = process.terminate(Duration::from_millis(10));
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert!(exit.service.terminate_all_pane_processes().is_ok());
}

/// Verifies an exact-process worker claims only its own keyed FIFO, leaving
/// unrelated provider dispatches available to the provider service.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_process_drain_preserves_unrelated_provider_dispatch() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();
    let instance = PaneProcessInstance {
        pane_id: "%1".to_string(),
        generation: 1,
    };

    let client = async {
        handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::DispatchAgentProvider {
                    agent_id: AgentId::opaque("agent-%1").unwrap(),
                    turn_id: "turn-pane-route".to_string(),
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::WriteInput {
                        bytes: b"pane-route".to_vec(),
                    },
                },
            ])
            .await
            .unwrap();

        assert_eq!(
            handle
                .drain_pane_process_io_side_effects(instance.clone(), 1)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::PaneProcessIo {
                instance,
                effect: PaneProcessIoEffect::WriteInput {
                    bytes: b"pane-route".to_vec(),
                },
            }]
        );
        assert_eq!(
            handle
                .drain_agent_provider_dispatch_side_effects(1)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::DispatchAgentProvider {
                agent_id: AgentId::opaque("agent-%1").unwrap(),
                turn_id: "turn-pane-route".to_string(),
            }]
        );
        handle.shutdown().await.unwrap();
    };

    let ((), _) = tokio::join!(client, actor.run());
}

/// Verifies typed shell deliveries retain pacing, priority, identity, and
/// receiver capability through exact-generation and pane-id fallback drains.
///
/// Priority payload delivery must precede later ordinary input for the same
/// pane without moving unrelated-pane work, and neither drain path may
/// downgrade shell input into ordinary pane bytes.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_preserves_typed_shell_delivery_and_priority_order() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();
    let instance = PaneProcessInstance {
        pane_id: "%1".to_string(),
        generation: 7,
    };
    let delivery = mez_mux::process::ShellInputDelivery::receiver_acknowledged(
        b"payload\n".to_vec(),
        "marker-delivery",
        true,
    );

    let client = async {
        handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::WritePaneInput {
                    pane_id: "%2".to_string(),
                    bytes: b"unrelated".to_vec(),
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::WriteInput {
                        bytes: b"later-user-input".to_vec(),
                    },
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::WriteShellInput {
                        delivery: delivery.clone(),
                    },
                },
            ])
            .await
            .unwrap();

        assert_eq!(
            handle.drain_pane_io_side_effects("%2", 8).await.unwrap(),
            vec![RuntimeSideEffect::WritePaneInput {
                pane_id: "%2".to_string(),
                bytes: b"unrelated".to_vec(),
            }]
        );
        assert_eq!(
            handle
                .drain_pane_process_io_side_effects(instance.clone(), 8)
                .await
                .unwrap(),
            vec![
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::WriteShellInput {
                        delivery: delivery.clone(),
                    },
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::WriteInput {
                        bytes: b"later-user-input".to_vec(),
                    },
                },
            ]
        );

        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PaneProcessIo {
                instance: instance.clone(),
                effect: PaneProcessIoEffect::WriteShellInput {
                    delivery: delivery.clone(),
                },
            }])
            .await
            .unwrap();
        assert_eq!(
            handle
                .drain_pane_io_side_effects(instance.pane_id.as_str(), 8)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::WritePaneShellInput {
                pane_id: instance.pane_id.clone(),
                delivery,
            }]
        );
        handle.shutdown().await.unwrap();
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies a generation-fenced shell transaction lease defers foreign pane
/// input across the wrapper-to-payload gap until the matching owner releases
/// it. This protects generated shell framing from user-input interleaving.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_defers_foreign_input_until_matching_shell_lease_release() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();
    let instance = PaneProcessInstance {
        pane_id: "%1".to_string(),
        generation: 7,
    };
    let owner_id = "marker-lease".to_string();
    let wrapper = mez_mux::process::ShellInputDelivery::generated_source_for_transaction(
        b"wrapper\n".to_vec(),
        owner_id.clone(),
    );
    let payload = mez_mux::process::ShellInputDelivery::receiver_acknowledged(
        b"payload\n".to_vec(),
        owner_id.clone(),
        true,
    );

    let client = async {
        handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::AcquireShellInputLease {
                        owner_id: owner_id.clone(),
                    },
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::WriteInput {
                        bytes: b"user-input".to_vec(),
                    },
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::WriteInputPriority {
                        bytes: b"terminal-response".to_vec(),
                    },
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::WriteShellInput {
                        delivery: wrapper.clone(),
                    },
                },
            ])
            .await
            .unwrap();

        assert_eq!(
            handle
                .drain_pane_process_io_side_effects(instance.clone(), 8)
                .await
                .unwrap(),
            vec![
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::WriteInputPriority {
                        bytes: b"terminal-response".to_vec(),
                    },
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::WriteShellInput { delivery: wrapper },
                },
            ]
        );

        handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::WriteShellInput {
                        delivery: payload.clone(),
                    },
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: instance.clone(),
                    effect: PaneProcessIoEffect::ReleaseShellInputLease {
                        owner_id: owner_id.clone(),
                    },
                },
            ])
            .await
            .unwrap();

        assert_eq!(
            handle
                .drain_pane_process_io_side_effects(instance.clone(), 8)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::PaneProcessIo {
                instance: instance.clone(),
                effect: PaneProcessIoEffect::WriteShellInput { delivery: payload },
            }]
        );
        assert_eq!(
            handle
                .drain_pane_process_io_side_effects(instance, 8)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::PaneProcessIo {
                instance: PaneProcessInstance {
                    pane_id: "%1".to_string(),
                    generation: 7,
                },
                effect: PaneProcessIoEffect::WriteInput {
                    bytes: b"user-input".to_vec(),
                },
            }]
        );
        handle.shutdown().await.unwrap();
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies shell-delivery cancellation removes only the matching transaction
/// payload for the exact process generation that owns it.
///
/// Pane ids can be reused while an old worker retires. A stale cancellation
/// must therefore leave a different delivery and replacement generation
/// untouched while placing the matching cancellation ahead of later input.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_cancels_only_matching_shell_delivery_generation() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();
    let current = PaneProcessInstance {
        pane_id: "%1".to_string(),
        generation: 7,
    };
    let replacement = PaneProcessInstance {
        pane_id: "%1".to_string(),
        generation: 8,
    };
    let matching = mez_mux::process::ShellInputDelivery::receiver_acknowledged(
        b"matching\n".to_vec(),
        "delivery-1",
        true,
    );
    let unrelated = mez_mux::process::ShellInputDelivery::receiver_acknowledged(
        b"unrelated\n".to_vec(),
        "delivery-2",
        true,
    );

    let client = async {
        handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::PaneProcessIo {
                    instance: current.clone(),
                    effect: PaneProcessIoEffect::WriteShellInput {
                        delivery: matching.clone(),
                    },
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: current.clone(),
                    effect: PaneProcessIoEffect::WriteShellInput {
                        delivery: unrelated.clone(),
                    },
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: replacement.clone(),
                    effect: PaneProcessIoEffect::WriteShellInput {
                        delivery: matching.clone(),
                    },
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: current.clone(),
                    effect: PaneProcessIoEffect::CancelShellInput {
                        delivery_id: "delivery-1".to_string(),
                        exact_process: false,
                    },
                },
            ])
            .await
            .unwrap();

        assert_eq!(
            handle
                .drain_pane_process_io_side_effects(current.clone(), 8)
                .await
                .unwrap(),
            vec![
                RuntimeSideEffect::PaneProcessIo {
                    instance: current.clone(),
                    effect: PaneProcessIoEffect::CancelShellInput {
                        delivery_id: "delivery-1".to_string(),
                        exact_process: false,
                    },
                },
                RuntimeSideEffect::PaneProcessIo {
                    instance: current,
                    effect: PaneProcessIoEffect::WriteShellInput {
                        delivery: unrelated,
                    },
                },
            ]
        );
        assert_eq!(
            handle
                .drain_pane_process_io_side_effects(replacement.clone(), 8)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::PaneProcessIo {
                instance: replacement,
                effect: PaneProcessIoEffect::WriteShellInput { delivery: matching },
            }]
        );
        handle.shutdown().await.unwrap();
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that pane close commands produce async termination side effects
/// after pane process ownership has moved out of the manager. A foreground
/// process callback can race with that termination after the pane has left the
/// layout, so every event from the retired current generation must become a
/// harmless no-op rather than failing the actor with `pane not found`.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_drains_service_deferred_termination_after_pane_handoff() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .split_pane_with_process(
            &primary,
            mez_mux::layout::SplitDirection::Vertical,
            Some("cat >/dev/null"),
        )
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut processes = handle
            .take_running_pane_process_instances_for_adapter(8)
            .await
            .unwrap();
        assert_eq!(processes.len(), 2);
        let removed_index = processes
            .iter()
            .position(|(instance, _)| instance.pane_id == "%1")
            .unwrap();
        let (instance, mut process) = processes.swap_remove(removed_index);
        let (_, mut remaining_process) = processes.pop().unwrap();
        let output = handle
            .execute_terminal_command(primary, "kill-pane --force -t %1".to_string())
            .await
            .unwrap();
        assert!(output.contains("closed=true"));

        let mut late_events = RuntimeEventBatch::new();
        late_events.push(RuntimeEvent::PaneProcess {
            instance: instance.clone(),
            event: PaneProcessEvent::Pane(PaneEvent::Output {
                pane_id: instance.pane_id.clone(),
                bytes: b"late removed-pane output\n".to_vec(),
            }),
        });
        late_events.push(RuntimeEvent::PaneProcess {
            instance: instance.clone(),
            event: PaneProcessEvent::Pane(PaneEvent::InputWritten {
                pane_id: instance.pane_id.clone(),
                bytes: 5,
            }),
        });
        late_events.push(RuntimeEvent::PaneProcess {
            instance: instance.clone(),
            event: PaneProcessEvent::Pane(PaneEvent::Resized {
                pane_id: instance.pane_id.clone(),
                size: Size::new(70, 20).unwrap(),
            }),
        });
        late_events.push(RuntimeEvent::PaneProcess {
            instance: instance.clone(),
            event: PaneProcessEvent::Pane(PaneEvent::ForegroundProcess {
                pane_id: instance.pane_id.clone(),
                process_name: "cat".to_string(),
                process_group_id: process.primary_pid(),
                current_working_directory: Some("/tmp/removed-pane".to_string()),
            }),
        });
        late_events.push(RuntimeEvent::PaneProcess {
            instance: instance.clone(),
            event: PaneProcessEvent::ForegroundProcessObservation(
                crate::runtime::PaneForegroundProcessObservation {
                    observation_id: "late-removed-pane-observation".to_string(),
                    process_name: Some("cat".to_string()),
                    process_group_id: Some(process.primary_pid()),
                    current_working_directory: Some("/tmp/removed-pane".to_string()),
                    error: None,
                },
            ),
        });
        late_events.push(RuntimeEvent::PaneProcess {
            instance: instance.clone(),
            event: PaneProcessEvent::Process(ProcessEvent::Exited {
                pane_id: instance.pane_id.clone(),
                primary_pid: Some(process.primary_pid()),
                exit_code: Some(0),
                signal: None,
            }),
        });
        let report = handle.submit_runtime_events(late_events).await.unwrap();
        assert_eq!(report.accepted, 6);
        assert_eq!(report.applied, 0);

        assert_eq!(
            handle
                .drain_pane_io_side_effects(instance.pane_id.as_str(), 8)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::TerminatePane {
                pane_id: instance.pane_id.clone(),
                force: true,
            }]
        );
        let _ = process.terminate(Duration::from_millis(10));
        let _ = remaining_process.terminate(Duration::from_millis(10));
        let _ = handle.shutdown().await.unwrap();
        instance
    };

    let (retired_instance, mut exit) = tokio::join!(client, actor.run());
    assert!(
        !exit
            .service
            .pane_process_instance_is_current(&retired_instance)
    );
    assert!(exit.service.terminate_all_pane_processes().is_ok());
}

/// Verifies routed-child terminal cleanup retires its adapter process before a
/// parent recovery continuation can be driven by late worker callbacks.
///
/// This reproduces the crash ordering with a blocked routed parent, a managed
/// child whose process has crossed the async adapter boundary, terminal child
/// settlement that closes its pane, and every pane-worker callback family
/// arriving afterward. The callbacks must remain accepted no-ops and recovery
/// must retain exactly one provider continuation for the parent.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_fences_late_routed_child_events_during_parent_recovery() {
    let mut service = test_service();
    service
        .agent_scheduler_mut()
        .set_max_concurrent_agents(1)
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let mut screen = mez_terminal::TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service
        .execute_agent_shell_command(&primary, "/loop --limit 3 recover from the routed child")
        .unwrap();
    assert!(start.contains("state=running"), "{start}");
    let parent_turn_id = service
        .agent_loop_turns_for_tests()
        .iter()
        .find(|(_, loop_turn)| loop_turn.pane_id == "%1")
        .map(|(turn_id, _)| turn_id.clone())
        .expect("loop command should create a routed parent turn");
    let worker_profile = service
        .agent_turn_model_profile(&parent_turn_id)
        .cloned()
        .expect("routed parent profile should exist");
    service
        .apply_routing_selected_transition(
            &AgentId::opaque("agent-%1").unwrap(),
            &parent_turn_id,
            mez_agent::AutoSizingRoutingSelection {
                selected_profile: worker_profile,
                selected_profile_name: "default".to_string(),
                routing_token_usage_by_model: std::collections::BTreeMap::new(),
                decision_summary: None,
                fallback: None,
            },
        )
        .unwrap();
    let child_turn_id = service
        .routed_workflow_for_tests(&parent_turn_id)
        .and_then(|workflow| workflow.child_turn_id.clone())
        .expect("routing selection should create a managed child turn");
    let child_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == child_turn_id)
        .cloned()
        .expect("managed child turn should be retained");
    let child_pane_id = child_turn.pane_id.clone();

    let mut processes = service
        .take_running_pane_process_instances_for_adapter(8)
        .unwrap();
    let child_index = processes
        .iter()
        .position(|(instance, _)| instance.pane_id == child_pane_id)
        .expect("managed child process should cross the adapter boundary");
    let (child_instance, mut child_process) = processes.swap_remove(child_index);
    service
        .complete_running_agent_turn_and_start_ready(
            &child_turn,
            mez_agent::AgentTurnState::Completed,
            "routed_worker_missing_execution",
        )
        .unwrap();
    assert!(
        service
            .session()
            .windows()
            .iter()
            .flat_map(|window| window.panes())
            .all(|pane| pane.id.as_str() != child_pane_id)
    );
    assert_eq!(
        service
            .pending_agent_provider_tasks()
            .iter()
            .filter(|task| task.turn_id == parent_turn_id)
            .count(),
        1
    );

    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let mut late_events = RuntimeEventBatch::new();
        late_events.push(RuntimeEvent::PaneProcess {
            instance: child_instance.clone(),
            event: PaneProcessEvent::Pane(PaneEvent::Output {
                pane_id: child_pane_id.clone(),
                bytes: b"late routed child output\n".to_vec(),
            }),
        });
        late_events.push(RuntimeEvent::PaneProcess {
            instance: child_instance.clone(),
            event: PaneProcessEvent::Pane(PaneEvent::InputWritten {
                pane_id: child_pane_id.clone(),
                bytes: 7,
            }),
        });
        late_events.push(RuntimeEvent::PaneProcess {
            instance: child_instance.clone(),
            event: PaneProcessEvent::Pane(PaneEvent::Resized {
                pane_id: child_pane_id.clone(),
                size: Size::new(70, 20).unwrap(),
            }),
        });
        late_events.push(RuntimeEvent::PaneProcess {
            instance: child_instance.clone(),
            event: PaneProcessEvent::Pane(PaneEvent::ForegroundProcess {
                pane_id: child_pane_id.clone(),
                process_name: "cat".to_string(),
                process_group_id: child_process.primary_pid(),
                current_working_directory: Some("/tmp/routed-child".to_string()),
            }),
        });
        late_events.push(RuntimeEvent::PaneProcess {
            instance: child_instance.clone(),
            event: PaneProcessEvent::ForegroundProcessObservation(
                crate::runtime::PaneForegroundProcessObservation {
                    observation_id: "late-routed-child-observation".to_string(),
                    process_name: Some("cat".to_string()),
                    process_group_id: Some(child_process.primary_pid()),
                    current_working_directory: Some("/tmp/routed-child".to_string()),
                    error: None,
                },
            ),
        });
        late_events.push(RuntimeEvent::PaneProcess {
            instance: child_instance.clone(),
            event: PaneProcessEvent::Process(ProcessEvent::Exited {
                pane_id: child_pane_id.clone(),
                primary_pid: Some(child_process.primary_pid()),
                exit_code: Some(0),
                signal: None,
            }),
        });
        let report = handle.submit_runtime_events(late_events).await.unwrap();
        assert_eq!(report.accepted, 6);
        assert_eq!(report.applied, 0);
        assert_eq!(
            handle
                .drain_pane_io_side_effects(&child_pane_id, 8)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::TerminatePane {
                pane_id: child_pane_id,
                force: true,
            }]
        );
        let _ = child_process.terminate(Duration::from_millis(10));
        for (_, mut process) in processes {
            let _ = process.terminate(Duration::from_millis(10));
        }
        let _ = handle.shutdown().await.unwrap();
        child_instance
    };

    let (retired_instance, mut exit) = tokio::join!(client, actor.run());
    assert!(
        !exit
            .service
            .pane_process_instance_is_current(&retired_instance)
    );
    assert_eq!(
        exit.service
            .pending_agent_provider_tasks()
            .iter()
            .filter(|task| task.turn_id == parent_turn_id)
            .count(),
        1
    );
    assert!(exit.service.terminate_all_pane_processes().is_ok());
}

/// Verifies an outstanding deferred slash-command work item cannot park the
/// actor: the command is submitted, claimed as the provider worker would claim
/// it, and left unsettled while an unrelated terminal step still completes.
///
/// This is the premise the deferred lane exists for - the command's store read
/// must not hold the serialized actor - so the assertion is the follow-up step's
/// forwarded byte rather than only the drained effect.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_serves_steps_while_deferred_command_work_is_outstanding() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let config_root =
        std::env::temp_dir().join(format!("mez-deferred-claim-{}", std::process::id()));
    std::fs::create_dir_all(&config_root).unwrap();
    service.set_config_root(config_root.clone());
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let submit = AttachedTerminalClientStepPlan {
            actions: vec![TerminalClientLoopAction::ForwardToPane(
                b"/issue query\r".to_vec(),
            )],
            output_lines: Vec::new(),
            output_line_style_spans: Vec::new(),
            input_hangup: false,
            output_hangup: false,
            error_roles: Vec::new(),
        };
        handle
            .apply_attached_terminal_step_plan(primary.clone(), submit)
            .await
            .unwrap();
        let effects = handle.drain_runtime_side_effects(8).await.unwrap();
        let (pane_id, conversation_id, command, input, claim_generation) = effects
            .iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::DispatchAgentCommand {
                    pane_id,
                    conversation_id,
                    command,
                    input,
                    claim_generation,
                    ..
                } => Some((
                    pane_id.clone(),
                    conversation_id.clone(),
                    command.clone(),
                    input.clone(),
                    *claim_generation,
                )),
                _ => None,
            })
            .expect("the submitted command must be handed to the worker lane");
        assert_eq!(command, "issue");

        // The worker claims the work and then stalls: nothing settles it here.
        let work = handle
            .claim_agent_command_work(
                primary.clone(),
                pane_id,
                command,
                input,
                claim_generation,
                conversation_id,
            )
            .await
            .unwrap()
            .expect("the current generation claims its work");

        let busy_view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        let busy_text = busy_view.lines.join("\n");
        assert!(busy_text.contains("command running"), "{busy_text}");
        assert!(!busy_text.contains("requires_runtime"), "{busy_text}");
        assert!(!busy_text.contains("deferred"), "{busy_text}");

        let follow_up = AttachedTerminalClientStepPlan {
            actions: vec![TerminalClientLoopAction::ForwardToPane(b"x".to_vec())],
            output_lines: Vec::new(),
            output_line_style_spans: Vec::new(),
            input_hangup: false,
            output_hangup: false,
            error_roles: Vec::new(),
        };
        let application = handle
            .apply_attached_terminal_step_plan(primary.clone(), follow_up)
            .await
            .unwrap();
        assert_eq!(
            application.agent_prompt_inputs_applied, 1,
            "the actor must promptly refuse owning-prompt input while command work is outstanding"
        );
        let refused_view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        let refused_text = refused_view.lines.join("\n");
        assert!(
            refused_text.contains("command is still running in this pane"),
            "{refused_text}"
        );

        // The command worker resolves the display projection before the actor
        // validates the claim and installs it.
        let outcome = crate::runtime::RuntimeSessionService::execute_deferred_agent_command(&work);
        let outcome =
            crate::runtime::RuntimeSessionService::project_deferred_agent_command_outcome(
                &work, outcome,
            )
            .unwrap();
        assert!(
            handle
                .complete_agent_command_work(work, outcome)
                .await
                .unwrap(),
            "the settled outcome applies for the current generation"
        );
        let settled_view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            !settled_view
                .lines
                .iter()
                .any(|line| line.contains("command running")),
            "{:?}",
            settled_view.lines
        );

        let _ = handle.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&config_root);
    };

    let ((), exit) = tokio::join!(client, actor.run());

    assert!(exit.commands_processed >= 2);
}

/// Verifies an attached-terminal step immediately hands a queued record-browser
/// refresh to the provider worker route.
///
/// Browser filter hotkeys queue their SQLite-backed rebuild while applying the
/// input. The attached client must drain that queue before replying; otherwise
/// the page remains stale until unrelated actor activity happens to run a
/// later drain.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_attached_step_drains_record_browser_refresh_dispatch() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    let root = std::env::temp_dir().join(format!(
        "mez-attached-browser-refresh-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).unwrap();
    service.set_config_root(root.clone());
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "attached-browser-refresh".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[issues]\nenabled = true\n".to_string(),
        }])
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let project = crate::storage::issues::project_key_for_working_directory(
        service
            .pane_current_working_directory("%1")
            .unwrap_or(root.clone()),
    );
    crate::storage::issues::IssueStore::under_config_root(&root)
        .add_issue(
            project,
            mez_agent::issues::IssueKind::Task,
            "Attached browser refresh".to_string(),
            None,
            None,
            1,
        )
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        handle
            .apply_attached_terminal_step_plan(
                primary.clone(),
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(
                        b"/show-issues\r".to_vec(),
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
        let command = handle
            .drain_agent_command_dispatch_side_effects(1)
            .await
            .unwrap()
            .into_iter()
            .next()
            .expect("the attached command submission must queue /show-issues work");
        let RuntimeSideEffect::DispatchAgentCommand {
            pane_id,
            conversation_id,
            command,
            input,
            claim_generation,
            ..
        } = command
        else {
            panic!("expected /show-issues command dispatch");
        };
        let work = handle
            .claim_agent_command_work(
                primary.clone(),
                pane_id,
                command,
                input,
                claim_generation,
                conversation_id,
            )
            .await
            .unwrap()
            .expect("the current browser command must be claimable");
        let outcome = crate::runtime::RuntimeSessionService::execute_deferred_agent_command(&work);
        let outcome =
            crate::runtime::RuntimeSessionService::project_deferred_agent_command_outcome(
                &work, outcome,
            )
            .unwrap();
        assert!(
            handle
                .complete_agent_command_work(work, outcome)
                .await
                .unwrap(),
            "the deferred /show-issues outcome must install the browser"
        );
        let view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            view.lines.iter().any(|line| line.contains("Issues")),
            "the fixture must render its issue browser before the hotkey: {view:?}"
        );
        let application = handle
            .apply_attached_terminal_step_plan(
                primary.clone(),
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(b"r".to_vec())],
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(application.forwarded_bytes, 0);

        let effects = handle
            .drain_agent_provider_dispatch_side_effects(1)
            .await
            .unwrap();
        assert!(
            matches!(
                effects.as_slice(),
                [RuntimeSideEffect::DispatchRecordBrowserRefresh {
                    refresh_key: _,
                    generation: _,
                }]
            ),
            "unexpected provider dispatches: {effects:?}"
        );
        handle
            .apply_attached_terminal_step_plan(
                primary.clone(),
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(b"a".to_vec())],
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .await
            .unwrap();
        let effects = handle
            .drain_agent_provider_dispatch_side_effects(1)
            .await
            .unwrap();
        assert!(
            matches!(
                effects.as_slice(),
                [RuntimeSideEffect::DispatchRecordBrowserRefresh {
                    refresh_key: _,
                    generation: _,
                }]
            ),
            "unexpected scope-toggle dispatches: {effects:?}"
        );
        handle
            .apply_attached_terminal_step_plan(
                primary.clone(),
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(b"\r".to_vec())],
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .await
            .unwrap();
        let effects = handle
            .drain_agent_command_dispatch_side_effects(1)
            .await
            .unwrap();
        assert!(
            matches!(
                effects.as_slice(),
                [RuntimeSideEffect::DispatchAgentCommand { command, .. }] if command == "show-issues"
            ),
            "unexpected detail dispatches: {effects:?}"
        );
        handle.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(root);
    };

    let ((), exit) = tokio::join!(client, actor.run());

    assert!(exit.commands_processed >= 2);
}

/// A stale exit from a genuinely prior adapter generation must be rejected
/// before descendant cleanup, even when it names the same real PID. The same
/// process moves through two actual handoffs; only the current owner's later
/// explicit close may retire its genuine child and queue native termination.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_stale_parent_exit_keeps_current_delegated_child() {
    let root = std::env::temp_dir().join(format!(
        "mez-cleanup-actor-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir(&root).unwrap();
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new()
        .control_socket(root.join("c.sock"))
        .build();
    service.set_agent_transcript_store(crate::storage::transcript::AgentTranscriptStore::new(
        root.join("transcripts"),
    ));
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "native-cleanup-owner".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nshell_mode = \"native\"\n[permissions]\nsandbox = \"policy-only\"\n"
                .to_string(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("cleanup-owner", true, Size::new(100, 30).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(Some("cat")).unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    let child = service
        .spawn_runtime_persistent_subagent_session_owned(
            SubagentSpawnRequest {
                parent_agent_id: "agent-%1".to_string(),
                requested_role: "worker".to_string(),
                placement: "new-pane".to_string(),
                cooperation_mode: CooperationMode::ExploreOnly,
                cooperation_mode_defaulted: false,
                read_scopes: Vec::new(),
                read_scopes_defaulted: false,
                write_scopes: Vec::new(),
                write_scopes_defaulted: false,
                session_mode: mez_agent::SubagentSessionMode::New,
                initial_model_size: None,
                initial_reasoning_effort: None,
                task_prompt: String::new(),
                explicit_user_approval: false,
                skip_initial_turn: true,
            },
            RuntimeSubagentPlacement::NewPane {
                direction: SplitDirection::Vertical,
                select: false,
            },
            &conversation,
            "generated current owner",
        )
        .unwrap();
    let child: serde_json::Value = serde_json::from_str(&child).unwrap();
    let child_pane = child["pane"]["pane_id"].as_str().unwrap().to_string();
    let first = service
        .take_running_pane_process_instances_for_adapter(8)
        .unwrap();
    let child_pid = first
        .iter()
        .find(|(instance, _)| instance.pane_id == child_pane)
        .unwrap()
        .1
        .primary_pid();
    let child_token = mez_mux::process::process_start_token_for_pid(child_pid).unwrap();
    let old_parent = first
        .iter()
        .find(|(instance, _)| instance.pane_id == "%1")
        .unwrap()
        .0
        .clone();
    for (instance, process) in first {
        service
            .restore_running_pane_process_from_adapter(instance.pane_id, process)
            .unwrap();
    }
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let processes = handle
            .take_running_pane_process_instances_for_adapter(8)
            .await
            .unwrap();
        let (current_parent, parent) = processes
            .iter()
            .find(|(instance, _)| instance.pane_id == "%1")
            .unwrap();
        assert_ne!(old_parent, *current_parent);
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::PaneProcess {
            instance: old_parent,
            event: PaneProcessEvent::Process(ProcessEvent::Exited {
                pane_id: "%1".to_string(),
                primary_pid: Some(parent.primary_pid()),
                exit_code: Some(0),
                signal: None,
            }),
        });
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.applied, 0);
        handle.shutdown().await.unwrap();
        processes
    };
    let (mut processes, mut exit) = tokio::join!(client, actor.run());
    assert!(
        exit.service
            .session()
            .windows()
            .iter()
            .flat_map(|window| window.panes())
            .any(|pane| pane.id.as_str() == child_pane)
    );
    let (child_instance, child_process) = processes
        .iter()
        .find(|(instance, _)| instance.pane_id == child_pane)
        .unwrap();
    assert_eq!(child_process.primary_pid(), child_pid);
    assert_eq!(
        exit.service
            .adapter_owned_pane_process_instance(&child_pane),
        Some(child_instance.clone())
    );
    assert_eq!(
        mez_mux::process::process_start_token_for_pid(child_pid),
        Some(child_token)
    );
    exit.service
        .dispatch_runtime_pane_close(&primary, r#"{"pane_id":"%1","force":true}"#)
        .unwrap();
    assert!(
        !exit
            .service
            .session()
            .windows()
            .iter()
            .flat_map(|window| window.panes())
            .any(|pane| pane.id.as_str() == child_pane)
    );
    for (_, process) in &mut processes {
        process.terminate(Duration::from_millis(10)).unwrap();
    }
    exit.service.terminate_all_pane_processes().unwrap();
}
