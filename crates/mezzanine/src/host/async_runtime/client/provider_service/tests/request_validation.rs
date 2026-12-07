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

struct RefusingCompactor;

impl AsyncModelProvider for RefusingCompactor {
    fn provider_id(&self) -> &str {
        "local-chat"
    }

    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
        mez_agent::ProviderApiCompatibility::OpenAiChatCompletions
    }

    fn send_request_async<'a>(
        &'a self,
        _request: &'a ModelRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        Box::pin(async {
            Err(
                MezError::new(crate::MezErrorKind::Forbidden, "offline compactor refused")
                    .with_provider_incurred_usage(mez_agent::ModelTokenUsage {
                        input_tokens: 17,
                        output_tokens: 3,
                        ..Default::default()
                    }),
            )
        })
    }
}

/// A retained prompt's refusal is not failure of the supervised provider lane.
#[tokio::test]
async fn failed_manual_compaction_keeps_control_and_sibling_alive() {
    use super::auxiliary_actor_faults::{Family, queued_fixture};
    use crate::host::async_runtime::{
        AsyncRuntimeService, AsyncRuntimeServiceExit, supervise_async_runtime_services,
    };

    let (root, mut service, primary, conversation) = queued_fixture(Family::Compaction);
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
    let mut layers = service.config_layers().to_vec();
    layers[0].text.push_str("\n[hooks.steering_guard]\nevent = 'user_prompt_submit'\nprogram = '/bin/false'\non_failure = 'block'\n[hooks.steering_guard.match]\npath = 'pane_id'\nequals = '%1'\n");
    service.replace_config_layers(layers).unwrap();
    service.use_hook_effect_adapter();
    let command = service
        .execute_agent_shell_command(&primary, "/compact")
        .unwrap();
    assert!(command.contains("state=queued"), "{command}");
    let command = service
        .execute_agent_shell_command(&primary, "retain original steering")
        .unwrap();
    assert!(command.contains("\"command\":\"compacting\""), "{command}");
    let original = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(original.len(), 1);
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
    service
        .execute_agent_shell_command(&primary, "complete unaffected sibling")
        .unwrap();
    let sibling = service
        .pending_agent_provider_tasks()
        .into_iter()
        .find(|task| task.pane_id == other)
        .unwrap();

    for work in service.claim_bookkeeping_candidates() {
        let history = work.execute();
        assert!(
            service
                .complete_bookkeeping_candidate(work, history)
                .unwrap()
        );
    }
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let actor = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_agent_compaction_task("%1".into(), generation)
        .await
        .unwrap()
        .unwrap();
    let sibling_dispatch = handle
        .claim_configured_agent_provider_task(
            AgentId::opaque(sibling.agent_id).unwrap(),
            sibling.turn_id.clone(),
        )
        .await;
    let sibling_dispatch = match sibling_dispatch {
        Ok(Some(dispatch)) => dispatch,
        other_result => {
            handle.shutdown().await.unwrap();
            let mut exit = actor.await.unwrap();
            exit.service.terminate_all_pane_processes().unwrap();
            let turn = exit.service.agent_turn_ledger().turn(&sibling.turn_id);
            let lines = exit
                .service
                .pane_screen(&other)
                .unwrap()
                .normal_content_lines();
            panic!(
                "sibling claim unavailable: {:?}; turn={turn:?}; screen={lines:?}",
                other_result.err()
            );
        }
    };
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
                    let observed = ObservedAsyncModelProvider::new(
                        &RefusingCompactor,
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
    let supervision = tokio::spawn(supervise_async_runtime_services(
        vec![provider, control],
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
    let ended_early = supervision.is_finished();
    let _ = cancel.send(());
    let report = supervision.await.unwrap();
    handle.shutdown().await.unwrap();
    let mut exit = actor.await.unwrap();
    exit.service.terminate_all_pane_processes().unwrap();
    assert!(report.unwrap().shutdown_requested);
    assert!(!ended_early, "provider supervision ended on local refusal");
    assert_eq!(
        exit.service
            .agent_turn_ledger()
            .turn(&sibling.turn_id)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Completed
    );
    let retained = exit.service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].id, original[0].id);
    assert_eq!(
        retained[0].status,
        mez_agent::transcript::SteeringRecoveryStatus::NotSent
    );
    let usage = exit
        .service
        .agent_token_usage_for_conversation(&conversation)[&usage_key];
    assert_eq!(
        (usage.input_tokens, usage.output_tokens),
        (before.input_tokens + 17, before.output_tokens + 3)
    );
}
