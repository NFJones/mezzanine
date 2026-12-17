//! Native monitor retirement through genuine actor admission and real execution.
//!
//! A synthetic accepted provider plan queues one native action. The actor mints
//! and claims its actual dispatch; the production executor owns the child,
//! readers and output. A bounded gate holds publication after execution so
//! monitor cancellation cannot be mistaken for blocking-worker completion.
//! Causal assertions run after the worker and original pane root are settled.

use super::*;
use std::os::fd::AsFd;

/// Owns one abort-capable harness until its actual exit is observed.
struct NativeProfileChild(std::process::Child);

impl Drop for NativeProfileChild {
    /// Reaps this exact harness on errors; unknown native fate remains unknown.
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// Actual native blocking panic, result adoption and in-flight cancellation
/// must settle genuine actor claims on normal multithread worker profiles1/2/4.
/// A fresh exact-profile receipt after all checks and successful owned child
/// exit are both required; zero-selected tests or early exit cannot pass.
#[test]
fn native_monitor_faults_retire_claims_on_default_runtime_workers() {
    const CHILD: &str = "MEZ_NATIVE_MONITOR_FAULT_PROFILE_CHILD";
    const RECEIPT: &str = "MEZ_NATIVE_MONITOR_FAULT_PROFILE_RECEIPT";
    if let Some(workers) = std::env::var_os(CHILD) {
        let workers = workers.into_string().unwrap().parse::<usize>().unwrap();
        assert!([1, 2, 4].contains(&workers));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::spawn(Box::pin(async {
                qualify_native_blocking_panic().await;
                qualify_completed_native_retirement().await;
                qualify_native_cancellation().await;
                qualify_supervised_native_cancellation().await;
                qualify_supervised_cleanup_cancellation().await;
                qualify_provider_driver_panic().await;
            }))
            .await
            .unwrap();
        });
        drop(runtime);
        let receipt = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(std::env::var_os(RECEIPT).unwrap())
            .unwrap();
        serde_json::to_writer(
            receipt,
            &serde_json::json!({
                "schema": 1, "workers": workers, "cases": 6,
                "completed": true, "debug_assertions": cfg!(debug_assertions),
            }),
        )
        .unwrap();
        return;
    }
    let receipts = std::env::temp_dir().join(format!(
        "mez-native-monitor-fault-profiles-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&receipts).unwrap();
    for workers in [1, 2, 4] {
        let receipt = receipts.join(format!("{workers}.json"));
        let mut child = NativeProfileChild(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "host::async_runtime::client::provider_service::tests::incomplete::native_retirement::native_monitor_faults_retire_claims_on_default_runtime_workers", "--nocapture"])
                .env_remove("RUST_MIN_STACK").env_remove("RUST_TEST_THREADS")
                .env_remove("TOKIO_WORKER_THREADS")
                .env(CHILD, workers.to_string()).env(RECEIPT, &receipt)
                // Keep nested libtest diagnostics out of the parent event stream.
                .stdout(std::io::stderr().as_fd().try_clone_to_owned().unwrap())
                .spawn().unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(45);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "native monitor workers={workers} watchdog expired; native fate unproven"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            status.success(),
            "native monitor workers={workers} exit={status}"
        );
        let observed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        assert_eq!(
            observed,
            serde_json::json!({
            "schema": 1, "workers": workers, "cases": 6,
                "completed": true, "debug_assertions": cfg!(debug_assertions),
            })
        );
        eprintln!("NATIVE_MONITOR_FAULT_PROFILE workers={workers} exit={status} receipt=verified");
    }
    std::fs::remove_dir_all(receipts).unwrap();
}

/// Queues one native action through the runtime's ordinary accepted-execution
/// path. The offline runner supplies a well-formed request/turn envelope; only
/// its fixture plan is replaced, as in the existing native liveness control.
/// No native outcome, claim generation or transaction marker is fabricated.
async fn native_action_fixture(command: String) -> (RuntimeSessionService, String, String) {
    let (mut service, agent, turn_id) = prepared_fixture("qualify native retirement").await;
    service.permission_policy_mut().set_approval_bypass(true);
    let dispatch = service
        .claim_configured_agent_provider_task(&agent, &turn_id)
        .unwrap()
        .unwrap();
    let provider = IncompleteProvider {
        requests: Mutex::new(Vec::new()),
        failures: 0,
        stream: false,
    };
    let (sender, _receiver) = tokio::sync::mpsc::channel(8);
    let observer = ProviderWireRequestObserver::new(
        &dispatch.turn.conversation_id,
        &dispatch.turn.pane_id,
        sender,
    );
    let mut execution = run_incomplete_fixture(&provider, &observer, &dispatch, 0, None)
        .await
        .unwrap();
    let action = mez_agent::AgentAction {
        id: "native-retirement-action".into(),
        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Return one owned native result".into(),
            command,
            interactive: false,
            stateful: false,
            timeout_ms: Some(5_000),
        },
    };
    execution.response.action_batch = Some(mez_agent::MaapBatch {
        rationale: "native retirement fixture".into(),
        actions: vec![action.clone()],
    });
    execution.action_results = vec![mez_agent::ActionResult::running(
        &dispatch.turn,
        &action,
        vec!["native action accepted".into()],
        Some(r#"{"state":"pending_dispatch"}"#.into()),
    )];
    execution.final_turn = true;
    execution.terminal_state = mez_agent::AgentTurnState::Running;
    service.remove_pending_agent_provider_task(&turn_id);
    service
        .apply_agent_provider_execution(
            &dispatch.turn,
            &dispatch.model_profile,
            &dispatch.model_profile.provider,
            execution,
        )
        .unwrap();
    let pending = service.pending_native_shell_actions();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].0, turn_id);
    (service, turn_id, action.id)
}

/// A real child may finish before failure reporting refuses the turn. Its
/// effects and raw output must stay under the original receipt after Blocked,
/// without retrying the command or claiming successful canonical settlement.
#[tokio::test]
async fn native_result_after_provider_failure_refusal_keeps_original_effect_once() {
    let root = std::env::temp_dir().join(format!(
        "mez-refused-native-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    let counter = root.join("counter");
    let command = format!(
        "printf x >> '{}'; printf retained-native-output",
        counter.display()
    );
    let (mut service, turn, action) = native_action_fixture(command).await;
    let dispatch = service
        .claim_native_shell_action(&turn, &action)
        .unwrap()
        .unwrap();
    let cancellation = dispatch.cancellation.flag();
    let (progress, _receiver) = tokio::sync::watch::channel(None);
    let outcome = tokio::task::spawn_blocking(move || {
        crate::runtime::execute_native_shell_dispatch_with_progress(dispatch, progress)
    })
    .await
    .unwrap();
    assert!(outcome.result.is_ok());
    assert_eq!(std::fs::read(&counter).unwrap(), b"x");
    let original = service.agent_turn_contexts()[&turn].clone();
    let cause = MezError::from(mez_agent::AgentContextError::new(
        "injected local context refusal after issued effect",
    ));
    service
        .fail_configured_agent_provider_task(&turn, &cause)
        .unwrap();
    assert!(service.provider_failure_source_for_tests(&turn).is_some());
    let primary = service
        .session()
        .clients()
        .iter()
        .find(|client| service.session().is_attached_primary(&client.id))
        .unwrap()
        .id
        .clone();
    let stopped = service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    assert!(
        stopped.contains("provider failure settlement refused"),
        "{stopped}"
    );
    assert!(
        cancellation.load(std::sync::atomic::Ordering::SeqCst),
        "Stop must cancel owned work before refusing destructive cleanup"
    );
    let key = (turn.clone(), action.clone(), outcome.marker.clone());
    assert!(
        service
            .complete_native_shell_action(outcome.clone())
            .unwrap()
    );
    let retained = service.retained_native_outcome_for_tests(&key).unwrap();
    assert_eq!(
        retained, &outcome,
        "retain the exact original output and effect evidence"
    );
    assert_eq!(service.agent_turn_contexts()[&turn], original);
    assert!(!service.complete_native_shell_action(outcome).unwrap());
    assert!(
        service
            .claim_native_shell_action(&turn, &action)
            .unwrap()
            .is_none()
    );
    assert_eq!(std::fs::read(&counter).unwrap(), b"x");
    assert_eq!(
        service.agent_turn_ledger().turn(&turn).unwrap().state,
        mez_agent::AgentTurnState::Blocked
    );
    service.terminate_all_pane_processes().unwrap();
    drop(service);
    std::fs::remove_dir_all(root).unwrap();
}

/// The worker is already running at reload. The seeded driver owns its actual
/// join, and the same control connection must answer after sibling settlement.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn native_shell_live_reload_keeps_supervised_driver_and_sibling() {
    Box::pin(qualify_live_hook_reload()).await;
}

#[cfg(target_os = "linux")]
async fn qualify_live_hook_reload() {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};
    use crate::control::{ControlConnectionState, decode_control_frame, encode_control_body};
    let root = std::env::temp_dir().join(format!("mez-live-hook-{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&root).unwrap();
    let started = root.join("started");
    let release = root.join("release");
    let hook = root.join("hook");
    let config = root.join("audit.toml");
    let (mut service, turn, action) = Box::pin(native_action_fixture(format!(
        "printf x >> '{}'; while [ ! -e '{}' ]; do sleep 0.01; done; printf live-shell-result",
        started.display(),
        release.display()
    )))
    .await;
    let (sibling, effect) = Box::pin(prepare_audited_sibling(&mut service, &root)).await;
    let store = service.agent_turn_transcript_store(&sibling).unwrap();
    let initial = format!(
        "[audit]\nenabled=true\nrequired=true\npath={}\n[hooks.live]\nevent='post_shell_command'\nprogram='/bin/sh'\nargs=['-c', 'printf h >> \"$1\"', 'hook', {}]\n",
        serde_json::to_string(&root.join("audit.jsonl")).unwrap(),
        serde_json::to_string(&hook).unwrap()
    );
    std::fs::write(&config, &initial).unwrap();
    let mut layers = service.config_layers().to_vec();
    layers.push(ConfigLayer {
        name: "live-audit".into(),
        path: Some(config.clone()),
        format: ConfigFormat::Toml,
        scope: ConfigScope::Primary,
        trusted: true,
        text: initial.clone(),
    });
    service.replace_config_layers(layers).unwrap();
    let primary = service.session().layout_owner_client_id().unwrap().clone();
    let (handle, actor) =
        crate::host::async_runtime::AsyncRuntimeSessionActor::new(service, Default::default())
            .unwrap();
    let actor = tokio::spawn(Box::pin(actor.run()));
    let (sent, original) = tokio::sync::oneshot::channel();
    let seed = async {
        let dispatch = handle
            .claim_native_shell_action(turn.clone(), action.clone())
            .await
            .unwrap()
            .unwrap();
        let retirement = AgentProviderServiceRetirement::new(handle.clone());
        let work = retirement.work();
        let (reaped, observed) = tokio::sync::oneshot::channel();
        let mut state = work.state.lock().await;
        let ProviderServiceState {
            workers,
            owners,
            seeded_workers_reaped,
            seeded_native,
            ..
        } = &mut *state;
        let task = spawn_native_shell_action_worker(
            workers,
            owners,
            handle.clone(),
            dispatch,
            move |dispatch, progress| {
                let result =
                    crate::runtime::execute_native_shell_dispatch_with_progress(dispatch, progress);
                let _ = sent.send(result.clone());
                result
            },
        )
        .unwrap();
        *seeded_native = Some(task.id());
        *seeded_workers_reaped = Some(reaped);
        (retirement, observed)
    };
    let reload = async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let disabled = initial.replace("enabled=true", "enabled=false");
        std::fs::write(&config, &disabled).unwrap();
        for key in ["revoke", "still-denied"] {
            let response = handle.handle_control_input_for_connection_with_snapshots(
                encode_control_body(&serde_json::json!({"jsonrpc":"2.0","id":key,"method":"config/reload","params":{"idempotency_key":key}}).to_string()),
                4096, ControlConnectionState::trusted_existing_client(primary.clone()),
                crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
            ).await.unwrap();
            let (body, _) = decode_control_frame(&response.output, 4096).unwrap();
            assert!(
                body.contains("audit logging is required but disabled"),
                "{body}"
            );
        }
        std::fs::write(&release, b"go").unwrap();
        disabled
    };
    let driver =
        reap_seeded_external_worker_for_tests(&handle, seed, Some((effect, store.clone())));
    let (result, disabled) = tokio::join!(
        Box::pin(driver),
        tokio::time::timeout(Duration::from_secs(8), reload)
    );
    let (exit, cleanup) = close_native_fixture(&handle, actor).await;
    cleanup.unwrap();
    result.unwrap();
    let disabled = disabled.unwrap();
    assert!(
        exit.service
            .config_layers()
            .iter()
            .any(|layer| layer.text == disabled)
    );
    assert_eq!(std::fs::read(started).unwrap(), b"x");
    assert!(!hook.exists());
    let outcome = original.await.unwrap();
    let (raw, plan) = exit
        .service
        .native_hook_start_refusal_for_tests(&outcome)
        .unwrap();
    assert_eq!(raw.result.as_ref().unwrap().stdout, "live-shell-result");
    assert_eq!(plan.hook_id, "live");
    let (_, group) = exit
        .service
        .completion_source_group_for_tests(&turn)
        .unwrap();
    let (execution, context, failure) = exit
        .service
        .original_completion_source_for_tests(&turn, &group)
        .unwrap();
    assert_eq!(execution.action_results.len(), 1);
    assert_eq!(execution.action_results[0].action_id, action);
    assert_eq!(
        execution.action_results[0].status,
        mez_agent::ActionStatus::Succeeded
    );
    assert_eq!(
        context
            .blocks()
            .iter()
            .filter(|b| b.source == ContextSourceKind::ActionResult
                && b.content.contains("live-shell-result"))
            .count(),
        1
    );
    assert_eq!(
        failure.as_ref().map(MezError::kind),
        Some(crate::error::MezErrorKind::Forbidden)
    );
    assert_eq!(
        exit.service
            .agent_turn_ledger()
            .turn(&sibling)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Completed
    );
    assert!(store.pending_append_receipts().unwrap().is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

/// A completed shell effect must survive a refusal to audit its post-hook
/// start. Hold the genuine joined result before the normal reaper adopts it.
#[tokio::test]
async fn native_shell_reaper_contains_post_hook_audit_reload_refusal() {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};
    use crate::control::{ControlConnectionState, decode_control_frame, encode_control_body};

    let root =
        std::env::temp_dir().join(format!("mez-native-audit-{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&root).unwrap();
    let config = root.join("audit.toml");
    let counter = root.join("shell-count");
    let hook_counter = root.join("hook-count");
    let initial = format!(
        "[audit]\nenabled=true\nrequired=true\npath={}\n\
         [hooks.held]\nevent='post_shell_command'\nprogram='/bin/sh'\n\
         args=['-c', 'printf h >> \"$1\"', 'hook', {}]\n",
        serde_json::to_string(&root.join("audit.jsonl")).unwrap(),
        serde_json::to_string(&hook_counter).unwrap(),
    );
    std::fs::write(&config, &initial).unwrap();
    let (mut service, turn_id, action_id) = native_action_fixture(format!(
        "printf x >> '{}'; printf original-shell-result",
        counter.display()
    ))
    .await;
    let turn = service.agent_turn_ledger().turn(&turn_id).unwrap();
    let original_pane = turn.pane_id.clone();
    let original_conversation = turn.conversation_id.clone();
    let original_incarnation = service
        .agent_shell_store()
        .get(&original_pane)
        .unwrap()
        .native_message_incarnation
        .clone();
    #[cfg(target_os = "linux")]
    let (sibling, sibling_work, sibling_store, sibling_conversation) = {
        let (sibling, work) = prepare_audited_sibling(&mut service, &root).await;
        let RuntimeSideEffect::SettleAgentProviderPersistence { work: original } = &work else {
            panic!("expected the original sibling bookkeeping offer");
        };
        let conversation = original.turn.conversation_id.clone();
        let store = service.agent_turn_transcript_store(&sibling).unwrap();
        (sibling, work, store, conversation)
    };
    let mut layers = service.config_layers().to_vec();
    layers.push(ConfigLayer {
        name: "native-audit-fixture".into(),
        path: Some(config.clone()),
        format: ConfigFormat::Toml,
        scope: ConfigScope::Primary,
        trusted: true,
        text: initial.clone(),
    });
    service.replace_config_layers(layers).unwrap();
    let primary = service
        .session()
        .clients()
        .iter()
        .find(|client| service.session().is_attached_primary(&client.id))
        .unwrap()
        .id
        .clone();
    let (handle, actor) =
        crate::host::async_runtime::AsyncRuntimeSessionActor::new(service, Default::default())
            .unwrap();
    let actor = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_native_shell_action(turn_id.clone(), action_id.clone())
        .await
        .unwrap()
        .unwrap();
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    spawn_native_shell_action_worker(
        &mut workers,
        &mut owners,
        handle.clone(),
        dispatch,
        crate::runtime::execute_native_shell_dispatch_with_progress,
    );
    let joined = workers.join_next_with_id().await.unwrap();
    let original = match &joined {
        Ok((_, Ok(Some((RuntimeEvent::NativeShell(outcome), false))))) => outcome.clone(),
        other => panic!("expected original native outcome, got {other:?}"),
    };
    let revoked = initial.replace("enabled=true", "enabled=false");
    std::fs::write(&config, &revoked).unwrap();
    let reload = handle.handle_control_input_for_connection_with_snapshots(
        encode_control_body(r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"native-hook-audit-reload"}}"#),
        4096,
        ControlConnectionState::trusted_existing_client(primary.clone()),
        crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
    ).await;
    let mut report = AsyncAgentProviderPollReport {
        polls: 0,
        executions: 0,
        idle_polls: 0,
        terminal_state: RuntimeLifecycleState::Running,
    };
    let recorded =
        record_owned_agent_provider_worker(joined, &handle, &mut report, &mut owners, &drains)
            .await;
    #[cfg(target_os = "linux")]
    let sibling_settlement = tokio::time::timeout(Duration::from_secs(10), async {
        if !handle.agent_turn_is_running(&sibling).await? {
            return Err(MezError::invalid_state(
                "sibling settled before its offer was released",
            ));
        }
        if handle
            .queue_runtime_side_effects(vec![sibling_work])
            .await?
            != 1
        {
            return Err(MezError::invalid_state(
                "original sibling offer was not admitted",
            ));
        }
        // Release only the bookkeeping offer after reaping the native result.
        // The sibling's provider result and required audit were accepted before reload.
        let report = crate::host::async_runtime::run_async_persistence_side_effect_service(
            &handle,
            crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
                max_polls: 64,
                drain_limit: 64,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        )
        .await?;
        if report.failed != 0 || handle.agent_turn_is_running(&sibling).await? {
            return Err(MezError::invalid_state(
                "sibling persistence did not settle",
            ));
        }
        sibling_store
            .inspect(&sibling_conversation)
            .map_err(MezError::from)
    })
    .await;
    // Restore through the same control ingress only after the genuine shell
    // result was reaped. The retained refusal must survive the writer change.
    std::fs::write(&config, &initial).unwrap();
    let restore = handle.handle_control_input_for_connection_with_snapshots(
        encode_control_body(r#"{"jsonrpc":"2.0","id":"restore","method":"config/reload","params":{"idempotency_key":"native-hook-audit-restore"}}"#),
        4096,
        ControlConnectionState::trusted_existing_client(primary.clone()),
        crate::storage::snapshot::SnapshotRepository::new(root.join("snapshots")),
    );
    let writer = crate::host::async_runtime::run_async_persistence_side_effect_service(
        &handle,
        crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
            max_polls: 64,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
        |_, _| false,
    );
    let restoration = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(Box::pin(restore), Box::pin(writer))
    })
    .await;
    let selection = handle.handle_control_input_for_connection(
        encode_control_body(&serde_json::json!({
            "jsonrpc": "2.0", "id": "select-owner", "method": "pane/select",
            "params": {"target": {"pane_id": original_pane}, "idempotency_key": "native-hook-select-owner"}
        }).to_string()),
        4096,
        ControlConnectionState::trusted_existing_client(primary.clone()),
    ).await;
    // Drive the primary's actual agent browser, not a direct mutation of the
    // pause state. Resume must not grant continuation after audit restoration.
    let pause_views = Box::pin(observe_native_refusal_pause(
        &handle,
        &primary,
        &original_pane,
    ))
    .await;
    let stopped = handle
        .execute_agent_shell_command(primary.clone(), "/stop".into())
        .await;
    // A healthy writer does not clear unresolved obligations on this pane.
    let replacement = handle
        .execute_agent_shell_command(primary, "/new".into())
        .await;
    let mut repeated = RuntimeEventBatch::new();
    repeated.push(RuntimeEvent::NativeShell(original.clone()));
    let duplicate = handle.submit_runtime_events(repeated).await;
    let ingress = handle.lifecycle_state().await;
    let (exit, cleanup) = close_native_fixture(&handle, actor).await;
    #[cfg(target_os = "linux")]
    let sibling_rows_after_cleanup = sibling_store.inspect(&sibling_conversation);
    let effects = std::fs::read(&counter);
    let hook_launched = hook_counter.exists();
    std::fs::remove_dir_all(root).unwrap();

    cleanup.unwrap();
    #[cfg(target_os = "linux")]
    {
        let live_rows = sibling_settlement.unwrap().unwrap();
        let final_rows = sibling_rows_after_cleanup.unwrap();
        for rows in [&live_rows, &final_rows] {
            let assistant = rows
                .iter()
                .filter(|row| {
                    row.turn_id == sibling
                        && row.role == mez_agent::transcript::TranscriptRole::Assistant
                })
                .collect::<Vec<_>>();
            assert_eq!(assistant.len(), 1);
            assert!(assistant[0].content.contains("healthy sibling completed"));
        }
        assert_eq!(
            exit.service
                .agent_turn_ledger()
                .turn(&sibling)
                .unwrap()
                .state,
            mez_agent::AgentTurnState::Completed
        );
    }
    let reload = reload.unwrap();
    let (body, _) = decode_control_frame(&reload.output, 4096).unwrap();
    assert!(
        body.contains("audit logging is required but disabled"),
        "{body}"
    );
    let (restore, writer) = restoration.unwrap();
    assert_eq!(writer.unwrap().failed, 0);
    let (body, _) = decode_control_frame(&restore.unwrap().output, 4096).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["id"], "restore");
    assert_eq!(reply["result"]["applied"], true, "{body}");
    let (body, _) = decode_control_frame(&selection.unwrap().output, 4096).unwrap();
    let selection: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(selection.get("result").is_some(), "{body}");
    let (paused, resumed) = pause_views.unwrap();
    let is_paused = |view: &str| {
        let agent = format!("agent-{original_pane}");
        view.lines().any(|line| {
            let mut cells = line.split('│').map(str::trim);
            cells.nth(1) == Some(agent.as_str()) && cells.any(|cell| cell == "paused")
        })
    };
    assert!(is_paused(&paused), "{paused}");
    assert!(is_paused(&resumed), "{resumed}");
    assert!(
        resumed.contains("audit logging is required but disabled"),
        "{resumed}"
    );
    let stop_reply = stopped.unwrap();
    assert!(
        stop_reply.contains("audit logging is required but disabled"),
        "{stop_reply}"
    );
    let replacement_error = replacement.expect_err("the original refusal must fence /new");
    assert_eq!(
        replacement_error.kind(),
        crate::error::MezErrorKind::Forbidden
    );
    assert!(
        replacement_error
            .to_string()
            .contains("audit logging is required but disabled"),
        "{replacement_error}"
    );
    let binding = exit
        .service
        .agent_shell_store()
        .get(&original_pane)
        .unwrap();
    assert_eq!(binding.session_id, original_conversation);
    assert_eq!(binding.native_message_incarnation, original_incarnation);
    assert_eq!(duplicate.unwrap().applied, 0);
    assert!(
        exit.service
            .config_layers()
            .iter()
            .any(|layer| layer.text == initial)
    );
    assert_eq!(effects.unwrap(), b"x");
    assert!(!hook_launched, "refused start must not launch the hook");
    let (retained, plan) = exit
        .service
        .native_hook_start_refusal_for_tests(&original)
        .expect("the exact receipt must own the raw result and unlaunched plan");
    assert_eq!(retained.command, original.command);
    assert_eq!(retained.started_at_unix_ms, original.started_at_unix_ms);
    assert_eq!(
        retained.result.as_ref().unwrap().stdout,
        "original-shell-result"
    );
    assert_eq!(plan.hook_id, "held");
    assert_eq!(plan.program.as_deref(), Some("/bin/sh"));
    assert_eq!(plan.args.last().map(String::as_str), hook_counter.to_str());
    // The canonical result also remains owned alongside the raw outcome.
    let (_, original_group) = exit
        .service
        .completion_source_group_for_tests(&turn_id)
        .expect("issued native work must retain its completion group");
    let (execution, context, failure) = exit
        .service
        .original_completion_source_for_tests(&turn_id, &original_group)
        .expect("original canonical completion must survive cleanup");
    assert_eq!(execution.action_results.len(), 1);
    assert_eq!(execution.action_results[0].action_id, action_id);
    assert_eq!(
        execution.action_results[0].status,
        mez_agent::ActionStatus::Succeeded
    );
    assert_eq!(
        context
            .blocks()
            .iter()
            .filter(|block| {
                block.source == ContextSourceKind::ActionResult
                    && block.content.contains("original-shell-result")
            })
            .count(),
        1,
    );
    assert_eq!(
        failure.as_ref().map(MezError::kind),
        Some(crate::error::MezErrorKind::Forbidden)
    );
    assert_eq!(ingress.unwrap(), RuntimeLifecycleState::Running);
    assert!(owners.is_empty());
    recorded.unwrap();
}

async fn observe_native_refusal_pause(
    handle: &AsyncRuntimeSessionHandle,
    primary: &mez_core::ids::ClientId,
    pane: &str,
) -> Result<(String, String)> {
    use crate::host::terminal::{
        AttachedTerminalClientStepPlan, TerminalClientLoopAction, TerminalClientLoopConfig,
    };

    // The browser wraps columns using the attached terminal's layout size,
    // not the size requested by render_client_view alone.
    let size = mez_mux::layout::Size::new(240, 40).unwrap();
    handle
        .resize_attached_primary_terminal(primary.clone(), size)
        .await?;
    let input_and_render = async |bytes: &[u8]| -> Result<String> {
        handle
            .apply_attached_terminal_step_plan(
                primary.clone(),
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(bytes.to_vec())],
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .await?;
        let view = handle
            .render_client_view(
                mez_mux::presentation::ClientViewRole::Primary,
                size,
                TerminalClientLoopConfig::default(),
            )
            .await?
            .ok_or_else(|| MezError::invalid_state("agent browser view unavailable"))?;
        Ok(view.lines.join("\n"))
    };
    input_and_render(b"/list-agents --all\r").await?;
    input_and_render(format!("/agent-{pane}\r").as_bytes()).await?;
    let paused = input_and_render(b"p").await?;
    let resumed = input_and_render(b"p").await?;
    input_and_render(b"\x1b").await?;
    Ok((paused, resumed))
}

/// Cancellation of an outer monitor must await the real blocking producer and
/// adopt its original result, not strand the genuine native claim or reserved
/// completion slot. A result gate distinguishes producer retirement from async
/// task abortion; normal actor ingress remains responsive while it is held.
#[tokio::test]
async fn native_service_retirement_waits_for_worker_and_adopts_original_result() {
    Box::pin(qualify_completed_native_retirement()).await;
}

/// Shared actual native result-adoption body for current-thread and default
/// multithread subprocess profiles; all original actor/custody checks remain.
async fn qualify_completed_native_retirement() {
    let (service, turn_id, action_id) =
        native_action_fixture("printf 'native-retirement-original-\\162esult'".into()).await;
    let store = service.agent_transcript_store().unwrap().clone();
    let conversation = service
        .agent_turn_ledger()
        .turn(&turn_id)
        .unwrap()
        .conversation_id
        .clone();
    let (handle, actor) =
        crate::host::async_runtime::AsyncRuntimeSessionActor::new(service, Default::default())
            .unwrap();
    let actor = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_native_shell_action(turn_id.clone(), action_id)
        .await
        .unwrap()
        .unwrap();
    let (produced, produced_receiver) = tokio::sync::oneshot::channel();
    let (finished, finished_receiver) = tokio::sync::oneshot::channel();
    let (release, release_receiver) = std::sync::mpsc::channel();
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    spawn_native_shell_action_worker(
        &mut workers,
        &mut owners,
        handle.clone(),
        dispatch,
        move |dispatch, progress| {
            let outcome =
                crate::runtime::execute_native_shell_dispatch_with_progress(dispatch, progress);
            let _ = produced.send(outcome.clone());
            let released = release_receiver
                .recv_timeout(Duration::from_secs(5))
                .is_ok();
            let _ = finished.send(released);
            outcome
        },
    );
    let original = tokio::time::timeout(Duration::from_secs(5), produced_receiver)
        .await
        .unwrap()
        .unwrap();
    let mut retirement = Box::pin(abort_agent_provider_workers(
        &mut workers,
        &handle,
        &drains,
        &mut owners,
    ));
    let early = tokio::time::timeout(Duration::from_millis(50), &mut retirement).await;
    let returned_early = early.is_ok();
    let ingress = handle.lifecycle_state().await;
    let _ = release.send(());
    let result = match early {
        Ok(result) => result,
        Err(_) => retirement.as_mut().await,
    };
    drop(retirement);
    let gate_released = tokio::time::timeout(Duration::from_secs(5), finished_receiver)
        .await
        .unwrap()
        .unwrap();
    let mut replay = RuntimeEventBatch::new();
    replay.push(RuntimeEvent::NativeShell(original));
    let duplicate = handle.submit_runtime_events(replay).await;
    let persistence = crate::host::async_runtime::run_async_persistence_side_effect_service(
        &handle,
        crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
            max_polls: 16,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
        |polls, _| polls >= 16,
    )
    .await;
    let running = handle.agent_turn_is_running(&turn_id).await.unwrap();
    handle.shutdown().await.unwrap();
    let mut exit = actor.await.unwrap();
    exit.service.terminate_all_pane_processes().unwrap();
    let archive = store.inspect(&conversation);
    // The native executor returned before its gated publication, and the root
    // is reaped above. Failed baseline assertions therefore leave no live child.
    result.unwrap();
    assert_eq!(persistence.unwrap().failed, 0);
    assert_eq!(duplicate.unwrap().applied, 0);
    assert_eq!(
        archive
            .unwrap()
            .iter()
            .filter_map(
                |row| mez_agent::TranscriptContextEvent::from_transcript_content(&row.content)
            )
            .filter(|event| matches!(event,
                mez_agent::TranscriptContextEvent::ExecutionBlock {
                    source: ContextSourceKind::ActionResult, content, ..
                } if content.contains("native-retirement-original-result")
            ))
            .count(),
        1
    );
    assert!(ingress.is_ok(), "native retirement blocked actor ingress");
    assert!(
        gate_released,
        "native result gate expired before its actual release"
    );
    assert!(
        !running,
        "native service retirement stranded its genuine claim"
    );
    assert!(exit.service.pending_native_shell_actions().is_empty());
    assert_eq!(
        exit.service
            .agent_turn_ledger()
            .turn(&turn_id)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Completed
    );
    assert!(owners.is_empty());
    assert!(drains.lock().unwrap().is_empty());
    assert!(
        !returned_early,
        "retirement returned before blocking producer exit"
    );
}

/// Drives the actual canonical worker, stops the actor and reaps its original
/// pane before returning any causal validation error to the owning regression.
async fn close_native_fixture(
    handle: &AsyncRuntimeSessionHandle,
    actor: tokio::task::JoinHandle<crate::host::async_runtime::AsyncRuntimeActorExit>,
) -> (
    crate::host::async_runtime::AsyncRuntimeActorExit,
    Result<()>,
) {
    let persistence = crate::host::async_runtime::run_async_persistence_side_effect_service(
        handle,
        crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
            max_polls: 16,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
        |polls, _| polls >= 16,
    )
    .await;
    let shutdown = handle.shutdown().await;
    let mut exit = actor.await.unwrap();
    let reaped = exit.service.terminate_all_pane_processes();
    let result = persistence
        .and_then(|report| {
            if report.failed == 0 {
                Ok(())
            } else {
                Err(MezError::invalid_state("native fixture persistence failed"))
            }
        })
        .and(shutdown.map(|_| ()))
        .and(reaped.map(|_| ()));
    (exit, result)
}

/// Cancellation before the monitor's first poll must retire the actor's real
/// issued native claim without evaluating the blocking executor at all. Exact
/// native completion validation, not an invented generation, accepts failure.
#[tokio::test(flavor = "current_thread")]
async fn native_retirement_before_first_poll_releases_claim_without_execution() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (service, turn_id, action_id) = native_action_fixture("printf unused".into()).await;
    let (handle, actor) =
        crate::host::async_runtime::AsyncRuntimeSessionActor::new(service, Default::default())
            .unwrap();
    let actor = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_native_shell_action(turn_id, action_id)
        .await
        .unwrap()
        .unwrap();
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    let monitor = spawn_native_shell_action_worker(
        &mut workers,
        &mut owners,
        handle.clone(),
        dispatch,
        move |dispatch, progress| {
            observed.fetch_add(1, Ordering::SeqCst);
            crate::runtime::execute_native_shell_dispatch_with_progress(dispatch, progress)
        },
    )
    .unwrap();
    monitor.abort();
    let retirement =
        abort_agent_provider_workers(&mut workers, &handle, &drains, &mut owners).await;
    let ingress = handle.lifecycle_state().await;
    let (exit, cleanup) = close_native_fixture(&handle, actor).await;
    cleanup.unwrap();
    retirement.unwrap();
    assert!(ingress.is_ok());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(exit.service.pending_native_shell_actions().is_empty());
    assert!(owners.is_empty());
}

/// A panic inside the actual blocking request boundary must settle the original
/// actor-issued turn/action/marker and preserve bounded failure facts, without
/// stopping actor ingress or publishing the arbitrary panic payload. Replaying
/// that same observed failure must not consume a second completion owner.
#[tokio::test]
async fn native_blocking_panic_settles_original_claim_with_bounded_failure() {
    Box::pin(qualify_native_blocking_panic()).await;
}

/// Shared genuine-claim blocking-panic body for ordinary and runtime profiles.
async fn qualify_native_blocking_panic() {
    let (service, turn_id, action_id) = native_action_fixture("printf unused".into()).await;
    let (handle, actor) =
        crate::host::async_runtime::AsyncRuntimeSessionActor::new(service, Default::default())
            .unwrap();
    let actor = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_native_shell_action(turn_id.clone(), action_id.clone())
        .await
        .unwrap()
        .unwrap();
    let expected_marker = dispatch.marker.clone();
    let expected_started = dispatch.started_at_unix_ms;
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    spawn_native_shell_action_worker(
        &mut workers,
        &mut owners,
        handle.clone(),
        dispatch,
        |_, _| panic!("PRIVATE_NATIVE_BLOCKING_REQUEST_PANIC"),
    );
    let joined = workers.join_next_with_id().await.unwrap();
    let outcome = match &joined {
        Ok((_, Ok(Some((RuntimeEvent::NativeShell(outcome), false))))) => Some(outcome.clone()),
        _ => None,
    };
    let mut report = AsyncAgentProviderPollReport {
        polls: 0,
        executions: 0,
        idle_polls: 0,
        terminal_state: RuntimeLifecycleState::Running,
    };
    let recorded =
        record_owned_agent_provider_worker(joined, &handle, &mut report, &mut owners, &drains)
            .await;
    let duplicate = if let Some(outcome) = &outcome {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::NativeShell(outcome.clone()));
        Some(handle.submit_runtime_events(batch).await)
    } else {
        None
    };
    let ingress = handle.lifecycle_state().await;
    let (exit, cleanup) = close_native_fixture(&handle, actor).await;
    cleanup.unwrap();
    recorded.unwrap();
    let outcome = outcome.unwrap();
    assert_eq!(
        (outcome.turn_id, outcome.action_id, outcome.marker),
        (turn_id, action_id, expected_marker)
    );
    assert_eq!(outcome.started_at_unix_ms, expected_started);
    assert!(outcome.launch_counts.is_none());
    assert_eq!(
        outcome.worker_retirement,
        crate::runtime::RuntimeNativeWorkerRetirement::JoinedWithoutOutcome
    );
    assert!(!outcome.direct_workload_cleanup_verified);
    let failure = outcome.result.unwrap_err();
    assert_eq!(failure.message, "native shell worker join failed: panic");
    assert!(failure.lifecycle.is_none());
    assert_eq!(duplicate.unwrap().unwrap().applied, 0);
    assert!(ingress.is_ok());
    assert!(exit.service.pending_native_shell_actions().is_empty());
    assert!(owners.is_empty());
}

/// An admitted dispatch that loses its monitor before installing a blocking
/// handle has a positive no-start witness, not an observed worker join.
#[tokio::test]
async fn native_unstarted_retirement_does_not_claim_a_join() {
    Box::pin(async {
        let (mut service, turn, action) = native_action_fixture("printf unused".into()).await;
        let observed = async {
            let dispatch = service
                .claim_native_shell_action(&turn, &action)?
                .ok_or_else(|| MezError::invalid_state("original native dispatch unavailable"))?;
            let owner = super::super::super::NativeWorkerOwner::register(&dispatch).unwrap();
            let outcome = owner.retire("native fixture retired before start").await?;
            let duplicate = owner.retire("duplicate retirement").await;
            let original = (
                outcome.turn_id.clone(),
                outcome.action_id.clone(),
                outcome.marker.clone(),
            );
            let retirement = outcome.worker_retirement;
            let cleanup_verified = outcome.direct_workload_cleanup_verified;
            let adopted = service.complete_native_shell_action(outcome)?;
            Ok::<_, MezError>((
                original,
                dispatch.marker,
                retirement,
                cleanup_verified,
                duplicate,
                adopted,
            ))
        }
        .await;
        service.terminate_all_pane_processes().unwrap();
        let (original, marker, retirement, cleanup_verified, duplicate, adopted) =
            observed.unwrap();
        assert!(adopted);
        assert_eq!(original, (turn, action, marker));
        assert_eq!(
            retirement,
            crate::runtime::RuntimeNativeWorkerRetirement::NotStarted
        );
        assert!(!cleanup_verified);
        assert!(duplicate.is_err());
    })
    .await;
}

/// Service cancellation after a real native readiness barrier must observe the
/// blocking executor's actual interrupted result and settle its original claim.
/// A delayed mutation is observed past its scheduled time after exact worker
/// retirement; no fixture success or replacement command stands in for cleanup.
#[tokio::test]
async fn native_service_cancellation_observes_interruption_without_delayed_effect() {
    Box::pin(qualify_native_cancellation()).await;
}

/// Shared real native cancellation body with worker join and delayed-effect
/// checks; used unchanged on default multithread runtime workers.
async fn qualify_native_cancellation() {
    let root = std::env::temp_dir().join(format!(
        "mez-native-monitor-cancel-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    let ready = root.join("ready");
    let effect = root.join("forbidden");
    let command = format!(
        "printf ready > '{}'; /bin/sleep 2; : > '{}'",
        ready.display(),
        effect.display()
    );
    let (service, turn_id, action_id) = native_action_fixture(command).await;
    let (handle, actor) =
        crate::host::async_runtime::AsyncRuntimeSessionActor::new(service, Default::default())
            .unwrap();
    let actor = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_native_shell_action(turn_id, action_id)
        .await
        .unwrap()
        .unwrap();
    let (finished, receiver) = tokio::sync::oneshot::channel();
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    spawn_native_shell_action_worker(
        &mut workers,
        &mut owners,
        handle.clone(),
        dispatch,
        move |dispatch, progress| {
            let outcome =
                crate::runtime::execute_native_shell_dispatch_with_progress(dispatch, progress);
            let _ = finished.send(
                outcome
                    .result
                    .as_ref()
                    .is_ok_and(|output| output.interrupted),
            );
            outcome
        },
    );
    let readiness = tokio::time::timeout(Duration::from_secs(5), async {
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let retirement =
        abort_agent_provider_workers(&mut workers, &handle, &drains, &mut owners).await;
    let interrupted = tokio::time::timeout(Duration::from_secs(5), receiver).await;
    let (exit, cleanup) = close_native_fixture(&handle, actor).await;
    let deadline = Instant::now() + Duration::from_millis(2_200);
    let mut delayed_effect = false;
    while Instant::now() < deadline {
        delayed_effect |= effect.exists();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    delayed_effect |= effect.exists();
    let removed = std::fs::remove_dir_all(root);
    cleanup.unwrap();
    removed.unwrap();
    readiness.unwrap();
    retirement.unwrap();
    assert!(interrupted.unwrap().unwrap());
    assert!(
        !delayed_effect,
        "cancelled native worker performed its delayed mutation"
    );
    assert!(exit.service.pending_native_shell_actions().is_empty());
    assert!(owners.is_empty());
}

/// Destroyed actor ingress must remain a fatal delivery failure even after
/// native resources have joined. Retirement cannot report successful result
/// adoption or discard known output merely because the destination disappeared.
#[tokio::test]
async fn native_retirement_actor_loss_remains_fatal_after_worker_join() {
    let (service, turn_id, action_id) = native_action_fixture("printf owned-result".into()).await;
    let (handle, actor) =
        crate::host::async_runtime::AsyncRuntimeSessionActor::new(service, Default::default())
            .unwrap();
    let actor = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_native_shell_action(turn_id, action_id)
        .await
        .unwrap()
        .unwrap();
    let (produced, receiver) = tokio::sync::oneshot::channel();
    let (finished, finished_receiver) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    spawn_native_shell_action_worker(
        &mut workers,
        &mut owners,
        handle.clone(),
        dispatch,
        move |dispatch, progress| {
            let outcome =
                crate::runtime::execute_native_shell_dispatch_with_progress(dispatch, progress);
            let _ = produced.send(());
            let released = gate.recv_timeout(Duration::from_secs(5)).is_ok();
            let _ = finished.send(released);
            outcome
        },
    );
    tokio::time::timeout(Duration::from_secs(5), receiver)
        .await
        .unwrap()
        .unwrap();
    handle.shutdown().await.unwrap();
    let mut exit = actor.await.unwrap();
    let _ = release.send(());
    let retirement =
        abort_agent_provider_workers(&mut workers, &handle, &drains, &mut owners).await;
    let finished = tokio::time::timeout(Duration::from_secs(5), finished_receiver).await;
    exit.service.terminate_all_pane_processes().unwrap();
    assert!(
        retirement.is_err(),
        "lost actor must not count as successful native adoption"
    );
    assert!(finished.unwrap().unwrap(), "native result gate expired");
    assert!(owners.is_empty());
}

/// The actual service supervisor aborts an auxiliary service future on shutdown.
/// Its retained request custody must outlive that future: supervision cannot
/// complete before the blocking producer joins or strand the genuine claim.
/// A real executor result is gated after child cleanup, and every causal check
/// runs after the blocking producer and original pane root have retired.
#[tokio::test]
async fn native_supervisor_cancellation_retains_service_worker_and_original_outcome() {
    Box::pin(qualify_supervised_native_cancellation()).await;
}

/// Shared production-builder/supervisor takeover for ordinary and default
/// runtime profiles; real request custody and all completion checks remain.
async fn qualify_supervised_native_cancellation() {
    let (service, turn_id, action_id) =
        native_action_fixture("printf supervisor-owned-native".into()).await;
    let (handle, actor) =
        crate::host::async_runtime::AsyncRuntimeSessionActor::new(service, Default::default())
            .unwrap();
    let actor = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_native_shell_action(turn_id.clone(), action_id)
        .await
        .unwrap()
        .unwrap();
    let (produced, produced_receiver) = tokio::sync::oneshot::channel();
    let (finished, finished_receiver) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let service = crate::host::async_runtime::provider::build_async_agent_provider_service(
        "native-retirement-fixture",
        handle.clone(),
        AsyncAgentProviderServiceConfig::new(1).unwrap(),
    )
    .unwrap();
    let retirement = service.agent_provider_retirement.as_ref().unwrap().clone();
    {
        let mut state = retirement.work.state.lock().await;
        let ProviderServiceState {
            workers, owners, ..
        } = &mut *state;
        spawn_native_shell_action_worker(
            workers,
            owners,
            handle.clone(),
            dispatch,
            move |dispatch, progress| {
                let outcome =
                    crate::runtime::execute_native_shell_dispatch_with_progress(dispatch, progress);
                let _ = produced.send(());
                let released = gate.recv_timeout(Duration::from_secs(5)).is_ok();
                let _ = finished.send(released);
                outcome
            },
        );
    }
    let primary = crate::host::async_runtime::AsyncRuntimeService::new("primary-fixture", async {
        std::future::pending::<()>().await;
        Ok(crate::host::async_runtime::AsyncRuntimeServiceExit::completed(0))
    });
    let (cancel, cancelled) = tokio::sync::oneshot::channel();
    let mut supervision = tokio::spawn(
        crate::host::async_runtime::supervise_async_runtime_services(
            vec![service, primary],
            async {
                let _ = cancelled.await;
            },
        ),
    );
    tokio::time::timeout(Duration::from_secs(5), produced_receiver)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !retirement.driver_started_for_tests() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    cancel.send(()).unwrap();
    let early = tokio::time::timeout(Duration::from_millis(50), &mut supervision).await;
    let returned_early = early.is_ok();
    let _ = release.send(());
    let result = match early {
        Ok(result) => result,
        Err(_) => supervision.await,
    };
    let finished = tokio::time::timeout(Duration::from_secs(5), finished_receiver).await;
    let running = handle.agent_turn_is_running(&turn_id).await;
    let (exit, cleanup) = close_native_fixture(&handle, actor).await;
    cleanup.unwrap();
    result.unwrap().unwrap();
    assert!(finished.unwrap().unwrap(), "native result gate expired");
    assert!(
        !running.unwrap(),
        "supervisor retirement left the live native turn running"
    );
    assert!(
        exit.service.pending_native_shell_actions().is_empty(),
        "supervisor cancellation stranded the original native claim"
    );
    assert_eq!(
        exit.service
            .agent_turn_ledger()
            .turn(&turn_id)
            .unwrap()
            .state,
        AgentTurnState::Completed
    );
    assert!(
        !returned_early,
        "supervision completed before its native producer exited"
    );
}

/// Supervisor cancellation can interrupt the normal service's cleanup after a
/// shared failure. The real native cancellation flag proves cleanup began
/// cancelling work before supervisor abort; it must keep the producer join alive,
/// preserve the first typed error and adopt the original completed native result.
#[tokio::test]
async fn native_supervisor_abort_during_cleanup_preserves_primary_and_worker_custody() {
    Box::pin(qualify_supervised_cleanup_cancellation()).await;
}

/// Shared actual cleanup interruption with the original typed causal error.
async fn qualify_supervised_cleanup_cancellation() {
    use std::sync::atomic::Ordering;
    let (service, turn_id, action_id) =
        native_action_fixture("printf cleanup-owned-native".into()).await;
    let (handle, actor) =
        crate::host::async_runtime::AsyncRuntimeSessionActor::new(service, Default::default())
            .unwrap();
    let actor = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_native_shell_action(turn_id.clone(), action_id)
        .await
        .unwrap()
        .unwrap();
    let cancellation = dispatch.cancellation.flag();
    let service = crate::host::async_runtime::provider::build_async_agent_provider_service(
        "cleanup-retirement-fixture",
        handle.clone(),
        AsyncAgentProviderServiceConfig::new(1).unwrap(),
    )
    .unwrap();
    let retirement = service.agent_provider_retirement.as_ref().unwrap().clone();
    let (produced, produced_receiver) = tokio::sync::oneshot::channel();
    let (finished, finished_receiver) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let (fail, failure) = tokio::sync::oneshot::channel();
    {
        let mut state = retirement.work.state.lock().await;
        let ProviderServiceState {
            workers, owners, ..
        } = &mut *state;
        spawn_native_shell_action_worker(
            workers,
            owners,
            handle.clone(),
            dispatch,
            move |dispatch, progress| {
                let outcome =
                    crate::runtime::execute_native_shell_dispatch_with_progress(dispatch, progress);
                let _ = produced.send(());
                let released = gate.recv_timeout(Duration::from_secs(5)).is_ok();
                let _ = finished.send(released);
                outcome
            },
        );
        spawn_owned_agent_provider_worker(workers, owners, None, async move {
            let _ = failure.await;
            Err(MezError::conflict("owned primary service failure")
                .with_provider_failure_json(r#"{"error":{"code":"owned-primary-control"}}"#))
        });
    }
    let primary = crate::host::async_runtime::AsyncRuntimeService::new("primary-fixture", async {
        std::future::pending::<()>().await;
        Ok(crate::host::async_runtime::AsyncRuntimeServiceExit::completed(0))
    });
    let (cancel, cancelled) = tokio::sync::oneshot::channel();
    let mut supervision = tokio::spawn(
        crate::host::async_runtime::supervise_async_runtime_services(
            vec![service, primary],
            async {
                let _ = cancelled.await;
            },
        ),
    );
    tokio::time::timeout(Duration::from_secs(5), produced_receiver)
        .await
        .unwrap()
        .unwrap();
    fail.send(()).unwrap();
    let draining = tokio::time::timeout(Duration::from_secs(5), async {
        while !cancellation.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    cancel.send(()).unwrap();
    let early = tokio::time::timeout(Duration::from_millis(50), &mut supervision).await;
    let returned_early = early.is_ok();
    let _ = release.send(());
    let result = match early {
        Ok(result) => result,
        Err(_) => supervision.await,
    };
    let finished = tokio::time::timeout(Duration::from_secs(5), finished_receiver).await;
    let running = handle.agent_turn_is_running(&turn_id).await;
    let (exit, cleanup) = close_native_fixture(&handle, actor).await;
    cleanup.unwrap();
    draining.unwrap();
    assert!(finished.unwrap().unwrap(), "native result gate expired");
    let error = result.unwrap().unwrap_err();
    assert_eq!(error.kind(), MezErrorKind::Conflict);
    assert_eq!(
        error.provider_failure_json(),
        Some(r#"{"error":{"code":"owned-primary-control"}}"#)
    );
    assert!(
        !running.unwrap(),
        "cleanup cancellation lost the native result"
    );
    assert_eq!(
        exit.service
            .agent_turn_ledger()
            .turn(&turn_id)
            .unwrap()
            .state,
        AgentTurnState::Completed
    );
    assert!(
        !returned_early,
        "cleanup cancellation detached native producer custody"
    );
}

/// Shared driver panic remains fatal to its service, but cannot drop an already
/// admitted native sibling or leak arbitrary panic text through structured
/// service diagnostics. The real result is held until supervision is waiting
/// on retirement, then adopted once before the actor and pane root are closed.
#[tokio::test]
async fn native_provider_driver_panic_remains_fatal_and_retires_native_sibling() {
    Box::pin(qualify_provider_driver_panic()).await;
}

/// Injects only the shared driver future, preserving the genuine actor claim,
/// actual blocking native executor and supervisor-retained cleanup path.
async fn qualify_provider_driver_panic() {
    let (service, turn_id, action_id) =
        native_action_fixture("printf driver-panic-owned-result".into()).await;
    let (handle, actor) =
        crate::host::async_runtime::AsyncRuntimeSessionActor::new(service, Default::default())
            .unwrap();
    let actor = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_native_shell_action(turn_id.clone(), action_id)
        .await
        .unwrap()
        .unwrap();
    let retirement = AgentProviderServiceRetirement::new(handle.clone());
    let (produced, ready) = tokio::sync::oneshot::channel();
    let (finished, finished_receiver) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    {
        let mut state = retirement.work.state.lock().await;
        let ProviderServiceState {
            workers, owners, ..
        } = &mut *state;
        spawn_native_shell_action_worker(
            workers,
            owners,
            handle.clone(),
            dispatch,
            move |dispatch, progress| {
                let outcome =
                    crate::runtime::execute_native_shell_dispatch_with_progress(dispatch, progress);
                let _ = produced.send(());
                let released = gate.recv_timeout(Duration::from_secs(5)).is_ok();
                let _ = finished.send(released);
                outcome
            },
        );
    }
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    let worker_retirement = retirement.clone();
    let mut service = crate::host::async_runtime::AsyncRuntimeService::new_auxiliary(
        "owned-driver-panic",
        async move {
            worker_retirement
                .start_driver(async { panic!("PRIVATE_SHARED_PROVIDER_DRIVER_PANIC") })
                .await?;
            let report = worker_retirement.join_driver().await?;
            Ok(crate::host::async_runtime::AsyncRuntimeServiceExit::completed(report.executions))
        },
    );
    service.agent_provider_retirement = Some(retirement);
    let mut supervision = tokio::spawn(
        crate::host::async_runtime::supervise_async_runtime_services(
            vec![service],
            std::future::pending(),
        ),
    );
    let early = tokio::time::timeout(Duration::from_millis(50), &mut supervision).await;
    let returned_early = early.is_ok();
    let _ = release.send(());
    let result = match early {
        Ok(result) => result,
        Err(_) => supervision.await,
    };
    let finished = tokio::time::timeout(Duration::from_secs(5), finished_receiver).await;
    let ingress = handle.lifecycle_state().await;
    let (exit, cleanup) = close_native_fixture(&handle, actor).await;
    cleanup.unwrap();
    assert!(finished.unwrap().unwrap(), "native result gate expired");
    let error = result.unwrap().unwrap_err();
    assert_eq!(error.kind(), MezErrorKind::InvalidState);
    assert!(error.message().contains("driver task failed: panic"));
    assert!(
        !error
            .message()
            .contains("PRIVATE_SHARED_PROVIDER_DRIVER_PANIC")
    );
    assert!(ingress.is_ok());
    assert_eq!(
        exit.service
            .agent_turn_ledger()
            .turn(&turn_id)
            .unwrap()
            .state,
        AgentTurnState::Completed
    );
    assert!(
        !returned_early,
        "driver panic detached the admitted native sibling"
    );
}
