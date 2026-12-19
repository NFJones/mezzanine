//! Normal provider-produced native actions on an internally registered disk root.
//!
//! Actual actor claim/preparation and lower policy planning precede completion
//! ingress. A real SQLite gate separates pending permission/source ownership from
//! accepted action results; no provider network, fake success or claim setter is
//! used. Full product root activation and restart folding remain separate work.

use super::*;
use crate::host::async_runtime::{AsyncRuntimeActorExit, AsyncRuntimeSessionHandle};
use crate::integrations::agent::{actions::AgentTurnRunner, provider::AsyncModelProvider};
use crate::runtime::{AgentProviderEvent, RuntimeEvent, RuntimeEventBatch};
use mez_agent::{
    ActionStatus, AgentAction, AgentActionPayload, AgentTurnExecution, AgentTurnRecord,
    ModelResponse,
};

/// One offline response through the actual provider runner and captured policy.
pub(super) struct OfflineMessage {
    response: ModelResponse,
    calls: AtomicUsize,
}
impl AsyncModelProvider for OfflineMessage {
    /// Matches the genuinely configured fixture provider.
    fn provider_id(&self) -> &str {
        "runtime-batch"
    }
    /// Uses the configured request grammar without contacting a provider.
    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
        mez_agent::ProviderApiCompatibility::OpenAiChatCompletions
    }
    /// Returns one authored response and counts every actual inference attempt.
    fn send_request_async<'a>(
        &'a self,
        _: &'a mez_agent::ModelRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = crate::Result<ModelResponse>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.response.clone())
        })
    }
}

/// Creates the actual live native pane before prompt/claim ownership is captured.
/// The task is selected from real pending-provider work, never a synthetic ledger
/// status. Normal teardown explicitly retires this fixture's actual process.
async fn actor_fixture(
    fixture: &Fixture,
    policy: mez_agent::ApprovalPolicy,
) -> (
    AsyncRuntimeSessionHandle,
    crate::host::async_runtime::AsyncRuntimeSessionActor,
    MmpCustodyRoot,
    AgentTurnRecord,
    SenderIdentity,
    mez_core::ids::ClientId,
) {
    actor_fixture_with_transcript(fixture, policy, false).await
}

/// Installs optional transcript ownership before creating the actual turn, as
/// the product does, so provider completion sees the original archive binding.
pub(super) async fn actor_fixture_with_transcript(
    fixture: &Fixture,
    policy: mez_agent::ApprovalPolicy,
    transcript: bool,
) -> (
    AsyncRuntimeSessionHandle,
    crate::host::async_runtime::AsyncRuntimeSessionActor,
    MmpCustodyRoot,
    AgentTurnRecord,
    SenderIdentity,
    mez_core::ids::ClientId,
) {
    actor_fixture_mode(fixture, policy, transcript, true).await
}

pub(super) async fn actor_fixture_mode(
    fixture: &Fixture,
    policy: mez_agent::ApprovalPolicy,
    transcript: bool,
    stored: bool,
) -> (
    AsyncRuntimeSessionHandle,
    crate::host::async_runtime::AsyncRuntimeSessionActor,
    MmpCustodyRoot,
    AgentTurnRecord,
    SenderIdentity,
    mez_core::ids::ClientId,
) {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};
    let root = fixture.root();
    assert_eq!(root.observe().await.unwrap(), CustodyWorkerStatus::Idle);
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    if !stored {
        *service.message_service_mut() = MessageService::with_pending_limits(
            128,
            65536,
            mez_agent::messaging::PendingDeliveryLimits {
                per_recipient: 1,
                ..Default::default()
            },
        )
        .unwrap();
    }
    if transcript {
        service.set_agent_transcript_store(crate::storage::transcript::AgentTranscriptStore::new(
            fixture.path.join("transcripts"),
        ));
    }
    let config_root = fixture.path.join("config");
    service.set_config_root(config_root.clone());
    service.set_auth_store(crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&config_root),
    ));
    service.replace_config_layers(vec![ConfigLayer{name:"native-action-storage".into(),path:None,format:ConfigFormat::Toml,scope:ConfigScope::Primary,trusted:true,
        text:"[agents]\ndefault_provider=\"runtime-batch\"\ndefault_model_profile=\"default\"\nshell_mode=\"native\"\n[providers.runtime-batch]\nkind=\"openai-compatible\"\nbase_url=\"http://127.0.0.1:9/v1\"\nmodels=[\"test\"]\ndefault_model=\"test\"\n[model_profiles.default]\nprovider=\"runtime-batch\"\nmodel=\"test\"\ncontext_window_tokens=128000\n[permissions]\napproval_policy=\"ask\"\nsandbox=\"policy-only\"\n".into()}]).unwrap();
    let primary = service
        .attach_primary(
            "native-action",
            true,
            mez_mux::layout::Size::new(80, 24).unwrap(),
            120,
        )
        .unwrap();
    service.start_initial_pane_process(Some("cat")).unwrap();
    service.set_pane_readiness("%1", mez_agent::PaneReadinessState::Ready);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "/shell-mode native --global")
        .unwrap();
    service.set_pane_approval_policy_override("%1", Some(policy));
    service
        .execute_agent_shell_command(&primary, "send one original stored message")
        .unwrap();
    let task = service
        .pending_agent_provider_tasks()
        .into_iter()
        .next()
        .expect("actual pending provider task");
    let turn = service
        .agent_turn_ledger()
        .turn(&task.turn_id)
        .unwrap()
        .clone();
    let target = service
        .message_service_mut()
        .register_agent(None, None, "target", vec![]);
    service
        .message_service_mut()
        .subscribe(&target.agent_id)
        .unwrap();
    let (handle, mut actor) = crate::host::async_runtime::AsyncRuntimeSessionActor::new(
        service,
        crate::host::async_runtime::AsyncRuntimeActorConfig::default(),
    )
    .unwrap();
    if stored {
        actor.register_message_custody(root.clone()).unwrap();
    }
    (handle, actor, root, turn, target, primary)
}

/// Plans the original send using an actual actor-issued dispatch and policy.
pub(super) async fn plan(
    dispatch: crate::runtime::RuntimeAgentProviderDispatch,
    target: &SenderIdentity,
    tracked: bool,
) -> (
    OfflineMessage,
    crate::runtime::RuntimeAgentProviderDispatch,
    AgentTurnExecution,
) {
    plan_with_discovery(dispatch, target, tracked, false).await
}

async fn plan_with_discovery(
    dispatch: crate::runtime::RuntimeAgentProviderDispatch,
    target: &SenderIdentity,
    tracked: bool,
    discovery: bool,
) -> (
    OfflineMessage,
    crate::runtime::RuntimeAgentProviderDispatch,
    AgentTurnExecution,
) {
    let mut provider = OfflineMessage {
        response: ModelResponse {
            provider: "runtime-batch".into(),
            model: "test".into(),
            raw_text: "one original stored send".into(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "one stored native action".into(),
                actions: vec![AgentAction {
                    id: "stored-action".into(),
                    payload: AgentActionPayload::SendMessage {
                        recipient: format!("agent:{}", target.agent_id),
                        scope: Some("session".into()),
                        content_type: "text/plain; charset=utf-8".into(),
                        payload: "original authorized action body".into(),
                        correlation_id: None,
                        expect_reply: tracked,
                    },
                }],
            }),
            provider_transcript_events: vec![],
        },
        calls: AtomicUsize::new(0),
    };
    if discovery {
        provider
            .response
            .action_batch
            .as_mut()
            .unwrap()
            .actions
            .push(AgentAction {
                id: "inline-discovery".into(),
                payload: AgentActionPayload::ListAgents {
                    agent_type: None,
                    scope: None,
                },
            });
    }
    run_offline(dispatch, provider).await
}

async fn run_offline(
    dispatch: crate::runtime::RuntimeAgentProviderDispatch,
    provider: OfflineMessage,
) -> (
    OfflineMessage,
    crate::runtime::RuntimeAgentProviderDispatch,
    AgentTurnExecution,
) {
    let permissions = crate::security::permissions::ProductPermissionPlanning::new(
        &dispatch.permission_policy,
        &dispatch.session_approvals,
        dispatch.path_scopes.as_ref(),
    )
    .with_shell_classification(&dispatch.shell_classification)
    .with_sandbox_first_local_prompts(dispatch.sandbox_first_local_prompts)
    .with_macro_bridge_recipients(dispatch.macro_bridge_recipients.clone());
    let runner = AgentTurnRunner {
        provider: &provider,
        model_profile: dispatch.model_profile.clone(),
        permissions: &permissions,
        subagent_scope: dispatch.subagent_scope.as_ref(),
        subagent_scope_enforcement: &mez_agent::DEFAULT_SUBAGENT_SCOPE_ENFORCEMENT,
        available_mcp_servers: dispatch.available_mcp_servers.clone(),
        available_mcp_tools: &dispatch.available_mcp_tools,
        memory_actions_enabled: dispatch.memory_actions_enabled,
        issue_actions_enabled: dispatch.issue_actions_enabled,
    };
    let execution = runner
        .run_turn_async_ref_with_previous_request_and_progress(
            &mut mez_agent::AgentTurnLedger::new(false),
            dispatch.turn.clone(),
            dispatch.context.durable(),
            dispatch.allowed_actions.clone(),
            dispatch.interaction_kind,
            dispatch.context.previous_request(),
            None,
            dispatch.turn_limits,
        )
        .await
        .unwrap();
    (provider, dispatch, execution)
}

/// Delivers the exact admitted provider generation through normal event ingress.
async fn complete(
    handle: &AsyncRuntimeSessionHandle,
    dispatch: &crate::runtime::RuntimeAgentProviderDispatch,
    execution: AgentTurnExecution,
) {
    let mut events = RuntimeEventBatch::new();
    events.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
        agent_id: mez_core::ids::AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap(),
        turn_id: dispatch.turn.turn_id.clone(),
        claim_generation: dispatch.claim_generation,
        execution: Box::new(execution),
    }));
    assert_eq!(
        handle.submit_runtime_events(events).await.unwrap().applied,
        1
    );
}

/// Waits for actual lower publication through actor requests; no synthetic label
/// or status setter qualifies the action's accepted result.
async fn await_delivery(handle: &AsyncRuntimeSessionHandle, target: &SenderIdentity) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if handle
                .message_fanout_ready_for(target.agent_id.clone(), u64::MAX, 10)
                .await
                .unwrap()
                .is_some()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

/// Checks actual original result/context after normal completion and shutdown.
fn accepted(exited: &AsyncRuntimeActorExit, turn: &AgentTurnRecord, tracked: bool) {
    let execution = exited
        .service
        .agent_turn_executions()
        .get(&turn.turn_id)
        .expect("original execution retained until next claim");
    let result = execution
        .action_results
        .iter()
        .find(|r| r.action_type == "send_message")
        .unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    let value: serde_json::Value =
        serde_json::from_str(result.structured_content_json.as_deref().unwrap()).unwrap();
    assert_eq!(value["delivery_status"], "accepted");
    assert_eq!(value["expect_reply"], tracked);
    assert_eq!(
        exited.service.tracked_message_request_usage().0.0,
        usize::from(tracked)
    );
    assert!(
        exited
            .service
            .agent_turn_contexts()
            .get(&turn.turn_id)
            .unwrap()
            .blocks()
            .iter()
            .any(|block| block.content.contains("delivery_status"))
    );
}

/// Actual tracked and untracked native actions must park their provider capacity
/// while disk is gated and retain their original result as pending. After real
/// commit, the same source publishes success exactly once with no extra inference.
async fn action_control(tracked: bool) {
    action_control_with_barrier(tracked, false).await;
}

/// The same real provider-produced source also waits behind registration
/// journaling when product spill/barrier policy is enabled.
async fn action_control_with_barrier(tracked: bool, barrier: bool) {
    action_control_with_discovery(tracked, barrier, false).await;
}

async fn action_control_with_discovery(tracked: bool, barrier: bool, discovery: bool) {
    let fixture = Fixture::new(false);
    let (handle, mut actor, _, turn, target, _) =
        actor_fixture(&fixture, mez_agent::ApprovalPolicy::AutoAllow).await;
    if barrier {
        actor
            .enable_message_payload_spill(Default::default())
            .unwrap();
        let sql = rusqlite::Connection::open(fixture.path.join("custody.sqlite")).unwrap();
        sql.execute_batch("CREATE TRIGGER require_native_before_source BEFORE INSERT ON records WHEN NEW.key LIKE 'a1:%:stage' AND NOT EXISTS(SELECT 1 FROM records WHERE key LIKE 'n1:%') BEGIN SELECT RAISE(ABORT,'native observation must precede source'); END;").unwrap();
    }
    let runner = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_configured_agent_provider_task(
            mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn.turn_id.clone(),
        )
        .await
        .unwrap();
    let dispatch = match dispatch {
        Some(dispatch) => dispatch,
        None => {
            let shutdown = handle.shutdown().await;
            let mut exited = runner.await.unwrap();
            let state = exited
                .service
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .cloned();
            let screen = exited
                .service
                .agent_pane_screen(&turn.pane_id)
                .map(|screen| screen.normal_content_lines());
            exited.service.terminate_all_pane_processes().unwrap();
            panic!(
                "actual provider claim refused: state={state:?}, shutdown={shutdown:?}, screen={screen:?}"
            );
        }
    };
    let (provider, dispatch, execution) =
        plan_with_discovery(dispatch, &target, tracked, discovery).await;
    assert_eq!(execution.action_results[0].status, ActionStatus::Running);
    complete(&handle, &dispatch, execution).await;
    if handle
        .message_fanout_ready_for(target.agent_id.clone(), u64::MAX, 10)
        .await
        .unwrap()
        .is_some()
    {
        let shutdown = handle.shutdown().await;
        let mut exited = runner.await.unwrap();
        exited.service.terminate_all_pane_processes().unwrap();
        panic!("native action published before its actual storage write: {shutdown:?}");
    }
    if tokio::time::timeout(Duration::from_secs(10), fixture.probe.started.notified())
        .await
        .is_err()
    {
        let shutdown = handle.shutdown().await;
        let mut exited = runner.await.unwrap();
        let results = exited
            .service
            .retained_completion_execution_for_tests(&turn.turn_id)
            .map(|execution| {
                execution
                    .action_results
                    .iter()
                    .map(|result| (result.action_type, result.status))
                    .collect::<Vec<_>>()
            });
        let screen = exited
            .service
            .agent_pane_screen(&turn.pane_id)
            .map(|screen| screen.normal_content_lines());
        exited.service.terminate_all_pane_processes().unwrap();
        panic!(
            "native storage did not issue: results={results:?} shutdown={shutdown:?} screen={screen:?}"
        );
    }
    assert_eq!(fixture.disk(), (0, 0));
    assert!(
        handle
            .pending_agent_provider_tasks()
            .await
            .unwrap()
            .iter()
            .all(|task| task.turn_id != turn.turn_id)
    );
    assert!(
        handle
            .message_fanout_ready_for(target.agent_id.clone(), u64::MAX, 10)
            .await
            .unwrap()
            .is_none()
    );
    assert!(handle.lifecycle_state().await.is_ok());
    fixture.probe.release();
    await_delivery(&handle, &target).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !handle
            .pending_agent_provider_tasks()
            .await
            .unwrap()
            .iter()
            .any(|task| task.turn_id == turn.turn_id)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("original parked source must fairly reacquire provider capacity after acceptance");
    handle.shutdown().await.unwrap();
    let mut exited = runner.await.unwrap();
    exited.service.terminate_all_pane_processes().unwrap();
    accepted(&exited, &turn, tracked);
    if discovery {
        let results = &exited.service.agent_turn_executions()[&turn.turn_id].action_results;
        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|result| {
            result.action_type == "list_agents" && result.status == ActionStatus::Succeeded
        }));
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    if barrier {
        // Spill can add genuine payload reads or record a newly reconciled
        // namespace. Count canonical occurrences, not unrelated physical jobs.
        let store =
            MmpCustodyStore::open_existing(&fixture.path, "original-session", Default::default())
                .unwrap();
        let limits = mez_agent::messaging::MessageAcceptanceDecodeLimits {
            payload_bytes: 1024 * 1024,
            auxiliary_bytes: 1024 * 1024,
            recipient_count: 4096,
            recipient_bytes: 1024 * 1024,
        };
        let inventory = store.inventory_custody(limits).unwrap();
        assert_eq!(inventory.occurrences.len(), 1);
        assert_eq!(inventory.native_continuity_keys.len(), 1);
        assert_eq!(exited.service.message_service().next_message_sequence(), 2);
        let fact = store
            .read_native_continuity(&turn.agent_id)
            .unwrap()
            .unwrap();
        let (source, _, _) = store.read_accepted_source(1, limits).unwrap();
        assert_eq!(source.native_sender(), Some(&fact.snapshot.native.owner));
        assert!(
            exited
                .service
                .message_service()
                .pending_native_continuity()
                .is_none()
        );
    } else {
        assert_eq!(fixture.probe.attempts.load(Ordering::SeqCst), 1);
    }
}

/// An already-authorized model action stays in its original semantic queue while
/// native registration metadata commits first. Both tracked and untracked sends
/// then publish exactly once without another provider call or user resend.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authorized_native_actions_wait_for_registration_before_source_reservation() {
    action_control_with_barrier(true, true).await;
    action_control_with_barrier(false, true).await;
}

/// A new native window can be registered between scheduled host captures.
/// Its first usable registration must already have a recoverable layout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_local_native_registration_requires_assigned_window() {
    hosted_window_registration(false, false).await;
}

/// Publication refusal is not registration. After recovery the actual journal
/// reply can still be lost; that retry must not publish another checkpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_local_native_window_survives_refusal_and_lost_journal_reply() {
    hosted_window_registration(true, false).await;
}

/// No unread obligations remain to drain when settled replay fills the full
/// checkpoint budget. A new window must not permanently block other channels.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_local_registration_progresses_past_settled_replay() {
    hosted_window_registration(false, true).await;
}

/// A new shell whose private checkpoint cannot fit must not install an
/// unpublishable interval and fence the already registered sender forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_local_oversized_new_binding_preserves_existing_channel() {
    let fixture = Fixture::new(true);
    let (_handle, mut actor, root, turn, target, primary) =
        actor_fixture_with_transcript(&fixture, mez_agent::ApprovalPolicy::AutoAllow, true).await;
    actor
        .enable_message_payload_spill(Default::default())
        .unwrap();
    let id = actor.service.session().id.to_string();
    actor.service.checkpoint_agent_session_metadata().unwrap();
    let store = actor.service.agent_transcript_store().unwrap().clone();
    let (origin, initial) = store.capture_native_session_metadata(&id).unwrap();
    store
        .save_agent_session_metadata_checkpoint_checked(&id, &initial, Some(&origin))
        .unwrap();
    let (prior, _) = store.capture_native_session_metadata(&id).unwrap();
    actor.poll_message_custody_for_tests();
    actor.observe_message_custody_for_tests().await.unwrap();
    let sender = actor
        .service
        .message_service()
        .registered_identity(&mez_core::ids::AgentId::opaque(turn.agent_id).unwrap())
        .unwrap()
        .clone();
    assert!(
        actor
            .service
            .message_service()
            .native_continuity_is_recorded(&sender.agent_id)
    );
    actor
        .service
        .session_mut_for_tests()
        .new_window(&primary, "oversized", true)
        .unwrap();
    let pane = actor.service.session().active_window().unwrap().panes()[0]
        .id
        .clone();
    actor
        .service
        .agent_shell_store_mut()
        .enter_or_resume(pane.as_str())
        .unwrap();
    let original = actor
        .service
        .agent_shell_store()
        .get(pane.as_str())
        .unwrap()
        .clone();
    let mut oversized = original.clone();
    oversized
        .prompt_cache_lineage_id
        .push_str(&"x".repeat(256 * 1024));
    actor
        .service
        .agent_shell_store_mut()
        .restore_session(pane.as_str(), oversized)
        .unwrap();
    let register = |service: &mut crate::runtime::RuntimeSessionService| {
        service.ensure_runtime_message_identity(
            &format!("agent-{pane}"),
            Some(pane.clone()),
            "agent",
            &["agent-harness"],
            101,
        )
    };
    let before = fixture.disk();
    let refused = register(&mut actor.service);
    assert!(
        refused.is_err(),
        "unpublishable native identity became current"
    );
    prior.revalidate().unwrap();
    let service = actor.service.message_service_mut();
    assert!(service.pending_native_continuity().is_none());
    assert!(
        service
            .registered_identity(&mez_core::ids::AgentId::opaque(format!("agent-{pane}")).unwrap())
            .is_none()
    );
    assert_eq!(fixture.disk(), before);
    let mut mail = envelope(&sender, &target, "existing-channel");
    mail.ttl_ms = None;
    mail.payload = "still available".into();
    let ticket = service
        .prepare_acceptance(
            &sender.agent_id,
            mail,
            MessageScope::Session,
            102,
            4096,
            None,
        )
        .unwrap();
    assert_eq!(ticket.sequence(), 1);
    root.start(service, &ticket, None).unwrap();
    root.observe().await.unwrap();
    root.adopt(service, None).unwrap();
    assert_eq!(
        service
            .receive_subscribed(&target.agent_id, 103, 1)
            .unwrap()
            .messages
            .len(),
        1
    );
    actor
        .service
        .agent_shell_store_mut()
        .restore_session(pane.as_str(), original)
        .unwrap();
    let peer = register(&mut actor.service).unwrap();
    assert_eq!(
        actor.service.message_service().pending_native_continuity(),
        Some(&peer.agent_id)
    );
    actor.service.terminate_all_pane_processes().unwrap();
}

async fn fill_settled_replay(
    root: &MmpCustodyRoot,
    service: &mut MessageService,
    sender: &SenderIdentity,
) -> SenderIdentity {
    let target = service.register_agent(None, None, "replay", vec![]);
    service.subscribe(&target.agent_id).unwrap();
    // Admission discards previously settled replay. Keep the burst pending
    // until the full capture refuses, then settle it without another send.
    let mut last = 0;
    for n in 1..=1000 {
        let mut mail = envelope(sender, &target, &format!("settled-{n}"));
        mail.ttl_ms = None;
        mail.payload = "x".into();
        let ticket = service
            .prepare_acceptance(
                &sender.agent_id,
                mail,
                MessageScope::Session,
                100,
                4096,
                None,
            )
            .unwrap();
        root.start(service, &ticket, None).unwrap();
        root.observe().await.unwrap();
        root.adopt(service, None).unwrap();
        if let Err(error) = service.prepare_storage_snapshot(root.storage_scope()) {
            assert_eq!(
                error.kind(),
                mez_agent::messaging::MessageErrorKind::Capacity
            );
            last = ticket.sequence();
            break;
        }
    }
    assert!(last > 1 && last < 1000);
    for first in (1..=last).step_by(16) {
        let endpoint = (first + 15).min(last);
        assert_eq!(
            service
                .receive_subscribed(&target.agent_id, 101, 16)
                .unwrap()
                .messages
                .len(),
            (endpoint - first + 1) as usize
        );
        let ack = service
            .prepare_acknowledgement(&target.agent_id, endpoint, 512 * 1024)
            .unwrap()
            .unwrap();
        root.start_acknowledgement(service, &ack).unwrap();
        root.observe().await.unwrap();
        root.adopt_acknowledgement(service).unwrap();
    }
    assert_eq!(
        service.storage_usage().unwrap().unwrap().pending_messages,
        0
    );
    assert!(
        service
            .prepare_storage_snapshot(root.storage_scope())
            .is_err_and(|e| e.kind() == mez_agent::messaging::MessageErrorKind::Capacity)
    );
    target
}

async fn hosted_window_registration(inject: bool, pressure: bool) {
    use crate::storage::local_assignment::{
        LocalAssignmentCheckpoint, LocalAssignmentReservationRequest,
        LocalSessionAssignmentRepository,
    };
    use crate::storage::snapshot::SnapshotRepository;
    let fixture = Fixture::new(true);
    let (_handle, mut actor, root, _, sender, primary) =
        actor_fixture_with_transcript(&fixture, mez_agent::ApprovalPolicy::AutoAllow, true).await;
    let mut limits = mez_agent::messaging::MessageStorageLimits::default();
    if pressure {
        limits.metadata_bytes = 5 * 1024 * 1024;
    }
    actor.enable_message_payload_spill(limits).unwrap();
    let sessions = LocalSessionAssignmentRepository::new(fixture.path.join("assignments"));
    let snapshots = SnapshotRepository::new(fixture.path.join("host-checkpoints"));
    let id = actor.service.session().id.to_string();
    // The fixture begins with a live turn. Establish the same writer policy
    // as checked restart without replacing the existing primary binding.
    actor.service.checkpoint_agent_session_metadata().unwrap();
    let store = actor.service.agent_transcript_store().unwrap();
    let (origin, initial) = store.capture_native_session_metadata(&id).unwrap();
    store
        .save_agent_session_metadata_checkpoint_checked(&id, &initial, Some(&origin))
        .unwrap();
    let pending = sessions
        .reserve_pending(LocalAssignmentReservationRequest {
            session_id: id.clone(),
            name: "fixture".into(),
            default_for_host: true,
            now_unix_seconds: 100,
        })
        .unwrap();
    let first = actor
        .initial_host_checkpoint(snapshots.clone(), "host-mmp-initial".into())
        .await
        .unwrap();
    let active = sessions
        .activate_with_checkpoint(
            &pending,
            LocalAssignmentCheckpoint {
                session_id: id.clone(),
                snapshot_id: first.id,
                snapshot_version: first.version,
                recorded_at_unix_seconds: 100,
            },
        )
        .unwrap();
    actor
        .bind_hosted_layout(sessions.clone(), snapshots.clone(), active.boot_generation)
        .unwrap();
    let unrelated = if pressure {
        for _ in 0..4 {
            actor.poll_message_custody_for_tests();
            actor.observe_message_custody_for_tests().await.unwrap();
        }
        Some(fill_settled_replay(&root, actor.service.message_service_mut(), &sender).await)
    } else {
        None
    };
    actor
        .service
        .session_mut_for_tests()
        .new_window(&primary, "new native", true)
        .unwrap();
    let pane = actor.service.session().active_window().unwrap().panes()[0]
        .id
        .clone();
    actor
        .service
        .agent_shell_store_mut()
        .enter_or_resume(pane.as_str())
        .unwrap();
    let peer = actor
        .service
        .ensure_runtime_message_identity(
            &format!("agent-{pane}"),
            Some(pane.clone()),
            "agent",
            &["agent-harness"],
            101,
        )
        .unwrap();
    // Hold the real metadata effect outside the actor, as a delayed writer
    // would. The layout alone must never open the new private interval.
    actor.service.use_transcript_effect_adapter();
    actor.service.checkpoint_agent_session_metadata().unwrap();
    let (store, records) = actor
        .service
        .drain_transcript_persistence_transition()
        .side_effects
        .into_iter()
        .find_map(|effect| match effect {
            crate::runtime::RuntimeSideEffect::PersistAgentSessionMetadata {
                store,
                mezzanine_session_id,
                records,
                ..
            } if mezzanine_session_id == id => Some((store, records)),
            _ => None,
        })
        .expect("queued private metadata");
    assert!(records.iter().any(|record| record.pane_id == pane.as_str()));
    let mut original = envelope(
        &sender,
        unrelated.as_ref().unwrap_or(&peer),
        "held-until-private-registration",
    );
    original.ttl_ms = None;
    original.payload = "first private message".into();
    let sequence = actor.service.message_service().next_message_sequence();
    if !inject && !pressure {
        // The initial pane may have an earlier durable record. Only withhold
        // the new pane, so the first registration can make real progress.
        let earlier = records
            .iter()
            .filter(|record| record.pane_id != pane.as_str())
            .cloned()
            .collect::<Vec<_>>();
        store
            .save_agent_session_metadata_checkpoint(&id, &earlier)
            .unwrap();
        for _ in 0..4 {
            actor.poll_message_custody_for_tests();
            actor.observe_message_custody_for_tests().await.unwrap();
        }
        assert!(
            !actor
                .service
                .message_service()
                .native_continuity_is_recorded(&peer.agent_id),
            "new interval admitted before private metadata publication"
        );
        assert!(
            actor
                .service
                .message_service()
                .pending_native_continuity()
                .is_some()
        );
        let before = fixture.disk();
        let assignment = sessions.get(&id).unwrap();
        let mut wrong = records.clone();
        let row = wrong
            .iter_mut()
            .find(|r| r.pane_id == pane.as_str())
            .unwrap();
        assert!(row.project_root.is_none());
        row.project_root = Some(fixture.path.to_string_lossy().into_owned());
        store
            .save_agent_session_metadata_checkpoint(&id, &wrong)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1050)).await;
        actor.poll_message_custody_for_tests();
        actor.observe_message_custody_for_tests().await.unwrap();
        assert!(
            actor
                .service
                .message_service_mut()
                .prepare_acceptance(
                    &sender.agent_id,
                    original.clone(),
                    MessageScope::Session,
                    101,
                    4096,
                    None,
                )
                .is_err()
        );
        assert_eq!(
            actor.service.message_service().next_message_sequence(),
            sequence
        );
        assert_eq!(fixture.disk(), before);
        assert_eq!(sessions.get(&id).unwrap(), assignment);
    }
    store
        .save_agent_session_metadata_checkpoint(&id, &records)
        .unwrap();
    if !inject && !pressure {
        tokio::time::sleep(Duration::from_millis(1050)).await;
    }
    if inject {
        let path = fixture.path.join("host-checkpoints");
        let retained = fixture.path.join("retained-layout");
        std::fs::rename(&path, &retained).unwrap();
        std::fs::File::create_new(&path).unwrap();
        let before = fixture.disk();
        actor.poll_message_custody_for_tests();
        assert_eq!(
            actor.observe_message_custody_for_tests().await.unwrap(),
            CustodyWorkerStatus::NativeContinuityAwaitingAdoption
        );
        assert_eq!(fixture.disk(), before);
        assert_eq!(sessions.get(&id).unwrap().unwrap(), active);
        assert!(
            actor
                .service
                .message_service()
                .pending_native_continuity()
                .is_some()
        );
        // The initial native and handoff scans can now run during backoff.
        // Neither may issue another registration or leave an immediate loop.
        for _ in 0..4 {
            if !actor.message_custody_wake_is_ready_for_tests() {
                break;
            }
            actor.poll_message_custody_for_tests();
        }
        assert!(!actor.message_custody_wake_is_ready_for_tests());
        assert_eq!(fixture.disk(), before);
        assert_eq!(sessions.get(&id).unwrap().unwrap(), active);
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&retained, &path).unwrap();
        assert!(snapshots.inspect_payload("host-mmp-initial").is_ok());
        fixture
            .probe
            .panic_after_commit
            .store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1050)).await;
        actor.poll_message_custody_for_tests();
        let CustodyWorkerStatus::NativeContinuityRetryAt(due) =
            actor.observe_message_custody_for_tests().await.unwrap()
        else {
            panic!("lost journal result must remain owned");
        };
        let published = sessions.get(&id).unwrap().unwrap();
        assert_eq!(
            published.assignment_generation,
            active.assignment_generation + 1
        );
        let committed = fixture.disk();
        assert!(committed.0 > before.0);
        tokio::time::sleep_until(due).await;
        actor.poll_message_custody_for_tests();
        assert_eq!(
            actor.observe_message_custody_for_tests().await.unwrap(),
            CustodyWorkerStatus::NativeContinuityAwaitingAdoption
        );
        assert_eq!(sessions.get(&id).unwrap().unwrap(), published);
        assert_eq!(fixture.disk(), committed);
    }
    for _ in 0..12 {
        actor.poll_message_custody_for_tests();
        actor.observe_message_custody_for_tests().await.unwrap();
        if actor
            .service
            .message_service()
            .native_continuity_is_recorded(&peer.agent_id)
        {
            break;
        }
    }
    let recorded = actor
        .service
        .message_service()
        .native_continuity_is_recorded(&peer.agent_id);
    let current = sessions.get(&id).unwrap().unwrap();
    let saved = snapshots
        .inspect_payload(&current.checkpoint.unwrap().snapshot_id)
        .unwrap();
    assert!(recorded, "registration stalled at sequence {sequence}");
    if !inject {
        let ticket = actor
            .service
            .message_service_mut()
            .prepare_acceptance(
                &sender.agent_id,
                original,
                MessageScope::Session,
                101,
                4096,
                None,
            )
            .unwrap();
        assert_eq!(ticket.sequence(), sequence);
        root.start(actor.service.message_service_mut(), &ticket, None)
            .unwrap();
        root.observe().await.unwrap();
        root.adopt(actor.service.message_service_mut(), None)
            .unwrap();
        assert_eq!(
            actor
                .service
                .message_service()
                .storage_usage()
                .unwrap()
                .unwrap()
                .pending_messages,
            1
        );
    }
    actor.service.terminate_all_pane_processes().unwrap();
    assert!(
        current.assignment_generation > active.assignment_generation,
        "registration published under the old layout"
    );
    assert!(
        saved
            .windows
            .iter()
            .flat_map(|window| &window.panes)
            .any(|p| p.pane_id == pane.as_str())
    );
    let checkpoint = saved.message_state.unwrap();
    let data = checkpoint.storage_snapshot.as_ref().unwrap();
    assert!(
        data.native
            .iter()
            .any(|n| n.agent_id == peer.agent_id.as_str())
    );
    if pressure {
        assert!(data.sources.is_empty());
        assert_eq!(checkpoint.next_sequence, sequence);
        assert_eq!(
            data.binding.as_ref().unwrap().sequence_watermark,
            sequence - 1
        );
        let before = fixture.disk();
        drop((actor, root, _handle));
        wait_until_unlocked(&fixture.path).await;
        let recovered = MmpCustodyRoot::recover(
            fixture.path.clone(),
            "original-session".into(),
            Default::default(),
            Handle::current(),
            CustodyRecoveryRequest {
                checkpoint: Some(checkpoint),
                limits,
                retention_messages: 1000,
                retention_bytes: 1024 * 1024,
            },
        );
        assert_eq!(
            recovered.observe().await.unwrap(),
            CustodyWorkerStatus::RecoveryAwaitingAdoption,
            "{:?}",
            recovered.failure()
        );
        let service = recovered.adopt_recovery().unwrap().into_service();
        assert_eq!(service.next_message_sequence(), sequence + 1);
        assert_eq!(
            service.storage_usage().unwrap().unwrap().pending_messages,
            1
        );
        assert_eq!(fixture.disk(), before);
    }
}

/// Tracked normal policy-planned sends install their exact request receipt before
/// the action's accepted result. No wait authority exists while storage is gated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tracked_native_action_waits_for_storage_then_publishes_original_result() {
    action_control(true).await;
}

/// Untracked normal policy-planned sends use the same actor-owned durable lane
/// without inventing a request receipt or replaying the original action batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untracked_native_action_waits_for_storage_then_publishes_original_result() {
    action_control(false).await;
}

/// Inline discovery must settle in the canonical response while the original
/// send waits for its actual storage acknowledgement, then continue once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_send_and_inline_discovery_reacquire_provider_capacity() {
    action_control_with_discovery(false, false, true).await;
}

/// Issues a genuine raw holder so a native source must wait before reservation.
/// Its watcher stays live independently of the spawned original reply observer.
async fn hold_root(
    handle: &AsyncRuntimeSessionHandle,
    target: &SenderIdentity,
) -> tokio::task::JoinHandle<crate::Result<crate::host::async_runtime::AsyncMessageInputResult>> {
    let (connection, owner, lease) = super::raw_actor::hello(handle).await;
    let input = crate::protocol::message::encode_mmp_body(
        &serde_json::json!({
        "protocol":"mmp/1","type":"send","id":"capacity-holder","time":"original-holder",
        "scope":"session","sender":{"agent_id":connection.agent_id.as_ref().unwrap().as_str()},
        "recipient":{"agent_id":target.agent_id.as_str()},"ttl_ms":null,"correlation_id":null,
        "content_type":"text/plain; charset=utf-8","payload":"capacity holder"})
        .to_string(),
    );
    let sender = handle.clone();
    tokio::spawn(async move {
        let _lease = lease;
        sender
            .handle_message_input_with_owner(input, 4096, connection, 1, Some(owner))
            .await
    })
}

/// Unlike the physical lane test, this fills the logical recipient quota before
/// any ticket can be issued. Only the original holder's ACK can free space.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_send_recovers_after_recipient_pressure_without_new_inference() {
    for (stored, tracked, approval) in [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (true, true, false),
        (false, true, true),
        (true, true, true),
    ] {
        let fixture = Fixture::new(true);
        let (handle, mut actor, _, turn, target, primary) = actor_fixture_mode(
            &fixture,
            if approval {
                mez_agent::ApprovalPolicy::Ask
            } else {
                mez_agent::ApprovalPolicy::AutoAllow
            },
            false,
            stored,
        )
        .await;
        actor.service.configure_agent_scheduler_limit(1).unwrap();
        if stored {
            actor
                .enable_message_payload_spill(mez_agent::messaging::MessageStorageLimits {
                    per_recipient: 1,
                    ..Default::default()
                })
                .unwrap();
            actor.poll_message_custody_for_tests();
            actor.observe_message_custody_for_tests().await.unwrap();
        }
        let runner = tokio::spawn(actor.run());
        let holder = hold_root(&handle, &target).await.await.unwrap().unwrap();
        let reply = super::raw_actor::body(&holder.output);
        assert_eq!(reply["type"], "ack", "{reply}");
        let batch = handle
            .message_fanout_ready_for(target.agent_id.clone(), 20, 10)
            .await
            .unwrap()
            .unwrap()
            .batch;
        let dispatch = handle
            .claim_configured_agent_provider_task(
                mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
                turn.turn_id.clone(),
            )
            .await
            .unwrap()
            .unwrap();
        let (provider, dispatch, execution) = plan(dispatch, &target, tracked).await;
        complete(&handle, &dispatch, execution).await;
        if approval {
            let list = control(
                &handle,
                &primary,
                "approval/list",
                serde_json::json!({"state":"pending"}),
            )
            .await;
            let approval = list["result"]["approvals"][0]["id"].as_str().unwrap();
            let decision = serde_json::json!({"approval_id":approval,"decision":"approve","idempotency_key":"pressure-approval"});
            control(&handle, &primary, "approval/decide", decision.clone()).await;
            control(&handle, &primary, "approval/decide", decision).await;
        }
        assert!(
            handle
                .pending_agent_provider_tasks()
                .await
                .unwrap()
                .is_empty()
        );
        assert!(handle.metrics().await.is_ok());
        let cursor = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                match handle.acknowledge_message_fanout(batch.clone()).await {
                    Ok(cursor) => break cursor,
                    Err(error) if error.message() == "MMP custody ACK lane busy or unavailable" => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => panic!("unexpected ACK failure: {error}"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(cursor.last_sequence, 1);
        let arrived = source_delivery_arrived(&handle, &target).await;
        handle.shutdown().await.unwrap();
        let mut exited = runner.await.unwrap();
        exited.service.terminate_all_pane_processes().unwrap();
        assert!(
            arrived,
            "original lost after ACK, tracked={tracked} stored={stored}"
        );
        accepted(&exited, &turn, tracked);
        assert_eq!(exited.service.message_service().next_message_sequence(), 3);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }
}

/// A registration capture can refuse before the send ever reaches recipient
/// quota checks. The original unissued action must still earn one decision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registration_pressure_offers_one_decision_then_resumes_new_choice() {
    let fixture = Fixture::new(true);
    let (handle, mut actor, root, turn, target, _) =
        actor_fixture(&fixture, mez_agent::ApprovalPolicy::AutoAllow).await;
    actor.service.shorten_pressure_deadline_for_tests();
    actor
        .enable_message_payload_spill(Default::default())
        .unwrap();
    let agent = mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap();
    let mut held = Vec::new();
    while let Ok(request) = actor
        .service
        .message_service()
        .prepare_native_continuity(root.storage_scope(), &agent)
    {
        held.push(request);
        assert!(held.len() < 1000);
    }
    assert!(!held.is_empty());
    let before = fixture.disk();
    let runner = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_configured_agent_provider_task(agent.clone(), turn.turn_id.clone())
        .await
        .unwrap()
        .unwrap();
    let (mut provider, dispatch, execution) = plan(dispatch, &target, true).await;
    complete(&handle, &dispatch, execution).await;
    let decision = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(dispatch) = handle
                .claim_configured_agent_provider_task(agent.clone(), turn.turn_id.clone())
                .await
                .unwrap()
            {
                break dispatch;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let blocked = fixture.disk();
    if let Ok(decision) = decision {
        assert!(
            decision
                .context
                .durable()
                .blocks()
                .iter()
                .any(|b| b.content.contains("capacity") && b.content.contains("accepted"))
        );
        provider.response.action_batch.as_mut().unwrap().actions[0].id = "new-choice".into();
        let (provider, dispatch, execution) = run_offline(decision, provider).await;
        complete(&handle, &dispatch, execution).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            handle
                .pending_agent_provider_tasks()
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
        assert_eq!(fixture.disk(), before);
    }
    drop(held);
    let arrived = source_delivery_arrived(&handle, &target).await;
    handle.shutdown().await.unwrap();
    let mut exited = runner.await.unwrap();
    exited.service.terminate_all_pane_processes().unwrap();
    assert_eq!(blocked, before);
    assert!(arrived);
    let mail = exited
        .service
        .message_service()
        .receive_subscribed(&target.agent_id, u64::MAX, 10)
        .unwrap();
    assert_eq!(mail.messages.len(), 1);
    assert_eq!(
        mail.messages[0].envelope.id,
        format!("{}:new-choice", turn.turn_id),
        "registration pressure skipped the same-turn decision"
    );
    assert_eq!(mail.messages[0].sequence, 1);
    assert_eq!(exited.service.tracked_message_request_usage().0.0, 1);
}

/// A second, independently chosen action is not a fresh recovery epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pressure_recovery_once_then_repark_until_actual_ack() {
    let fixture = Fixture::new(true);
    let (handle, mut actor, _, turn, target, _) =
        actor_fixture_mode(&fixture, mez_agent::ApprovalPolicy::AutoAllow, false, false).await;
    actor.service.configure_agent_scheduler_limit(1).unwrap();
    actor.service.shorten_pressure_deadline_for_tests();
    let runner = tokio::spawn(actor.run());
    let holder = hold_root(&handle, &target).await.await.unwrap().unwrap();
    assert_eq!(super::raw_actor::body(&holder.output)["type"], "ack");
    let batch = handle
        .message_fanout_ready_for(target.agent_id.clone(), 20, 10)
        .await
        .unwrap()
        .unwrap()
        .batch;
    let claim = || async {
        loop {
            if let Some(dispatch) = handle
                .claim_configured_agent_provider_task(
                    mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
                    turn.turn_id.clone(),
                )
                .await
                .unwrap()
            {
                break dispatch;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let (mut provider, dispatch, execution) = plan(claim().await, &target, false).await;
    complete(&handle, &dispatch, execution).await;
    let decision = tokio::time::timeout(Duration::from_secs(5), claim())
        .await
        .expect("same-turn pressure decision");
    let replacement = &mut provider.response.action_batch.as_mut().unwrap().actions[0];
    replacement.id = "new-choice".into();
    let AgentActionPayload::SendMessage { payload, .. } = &mut replacement.payload else {
        unreachable!()
    };
    *payload = "smaller".into();
    let (provider, dispatch, execution) = run_offline(decision, provider).await;
    complete(&handle, &dispatch, execution).await;
    tokio::time::sleep(Duration::from_millis(350)).await;
    let pending = handle.pending_agent_provider_tasks().await.unwrap();
    handle.acknowledge_message_fanout(batch).await.unwrap();
    let arrived = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(offer) = handle
                .message_fanout_ready_for(target.agent_id.clone(), u64::MAX, 10)
                .await
                .unwrap()
            {
                break offer.batch;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    handle.shutdown().await.unwrap();
    let mut exited = runner.await.unwrap();
    exited.service.terminate_all_pane_processes().unwrap();
    assert!(pending.is_empty(), "unchanged pressure renewed recovery");
    let arrived = arrived.unwrap();
    assert_eq!(arrived.batch.messages.len(), 1);
    assert_eq!(
        arrived.batch.messages[0].envelope.id,
        format!("{}:new-choice", turn.turn_id)
    );
    assert_eq!(arrived.batch.messages[0].envelope.payload, "smaller");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert_eq!(exited.service.message_service().next_message_sequence(), 3);
}

/// Three independently authorized sends share a saturated sink. With a single
/// provider slot, a sender retaining that slot prevents the next prompt running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_senders_resume_original_turns_after_recipient_pressure() {
    three_senders(false, false, false).await;
}

/// Each native sender owns an unread input and targets the next full peer.
/// Only the production receive sweep can break this cycle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_native_peers_drain_closed_pressure_cycle_with_one_slot() {
    three_senders(true, false, false).await;
}

/// Ordinary sessions use the transcript writer even without a custody root.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcript_native_peers_drain_closed_pressure_cycle_with_one_slot() {
    three_senders(true, true, false).await;
}

/// The same cycle must also drain when canonical commit and durable ACK
/// compete for the single writer with all three parked sends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_native_peers_drain_closed_pressure_cycle_with_one_slot() {
    three_senders(true, true, true).await;
}

async fn three_senders(ring: bool, transcript: bool, stored: bool) {
    let fixture = Fixture::new(true);
    let (handle, mut actor, root, _, target, primary) = actor_fixture_mode(
        &fixture,
        mez_agent::ApprovalPolicy::AutoAllow,
        transcript,
        stored,
    )
    .await;
    actor.service.configure_agent_scheduler_limit(1).unwrap();
    for pane in ["%2", "%3"] {
        let service = &mut actor.service;
        service
            .create_window_with_pane_process(&primary, pane, true, Some("cat"))
            .unwrap();
        service.set_pane_readiness(pane, mez_agent::PaneReadinessState::Ready);
        service
            .agent_shell_store_mut()
            .enter_or_resume(pane)
            .unwrap();
        service.set_pane_approval_policy_override(pane, Some(mez_agent::ApprovalPolicy::AutoAllow));
        service
            .execute_agent_shell_command(&primary, "send from another pane")
            .unwrap();
    }
    let mut peers = Vec::new();
    let barrier = if ring {
        for pane in ["%1", "%2", "%3"] {
            let peer = actor
                .service
                .ensure_runtime_message_identity(
                    &format!("agent-{pane}"),
                    None,
                    "agent",
                    &["agent-harness"],
                    crate::runtime::current_unix_millis(),
                )
                .unwrap();
            actor
                .service
                .message_service_mut()
                .subscribe(&peer.agent_id)
                .unwrap();
            peers.push(peer);
        }
        if stored {
            actor
                .enable_message_payload_spill(mez_agent::messaging::MessageStorageLimits {
                    per_recipient: 1,
                    ..Default::default()
                })
                .unwrap();
            for _ in &peers {
                actor.poll_message_custody_for_tests();
                assert_eq!(
                    actor.observe_message_custody_for_tests().await.unwrap(),
                    CustodyWorkerStatus::NativeContinuityAwaitingAdoption
                );
            }
        }
        for i in 0..3 {
            let mut mail = envelope(&peers[i], &peers[(i + 1) % 3], &format!("ring-holder-{i}"));
            mail.payload = format!("ring input {i}");
            mail.ttl_ms = None;
            mail.content_type = "text/plain; charset=utf-8".into();
            let service = actor.service.message_service_mut();
            let now = crate::runtime::current_unix_millis();
            if stored {
                let ticket = service
                    .prepare_acceptance(
                        &peers[i].agent_id,
                        mail,
                        MessageScope::Session,
                        now,
                        4096,
                        None,
                    )
                    .unwrap();
                root.start(service, &ticket, None).unwrap();
                assert_eq!(
                    root.observe().await.unwrap(),
                    CustodyWorkerStatus::AwaitingAdoption
                );
                root.adopt(service, None).unwrap();
            } else {
                service
                    .accept_at_with_scope(&peers[i].agent_id, mail, MessageScope::Session, now)
                    .unwrap();
            }
        }
        Some(actor.service.defer_receive_until_pressured_for_tests(3))
    } else {
        None
    };
    let runner = tokio::spawn(actor.run());
    let work = async {
        if !ring {
            let holder = hold_root(&handle, &target).await.await.unwrap().unwrap();
            assert_eq!(super::raw_actor::body(&holder.output)["type"], "ack");
        }
        let mut originals = std::collections::BTreeSet::new();
        let mut providers = std::collections::BTreeMap::new();
        let claim = || async {
            loop {
                if transcript {
                    super::native_bridge_continuation::writer(&handle).await;
                }
                let tasks = handle.pending_agent_provider_tasks().await.unwrap();
                assert!(tasks.len() <= 1);
                if let Some(task) = tasks.first()
                    && let Some(dispatch) = handle
                        .claim_configured_agent_provider_task(
                            mez_core::ids::AgentId::opaque(task.agent_id.clone()).unwrap(),
                            task.turn_id.clone(),
                        )
                        .await
                        .unwrap()
                {
                    break dispatch;
                }
                tokio::task::yield_now().await;
            }
        };
        for _ in 0..3 {
            let dispatch = claim().await;
            let destination = if ring {
                let index = peers
                    .iter()
                    .position(|p| p.agent_id.as_str() == dispatch.turn.agent_id)
                    .unwrap();
                &peers[(index + 1) % 3]
            } else {
                &target
            };
            let (provider, dispatch, execution) = plan(dispatch, destination, false).await;
            assert!(originals.insert(dispatch.turn.turn_id.clone()));
            providers.insert(dispatch.turn.turn_id.clone(), provider);
            complete(&handle, &dispatch, execution).await;
        }
        if !ring {
            assert!(
                handle
                    .pending_agent_provider_tasks()
                    .await
                    .unwrap()
                    .is_empty()
            );
            let mut sent = std::collections::BTreeSet::new();
            for sequence in 1..=4 {
                let batch = loop {
                    if let Some(offer) = handle
                        .message_fanout_ready_for(target.agent_id.clone(), u64::MAX, 10)
                        .await
                        .unwrap()
                    {
                        break offer.batch;
                    }
                    tokio::task::yield_now().await;
                };
                assert_eq!(batch.batch.messages.len(), 1);
                let message = &batch.batch.messages[0];
                assert_eq!(message.sequence, sequence);
                if sequence > 1 {
                    assert!(sent.insert(message.envelope.id.clone()));
                    assert_eq!(message.envelope.payload, "original authorized action body");
                }
                handle.acknowledge_message_fanout(batch).await.unwrap();
            }
            assert_eq!(
                sent,
                originals
                    .iter()
                    .map(|turn| format!("{turn}:stored-action"))
                    .collect()
            );
        }
        for _ in 0..3 {
            let dispatch = claim().await;
            let mut provider = providers.remove(&dispatch.turn.turn_id).unwrap();
            provider.response.action_batch.as_mut().unwrap().actions = vec![AgentAction {
                id: "finish".into(),
                payload: AgentActionPayload::Say {
                    status: mez_agent::SayStatus::Final,
                    text: "done".into(),
                    content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.into(),
                },
            }];
            let (provider, dispatch, execution) = run_offline(dispatch, provider).await;
            assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
            complete(&handle, &dispatch, execution).await;
        }
        if transcript {
            super::native_bridge_continuation::writer(&handle).await;
        }
        originals
    };
    let result = tokio::time::timeout(Duration::from_secs(15), Box::pin(work)).await;
    tokio::time::timeout(Duration::from_secs(5), handle.shutdown())
        .await
        .unwrap()
        .unwrap();
    let mut exited = runner.await.unwrap();
    exited.service.terminate_all_pane_processes().unwrap();
    exited.shutdown_result.unwrap().unwrap();
    if let Some(barrier) = barrier {
        assert!(
            barrier.load(Ordering::SeqCst),
            "never simultaneously pressured: staged={}, next sequence={}, result={result:?}",
            exited.service.staged_message_count_for_tests(),
            exited.service.message_service().next_message_sequence()
        );
        assert_eq!(exited.service.message_service().next_message_sequence(), 7);
        if stored {
            // Three initial holders and three provider sends must each have
            // canonical evidence and a durable recipient ACK, not just a
            // completed sender or an empty in-memory queue.
            let counts = fixture
                .connection()
                .query_row(
                    "SELECT sum(key LIKE 'c1:%'), sum(key LIKE 'k1:%') FROM records",
                    [],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )
                .unwrap();
            assert_eq!(counts, (6, 6));
            assert_eq!(
                exited
                    .service
                    .message_service()
                    .storage_usage()
                    .unwrap()
                    .unwrap()
                    .pending_messages,
                0
            );
        }
        for peer in &peers {
            assert!(
                exited
                    .service
                    .message_service()
                    .receive_subscribed(&peer.agent_id, crate::runtime::current_unix_millis(), 10)
                    .unwrap()
                    .messages
                    .is_empty()
            );
        }
    }
    for id in result.unwrap() {
        assert_eq!(
            exited.service.agent_turn_ledger().turn(&id).unwrap().state,
            mez_agent::AgentTurnState::Completed
        );
    }
}

/// A full disk lane must not prevent an earlier ACK while an authorized native
/// action retains its original lower reservation and provider result. Once a
/// test-only capacity increase is observed, the same original succeeds once.
async fn native_capacity_ack_control(tracked: bool) {
    let fixture = Fixture::new(true);
    let (handle, actor, root, turn, target, _) =
        actor_fixture(&fixture, mez_agent::ApprovalPolicy::AutoAllow).await;
    {
        let mut state = root.0.state.lock().unwrap();
        let State::Idle(opened) = &mut *state else {
            panic!("root not idle")
        };
        opened.store.set_test_record_limit(4);
    }
    let runner = tokio::spawn(actor.run());
    let holder = hold_root(&handle, &target).await.await.unwrap().unwrap();
    assert_eq!(super::raw_actor::body(&holder.output)["type"], "ack");
    let batch = handle
        .message_fanout_ready_for(target.agent_id.clone(), 20, 10)
        .await
        .unwrap()
        .unwrap()
        .batch;
    let dispatch = handle
        .claim_configured_agent_provider_task(
            mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn.turn_id.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let (provider, dispatch, execution) = plan(dispatch, &target, tracked).await;
    complete(&handle, &dispatch, execution).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if matches!(
                root.observe().await.unwrap(),
                CustodyWorkerStatus::RetryAt(_)
            ) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    {
        let mut state = root.0.state.lock().unwrap();
        let State::Joined { retry_at, .. } = &mut *state else {
            panic!("native original not retained")
        };
        *retry_at = Instant::now() + Duration::from_secs(2);
    }
    let cursor = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Ok(cursor) = handle.acknowledge_message_fanout(batch.clone()).await {
                break cursor;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(cursor.last_sequence, 1);
    provide_record_capacity(&root, 7).await;
    await_source_delivery(&handle, &target).await;
    handle.shutdown().await.unwrap();
    let mut exited = runner.await.unwrap();
    accepted(&exited, &turn, tracked);
    let snapshot = exited.service.message_service().snapshot_state().unwrap();
    assert!(
        snapshot
            .retained_messages
            .iter()
            .chain(snapshot.custody_messages.as_deref().unwrap_or(&[]))
            .any(|row| row.sequence == 2
                && row.envelope.payload == "original authorized action body")
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    exited.service.terminate_all_pane_processes().unwrap();
}

/// No quota increase, ACK, shutdown or new user prompt may be required for
/// the actor to reconcile an unwritten original and offer a recovery decision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_store_reconciles_before_offering_native_capacity_decision() {
    full_store_decision(false).await;
}

/// A new choice can encounter the same physical limit. The writer must still
/// reconcile and yield, without another correction or losing the new choice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_store_releases_writer_on_second_choice_without_renewing_feedback() {
    full_store_decision(true).await;
}

/// The accepted send is already published, but a failed position read must not
/// leave the actor's durable root fenced. The actor alone drives the bounded
/// retry back to Idle without another write, provider call or send.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_native_position_refresh_backoff_recovers_accepted_send() {
    let fixture = Fixture::new(true);
    let (handle, mut actor, root, turn, target, _) =
        actor_fixture(&fixture, mez_agent::ApprovalPolicy::AutoAllow).await;
    actor.service.configure_agent_scheduler_limit(1).unwrap();
    fixture.probe.lose_acceptance_anchor_reads(2);
    let runner = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_configured_agent_provider_task(
            mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn.turn_id.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let (provider, dispatch, execution) = plan(dispatch, &target, false).await;
    complete(&handle, &dispatch, execution).await;
    await_delivery(&handle, &target).await;
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if root.observe().await.unwrap() == CustodyWorkerStatus::Idle {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("actor must drive the original root back to idle after position failure");
    handle.shutdown().await.unwrap();
    let mut exited = runner.await.unwrap();
    exited.service.terminate_all_pane_processes().unwrap();
    accepted(&exited, &turn, false);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.probe.attempts.load(Ordering::SeqCst), 1);
}

/// A permanent post-publication position-read failure must surface at graceful
/// shutdown without hanging forever on the bounded retry backoff. The accepted
/// occurrence is already on disk and must not be rewritten or republished.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_permanent_position_read_failure_does_not_block_shutdown() {
    let fixture = Fixture::new(true);
    let (handle, mut actor, _root, turn, target, _) =
        actor_fixture(&fixture, mez_agent::ApprovalPolicy::AutoAllow).await;
    actor.service.configure_agent_scheduler_limit(1).unwrap();
    fixture.probe.lose_acceptance_anchor_reads(usize::MAX);
    let runner = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_configured_agent_provider_task(
            mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn.turn_id.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let (provider, dispatch, execution) = plan(dispatch, &target, false).await;
    complete(&handle, &dispatch, execution).await;
    await_delivery(&handle, &target).await;
    let shutdown = tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("permanent position failure must not hang shutdown");
    assert!(shutdown.is_err());
    let mut exited = runner.await.unwrap();
    exited.service.terminate_all_pane_processes().unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.probe.attempts.load(Ordering::SeqCst), 1);
}

async fn full_store_decision(replace: bool) {
    let fixture = Fixture::new(true);
    let (handle, mut actor, root, turn, target, _) =
        actor_fixture(&fixture, mez_agent::ApprovalPolicy::AutoAllow).await;
    actor.service.shorten_pressure_deadline_for_tests();
    {
        let mut state = root.0.state.lock().unwrap();
        let State::Idle(opened) = &mut *state else {
            panic!("root not idle")
        };
        opened.store.set_test_record_limit(4);
    }
    let runner = tokio::spawn(actor.run());
    let holder = hold_root(&handle, &target).await.await.unwrap().unwrap();
    assert_eq!(super::raw_actor::body(&holder.output)["type"], "ack");
    let dispatch = handle
        .claim_configured_agent_provider_task(
            mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn.turn_id.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let (provider, dispatch, execution) = plan(dispatch, &target, true).await;
    complete(&handle, &dispatch, execution).await;
    let recovered = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if handle
                .pending_agent_provider_tasks()
                .await
                .unwrap()
                .iter()
                .any(|t| t.turn_id == turn.turn_id)
            {
                break root.observe().await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    if replace {
        let dispatch = handle
            .claim_configured_agent_provider_task(
                mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
                turn.turn_id.clone(),
            )
            .await
            .unwrap()
            .unwrap();
        let mut provider = provider;
        provider.response.action_batch.as_mut().unwrap().actions[0].id = "new-choice".into();
        let before = fixture.probe.attempts.load(Ordering::SeqCst);
        let (provider, dispatch, execution) = run_offline(dispatch, provider).await;
        complete(&handle, &dispatch, execution).await;
        let free = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if fixture.probe.attempts.load(Ordering::SeqCst) >= before + 2
                    && root.observe().await.unwrap() == CustodyWorkerStatus::Idle
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let tasks = handle.pending_agent_provider_tasks().await.unwrap();
        // Restoring quota alone isn't a wake. ACK the real holder on the
        // released lane and require the same reparked choice to commit.
        if free.is_ok() {
            let mut state = root.0.state.lock().unwrap();
            let State::Idle(opened) = &mut *state else {
                panic!("writer not idle")
            };
            opened.store.set_test_record_limit(7);
        }
        let arrived = if free.is_ok() {
            let holder = handle
                .message_fanout_ready_for(target.agent_id.clone(), 20, 10)
                .await
                .unwrap()
                .unwrap()
                .batch;
            assert_eq!(
                handle
                    .acknowledge_message_fanout(holder)
                    .await
                    .unwrap()
                    .last_sequence,
                1
            );
            source_delivery_arrived(&handle, &target).await
        } else {
            false
        };
        handle.shutdown().await.unwrap();
        let mut exited = runner.await.unwrap();
        exited.service.terminate_all_pane_processes().unwrap();
        free.expect("spent correction pinned the writer");
        assert!(tasks.is_empty());
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
        assert!(arrived, "verified noncommit lost the reparked choice");
        assert_eq!(exited.service.tracked_message_request_usage().0.0, 1);
        let delivered = exited
            .service
            .message_service()
            .receive_subscribed(&target.agent_id, u64::MAX, 10)
            .unwrap();
        assert_eq!(delivered.messages.len(), 1);
        assert_eq!(
            delivered.messages[0].envelope.id,
            format!("{}:new-choice", turn.turn_id)
        );
        return;
    }
    handle.shutdown().await.unwrap();
    let mut exited = runner.await.unwrap();
    exited.service.terminate_all_pane_processes().unwrap();
    assert_eq!(
        recovered.expect("live recovery decision"),
        CustodyWorkerStatus::Idle
    );
    let context = &exited.service.agent_turn_contexts()[&turn.turn_id];
    let results = context
        .blocks()
        .iter()
        .filter(|block| block.content.contains("delivery_status"))
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 1);
    let result = results[0].content.replace('\\', "");
    assert!(result.contains("\"code\":\"capacity\""), "{result}");
    assert!(result.contains("\"accepted\":false"));
    assert!(result.contains("failed"));
    assert_eq!(exited.service.tracked_message_request_usage().0.0, 0);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    let mail = exited
        .service
        .message_service()
        .receive_subscribed(&target.agent_id, 20, 10)
        .unwrap();
    assert_eq!(mail.messages.len(), 1);
    assert_eq!(mail.messages[0].envelope.payload, "capacity holder");
}

/// A tracked native request keeps its original authorization and request owner
/// while an earlier recipient drains an ACK through a full storage lane.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_store_ack_preserves_tracked_native_action() {
    native_capacity_ack_control(true).await;
}

/// Untracked native actions receive the same fairness and exactly-once source
/// retention without manufacturing a tracked-request receipt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_store_ack_preserves_untracked_native_action() {
    native_capacity_ack_control(false).await;
}

/// Waits for this source rather than mistaking the older holder for completion.
async fn await_source_delivery(handle: &AsyncRuntimeSessionHandle, target: &SenderIdentity) {
    assert!(source_delivery_arrived(handle, target).await);
}

/// Observes an original source without consuming it, allowing fixture cleanup
/// and bounded diagnostic collection if the expected delivery never arrives.
async fn source_delivery_arrived(
    handle: &AsyncRuntimeSessionHandle,
    target: &SenderIdentity,
) -> bool {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(batch) = handle
                .message_fanout_ready_for(target.agent_id.clone(), u64::MAX, 10)
                .await
                .unwrap()
                && batch
                    .batch
                    .batch
                    .messages
                    .iter()
                    .any(|m| m.envelope.payload == "original authorized action body")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok()
}

/// Executes actual client-affine control against this fixture's attached client.
/// Decision and idempotency receipts come from the real control dispatcher.
async fn control(
    handle: &AsyncRuntimeSessionHandle,
    primary: &mez_core::ids::ClientId,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let input = crate::control::encode_control_body(
        &serde_json::json!({"jsonrpc":"2.0","id":method,"method":method,"params":params})
            .to_string(),
    );
    let response = handle
        .handle_control_input_for_connection(
            input,
            8192,
            crate::control::ControlConnectionState::trusted_existing_client(primary.clone()),
        )
        .await
        .unwrap();
    let body = crate::control::decode_control_frame(&response.output, 8192)
        .unwrap()
        .0;
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(value.get("error").is_none(), "{value}");
    value
}

/// A source waiting behind a real write retains semantics, not an already built
/// stale envelope. Selection samples its clock and current telemetry only after
/// capacity returns, while the original authorized body is delivered once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_action_waiting_for_capacity_refreshes_only_selected_envelope_metadata() {
    let fixture = Fixture::new(false);
    let (handle, actor, _, turn, target, primary) =
        actor_fixture_with_transcript(&fixture, mez_agent::ApprovalPolicy::AutoAllow, true).await;
    let runner = tokio::spawn(actor.run());
    let holder = hold_root(&handle, &target).await;
    tokio::time::timeout(Duration::from_secs(10), fixture.probe.started.notified())
        .await
        .unwrap();
    let dispatch = handle
        .claim_configured_agent_provider_task(
            mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn.turn_id.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let (provider, dispatch, execution) = plan(dispatch, &target, false).await;
    complete(&handle, &dispatch, execution).await;
    for effect in handle.drain_persistence_side_effects(64).await.unwrap() {
        if let crate::runtime::RuntimeSideEffect::SettleAgentProviderPersistence { work } = effect {
            let outcome = tokio::task::spawn_blocking(move || {
                crate::runtime::execute_agent_provider_persistence_work(*work)
            })
            .await
            .unwrap()
            .unwrap();
            let mut events = RuntimeEventBatch::new();
            events.push(RuntimeEvent::AgentProvider(
                AgentProviderEvent::PersistenceSettled {
                    outcome: Box::new(outcome),
                },
            ));
            handle.submit_runtime_events(events).await.unwrap();
        }
    }
    let objective = handle
        .execute_agent_shell_command(
            primary,
            "/objective Changed while waiting for capacity".into(),
        )
        .await
        .unwrap();
    assert!(objective.contains("source=user"), "{objective}");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let selected_after = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    fixture.probe.release();
    holder.await.unwrap().unwrap();
    if !source_delivery_arrived(&handle, &target).await {
        let shutdown = handle.shutdown().await;
        let mut exited = runner.await.unwrap();
        let results = exited
            .service
            .retained_completion_execution_for_tests(&turn.turn_id)
            .map(|execution| {
                execution
                    .action_results
                    .iter()
                    .map(|result| {
                        (
                            result.status,
                            result
                                .error
                                .as_ref()
                                .map(|error| (&error.code, &error.message)),
                        )
                    })
                    .collect::<Vec<_>>()
            });
        let diagnostic = format!(
            "source not delivered: attempts={} shutdown={shutdown:?} results={results:?} turn={:?} screen={:?}",
            fixture.probe.attempts.load(Ordering::SeqCst),
            exited.service.agent_turn_ledger().turn(&turn.turn_id),
            exited
                .service
                .agent_pane_screen(&turn.pane_id)
                .map(|screen| screen.normal_content_lines())
        );
        exited.service.terminate_all_pane_processes().unwrap();
        panic!("{diagnostic}");
    }
    handle.shutdown().await.unwrap();
    let mut exited = runner.await.unwrap();
    accepted(&exited, &turn, false);
    let mail = exited
        .service
        .message_service()
        .receive_subscribed(&target.agent_id, u64::MAX, 10)
        .unwrap();
    let source = mail
        .messages
        .iter()
        .find(|m| m.envelope.payload == "original authorized action body")
        .unwrap();
    assert!(
        source
            .envelope
            .time
            .strip_prefix("runtime:")
            .unwrap()
            .parse::<u64>()
            .unwrap()
            >= selected_after
    );
    assert_eq!(
        source.envelope.sender.objective,
        exited
            .service
            .message_service()
            .registered_identity(&source.envelope.sender.agent_id)
            .unwrap()
            .objective
    );
    assert_eq!(
        source.envelope.sender.objective.as_deref(),
        Some("Changed while waiting for capacity")
    );
    assert_eq!(
        mail.messages
            .iter()
            .filter(|m| m.envelope.payload == "original authorized action body")
            .count(),
        1
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.probe.attempts.load(Ordering::SeqCst), 2);
    exited.service.terminate_all_pane_processes().unwrap();
}

/// Exact decided approval is captured while storage remains occupied and no
/// provider permit is required to retain it. Ask policy stays enabled; resuming
/// the same decision cannot redispatch approval or create a second source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_approved_action_retains_original_grant_before_storage_capacity() {
    let fixture = Fixture::new(false);
    let (handle, actor, _, turn, target, primary) =
        actor_fixture(&fixture, mez_agent::ApprovalPolicy::Ask).await;
    let runner = tokio::spawn(actor.run());
    let holder = hold_root(&handle, &target).await;
    tokio::time::timeout(Duration::from_secs(10), fixture.probe.started.notified())
        .await
        .unwrap();
    let dispatch = handle
        .claim_configured_agent_provider_task(
            mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn.turn_id.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let (provider, dispatch, execution) = plan(dispatch, &target, true).await;
    assert_eq!(execution.action_results[0].status, ActionStatus::Blocked);
    complete(&handle, &dispatch, execution).await;
    let list = control(
        &handle,
        &primary,
        "approval/list",
        serde_json::json!({"state":"pending"}),
    )
    .await;
    let approval = list["result"]["approvals"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let decision = serde_json::json!({"approval_id":approval,"decision":"approve","idempotency_key":"stored-source-original-approval"});
    control(&handle, &primary, "approval/decide", decision.clone()).await;
    control(&handle, &primary, "approval/decide", decision).await;
    assert_eq!(fixture.probe.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.disk(), (0, 0));
    let list = control(
        &handle,
        &primary,
        "approval/list",
        serde_json::json!({"state":"pending"}),
    )
    .await;
    assert!(list["result"]["approvals"].as_array().unwrap().is_empty());
    assert!(
        handle
            .pending_agent_provider_tasks()
            .await
            .unwrap()
            .is_empty()
    );
    fixture.probe.release();
    holder.await.unwrap().unwrap();
    await_source_delivery(&handle, &target).await;
    handle.shutdown().await.unwrap();
    let mut exited = runner.await.unwrap();
    accepted(&exited, &turn, true);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.probe.attempts.load(Ordering::SeqCst), 2);
    exited.service.terminate_all_pane_processes().unwrap();
}

/// Actual commit followed by worker-result loss must reconcile the same record
/// and publish one original action result without another inference or envelope.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_action_reconciles_actual_worker_loss_without_replaying_source() {
    let fixture = Fixture::new(true);
    fixture
        .probe
        .panic_after_commit
        .store(true, Ordering::SeqCst);
    let (handle, actor, root, turn, target, _) =
        actor_fixture(&fixture, mez_agent::ApprovalPolicy::AutoAllow).await;
    let runner = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_configured_agent_provider_task(
            mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn.turn_id.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let (provider, dispatch, execution) = plan(dispatch, &target, true).await;
    complete(&handle, &dispatch, execution).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if matches!(
                root.observe().await.unwrap(),
                CustodyWorkerStatus::RetryAt(_)
            ) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let committed = fixture.disk();
    await_source_delivery(&handle, &target).await;
    handle.shutdown().await.unwrap();
    let mut exited = runner.await.unwrap();
    accepted(&exited, &turn, true);
    assert_eq!(fixture.disk(), committed);
    assert_eq!(fixture.probe.attempts.load(Ordering::SeqCst), 2);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    exited.service.terminate_all_pane_processes().unwrap();
}

/// Physical final-marker failure remains ambiguous until the root's actual
/// shutdown reconciliation qualifies noncommit and complete abort. Only then may
/// native/lower charges release and the original result become rejected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_action_qualified_refusal_preserves_original_rejected_result() {
    let fixture = Fixture::new(true);
    let (handle, actor, root, turn, target, _) =
        actor_fixture(&fixture, mez_agent::ApprovalPolicy::AutoAllow).await;
    rusqlite::Connection::open(fixture.path.join("custody.sqlite")).unwrap().execute_batch(
        "CREATE TRIGGER fail_action_marker BEFORE INSERT ON records WHEN NEW.key LIKE 'a1:%:commit' BEGIN SELECT RAISE(ABORT,'action marker failure'); END;").unwrap();
    let runner = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_configured_agent_provider_task(
            mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn.turn_id.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let (provider, dispatch, execution) = plan(dispatch, &target, true).await;
    complete(&handle, &dispatch, execution).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if matches!(
                root.observe().await.unwrap(),
                CustodyWorkerStatus::RetryAt(_)
            ) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    handle.shutdown().await.unwrap();
    let mut exited = runner.await.unwrap();
    let execution = exited
        .service
        .agent_turn_executions()
        .get(&turn.turn_id)
        .unwrap();
    assert_eq!(execution.action_results[0].status, ActionStatus::Failed);
    assert_eq!(
        exited.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    assert!(
        !exited
            .service
            .message_service()
            .has_unpublished_acceptance()
    );
    assert!(
        exited
            .service
            .message_service()
            .receive_subscribed(&target.agent_id, u64::MAX, 10)
            .unwrap()
            .messages
            .is_empty()
    );
    assert_eq!(fixture.disk().1, 1);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    exited.service.terminate_all_pane_processes().unwrap();
}

/// A real approved send remains accepted when its later original-result
/// publication fails. Shutdown reports the original error and never retries the
/// committed write or dispatches the provider a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approved_native_action_retains_commit_after_late_publication_failure() {
    let fixture = Fixture::new(false);
    let (handle, mut actor, _, turn, target, primary) =
        actor_fixture(&fixture, mez_agent::ApprovalPolicy::Ask).await;
    actor
        .service
        .fail_next_approved_message_late_publication_for_tests();
    let runner = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_configured_agent_provider_task(
            mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn.turn_id.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let (provider, dispatch, execution) = plan(dispatch, &target, true).await;
    assert_eq!(execution.action_results[0].status, ActionStatus::Blocked);
    complete(&handle, &dispatch, execution).await;
    let list = control(
        &handle,
        &primary,
        "approval/list",
        serde_json::json!({"state":"pending"}),
    )
    .await;
    let approval = list["result"]["approvals"][0]["id"].as_str().unwrap();
    control(
        &handle,
        &primary,
        "approval/decide",
        serde_json::json!({
            "approval_id":approval,"decision":"approve","idempotency_key":"late-stored-source"
        }),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), fixture.probe.started.notified())
        .await
        .unwrap();
    assert_eq!(fixture.disk(), (0, 0));
    fixture.probe.release();
    await_source_delivery(&handle, &target).await;
    let error = handle.shutdown().await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected approved message late publication failure")
    );
    let mut exited = runner.await.unwrap();
    let execution = exited
        .service
        .retained_completion_execution_for_tests(&turn.turn_id)
        .unwrap();
    assert_eq!(execution.action_results[0].status, ActionStatus::Succeeded);
    assert!(
        execution.action_results[0]
            .structured_content_json
            .as_deref()
            .unwrap()
            .contains("accepted")
    );
    let mail = exited
        .service
        .message_service()
        .receive_subscribed(&target.agent_id, u64::MAX, 10)
        .unwrap();
    assert_eq!(
        mail.messages
            .iter()
            .filter(|m| m.envelope.payload == "original authorized action body")
            .count(),
        1
    );
    assert_eq!(fixture.probe.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    exited.service.terminate_all_pane_processes().unwrap();
}

/// Stop cancels a source still queued behind an unrelated real write. Starting
/// a new conversation cannot inherit that grant or issue its message later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_queued_native_action_does_not_follow_new_conversation() {
    let fixture = Fixture::new(false);
    let (handle, actor, _, turn, target, primary) =
        actor_fixture(&fixture, mez_agent::ApprovalPolicy::AutoAllow).await;
    let runner = tokio::spawn(actor.run());
    let holder = hold_root(&handle, &target).await;
    tokio::time::timeout(Duration::from_secs(10), fixture.probe.started.notified())
        .await
        .unwrap();
    let dispatch = handle
        .claim_configured_agent_provider_task(
            mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn.turn_id.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let (provider, dispatch, execution) = plan(dispatch, &target, true).await;
    complete(&handle, &dispatch, execution).await;
    handle
        .execute_agent_shell_command(primary.clone(), "/stop".into())
        .await
        .unwrap();
    handle
        .execute_agent_shell_command(primary, "/new".into())
        .await
        .unwrap();
    fixture.probe.release();
    holder.await.unwrap().unwrap();
    handle.shutdown().await.unwrap();
    let mut exited = runner.await.unwrap();
    let mail = exited
        .service
        .message_service()
        .receive_subscribed(&target.agent_id, u64::MAX, 10)
        .unwrap();
    assert!(
        mail.messages
            .iter()
            .all(|m| m.envelope.payload != "original authorized action body")
    );
    assert_eq!(fixture.probe.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        exited.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    exited.service.terminate_all_pane_processes().unwrap();
}

/// Stop cannot declare an already-issued physical write absent. Its original
/// failed backing retains the late committed result, while the actor joins the
/// same worker and never repeats the original send or provider call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_issued_native_action_retains_actual_late_commit() {
    let fixture = Fixture::new(false);
    let (handle, actor, _, turn, target, primary) =
        actor_fixture(&fixture, mez_agent::ApprovalPolicy::AutoAllow).await;
    let runner = tokio::spawn(actor.run());
    let dispatch = handle
        .claim_configured_agent_provider_task(
            mez_core::ids::AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn.turn_id.clone(),
        )
        .await
        .unwrap()
        .unwrap();
    let (provider, dispatch, execution) = plan(dispatch, &target, true).await;
    complete(&handle, &dispatch, execution).await;
    tokio::time::timeout(Duration::from_secs(10), fixture.probe.started.notified())
        .await
        .unwrap();
    let stop = handle
        .execute_agent_shell_command(primary, "/stop".into())
        .await
        .unwrap();
    assert!(stop.contains("unprojected phase evidence"));
    assert_eq!(fixture.disk(), (0, 0));
    fixture.probe.release();
    await_source_delivery(&handle, &target).await;
    let shutdown = handle.shutdown().await;
    let mut exited = runner.await.unwrap();
    let execution = exited
        .service
        .retained_completion_execution_for_tests(&turn.turn_id)
        .unwrap();
    assert_eq!(execution.action_results[0].status, ActionStatus::Succeeded);
    assert!(
        execution.action_results[0]
            .structured_content_json
            .as_deref()
            .unwrap()
            .contains("accepted")
    );
    assert!(
        shutdown
            .unwrap_err()
            .to_string()
            .contains("unprojected phase evidence")
    );
    assert_eq!(fixture.probe.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    exited.service.terminate_all_pane_processes().unwrap();
}
