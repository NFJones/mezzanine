//! Actual worker-event classification, actor refusal and persistent socket.
//! Only inference is synthetic; request assembly, claims, event settlement,
//! control framing and the healthy sibling's production runner remain real.

use super::*;
use crate::control::{ControlConnectionState, decode_control_frame, encode_control_body};
use crate::host::async_runtime::{
    AsyncRuntimeControlConnectionConfig, AsyncRuntimeSessionActor,
    serve_async_runtime_control_connection_loop,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

pub(super) struct FinalProvider;

impl AsyncModelProvider for FinalProvider {
    fn provider_id(&self) -> &str {
        "local-chat"
    }
    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
        mez_agent::ProviderApiCompatibility::OpenAiResponses
    }
    fn send_request_async<'a>(
        &'a self,
        request: &'a ModelRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        Box::pin(async move {
            Ok(ModelResponse {
                provider: request.provider.clone(),
                model: request.model.clone(),
                raw_text: "healthy sibling completed".into(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Vec::new(),
                provider_transcript_events: Vec::new(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "complete healthy sibling".into(),
                    actions: vec![mez_agent::AgentAction {
                        id: "finish".into(),
                        payload: mez_agent::AgentActionPayload::Say {
                            status: mez_agent::SayStatus::Final,
                            text: "healthy sibling completed".into(),
                            content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.into(),
                        },
                    }],
                }),
            })
        })
    }
}

/// Read exactly one complete frame; a partial response or EOF is never success.
pub(super) async fn round_trip(stream: &mut UnixStream, request: &str) -> serde_json::Value {
    try_round_trip(stream, request).await.unwrap()
}

/// Returns probe failures so callers with live workers can tear down first.
pub(in crate::host::async_runtime::client::provider_service) async fn try_round_trip(
    stream: &mut UnixStream,
    request: &str,
) -> Result<serde_json::Value> {
    tokio::time::timeout(Duration::from_secs(10), async {
        stream.write_all(&encode_control_body(request)).await?;
        let mut bytes = Vec::new();
        loop {
            let mut chunk = [0; 1024];
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                return Err(MezError::invalid_state(
                    "control connection closed before complete response",
                ));
            }
            bytes.extend_from_slice(&chunk[..read]);
            if bytes.len() > 65536 {
                return Err(MezError::invalid_state(
                    "control response exceeds probe limit",
                ));
            }
            if let Ok((body, consumed)) = decode_control_frame(&bytes, 65536) {
                if consumed != bytes.len() {
                    return Err(MezError::invalid_state("unexpected trailing control bytes"));
                }
                return serde_json::from_str(&body)
                    .map_err(|_| MezError::invalid_state("invalid control response JSON"));
            }
        }
    })
    .await
    .map_err(|_| MezError::invalid_state("control probe timed out"))?
}

#[tokio::test]
async fn local_request_failure_keeps_control_socket_and_sibling_alive() {
    let (mut service, agent, turn) =
        super::incomplete::prepared_fixture("retain failed original task").await;
    let original = service.agent_turn_contexts()[&turn].clone();
    let primary = service
        .session()
        .clients()
        .iter()
        .find(|client| service.session().is_attached_primary(&client.id))
        .unwrap()
        .id
        .clone();
    let other = service
        .split_pane_with_process(
            &primary,
            mez_mux::layout::SplitDirection::Vertical,
            Some("cat >/dev/null"),
        )
        .unwrap()
        .pane_id
        .to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&other)
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "complete unaffected sibling")
        .unwrap();
    let sibling = service
        .pending_agent_provider_tasks()
        .into_iter()
        .find(|task| task.pane_id == other)
        .unwrap();
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let actor = tokio::spawn(actor.run());
    let (mut client, mut server) = UnixStream::pair().unwrap();
    let control_handle = handle.clone();
    let control = tokio::spawn(async move {
        serve_async_runtime_control_connection_loop(
            &mut server,
            &control_handle,
            &mut ControlConnectionState::new(true, true),
            AsyncRuntimeControlConnectionConfig::new(
                65536,
                crate::runtime::current_effective_uid(),
            )
            .unwrap(),
            |served, _| served >= 2,
        )
        .await
    });
    let before = round_trip(&mut client, r#"{"jsonrpc":"2.0","id":"init","method":"control/initialize","params":{"client_name":"refusal-control","requested_version":2,"requested_role":"primary","client":{"name":"refusal-control","interactive":true,"terminal":{"columns":80,"rows":24,"term":"xterm"}},"authentication":{"mechanism":"peer_credentials"}}}"#).await;
    assert_eq!(before["id"], "init");
    assert!(before.get("error").is_none(), "{before}");
    let dispatch = handle
        .claim_configured_agent_provider_task(agent.clone(), turn.clone())
        .await
        .unwrap()
        .unwrap();
    let mut rejected_profile = dispatch.model_profile.clone();
    rejected_profile.model.clear();
    let error: MezError = crate::integrations::agent::context::assemble_model_request(
        &rejected_profile,
        mez_agent::ProviderApiCompatibility::OpenAiResponses,
        &dispatch.turn,
        &dispatch.context.to_agent_context(),
    )
    .unwrap_err()
    .into();
    assert!(error.is_agent_request_assembly_failure());
    let (event, completed) = provider_worker_event(
        agent,
        turn.clone(),
        dispatch.claim_generation,
        Ok(Err(error)),
    );
    assert!(!completed);
    assert!(matches!(
        event,
        RuntimeEvent::AgentProvider(AgentProviderEvent::LocalRequestFailure { .. })
    ));
    submit_authoritative_runtime_event(&handle, event)
        .await
        .unwrap();
    assert!(!handle.agent_turn_is_running(&turn).await.unwrap());

    let sibling_dispatch = handle
        .claim_configured_agent_provider_task(
            AgentId::opaque(sibling.agent_id).unwrap(),
            sibling.turn_id.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let (sender, _observations) = tokio::sync::mpsc::channel(8);
    let observer = ProviderWireRequestObserver::new(
        sibling_dispatch.turn.conversation_id.clone(),
        &other,
        sender,
    );
    let execution = super::incomplete::run_incomplete_fixture(
        &FinalProvider,
        &observer,
        &sibling_dispatch,
        0,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        execution.terminal_state,
        mez_agent::AgentTurnState::Completed
    );
    let (event, completed) = provider_worker_event(
        AgentId::opaque(sibling_dispatch.turn.agent_id.clone()).unwrap(),
        sibling.turn_id.clone(),
        sibling_dispatch.claim_generation,
        Ok(Ok(RuntimeAgentProviderWorkerOutcome::Execution(Box::new(
            execution,
        )))),
    );
    assert!(completed);
    submit_authoritative_runtime_event(&handle, event)
        .await
        .unwrap();
    // Accepted completion still owns checked transcript/publication work. Run
    // the production persistence service rather than treating event acceptance
    // as terminal settlement or manually finishing the sibling's ledger.
    let persistence = crate::host::async_runtime::run_async_persistence_side_effect_service(
        &handle,
        crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
            max_polls: 32,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
        |polls, _| polls >= 32,
    )
    .await
    .unwrap();
    assert_eq!(persistence.failed, 0);
    let after = round_trip(
        &mut client,
        r#"{"jsonrpc":"2.0","id":"after","method":"session/get","params":{}}"#,
    )
    .await;
    assert_eq!(after["id"], "after");
    assert!(after.get("error").is_none(), "{after}");
    assert_eq!(control.await.unwrap().unwrap(), 2);
    assert_eq!(
        handle.lifecycle_state().await.unwrap(),
        RuntimeLifecycleState::Running
    );
    handle.shutdown().await.unwrap();
    let mut exit = actor.await.unwrap();
    exit.service.terminate_all_pane_processes().unwrap();
    assert_eq!(exit.service.agent_turn_contexts()[&turn], original);
    assert!(!exit.service.agent_turn_executions().contains_key(&turn));
    assert_eq!(
        exit.service.agent_turn_ledger().turn(&turn).unwrap().state,
        mez_agent::AgentTurnState::Blocked
    );
    assert_eq!(
        exit.service
            .agent_turn_ledger()
            .turn(&sibling.turn_id)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Completed
    );
}

struct FixtureCompactor {
    succeeds: bool,
}

impl AsyncModelProvider for FixtureCompactor {
    fn provider_id(&self) -> &str {
        "local-chat"
    }

    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
        mez_agent::ProviderApiCompatibility::OpenAiChatCompletions
    }

    fn send_request_async<'a>(
        &'a self,
        request: &'a ModelRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        Box::pin(async move {
            let usage = mez_agent::ModelTokenUsage {
                input_tokens: 17,
                output_tokens: 3,
                ..Default::default()
            };
            if !self.succeeds {
                return Err(MezError::new(
                    crate::MezErrorKind::Forbidden,
                    "offline compactor refused",
                )
                .with_provider_incurred_usage(usage));
            }
            Ok(ModelResponse {
                provider: request.provider.clone(),
                model: request.model.clone(),
                raw_text: "The foreground task completed; no work remains for it.".into(),
                usage,
                latest_request_usage: None,
                quota_usage: Vec::new(),
                action_batch: None,
                provider_transcript_events: Vec::new(),
            })
        })
    }
}

/// A retained prompt's refusal is not failure of the supervised provider lane.
#[tokio::test]
async fn failed_manual_compaction_keeps_control_and_sibling_alive() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::Denial,
    ))
    .await;
}

/// Failure to spawn the original hook also settles only its retained prompt.
#[tokio::test]
async fn failed_manual_compaction_contains_retained_hook_spawn_failure() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::Missing,
    ))
    .await;
}

/// Successful submit-hook settlement admits the original input without resubmission.
#[tokio::test]
async fn failed_manual_compaction_admits_original_after_retained_hook_success() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::Success,
    ))
    .await;
}

/// The same compactor refusal without accepted steering has no hook to run.
#[tokio::test]
async fn failed_manual_compaction_without_steering_keeps_sibling_alive() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::NoSteering,
    ))
    .await;
}

/// Normal compaction publishes a durable epoch and does not start a submit hook.
#[tokio::test]
async fn successful_manual_compaction_publishes_with_sibling_alive() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::CompactorSuccess,
    ))
    .await;
}

/// Loss of the actor after physical worker join is not a local refusal.
#[tokio::test]
async fn failed_manual_compaction_actor_loss_remains_a_shared_error() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::ActorLoss,
    ))
    .await;
}

/// The original compactor failure survives a refused optional status write.
#[tokio::test]
async fn failed_manual_compaction_contains_status_paint_failure() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::StatusPaintFailure,
    ))
    .await;
}

/// Stop revokes prompt admission, not custody of the already-entered hook result.
#[tokio::test]
async fn failed_manual_compaction_stop_fences_entered_retained_hook() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::StopEnteredHook,
    ))
    .await;
}

/// Pause revokes admission without losing settlement of an entered hook.
#[tokio::test]
async fn failed_manual_compaction_pause_fences_entered_retained_hook() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::PauseEnteredHook,
    ))
    .await;
}

/// The live audit worker releases the original batch after an authorized grant.
#[tokio::test]
async fn failed_manual_compaction_resumes_after_audited_trust_grant() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::TrustGrant,
    ))
    .await;
}

/// Replacing the pane conversation must not adopt the old hook's result there.
#[tokio::test]
async fn failed_manual_compaction_rebind_fences_entered_retained_hook() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::RebindEnteredHook,
    ))
    .await;
}

enum RetainedHookCase {
    Success,
    Denial,
    Missing,
    NoSteering,
    CompactorSuccess,
    ActorLoss,
    StatusPaintFailure,
    FocusedHookDiagnosticRefusal,
    StopEnteredHook,
    PauseEnteredHook,
    RebindEnteredHook,
    CloseEnteredHook,
    TrustGrant,
}

/// A focused-shell prelaunch refusal remains local even if its diagnostic cannot fit.
#[tokio::test]
async fn failed_manual_compaction_contains_focused_hook_diagnostic_refusal() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::FocusedHookDiagnosticRefusal,
    ))
    .await;
}

/// Closing the pane does not give an entered hook authority to admit a turn.
#[tokio::test]
async fn failed_manual_compaction_close_fences_entered_retained_hook() {
    Box::pin(qualify_failed_manual_compaction_hook(
        RetainedHookCase::CloseEnteredHook,
    ))
    .await;
}

async fn qualify_failed_manual_compaction_hook(case: RetainedHookCase) {
    use super::auxiliary_actor_faults::{Family, queued_fixture};
    use crate::host::async_runtime::{
        AsyncRuntimeService, AsyncRuntimeServiceExit, supervise_async_runtime_services,
    };

    let (root, mut service, primary, conversation) = queued_fixture(Family::Compaction);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    std::fs::create_dir_all(root.path().join("macros")).unwrap();
    let usage = crate::storage::token_usage::TokenUsageStore::new(root.path().join("usage.sqlite"));
    usage.initialize(1).unwrap();
    service.set_token_usage_store(usage);
    let turn = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .running_turn_id
        .clone()
        .unwrap();
    service.cancel_current_agent_compaction_task("%1");
    crate::test_support::compaction_source::complete_task(
        &mut service,
        &turn,
        "foreground task completed",
        mez_agent::ProviderApiCompatibility::OpenAiChatCompletions,
    );
    service
        .start_initial_pane_process_with_start_directory(None, root.path())
        .unwrap();
    // This test drives prompt admission and inference, not shell bootstrap.
    // Feed the normal provider authority check a generated environment sample.
    service.set_pane_environment_signature_for_tests(
        "%1",
        mez_agent::EnvironmentSignature::new(
            std::env::consts::OS,
            std::env::consts::ARCH,
            None,
            "fixture-host",
            "fixture-user",
            Some(root.path().to_string_lossy().into_owned()),
            "/bin/sh",
            mez_agent::ShellClassification::PosixSh,
            None,
            Some("/usr/bin:/bin".into()),
            root.path().to_string_lossy(),
            None,
            false,
            None,
            Vec::new(),
        )
        .unwrap(),
    );
    let marker = root.path().join("steering-hook-count");
    let focused_hook = matches!(case, RetainedHookCase::FocusedHookDiagnosticRefusal);
    let compactor_succeeds = matches!(case, RetainedHookCase::CompactorSuccess);
    let has_steering = !compactor_succeeds && !matches!(case, RetainedHookCase::NoSteering);
    let missing_program = matches!(case, RetainedHookCase::Missing);
    let trust_grant = matches!(case, RetainedHookCase::TrustGrant);
    let admits_original = trust_grant || matches!(case, RetainedHookCase::Success);
    let rebind = matches!(case, RetainedHookCase::RebindEnteredHook);
    let close = matches!(case, RetainedHookCase::CloseEnteredHook);
    let pause = matches!(case, RetainedHookCase::PauseEnteredHook);
    let hold_entered_hook =
        rebind || close || pause || matches!(case, RetainedHookCase::StopEnteredHook);
    let hook_release = root.path().join("release-steering-hook");
    let exit_code = if admits_original || hold_entered_hook {
        0
    } else {
        7
    };
    let script = if hold_entered_hook {
        "printf x >> \"$1\"; while [ ! -f \"$2\" ]; do sleep 0.02; done; exit 0".to_owned()
    } else {
        format!("printf x >> \"$1\"; exit {exit_code}")
    };
    let program = if missing_program {
        root.path().join("missing-steering-hook")
    } else {
        std::path::PathBuf::from("/bin/sh")
    };
    let mut layers = service.config_layers().to_vec();
    assert!(layers[0].text.contains("http://127.0.0.1:9/v1"));
    layers[0].text = layers[0]
        .text
        .replace("http://127.0.0.1:9/v1", &format!("http://{address}/v1"));
    if focused_hook {
        layers[0].text.push_str(
            "\n[hooks.steering_guard]\nevent = 'user_prompt_submit'\ncommand = 'false'\nagent_hook = true\non_failure = 'block'\n[hooks.steering_guard.match]\npath = 'pane_id'\nequals = '%1'\n",
        );
    } else {
        layers[0].text.push_str(&format!(
        "\n[hooks.steering_guard]\nevent = 'user_prompt_submit'\nprogram = {}\nargs = ['-c', {}, 'hook', {}, {}]\non_failure = 'block'\n[hooks.steering_guard.match]\npath = 'pane_id'\nequals = '%1'\n",
        serde_json::to_string(&program).unwrap(),
        serde_json::to_string(&script).unwrap(),
        serde_json::to_string(&marker).unwrap(),
        serde_json::to_string(&hook_release).unwrap(),
    ));
    }
    if trust_grant {
        layers[0].text.push_str(
            "\n[audit]\nenabled = true\nrequired = true\npath = 'retained-audit.jsonl'\n",
        );
        service.set_project_trust_store(Default::default(), None);
    }
    service.replace_config_layers(layers).unwrap();
    service.use_hook_effect_adapter();
    // Capture the compactor's source only after the PTY has its adapter
    // generation. Transferring it later correctly invalidates that source.
    let (instance, process) = service
        .take_running_pane_process_instances_for_adapter(1)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(instance.pane_id, "%1");
    let pane_pid = process.primary_pid();
    let pane_driver = crate::host::async_runtime::AsyncPaneProcessDriver::new_for_instance(
        instance.clone(),
        crate::host::async_runtime::AsyncPtyPaneProcessIo::new(instance.pane_id.clone(), process)
            .unwrap(),
        Default::default(),
    )
    .unwrap();
    let command = service
        .execute_agent_shell_command(&primary, "/compact")
        .unwrap();
    assert!(command.contains("state=queued"), "{command}");
    let inputs = ["retain original steering", "retain the second occurrence"];
    let expected_batch = inputs.join("\n\n");
    if has_steering {
        for input in inputs {
            let command = service
                .execute_agent_shell_command(&primary, input)
                .unwrap();
            assert!(command.contains("\"command\":\"compacting\""), "{command}");
        }
    }
    let original = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(original.len(), inputs.len() * usize::from(has_steering));
    let generation = service
        .pending_agent_compaction_task_generation("%1")
        .unwrap();
    let usage_key = mez_agent::ModelTokenUsageKey::new("local-chat", "test");
    let before = service
        .agent_token_usage_for_conversation(&conversation)
        .get(&usage_key)
        .copied()
        .unwrap_or_default();

    let other = service
        .split_pane_with_process(
            &primary,
            mez_mux::layout::SplitDirection::Vertical,
            Some("cat >/dev/null"),
        )
        .unwrap()
        .pane_id
        .to_string();
    service.set_agent_native_shell_mode_for_tests(&other);
    service
        .agent_shell_store_mut()
        .enter_or_resume(&other)
        .unwrap();
    let sibling_conversation = service
        .agent_shell_store()
        .get(&other)
        .unwrap()
        .session_id
        .clone();

    for work in service.claim_bookkeeping_candidates() {
        let history = work.execute();
        assert!(
            service
                .complete_bookkeeping_candidate(work, history)
                .unwrap()
        );
    }
    let fail_status_paint = matches!(case, RetainedHookCase::StatusPaintFailure);
    if fail_status_paint {
        service
            .replace_event_log_for_tests(crate::protocol::event::EventLog::new(512, 8192).unwrap());
        service.fail_agent_presentation_install_for_tests(0);
    }
    if focused_hook {
        use crate::protocol::event::{EventKind, EventLog};
        let mut log = EventLog::new(512, 8192).unwrap();
        log.refuse_kind_once_for_tests(EventKind::HookFailed);
        service.replace_event_log_for_tests(log);
    }
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let actor = tokio::spawn(actor.run());
    let pane_worker = tokio::spawn(crate::host::async_runtime::run_owned_pane_process_worker(
        handle.clone(),
        instance,
        pane_pid,
        pane_driver,
        Default::default(),
    ));
    let dispatch = handle
        .claim_agent_compaction_task("%1".into(), generation)
        .await
        .unwrap()
        .unwrap();
    let provider = crate::host::async_runtime::provider::build_async_agent_provider_service(
        "compaction-refusal-provider",
        handle.clone(),
        AsyncAgentProviderServiceConfig::new(1).unwrap(),
    )
    .unwrap();
    let (release_compactor, compactor_release) = tokio::sync::oneshot::channel();
    let retirement = provider.agent_provider_retirement.as_ref().unwrap();
    {
        let mut state = retirement.work.state.lock().await;
        let ProviderServiceState {
            workers,
            owners,
            drains,
            ..
        } = &mut *state;
        let owner = ProviderWorkerOwner::compaction(&dispatch);
        spawn_owned_agent_provider_worker(
            workers,
            owners,
            Some(owner),
            monitor_runtime_agent_compaction_dispatch(
                handle.clone(),
                "%1".into(),
                dispatch,
                drains.clone(),
                move |dispatch, observer| async move {
                    compactor_release.await.map_err(|_| {
                        MezError::invalid_state("fixture stopped before releasing compactor")
                    })?;
                    let compactor = FixtureCompactor {
                        succeeds: compactor_succeeds,
                    };
                    let observed = ObservedAsyncModelProvider::new(
                        &compactor,
                        &observer,
                        ProviderRequestPurpose::Compaction,
                    );
                    let shape = dispatch.task.compaction_request_shape.clone().unwrap();
                    dispatch
                        .task
                        .replay_source
                        .as_ref()
                        .unwrap()
                        .execute_model_wave(&observed, &dispatch.task, shape)
                        .await
                },
            ),
        );
    }

    if matches!(case, RetainedHookCase::ActorLoss) {
        release_compactor.send(()).unwrap();
        let mut state = retirement.work.state.lock().await;
        let ProviderServiceState {
            workers,
            owners,
            drains,
            ..
        } = &mut *state;
        let joined =
            tokio::time::timeout(Duration::from_secs(10), workers.join_next_with_id()).await;
        handle.shutdown().await.unwrap();
        let mut exit = actor.await.unwrap();
        let _ = pane_worker.await.unwrap();
        exit.service.terminate_all_pane_processes().unwrap();
        let joined = joined.unwrap().unwrap();
        assert!(matches!(
            &joined,
            Ok((_, Ok(Some((RuntimeEvent::AgentCompaction(AgentCompactionEvent::Failed {
                task_generation, message, ..
            }), false))))) if *task_generation == generation && message == "offline compactor refused"
        ));
        let mut report = AsyncAgentProviderPollReport {
            polls: 0,
            executions: 0,
            idle_polls: 0,
            terminal_state: *handle.lifecycle_state_watcher().borrow(),
        };
        assert!(
            record_owned_agent_provider_worker(joined, &handle, &mut report, owners, drains)
                .await
                .is_err()
        );
        assert!(owners.is_empty());
        assert_eq!(report.executions, 0);
        assert_eq!(
            exit.service.steering_presentation_receipts("%1").unwrap(),
            original
        );
        assert!(!marker.exists());
        return;
    }

    let (mut client, mut server) = UnixStream::pair().unwrap();
    let control_handle = handle.clone();
    let control = AsyncRuntimeService::new("compaction-refusal-control", async move {
        let served = serve_async_runtime_control_connection_loop(
            &mut server,
            &control_handle,
            &mut ControlConnectionState::new(true, true),
            AsyncRuntimeControlConnectionConfig::new(
                65536,
                crate::runtime::current_effective_uid(),
            )
            .unwrap(),
            |_, _| false,
        )
        .await?;
        Ok(AsyncRuntimeServiceExit::completed(served))
    });
    let (cancel, cancelled) = tokio::sync::oneshot::channel();
    let (hook_observer, hook_event) = tokio::sync::oneshot::channel();
    let hook_handle = handle.clone();
    let hooks = AsyncRuntimeService::new_auxiliary("compaction-refusal-hooks", async move {
        let report = crate::host::async_runtime::side_effects::run_async_hook_worker_with_event_observer_for_tests(
            &hook_handle,
            crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
                max_polls: u64::MAX,
                drain_limit: 1,
                idle_interval: Duration::from_millis(5),
            },
            hook_observer,
        ).await?;
        Ok(AsyncRuntimeServiceExit::completed(report.completed))
    });
    let persistence = crate::host::async_runtime::build_async_persistence_side_effect_service(
        "compaction-refusal-persistence",
        handle.clone(),
        crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
            max_polls: u64::MAX,
            drain_limit: 64,
            idle_interval: Duration::from_millis(5),
        },
    )
    .unwrap();
    let supervision = tokio::spawn(supervise_async_runtime_services(
        vec![
            provider,
            control,
            hooks,
            persistence,
            crate::host::async_runtime::build_async_runtime_timer_side_effect_service(
                "compaction-refusal-timer",
                handle.clone(),
                crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
                    max_polls: u64::MAX,
                    drain_limit: 64,
                    idle_interval: Duration::from_millis(5),
                },
                crate::runtime::current_unix_millis(),
            )
            .unwrap(),
        ],
        async {
            let _ = cancelled.await;
        },
    ));
    let initialized = round_trip(&mut client, r#"{"jsonrpc":"2.0","id":"init","method":"control/initialize","params":{"client_name":"compaction-refusal-control","requested_version":2,"requested_role":"primary","client":{"name":"compaction-refusal-control","interactive":true,"terminal":{"columns":80,"rows":24,"term":"xterm"}},"authentication":{"mechanism":"peer_credentials"}}}"#).await;
    assert!(initialized.get("error").is_none(), "{initialized}");
    assert!(
        handle
            .agent_compaction_claim_is_current("%1", generation)
            .await
            .unwrap()
    );
    if trust_grant {
        // Introduce the overlay after claim; only retained admission discovers it.
        let overlay = root.path().join(".mezzanine");
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::write(
            overlay.join("config.toml"),
            format!(
                "version = {}\n[history]\nlines = 700\n",
                crate::config::CURRENT_CONFIG_SCHEMA_VERSION,
            ),
        )
        .unwrap();
    }
    release_compactor.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle
            .agent_compaction_claim_is_current("%1", generation)
            .await
            .unwrap()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    if trust_grant {
        // Compaction retirement queues overlay preparation; it does not mean
        // the retained batch is already waiting for a trust decision.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let capture = round_trip(&mut client, r#"{"jsonrpc":"2.0","id":"trust-hold-capture","method":"pane/capture","params":{"target":{"pane_id":"%1"},"range":{"origin":"visible","start":"start","end":"end"}}}"#).await;
                assert!(capture.get("error").is_none(), "{capture}");
                let visible = capture.to_string().replace("\\n", "");
                let visible: String = visible.chars().filter(|ch| !ch.is_whitespace() && *ch != '│').collect();
                if visible.contains("projecttrustdecisionpending") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("retained overlay did not publish its trust hold");
        assert!(!marker.exists());
        // A generated directory has no repository marker. Discover from
        // the overlay itself, just as the pending trust gate does.
        let project = crate::security::project::discover_project_root(
            &root.path().join(".mezzanine/config.toml"),
        );
        let grant = serde_json::json!({
            "jsonrpc": "2.0",
            "id": "trust",
            "method": "project/trust/decide",
            "params": {
                "project_root": project,
                "decision": "trust",
                "idempotency_key": "trust-retained-compaction-fixture",
            },
        });
        let granted = round_trip(&mut client, &grant.to_string()).await;
        assert_eq!(
            granted["result"]["project"]["state"], "trusted",
            "{granted}"
        );
    }

    if hold_entered_hook {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !marker.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("retained hook did not enter");
        if close {
            let closed = handle
                .execute_terminal_command(primary.clone(), "kill-pane --force -t %1".into())
                .await;
            std::fs::write(&hook_release, b"release").unwrap();
            closed.unwrap();
        } else if pause {
            use crate::host::terminal::{AttachedTerminalClientStepPlan, TerminalClientLoopAction};
            for bytes in [b"/list-agents --all\r".as_slice(), b"/agent-%1\r", b"p"] {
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
                    .await
                    .unwrap();
            }
            std::fs::write(&hook_release, b"release").unwrap();
        } else {
            handle
                .execute_terminal_command(primary.clone(), "select-pane -t %1".into())
                .await
                .unwrap();
            let command = if rebind { "/new" } else { "/stop" };
            let transition = handle
                .execute_agent_shell_command(primary.clone(), command.into())
                .await;
            std::fs::write(&hook_release, b"release").unwrap();
            let transition = transition.unwrap();
            let expected = if rebind {
                "\"command\":\"new\""
            } else {
                "command_cancelled=true"
            };
            assert!(transition.contains(expected), "{transition}");
        }
        handle
            .execute_terminal_command(primary.clone(), format!("select-pane -t {other}"))
            .await
            .unwrap();
    }

    let mut hook_event = hook_event;
    if has_steering && !focused_hook {
        let completion = match tokio::time::timeout(Duration::from_secs(10), &mut hook_event).await
        {
            Ok(Ok(completion)) => completion,
            failure => {
                let _ = cancel.send(());
                let supervision = supervision.await.unwrap();
                handle.shutdown().await.unwrap();
                let pane = pane_worker.await;
                let mut exit = actor.await.unwrap();
                exit.service.terminate_all_pane_processes().unwrap();
                let receipts = exit.service.steering_presentation_receipts("%1");
                let mut lines = exit
                    .service
                    .pane_screen("%1")
                    .unwrap()
                    .normal_content_lines();
                lines.drain(..lines.len().saturating_sub(24));
                panic!(
                    "retained hook did not settle: {failure:?}; supervision={supervision:?}; receipts={receipts:?}; pane={lines:?}; worker={pane:?}"
                );
            }
        };
        let crate::runtime::AsyncHookEvent::ProgramCompleted {
            receipt,
            plan,
            result,
            ..
        } = &completion
        else {
            panic!("expected retained hook completion, got {completion:?}");
        };
        assert_eq!(plan.hook_id, "steering_guard");
        use crate::integrations::hooks::HookFailureKind;
        let expected = if missing_program {
            (None, Some(HookFailureKind::Spawn))
        } else if admits_original || hold_entered_hook {
            (Some(0), None)
        } else {
            (Some(7), Some(HookFailureKind::ExitNonZero))
        };
        assert_eq!(result.exit_code, expected.0);
        assert_eq!(
            result.failure.as_ref().map(|failure| failure.kind),
            expected.1
        );
        if trust_grant {
            // The observer reports ingress. Only the real persistence worker's
            // joined completion can release this required-audit hook.
            tokio::time::timeout(Duration::from_secs(5), async {
                while !receipt.is_adopted() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("retained hook audit did not reach adoption");
        }
        assert!(receipt.is_adopted());
        let mut duplicate = crate::runtime::RuntimeEventBatch::new();
        duplicate.push(crate::runtime::RuntimeEvent::Hook(completion));
        assert_eq!(
            handle
                .submit_runtime_events(duplicate)
                .await
                .unwrap()
                .applied,
            0
        );
    }

    if admits_original
        && tokio::time::timeout(
            Duration::from_secs(10),
            respond_to_compaction_fixture(&listener, true),
        )
        .await
        .is_err()
    {
        let pending = handle.pending_agent_provider_tasks().await;
        let _ = cancel.send(());
        let supervision = supervision.await.unwrap();
        handle.shutdown().await.unwrap();
        let pane = pane_worker.await;
        let mut exit = actor.await.unwrap();
        exit.service.terminate_all_pane_processes().unwrap();
        let turns = exit.service.agent_turn_ledger().turns();
        let mut lines = exit
            .service
            .pane_screen("%1")
            .unwrap()
            .normal_content_lines();
        lines.drain(..lines.len().saturating_sub(24));
        panic!(
            "original retained prompt was not issued: pending={pending:?}; supervision={supervision:?}; turns={turns:?}; pane={lines:?}; worker={pane:?}"
        );
    }
    let submitted = handle
        .execute_agent_shell_command(primary.clone(), "complete unaffected sibling".into())
        .await
        .unwrap();
    let sibling: serde_json::Value = serde_json::from_str(&submitted).unwrap();
    let turn_id = sibling["turn"]["id"].as_str().expect(&submitted);
    tokio::time::timeout(
        Duration::from_secs(10),
        respond_to_compaction_fixture(&listener, false),
    )
    .await
    .expect("supervised provider did not issue the sibling request");
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle.agent_turn_is_running(turn_id).await.unwrap() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fresh sibling did not settle");
    let after = round_trip(
        &mut client,
        r#"{"jsonrpc":"2.0","id":"after","method":"session/get","params":{}}"#,
    )
    .await;
    assert_eq!(after["id"], "after");
    assert!(after.get("error").is_none(), "{after}");
    if !has_steering || focused_hook {
        assert!(matches!(
            hook_event.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
    }
    let ended_early = supervision.is_finished();
    let _ = cancel.send(());
    let report = supervision.await.unwrap();
    handle.shutdown().await.unwrap();
    let pane = pane_worker.await.unwrap();
    let mut exit = actor.await.unwrap();
    exit.service.terminate_all_pane_processes().unwrap();
    assert_eq!(
        exit.service.native_pane_retirement_owner().outstanding(),
        0,
        "pane worker: {pane:?}"
    );
    assert!(report.unwrap().shutdown_requested);
    assert!(!ended_early, "provider supervision ended on local refusal");
    if trust_grant {
        let project = crate::security::project::discover_project_root(
            &root.path().join(".mezzanine/config.toml"),
        );
        let audit = std::fs::read_to_string(root.path().join("retained-audit.jsonl")).unwrap();
        let grants = audit
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|row| {
                row["event_type"] == "configuration"
                    && row["action"] == "project_trust_decide"
                    && row["outcome"] == "applied"
                    && row["metadata"]["project_root"].as_str() == project.to_str()
            })
            .count();
        assert_eq!(
            grants, 1,
            "expected one durable grant for the retained prompt"
        );
    }
    if fail_status_paint {
        use crate::protocol::event::EventAudience;
        let events = exit
            .service
            .event_log()
            .unwrap()
            .replay_for(&EventAudience::AllPrimaries);
        let failures: Vec<_> = events
            .iter()
            .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).ok())
            .filter(|payload| payload["kind"] == "compaction_failure_presentation_failed")
            .collect();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0]["task_generation"], generation);
        assert_eq!(failures[0]["cause"], "offline compactor refused");
    }
    if focused_hook {
        assert_eq!(
            exit.service
                .event_log()
                .unwrap()
                .pending_refusal_for_tests(),
            None,
            "the focused-hook diagnostic must have reached the injected refusal"
        );
    }
    if missing_program || !has_steering || focused_hook {
        assert_eq!(
            std::fs::read(&marker).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    } else {
        assert_eq!(std::fs::read(&marker).unwrap(), b"x");
    }
    let sibling_turn = exit.service.agent_turn_ledger().turn(turn_id).unwrap();
    assert_eq!(sibling_turn.conversation_id, sibling_conversation);
    assert_eq!(sibling_turn.state, mez_agent::AgentTurnState::Completed);
    let store = exit.service.agent_transcript_store().unwrap();
    let replay = store
        .load_replay_epoch(&conversation, mez_agent::AgentContext::empty())
        .unwrap();
    assert_eq!(
        replay
            .as_ref()
            .is_some_and(|(_, owner)| owner.head().is_some()),
        compactor_succeeds,
    );
    let sibling_rows = store.inspect(&sibling_conversation).unwrap();
    assert_one_fixture_result(&sibling_rows, turn_id, false);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), listener.accept())
            .await
            .is_err(),
        "unexpected extra provider request"
    );
    if rebind {
        let replacement = exit.service.agent_shell_store().get("%1").unwrap();
        assert_ne!(replacement.session_id, conversation);
        assert!(replacement.running_turn_id.is_none());
        assert!(
            exit.service
                .steering_presentation_receipts("%1")
                .unwrap()
                .is_empty()
        );
    }
    if close {
        assert!(exit.service.pane_screen("%1").is_none());
    }
    if pause {
        assert!(exit.service.agent_is_human_paused("%1"));
    }
    let retained = if rebind || close {
        exit.service
            .steering_recovery_checkpoint("%1", &conversation)
            .unwrap()
    } else {
        exit.service.steering_presentation_receipts("%1").unwrap()
    };
    assert_eq!(retained.len(), original.len());
    for (receipt, original) in retained.iter().zip(&original) {
        assert_eq!(receipt.id, original.id);
        assert_eq!(receipt.acceptance_order, original.acceptance_order);
        assert_eq!(receipt.occurrence, original.occurrence);
        assert_eq!(receipt.display, original.display);
    }
    use mez_agent::transcript::{SteeringRecoveryStatus, TranscriptContextEvent};
    let rows = store.inspect(&conversation).unwrap();
    let matching = rows
        .iter()
        .filter(|row| {
            matches!(
                TranscriptContextEvent::from_transcript_content(&row.content),
                Some(TranscriptContextEvent::UserEvent { ref content, .. }
                    | TranscriptContextEvent::TaskAdmission { ref content, .. })
                    if inputs.iter().any(|input| content.contains(input))
            )
        })
        .collect::<Vec<_>>();
    if admits_original {
        let owning_turn = retained[0].turn_id.as_deref().unwrap();
        let sequence = retained[0].event_sequence.unwrap();
        for receipt in &retained {
            assert!(
                matches!(receipt.status, SteeringRecoveryStatus::Admitted(generation) if generation > 0)
            );
            assert_eq!(receipt.turn_id.as_deref(), Some(owning_turn));
            assert_eq!(receipt.event_sequence, Some(sequence));
        }
        let [row] = matching.as_slice() else {
            panic!(
                "expected one durable retained user event, got {}",
                matching.len()
            );
        };
        assert_eq!(row.turn_id, owning_turn);
        assert!(matches!(
            TranscriptContextEvent::from_transcript_content(&row.content),
            Some(TranscriptContextEvent::UserEvent { event_sequence, content, .. }
                | TranscriptContextEvent::TaskAdmission { event_sequence, content, .. })
                if event_sequence == sequence && content == expected_batch
        ));
        assert_eq!(
            exit.service
                .agent_turn_ledger()
                .turn(owning_turn)
                .unwrap()
                .state,
            mez_agent::AgentTurnState::Completed
        );
        assert_one_fixture_result(&rows, owning_turn, true);
    } else if has_steering {
        assert!(
            retained
                .iter()
                .all(|receipt| receipt.status == SteeringRecoveryStatus::NotSent)
        );
        assert!(
            matching.is_empty(),
            "unadmitted steering became a durable user event"
        );
    }
    let usage = exit
        .service
        .agent_token_usage_for_conversation(&conversation)[&usage_key];
    assert_eq!(
        (usage.input_tokens, usage.output_tokens),
        (
            before.input_tokens + 17 + 11 * u64::from(admits_original),
            before.output_tokens + 3 + 3 * u64::from(admits_original)
        )
    );
}

fn fixture_result(retained: bool) -> &'static str {
    if retained {
        "original retained prompt completed"
    } else {
        "healthy sibling completed"
    }
}

/// Check disk, not just the actor's in-memory execution ledger.
fn assert_one_fixture_result(
    rows: &[mez_agent::transcript::TranscriptEntry],
    turn_id: &str,
    retained: bool,
) {
    use mez_agent::transcript::TranscriptRole;
    let assistant: Vec<_> = rows
        .iter()
        .filter(|row| row.turn_id == turn_id && row.role == TranscriptRole::Assistant)
        .collect();
    assert_eq!(
        assistant.len(),
        1,
        "missing or duplicated durable fixture result for {turn_id}"
    );
    assert_eq!(
        assistant[0].content.lines().last(),
        Some(fixture_result(retained)),
        "wrong durable fixture result for {turn_id}"
    );
}

/// Require the exact expected prompt on each ordinary request.
pub(super) async fn respond_to_compaction_fixture(
    listener: &tokio::net::TcpListener,
    retained: bool,
) {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    let header_end = loop {
        if let Some(index) = bytes.windows(4).position(|s| s == b"\r\n\r\n") {
            break index + 4;
        }
        let n = socket.read(&mut chunk).await.unwrap();
        assert!(n > 0 && bytes.len() + n <= 1024 * 1024);
        bytes.extend_from_slice(&chunk[..n]);
    };
    let headers = std::str::from_utf8(&bytes[..header_end]).unwrap();
    assert!(
        headers.starts_with("POST /v1/chat/completions "),
        "{headers}"
    );
    let length: usize = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .unwrap()
        .1
        .trim()
        .parse()
        .unwrap();
    assert!(length <= 1024 * 1024 - header_end);
    while bytes.len() < header_end + length {
        let n = socket.read(&mut chunk).await.unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&chunk[..n]);
    }
    let request = std::str::from_utf8(&bytes[header_end..header_end + length]).unwrap();
    assert_eq!(
        request.contains("complete unaffected sibling"),
        !retained,
        "loopback request: original patch prompt={}, seeded history={}, roles={:?}",
        request.contains("qualify filesystem root ownership"),
        request.contains("earlier saved history"),
        serde_json::from_str::<serde_json::Value>(request).unwrap()["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|message| message["role"].as_str())
            .collect::<Vec<_>>(),
    );
    assert_eq!(request.contains("retain original steering"), retained);
    let text = serde_json::json!({"rationale":"compaction regression fixture","actions":[{"type":"say","status":"final","content_type":"text/plain; charset=utf-8","text":fixture_result(retained)}]}).to_string();
    let body = serde_json::json!({"model":"test","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":text}}],"usage":{"prompt_tokens":11,"completion_tokens":3}}).to_string();
    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
}
