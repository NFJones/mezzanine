//! Actual provider-lane filesystem owners, independent of selector activation.
//!
//! An offline request fixture supplies the real canonical turn/context. No shell
//! lowering is invoked: opaque filesystem offers cross the actor provider lane,
//! actual descriptors mutate private files and the real ordered writer settles
//! original source. Root maps remain authoritative across lost monitors/recovery.

use super::*;
use crate::host::async_runtime::{AsyncRuntimeActorExit, AsyncRuntimeSessionActor};
use crate::runtime::native_filesystem::NativeFilesystemProducer;
use crate::runtime::{RuntimeNativeFilesystemOffer, RuntimeSessionService};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Owns a private directory after the actual pane/native workers are reaped.
struct Root(std::path::PathBuf);
impl Drop for Root {
    /// Removes only this fixture's private files on normal completion or unwind.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Installs exact accepted assistant/action chronology without shell lowering.
/// Offers are actual actor-owned tokens, never reconstructed labels or rights.
async fn fixture(
    count: usize,
) -> (
    Root,
    RuntimeSessionService,
    Vec<RuntimeNativeFilesystemOffer>,
) {
    Box::pin(fixture_with_config(count, |_| {})).await
}

/// Applies fixture configuration before immutable source admission. This lets
/// guard tests exercise the guard rather than invalidate an existing epoch.
async fn fixture_with_config(
    count: usize,
    configure: impl FnOnce(&mut RuntimeSessionService),
) -> (
    Root,
    RuntimeSessionService,
    Vec<RuntimeNativeFilesystemOffer>,
) {
    Box::pin(fixture_with_budget(count, configure, false, false)).await
}

async fn fixture_with_budget(
    count: usize,
    configure: impl FnOnce(&mut RuntimeSessionService),
    budget_enabled: bool,
    partial_move: bool,
) -> (
    Root,
    RuntimeSessionService,
    Vec<RuntimeNativeFilesystemOffer>,
) {
    let (root, service, offers, ()) = Box::pin(fixture_with_setup(
        count,
        async move |service, _root| configure(service),
        budget_enabled,
        partial_move,
    ))
    .await;
    (root, service, offers)
}

/// Completes async fixture setup before the first patch captures immutable
/// policy and audit-writer identity. Returns the setup's separately owned work.
async fn fixture_with_setup<T>(
    count: usize,
    setup: impl AsyncFnOnce(&mut RuntimeSessionService, &Root) -> T,
    budget_enabled: bool,
    partial_move: bool,
) -> (
    Root,
    RuntimeSessionService,
    Vec<RuntimeNativeFilesystemOffer>,
    T,
) {
    let prepared = Box::pin(prepared_fixture("qualify filesystem root ownership")).await;
    Box::pin(filesystem_fixture_from_turn(
        prepared,
        count,
        setup,
        budget_enabled,
        partial_move,
    ))
    .await
}

async fn filesystem_fixture_from_turn<T>(
    (mut service, agent, turn_id): (RuntimeSessionService, AgentId, String),
    count: usize,
    setup: impl AsyncFnOnce(&mut RuntimeSessionService, &Root) -> T,
    budget_enabled: bool,
    partial_move: bool,
) -> (
    Root,
    RuntimeSessionService,
    Vec<RuntimeNativeFilesystemOffer>,
    T,
) {
    let base = service
        .agent_transcript_store()
        .unwrap()
        .root()
        .parent()
        .unwrap()
        .to_path_buf();
    let root = Root(base);
    let directory = root.0.join("native-files");
    std::fs::create_dir(&directory).unwrap();
    let mut layers = service.config_layers().to_vec();
    let scope = serde_json::to_string(directory.to_str().unwrap()).unwrap();
    layers[0].text = layers[0].text.replace(
        "[permissions]\n",
        &format!("[permissions]\nread_scopes=[{scope}]\nwrite_scopes=[{scope}]\n"),
    );
    service.replace_config_layers(layers).unwrap();
    service.permission_policy_mut().set_approval_bypass(true);
    if budget_enabled {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        service.enable_runtime_budget_membership_for_tests();
        let work = service.prepare_agent_provider_work(&turn_id).unwrap();
        let prepared = RuntimeSessionService::execute_agent_provider_preparation(work).await;
        service.apply_agent_provider_preparation(prepared).unwrap();
    }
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
    let mut execution = Box::pin(run_incomplete_fixture(
        &provider, &observer, &dispatch, 0, None,
    ))
    .await
    .unwrap();
    if partial_move {
        std::fs::write(directory.join("source"), b"old\n").unwrap();
    }
    let actions: Vec<_> = (0..count)
        .map(|index| mez_agent::AgentAction {
            id: format!("filesystem-{index}"),
            payload: mez_agent::AgentActionPayload::ApplyPatch {
                patch: if partial_move {
                    format!(
                        "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n@@\n-old\n+new\n*** End Patch",
                        directory.join("source").display(),
                        directory.join(format!("f{index}")).display(),
                    )
                } else {
                    format!(
                        "*** Begin Patch\n*** Add File: {}\n+root-{index}\n*** End Patch",
                        directory.join(format!("f{index}")).display()
                    )
                },
                strip: None,
            },
        })
        .collect();
    execution.response.action_batch = Some(mez_agent::MaapBatch {
        rationale: "root filesystem ownership".into(),
        actions: actions.clone(),
    });
    execution.action_results = actions
        .iter()
        .map(|action| mez_agent::ActionResult::running(&dispatch.turn, action, Vec::new(), None))
        .collect();
    execution.final_turn = false;
    execution.terminal_state = mez_agent::AgentTurnState::Running;
    service.remove_pending_agent_provider_task(&turn_id);
    service
        .append_agent_execution_chronology(&dispatch.turn, &execution)
        .unwrap();
    service
        .agent_turn_executions_mut()
        .insert(turn_id, execution.clone());
    service.use_transcript_effect_adapter();
    let setup = setup(&mut service, &root).await;
    let mut offers = Vec::new();
    for action in &actions {
        offers.push(RuntimeNativeFilesystemOffer::new(
            service
                .queue_native_filesystem_action(&dispatch.turn, action, &execution)
                .unwrap(),
        ));
    }
    (root, service, offers, setup)
}

/// Uses the real actor with an actual join owned through normal test teardown.
fn actor(
    service: RuntimeSessionService,
) -> (
    AsyncRuntimeSessionHandle,
    tokio::task::JoinHandle<AsyncRuntimeActorExit>,
) {
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    (handle, tokio::spawn(Box::pin(actor.run())))
}

/// Reaps the real pane after actor exit; no test treats task abortion as cleanup.
async fn finish(
    handle: &AsyncRuntimeSessionHandle,
    actor: tokio::task::JoinHandle<AsyncRuntimeActorExit>,
) -> RuntimeSessionService {
    handle.shutdown().await.unwrap();
    let mut exit = actor.await.unwrap();
    exit.service.terminate_all_pane_processes().unwrap();
    exit.service
}

/// Starts the actual ordered journal/append/settle worker, not a success bit.
fn writer(handle: AsyncRuntimeSessionHandle) -> (Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let task = tokio::spawn(Box::pin(async move {
        let report = crate::host::async_runtime::run_async_persistence_side_effect_service(
            &handle,
            crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
                max_polls: 10_000,
                drain_limit: 64,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| stopping.load(Ordering::Acquire),
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 0);
    }));
    (stop, task)
}

/// Builds report counters without inventing any native execution observation.
fn report(handle: &AsyncRuntimeSessionHandle) -> AsyncAgentProviderPollReport {
    AsyncAgentProviderPollReport {
        polls: 0,
        executions: 0,
        idle_polls: 0,
        terminal_state: *handle.lifecycle_state_watcher().borrow(),
    }
}

/// Root registration exists before the first claim poll, then the real actor
/// lane, descriptor worker and writer produce an exact ack before root removal.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_registers_before_claim_and_removes_only_exact_ack() {
    let (root, service, offers) = Box::pin(fixture(1)).await;
    let (handle, actor) = actor(service);
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    Box::pin(filesystem_ownership::recover_filesystem_workers(
        &handle,
        &mut workers,
        &mut owners,
        &drains,
    ))
    .await
    .unwrap();
    assert_eq!(owners.len(), 1);
    let id = *owners.keys().next().unwrap();
    let producer = worker_ownership::filesystem_owner_for_tests(&owners, id).unwrap();
    assert!(
        !producer.is_claimed().unwrap(),
        "claim polled before synchronous registration completed"
    );
    let (stop, persistence) = writer(handle.clone());
    let joined = tokio::time::timeout(Duration::from_secs(10), workers.join_next_with_id())
        .await
        .unwrap()
        .unwrap();
    record_owned_agent_provider_worker(joined, &handle, &mut report(&handle), &mut owners, &drains)
        .await
        .unwrap();
    assert!(owners.is_empty());
    assert!(
        producer
            .transfer_acknowledgement()
            .unwrap()
            .unwrap()
            .acknowledges(&producer)
    );
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        b"root-0\n"
    );
    stop.store(true, Ordering::Release);
    persistence.await.unwrap();
    let service = finish(&handle, actor).await;
    assert!(
        service
            .retained_native_filesystem_producer(offers[0].attempt())
            .is_none()
    );
}

/// A committed patch with a failed physical audit append must not fail the
/// provider reaper or be mistaken for a completed archive transfer.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_contains_post_commit_audit_failure() {
    Box::pin(qualify_joined_filesystem_audit_failure(true, false)).await;
}

/// Cancel the original monitor before audit I/O and park its exact root only
/// after the retained recovery task sees the real joined audit failure.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_recovery_contains_post_commit_audit_failure() {
    Box::pin(qualify_joined_filesystem_audit_failure(true, true)).await;
}

/// The real patch and audit workers leave enough evidence to distinguish an
/// exact joined producer from another allocation naming the same attempt.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_identifies_original_joined_audit_failure() {
    Box::pin(qualify_joined_filesystem_audit_failure(false, false)).await;
}

fn fail_audit_append(service: &mut RuntimeSessionService) {
    use crate::security::audit::{AuditConfig, AuditLog};

    let audit_parent = service
        .agent_transcript_store()
        .unwrap()
        .root()
        .parent()
        .unwrap()
        .join("blocked-audit");
    std::fs::write(&audit_parent, b"not a directory").unwrap();
    service.use_audit_effect_adapter();
    service.set_audit_log(AuditLog::new(AuditConfig {
        enabled: true,
        required: true,
        path: audit_parent.join("events.jsonl"),
        hash_chain: true,
    }));
}

async fn qualify_joined_filesystem_audit_failure(expect_containment: bool, cancel_monitor: bool) {
    let (root, service, offers) = Box::pin(fixture_with_config(1, fail_audit_append)).await;
    let (handle, actor) = actor(service);
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    Box::pin(filesystem_ownership::recover_filesystem_workers(
        &handle,
        &mut workers,
        &mut owners,
        &drains,
    ))
    .await
    .unwrap();
    let id = *owners.keys().next().unwrap();
    let producer = worker_ownership::filesystem_owner_for_tests(&owners, id).unwrap();
    let recovery = worker_ownership::filesystem_recovery_for_tests(&owners, id).unwrap();
    if cancel_monitor {
        tokio::time::timeout(Duration::from_secs(5), async {
            while producer.joined_outcome().is_none() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("native producer must actually join before monitor cancellation");
        workers.abort_all();
    }
    let stop = AtomicBool::new(false);
    let (adopted, persistence, pump) = tokio::join!(
        async {
            let adopted = tokio::time::timeout(Duration::from_secs(10), async {
                let joined = workers.join_next_with_id().await.unwrap();
                if cancel_monitor {
                    assert!(matches!(&joined, Err(error) if error.is_cancelled()));
                }
                record_owned_agent_provider_worker(
                    joined,
                    &handle,
                    &mut report(&handle),
                    &mut owners,
                    &drains,
                )
                .await?;
                if cancel_monitor {
                    while !recovery.recovery_ready() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    worker_ownership::drain_filesystem_recoveries(&handle, &mut owners).await?;
                    assert!(
                        !recovery.recovery_ready(),
                        "parked recovery must not be polled again"
                    );
                }
                Ok::<(), crate::error::MezError>(())
            })
            .await;
            stop.store(true, Ordering::Release);
            adopted
        },
        crate::host::async_runtime::run_async_persistence_side_effect_service(
            &handle,
            crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
                max_polls: 10_000,
                drain_limit: 64,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| stop.load(Ordering::Acquire),
        ),
        async {
            // Empty batches never reach the actor. A stale timer exercises
            // ingress and drains deferred work without applying a timer.
            while !stop.load(Ordering::Acquire) {
                use crate::runtime::{
                    RuntimeEventBatch, RuntimeTimerKey, RuntimeTimerKind, TimerEvent,
                };
                let mut batch = RuntimeEventBatch::new();
                batch.push(RuntimeEvent::Timer(TimerEvent {
                    key: RuntimeTimerKey::new(RuntimeTimerKind::ProviderPoll, "stale-fixture", 0),
                    now_ms: 0,
                }));
                assert_eq!(handle.submit_runtime_events(batch).await?.applied, 0);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Ok::<(), crate::error::MezError>(())
        },
    );
    use crate::runtime::native_filesystem::NativeFilesystemProjection;
    // A concurrent observer can hold this lock even after the actual join.
    // The actor must neither wait for it nor report a false conflict.
    let observer = producer.hold_execution_for_tests().await;
    for _ in 0..2 {
        let projection = tokio::time::timeout(
            Duration::from_secs(5),
            handle.project_joined_filesystem_completion(&producer),
        )
        .await
        .expect("projection must not wait for the observer")
        .unwrap();
        let NativeFilesystemProjection::RetainedAuditFailure(error) = projection else {
            panic!("the original joined producer must report its retained audit failure");
        };
        assert_eq!(error.kind(), crate::error::MezErrorKind::Io);
    }
    drop(observer);
    let replacement = crate::runtime::native_filesystem::NativeFilesystemProducer::new(
        producer.attempt().clone(),
    );
    assert!(matches!(
        handle.project_joined_filesystem_completion(&replacement).await,
        Err(error) if error.kind() == crate::error::MezErrorKind::Conflict
    ));
    let adopted = adopted.expect("the original filesystem monitor or recovery did not join");
    if expect_containment {
        adopted.expect("a failed post-commit audit must not stop the provider reaper");
        for _ in 0..3 {
            worker_ownership::drain_filesystem_recoveries(&handle, &mut owners)
                .await
                .unwrap();
            assert_eq!(owners.len(), 1);
            assert!(
                producer.same(&worker_ownership::filesystem_owner_for_tests(&owners, id).unwrap())
            );
            assert!(producer.transfer_acknowledgement().unwrap().is_none());
        }
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            retire_agent_provider_workers(
                &mut workers,
                &handle,
                &drains,
                &mut owners,
                &mut ProviderCleanupFailures::default(),
            ),
        )
        .await
        .expect("shutdown must not wait for a failed audit to settle")
        .unwrap_err();
        assert_eq!(error.kind(), crate::error::MezErrorKind::Io);
        assert!(error.message().contains("retains unarchived source"));
        assert!(
            error
                .message()
                .contains("native filesystem physical audit settlement")
        );
        assert_eq!(owners.len(), 1);
    }
    let service = finish(&handle, actor).await;
    pump.unwrap();
    assert_eq!(
        persistence.unwrap().failed,
        1,
        "patch exists: {}",
        root.0.join("native-files/f0").exists()
    );
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        b"root-0\n"
    );
    assert!(
        service
            .retained_native_filesystem_outcome(offers[0].attempt())
            .is_some()
    );
    assert!(producer.transfer_acknowledgement().unwrap().is_none());
    assert!(service.has_joined_filesystem_audit_failure(&producer));
    assert!(!service.has_joined_filesystem_audit_failure(&replacement));
}

/// Captures one already-audited response's original bookkeeping offer. Only
/// this read/settlement phase is held while the other pane's audit fails.
pub(crate) async fn prepare_audited_sibling(
    service: &mut RuntimeSessionService,
    root: &std::path::Path,
) -> (String, RuntimeSideEffect) {
    use super::super::request_validation::FinalProvider;
    use crate::security::audit::{AuditConfig, AuditLog};

    let audit = root.join("sibling-audit/events.jsonl");
    service.set_audit_log(AuditLog::new(AuditConfig {
        enabled: true,
        required: true,
        path: audit.clone(),
        hash_chain: true,
    }));
    service.use_provider_settlement_effect_adapter();
    let primary = service
        .session()
        .clients()
        .iter()
        .find(|client| service.session().is_attached_primary(&client.id))
        .unwrap()
        .id
        .clone();
    let pane = service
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
        .enter_or_resume(&pane)
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "complete unaffected sibling")
        .unwrap();
    let task = service
        .pending_agent_provider_tasks()
        .into_iter()
        .find(|task| task.pane_id == pane)
        .unwrap();
    let turn = task.turn_id;
    let agent = AgentId::opaque(task.agent_id).unwrap();
    let prepared = service.prepare_agent_provider_work(&turn).unwrap();
    let prepared = RuntimeSessionService::execute_agent_provider_preparation(prepared).await;
    service.apply_agent_provider_preparation(prepared).unwrap();
    let dispatch = service
        .claim_configured_agent_provider_task(&agent, &turn)
        .unwrap()
        .unwrap();
    let (sender, _receiver) = tokio::sync::mpsc::channel(8);
    let observer = ProviderWireRequestObserver::new(&dispatch.turn.conversation_id, &pane, sender);
    let execution = run_incomplete_fixture(&FinalProvider, &observer, &dispatch, 0, None)
        .await
        .unwrap();
    assert_eq!(
        execution.terminal_state,
        mez_agent::AgentTurnState::Completed
    );
    assert!(
        service
            .apply_agent_provider_completed_event(&agent, &turn, execution)
            .await
            .unwrap()
    );
    let records = std::fs::read_to_string(audit).unwrap();
    assert!(records.lines().any(|line| line.contains("provider_request")
        && line.contains(&turn)
        && line.contains("succeeded")));
    let mut effects = service.drain_provider_settlement_transition().side_effects;
    assert_eq!(
        effects.len(),
        1,
        "only the original sibling bookkeeping offer"
    );
    let work = effects.pop().unwrap();
    assert!(
        matches!(&work, RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == turn && work.bookkeeping_read.is_some())
    );
    (turn, work)
}

/// Exercises repeated iterations of the actual provider loop after its reaper
/// sees the failure, with an already initialized control connection and writer.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_retirement_audit_failure_keeps_driver_and_control_live() {
    Box::pin(qualify_supervised_filesystem_failure(
        SupervisedFailure::Audit,
    ))
    .await;
}

/// The original patch's hook diagnostic refusal must stay local through the
/// actual monitor, reaper, and explicit supervisor shutdown.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_retirement_hook_refusal_keeps_driver_and_control_live() {
    Box::pin(qualify_supervised_filesystem_failure(
        SupervisedFailure::Hook,
    ))
    .await;
}

/// A changed durable prefix must not stop the monitor's shared services or
/// allow the original patch to run again.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_retirement_archive_mismatch_keeps_driver_and_control_live() {
    Box::pin(qualify_supervised_filesystem_failure(
        SupervisedFailure::Archive,
    ))
    .await;
}

/// The supervised writer refuses the original admitted receipt, but the
/// provider driver still reaps that monitor and settles the healthy sibling.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_retirement_archive_writer_refusal_keeps_driver_and_control_live() {
    Box::pin(qualify_supervised_filesystem_failure(
        SupervisedFailure::ArchiveWriter,
    ))
    .await;
}

/// An exact checked archive proposal can be refused before publishing its
/// first receipt. The original joined patch owner sees the refusal, and a
/// replacement writer can settle a fresh independent row without retrying it.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_first_archive_receipt_refusal_reaches_original_owner() {
    Box::pin(qualify_first_archive_receipt_refusal()).await;
}

async fn qualify_first_archive_receipt_refusal() {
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
    let (service, primary) = offline_service_fixture_with_config(|_, _, text| {
        assert!(text.contains("http://127.0.0.1:1/v1"));
        *text = text
            .replace("http://127.0.0.1:1/v1", &format!("http://{address}/v1"))
            .replace(
                "[agents]\n",
                "[agents]\nsession_title_policy=\"first_prompt\"\n",
            );
    });
    let prepared = Box::pin(prepare_fixture_turn(
        service,
        &primary,
        "qualify filesystem root ownership",
    ))
    .await;
    let (root, service, offers, (primary, pane, sibling_conversation)) =
        Box::pin(filesystem_fixture_from_turn(
            prepared,
            1,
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

    // Keep both directory identities stable across the storage gate. The
    // fault below changes the fixture's RAW contents, not its parent.
    std::fs::create_dir_all(store.root().join(".append-receipts")).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let (entered, observe) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    store.gate_conversation_receipt_enumeration_for_tests(&conversation, entered, held);
    let joined = project_joined_native_filesystem_facts(&handle, &producer)
        .await
        .unwrap()
        .unwrap();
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
                primary,
                &pane,
                &sibling_conversation,
                &store,
            ))
            .await,
        )
    } else {
        None
    };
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
    use super::super::request_validation::respond_to_compaction_fixture;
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum SupervisedFailure {
    Audit,
    Hook,
    Archive,
    ArchiveWriter,
}

async fn qualify_supervised_filesystem_failure(fault: SupervisedFailure) {
    use super::super::request_validation::round_trip;
    use crate::control::ControlConnectionState;
    use crate::host::async_runtime::{
        AsyncRuntimeControlConnectionConfig, AsyncRuntimeService, AsyncRuntimeServiceExit,
        AsyncRuntimeSideEffectServiceConfig, build_async_persistence_side_effect_service,
        build_async_runtime_timer_side_effect_service, serve_async_runtime_control_connection_loop,
        supervise_async_runtime_services,
    };
    use tokio::net::UnixStream;

    let (root, mut service, mut offers, (sibling, sibling_work)) = Box::pin(fixture_with_setup(
        1,
        async move |service, root| {
            let sibling = prepare_audited_sibling(service, &root.0).await;
            match fault {
                SupervisedFailure::Hook => service.install_native_patch_hook_refusal_for_tests(),
                SupervisedFailure::Audit => fail_audit_append(service),
                SupervisedFailure::Archive | SupervisedFailure::ArchiveWriter => {}
            }
            sibling
        },
        false,
        false,
    ))
    .await;
    if fault == SupervisedFailure::Hook {
        // The patch already owns its frozen definitions. Keep the short
        // diagnostic publishable but reject the oversized one before append.
        service
            .replace_event_log_for_tests(crate::protocol::event::EventLog::new(100, 512).unwrap());
    }
    let offer = offers.pop().unwrap();
    let attempt = offer.attempt().clone();
    let sibling_store = service.agent_turn_transcript_store(&sibling).unwrap();
    let archive_fault = matches!(
        fault,
        SupervisedFailure::Archive | SupervisedFailure::ArchiveWriter
    );
    let archive = archive_fault.then(|| {
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter_map(|turn| {
                service
                    .agent_turn_transcript_store(&turn.turn_id)
                    .map(|store| (turn.turn_id.clone(), (store, turn.conversation_id.clone())))
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    });
    let (handle, actor) = actor(service);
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
    let before = round_trip(&mut client, r#"{"jsonrpc":"2.0","id":"init","method":"control/initialize","params":{"client_name":"audit-fault","requested_version":2,"requested_role":"primary","client":{"name":"audit-fault","interactive":true,"terminal":{"columns":80,"rows":24,"term":"xterm"}},"authentication":{"mechanism":"peer_credentials"}}}"#).await;
    assert_eq!(before["id"], "init");
    assert!(before.get("error").is_none(), "{before}");

    let changed_archive = if let Some(mut archive) = archive {
        use crate::host::async_runtime::native_filesystem::{
            claim_and_start_native_filesystem_producer, prepare_joined_native_filesystem_archive,
            project_joined_native_filesystem_facts,
        };
        let producer = attempt.root_producer().unwrap();
        let (stop_writer, initial_writer) = writer(handle.clone());
        let ready = tokio::time::timeout(Duration::from_secs(10), async {
            assert!(
                claim_and_start_native_filesystem_producer(handle.clone(), &producer)
                    .await
                    .unwrap()
            );
            if fault == SupervisedFailure::ArchiveWriter {
                assert!(
                    project_joined_native_filesystem_facts(&handle, &producer)
                        .await
                        .unwrap()
                        .is_some()
                );
                let outcome = producer.joined_outcome().unwrap();
                return archive
                    .remove(&outcome.result.identity.turn_id)
                    .expect("original archive target");
            }
            loop {
                if prepare_joined_native_filesystem_archive(&handle, &producer)
                    .await
                    .unwrap()
                    .is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let outcome = producer.joined_outcome().unwrap();
            let turn_id = &outcome.result.identity.turn_id;
            let (store, conversation) = archive.remove(turn_id).expect("original archive target");
            assert_ne!(turn_id, &sibling);
            // Logical acceptance is not proof that the ordered writer has
            // received, written and retired the original append receipt.
            loop {
                match store.inspect(&conversation) {
                    Ok(rows)
                        if rows.iter().any(|row| {
                            row.turn_id == *turn_id
                                && row.role == mez_agent::transcript::TranscriptRole::Tool
                        }) && store.pending_append_receipts().unwrap().is_empty() =>
                    {
                        break (store, conversation);
                    }
                    Ok(_) => {}
                    Err(error)
                        if error.kind()
                            == mez_transcript_store::TranscriptStoreErrorKind::NotFound => {}
                    Err(error) => panic!("inspect original patch archive: {error}"),
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        stop_writer.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(10), initial_writer)
            .await
            .unwrap()
            .unwrap();
        let (store, conversation) =
            ready.expect("the original patch must reach archive preparation");
        assert!(producer.archive_worker().unwrap().is_none());
        assert!(store.pending_append_receipts().unwrap().is_empty());
        let path = store.transcript_path(&conversation).unwrap();
        let mut rows = match store.inspect(&conversation) {
            Ok(rows) => rows,
            Err(error)
                if error.kind() == mez_transcript_store::TranscriptStoreErrorKind::NotFound
                    && fault == SupervisedFailure::ArchiveWriter =>
            {
                Vec::new()
            }
            Err(error) => panic!("inspect original patch archive: {error}"),
        };
        let pending = if fault == SupervisedFailure::ArchiveWriter {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if prepare_joined_native_filesystem_archive(&handle, &producer)
                        .await
                        .unwrap()
                        .is_some()
                    {
                        let pending = store.pending_append_receipts().unwrap();
                        if !pending.is_empty() {
                            break pending;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("original archive receipt was not admitted before writer start")
        } else {
            Vec::new()
        };
        let changed_index = if fault == SupervisedFailure::ArchiveWriter {
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0][0].conversation_id, conversation);
            let index = rows.len();
            rows.extend(pending[0].iter().cloned());
            index
        } else {
            0
        };
        rows[changed_index].created_at_unix_seconds ^= 1;
        let changed: String = rows
            .iter()
            .map(|row| {
                format!(
                    "{}\n",
                    mez_transcript_store::encode_transcript_entry(row).unwrap()
                )
            })
            .collect();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &changed).unwrap();
        Some((store, path, changed, pending))
    } else {
        None
    };

    let retirement = AgentProviderServiceRetirement::new(handle.clone());
    let work = retirement.work();
    let (id, retained) = {
        let mut state = work.state.lock().await;
        let ProviderServiceState {
            workers, owners, ..
        } = &mut *state;
        let task = filesystem_ownership::spawn_filesystem_action_worker(
            workers,
            owners,
            handle.clone(),
            offer,
        )
        .unwrap();
        let retained = worker_ownership::filesystem_recovery_for_tests(owners, task.id()).unwrap();
        (task.id(), retained)
    };
    let (parked, observed) = tokio::sync::oneshot::channel();
    let mut parked = Some(parked);
    let mut first = None;
    let probe = retained.clone();
    let driver_handle = handle.clone();
    let driver_retirement = retirement.clone();
    // Same driver and retirement registration as the production builder;
    // the existing poll callback provides a deterministic test observation.
    let mut provider = AsyncRuntimeService::new_auxiliary("audit-fault-provider", async move {
        let work = driver_retirement.work();
        driver_retirement
            .start_driver(async move {
                run_async_agent_provider_service_owned(
                    &driver_handle,
                    AsyncAgentProviderServiceConfig::new(1).unwrap(),
                    move |polls, state| {
                        if probe.failure_is_retained() {
                            let first = *first.get_or_insert(polls);
                            if polls >= first.saturating_add(2)
                                && let Some(parked) = parked.take()
                            {
                                let _ = parked.send(());
                            }
                        }
                        crate::host::async_runtime::provider::is_terminal_runtime_lifecycle_state(
                            state,
                        )
                    },
                    work,
                )
                .await
            })
            .await?;
        let report = driver_retirement.join_driver().await?;
        Ok(AsyncRuntimeServiceExit::completed(report.executions))
    });
    provider.agent_provider_retirement = Some(retirement);
    let config = AsyncRuntimeSideEffectServiceConfig {
        max_polls: 10_000,
        drain_limit: 64,
        idle_interval: Duration::from_millis(1),
    };
    let persistence = build_async_persistence_side_effect_service(
        "audit-fault-persistence",
        handle.clone(),
        config,
    )
    .unwrap();
    let timer = build_async_runtime_timer_side_effect_service(
        "audit-fault-timer",
        handle.clone(),
        config,
        0,
    )
    .unwrap();
    let primary = AsyncRuntimeService::new("audit-fault-primary", std::future::pending());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut supervision = tokio::spawn(supervise_async_runtime_services(
        vec![provider, persistence, timer, primary],
        async move {
            let _ = stopped.await;
        },
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            result = &mut supervision => panic!("supervision ended before explicit stop: {result:?}"),
            result = observed => result.expect("provider did not complete post-reap polls"),
        }
    })
    .await
    .unwrap();
    assert!(handle.agent_turn_is_running(&sibling).await.unwrap());
    let RuntimeSideEffect::SettleAgentProviderPersistence { work: original } = &sibling_work else {
        panic!("expected the original sibling bookkeeping offer");
    };
    let sibling_conversation = original.turn.conversation_id.clone();
    // Only bookkeeping is released here. The original response and its
    // required audit were accepted before the patch fault; do not re-claim it.
    assert_eq!(
        handle
            .queue_runtime_side_effects(vec![sibling_work])
            .await
            .unwrap(),
        1
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while handle.agent_turn_is_running(&sibling).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("independent sibling must settle while the patch remains parked");
    // The ledger can finish before the ordered writer commits the append.
    let rows = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match sibling_store.inspect(&sibling_conversation) {
                Ok(rows)
                    if rows.iter().any(|row| {
                        row.turn_id == sibling
                            && row.role == mez_agent::transcript::TranscriptRole::Assistant
                            && row.content.contains("healthy sibling completed")
                    }) =>
                {
                    break rows;
                }
                Ok(_) => {}
                Err(error)
                    if error.kind() == mez_transcript_store::TranscriptStoreErrorKind::NotFound => {
                }
                Err(error) => panic!("sibling transcript inspection failed: {error}"),
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the original sibling response must reach its durable transcript");
    assert_eq!(
        rows.iter()
            .filter(
                |row| row.turn_id == sibling && row.content.contains("healthy sibling completed")
            )
            .filter(|row| row.role == mez_agent::transcript::TranscriptRole::Assistant)
            .count(),
        1,
        "the sibling response must be durable before shutdown"
    );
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
    assert!(!supervision.is_finished());
    assert!(
        retained
            .producer()
            .transfer_acknowledgement()
            .unwrap()
            .is_none()
    );

    stop.send(()).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(10), &mut supervision)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    let state = work.state.lock().await;
    assert_eq!(state.owners.len(), 1);
    assert!(
        retained
            .producer()
            .same(&worker_ownership::filesystem_owner_for_tests(&state.owners, id).unwrap())
    );
    drop(state);
    let service = finish(&handle, actor).await;
    assert!(error.message().contains("retains unarchived source"));
    assert_eq!(service.completion_admission_is_inhibited(), !archive_fault);
    assert_eq!(
        service.agent_turn_ledger().turn(&sibling).unwrap().state,
        mez_agent::AgentTurnState::Completed
    );
    assert!(
        retained
            .producer()
            .transfer_acknowledgement()
            .unwrap()
            .is_none()
    );
    // Other operations can also write to this sink; verify this patch's own
    // receipt rather than inferring its outcome from aggregate writer counts.
    let audit = service.filesystem_audit_append_for_tests(&attempt).unwrap();
    if let Some((store, path, changed, pending)) = changed_archive {
        assert_eq!(error.kind(), crate::error::MezErrorKind::Conflict);
        if fault == SupervisedFailure::ArchiveWriter {
            assert!(
                error
                    .message()
                    .contains("transcript receipt conflicts with durable contents")
            );
        } else {
            assert!(error.is_verified_transcript_prefix_mismatch());
        }
        assert_eq!(store.pending_append_receipts().unwrap(), pending);
        assert_eq!(std::fs::read(path).unwrap(), changed.as_bytes());
        let (append, _) = audit.unwrap();
        assert!(matches!(
            append.receipt.unwrap().status(),
            crate::security::audit::AuditAppendStatus::Accepted
        ));
    } else if fault == SupervisedFailure::Hook {
        assert_eq!(error.kind(), crate::error::MezErrorKind::InvalidArgs);
        assert!(
            error
                .message()
                .contains("event payload exceeds configured limit")
        );
        assert!(audit.is_none(), "hook refusal cannot admit patch audit");
        assert_eq!(
            service
                .event_log()
                .unwrap()
                .replay_for(&crate::protocol::event::EventAudience::AllPrimaries)
                .into_iter()
                .filter(|event| event.kind == mez_control_wire::EventKind::HookFailed)
                .count(),
            1,
            "the earlier diagnostic must not be replayed during retirement"
        );
    } else {
        assert_eq!(error.kind(), crate::error::MezErrorKind::Io);
        assert!(
            error
                .message()
                .contains("native filesystem physical audit settlement")
        );
        let (append, deferred) = audit.unwrap();
        assert!(deferred && append.receipt.unwrap().worker_joined());
        assert!(service.has_joined_filesystem_audit_failure(retained.producer()));
    }
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        b"root-0\n"
    );
    assert!(Arc::ptr_eq(
        &retained.producer().joined_outcome().unwrap(),
        &service
            .retained_native_filesystem_outcome(&attempt)
            .unwrap(),
    ));
}

/// Physical patch completion and a joined producer are not archive transfer.
/// Hold the real writer off until an exhausted root observes that distinction.
#[tokio::test(flavor = "current_thread")]
async fn budget_filesystem_remains_charged_until_original_archive_transfer() {
    Box::pin(qualify_budget_filesystem_archive_transfer(
        BudgetFilesystemCase::Complete,
    ))
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn budget_filesystem_failed_observation_still_retires_original_work() {
    Box::pin(qualify_budget_filesystem_archive_transfer(
        BudgetFilesystemCase::ObservationFailure,
    ))
    .await;
}

/// A real destination commit is not a completed move; archive its partial result.
#[tokio::test(flavor = "current_thread")]
async fn budget_filesystem_partial_move_drains_until_original_archive_transfer() {
    Box::pin(qualify_budget_filesystem_archive_transfer(
        BudgetFilesystemCase::PartialMove,
    ))
    .await;
}

/// A failed join cannot turn a confirmed destination into a completed move.
#[tokio::test(flavor = "current_thread")]
async fn budget_filesystem_lost_join_result_archives_uncertainty() {
    Box::pin(qualify_budget_filesystem_archive_transfer(
        BudgetFilesystemCase::LostResult,
    ))
    .await;
}

#[derive(Clone, Copy)]
enum BudgetFilesystemCase {
    Complete,
    ObservationFailure,
    PartialMove,
    LostResult,
}

async fn qualify_budget_filesystem_archive_transfer(case: BudgetFilesystemCase) {
    use crate::host::async_runtime::native_filesystem::{
        retain_joined_native_filesystem_outcome, start_native_filesystem_producer,
        start_native_filesystem_producer_with_endpoint_fault_for_tests,
        transfer_joined_native_filesystem_producer,
    };
    use crate::storage::token_usage::TokenUsageStore;
    use crate::storage::token_usage::budget::operations::BudgetPolicyOperation;
    use crate::storage::token_usage::budget::policy_projection::{
        BudgetConfigPolicy, BudgetPolicyPublication,
    };
    use mez_agent::token_budget::{BudgetLimits, BudgetOverride, BudgetReceiptId, TokenLimit};

    let fail_observation = matches!(case, BudgetFilesystemCase::ObservationFailure);
    let lost_result = matches!(case, BudgetFilesystemCase::LostResult);
    let partial_move = matches!(
        case,
        BudgetFilesystemCase::PartialMove | BudgetFilesystemCase::LostResult
    );
    let (root, service, offers) =
        Box::pin(fixture_with_budget(1, |_| {}, true, partial_move)).await;
    let original = service.agent_turn_ledger().turns().first().unwrap().clone();
    let primary = service
        .session()
        .clients()
        .iter()
        .find(|client| service.session().is_attached_primary(&client.id))
        .unwrap()
        .id
        .clone();
    let store = TokenUsageStore::new(root.0.join("usage.sqlite"));
    let (member, _) = store
        .budget_membership(&original.conversation_id)
        .unwrap()
        .unwrap();
    let policy = BudgetPolicyPublication {
        namespace: member.namespace.clone(),
        id: BudgetReceiptId::new("filesystem-initial-policy").unwrap(),
        expected_revision: 0,
        previous_digest: "a".repeat(64),
        proposed: BudgetConfigPolicy {
            source: "primary".into(),
            digest: "b".repeat(64),
            limits: BudgetLimits {
                input: TokenLimit::Unlimited,
                output: TokenLimit::Unlimited,
            },
        },
        supersedes: None,
    };
    store.begin_budget_policy_publication(&policy).unwrap();
    store
        .reconcile_budget_policy_publication(&policy, &policy.proposed.digest)
        .unwrap();
    let producer = offers[0].attempt().root_producer().unwrap();
    // Until retirement is positively observed, unwinding must not unlink a
    // store a worker can still be using.
    let root = std::mem::ManuallyDrop::new(root);
    let (handle, actor) = actor(service);
    let mut persistence = None;
    use futures_util::FutureExt;
    let probe = std::panic::AssertUnwindSafe(Box::pin(async {
        assert!(
            handle
                .claim_native_filesystem_producer(producer.clone())
                .await?
        );
        let operation = BudgetPolicyOperation {
            id: "filesystem-exhaust-original-root".into(),
            namespace: member.namespace.clone(),
            root: member.root.clone(),
            input: Some(BudgetOverride::Explicit(TokenLimit::Limited(0))),
            output: None,
        };
        tokio::task::spawn_blocking(move || store.commit_budget_policy(&operation))
            .await
            .unwrap()
            .unwrap();
        let started = if partial_move {
            start_native_filesystem_producer_with_endpoint_fault_for_tests(
                handle.clone(),
                &producer,
                lost_result,
            )
            .await?
        } else {
            start_native_filesystem_producer(handle.clone(), &producer).await?
        };
        assert!(started);
        let raw = retain_joined_native_filesystem_outcome(&handle, &producer)
            .await
            .unwrap()
            .unwrap();
        let before = raw.receipts.len();
        if partial_move {
            assert_eq!(
                raw.result.certainty,
                if lost_result {
                    mez_agent::native_action::NativeEffectCertainty::Unknown
                } else {
                    mez_agent::native_action::NativeEffectCertainty::Partial
                }
            );
            assert!(raw.result.confirmed_effects.is_empty());
            assert!(raw.completed_operations.is_empty());
        }
        if fail_observation {
            return Err(crate::error::MezError::invalid_state(
                "injected post-join observation failure",
            ));
        }
        let pending = transfer_joined_native_filesystem_producer(&handle, &producer)
            .await
            .unwrap()
            .is_none()
            && producer.transfer_acknowledgement().unwrap().is_none();
        for _ in 0..2 {
            assert!(
                handle
                    .refresh_completion_budget_activity(&original.turn_id)
                    .await
                    .unwrap()
            );
        }
        let view = handle
            .render_client_view(
                mez_mux::presentation::ClientViewRole::Primary,
                mez_mux::layout::Size::new(160, 60).unwrap(),
                crate::host::terminal::TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        let text: String = view
            .lines
            .join("\n")
            .chars()
            .filter(|ch| !ch.is_whitespace() && *ch != '│')
            .collect();
        let expected = format!(
            "sessiontokenbudgetdraining;root{};originalfilesystemsettlementpending",
            member.root.as_str()
        );
        let pending = pending && text.matches(&expected).count() == 1;
        handle
            .execute_terminal_command(primary, "list-panes".into())
            .await
            .unwrap();
        persistence = Some(writer(handle.clone()));
        let transferred = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(ack) =
                    transfer_joined_native_filesystem_producer(&handle, &producer).await?
                {
                    let repeated =
                        transfer_joined_native_filesystem_producer(&handle, &producer).await?;
                    break crate::error::Result::Ok(
                        ack.acknowledges(&producer)
                            && repeated.is_some_and(|ack| ack.acknowledges(&producer)),
                    );
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        Ok((before, pending, transferred))
    }))
    .catch_unwind()
    .await;
    // The probe may have failed before starting the writer or after handing
    // it an append. Retire the same producer without replaying the patch.
    let (stop, persistence) = persistence.unwrap_or_else(|| writer(handle.clone()));
    let retired = tokio::time::timeout(
        Duration::from_secs(10),
        filesystem_ownership::retire_filesystem_owner(&handle, &producer),
    )
    .await;
    stop.store(true, Ordering::Release);
    let persisted = persistence.await;
    let shutdown = handle.shutdown().await;
    let exit = actor.await;
    let mut exit =
        exit.unwrap_or_else(|error| panic!("fixture retained at {}: {error}", root.0.display()));
    let pane_retired = exit.service.terminate_all_pane_processes();
    assert!(
        matches!(retired, Ok(Ok(())))
            && persisted.is_ok()
            && shutdown.is_ok()
            && pane_retired.is_ok(),
        "fixture retained at {}: producer {retired:?}, writer {persisted:?}, actor {shutdown:?}, pane {pane_retired:?}",
        root.0.display()
    );
    let root = std::mem::ManuallyDrop::into_inner(root);
    let service = exit.service;
    let probe = probe.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    if fail_observation {
        assert_eq!(
            probe.unwrap_err().message(),
            "injected post-join observation failure"
        );
        assert!(
            producer
                .transfer_acknowledgement()
                .unwrap()
                .is_some_and(|ack| ack.acknowledges(&producer))
        );
        assert!(
            service
                .retained_native_filesystem_producer(offers[0].attempt())
                .is_none()
        );
        let path = root.0.clone();
        drop(service);
        drop(root);
        assert!(!path.exists());
        return;
    }
    let (before, pending, transferred) = probe.unwrap();
    assert_eq!(before, 1);
    assert!(
        pending,
        "joining the original patch must not settle its archive"
    );
    assert!(transferred.unwrap().unwrap());
    assert!(
        service
            .retained_native_filesystem_producer(offers[0].attempt())
            .is_none()
    );
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        if partial_move {
            b"new\n".as_slice()
        } else {
            b"root-0\n".as_slice()
        },
    );
    if partial_move {
        assert_eq!(
            std::fs::read(root.0.join("native-files/source")).unwrap(),
            b"old\n"
        );
    }
    let rows = service
        .agent_transcript_store()
        .unwrap()
        .inspect(&original.conversation_id)
        .unwrap();
    let original_results: Vec<_> = rows
        .iter()
        .filter(|row| {
            row.turn_id == original.turn_id
                && row.agent_id == original.agent_id.as_str()
                && row.pane_id == original.pane_id
                && row.role == mez_agent::transcript::TranscriptRole::Tool
                && row.content.contains("confirmed_endpoints")
        })
        .collect();
    assert_eq!(
        original_results.len(),
        1,
        "only the original patch result may appear in the archive"
    );
    let result = &original_results[0].content;
    assert!(result.contains(match case {
        BudgetFilesystemCase::LostResult => "native_patch_unknown",
        BudgetFilesystemCase::PartialMove => "native_patch_partial",
        _ => "Native patch completed; 1 confirmed file endpoint(s).",
    }));
    assert!(result.contains("native-files/f0"));
}

/// A cancelled monitor and cancelled cleanup observer leave actual recovery
/// handles and original producer in the map. Real writer completion permits
/// resumed retirement without dispatching the mutation a second time.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_retains_recovery_across_monitor_and_cleanup_cancellation() {
    let (root, service, offers) = Box::pin(fixture(1)).await;
    let (handle, actor) = actor(service);
    let _ = handle
        .drain_agent_provider_dispatch_side_effects(64)
        .await
        .unwrap();
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    let task = filesystem_ownership::spawn_filesystem_action_worker(
        &mut workers,
        &mut owners,
        handle.clone(),
        offers[0].clone(),
    )
    .unwrap();
    let producer = worker_ownership::filesystem_owner_for_tests(&owners, task.id()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while producer.joined_outcome().is_none() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    let joined = workers.join_next_with_id().await.unwrap();
    record_owned_agent_provider_worker(joined, &handle, &mut report(&handle), &mut owners, &drains)
        .await
        .unwrap();
    assert_eq!(owners.len(), 1);
    let mut failures = ProviderCleanupFailures::default();
    let mut cleanup = Box::pin(retire_agent_provider_workers(
        &mut workers,
        &handle,
        &drains,
        &mut owners,
        &mut failures,
    ));
    assert!(futures_util::poll!(cleanup.as_mut()).is_pending());
    drop(cleanup);
    assert_eq!(owners.len(), 1);
    assert!(producer.transfer_acknowledgement().unwrap().is_none());
    let (stop, persistence) = writer(handle.clone());
    tokio::time::timeout(
        Duration::from_secs(10),
        retire_agent_provider_workers(&mut workers, &handle, &drains, &mut owners, &mut failures),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(owners.is_empty());
    assert!(
        producer
            .transfer_acknowledgement()
            .unwrap()
            .unwrap()
            .acknowledges(&producer)
    );
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        b"root-0\n"
    );
    stop.store(true, Ordering::Release);
    persistence.await.unwrap();
    drop(finish(&handle, actor).await);
}

/// Monitor panic preserves its bounded fatal cause and original owner. Actual
/// native success is adopted once during recovery, never overwritten as cancel.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_monitor_panic_keeps_actual_producer_until_transfer() {
    let (root, service, offers) = Box::pin(fixture(1)).await;
    let (handle, actor) = actor(service);
    let _ = handle
        .drain_agent_provider_dispatch_side_effects(64)
        .await
        .unwrap();
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    let producer = NativeFilesystemProducer::new(offers[0].attempt().clone());
    let executing = producer.clone();
    let context = handle.clone();
    let task = worker_ownership::spawn_owned_filesystem_agent_worker(
        &mut workers,
        &mut owners,
        producer.clone(),
        async move {
            assert!(crate::host::async_runtime::native_filesystem::claim_and_start_native_filesystem_producer(context, &executing).await?);
            executing.observe().await?;
            panic!("private filesystem monitor payload");
        },
    ).unwrap();
    let joined = workers.join_next_with_id().await.unwrap();
    let failure = record_owned_agent_provider_worker(
        joined,
        &handle,
        &mut report(&handle),
        &mut owners,
        &drains,
    )
    .await
    .unwrap_err();
    assert!(
        !failure
            .message()
            .contains("private filesystem monitor payload")
    );
    assert!(
        worker_ownership::filesystem_owner_for_tests(&owners, task.id())
            .unwrap()
            .same(&producer)
    );
    let (stop, persistence) = writer(handle.clone());
    tokio::time::timeout(
        Duration::from_secs(10),
        retire_agent_provider_workers(
            &mut workers,
            &handle,
            &drains,
            &mut owners,
            &mut ProviderCleanupFailures::default(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(owners.is_empty());
    assert!(
        producer
            .transfer_acknowledgement()
            .unwrap()
            .unwrap()
            .acknowledges(&producer)
    );
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        b"root-0\n"
    );
    stop.store(true, Ordering::Release);
    persistence.await.unwrap();
    drop(finish(&handle, actor).await);
}

/// Stop can fence an unpolled offer without an actor reply. A later producer
/// with the same real token cannot resurrect writes. Canonical refusal and
/// original storage accept custody without fabricating a native join.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_preclaim_stop_fences_actor_source_and_retains_metadata() {
    let (root, service, offers) = Box::pin(fixture(1)).await;
    let (handle, actor) = actor(service);
    let _ = handle
        .drain_agent_provider_dispatch_side_effects(64)
        .await
        .unwrap();
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    let task = filesystem_ownership::spawn_filesystem_action_worker(
        &mut workers,
        &mut owners,
        handle.clone(),
        offers[0].clone(),
    )
    .unwrap();
    let producer = worker_ownership::filesystem_owner_for_tests(&owners, task.id()).unwrap();
    producer.close().unwrap();
    let joined = workers.join_next_with_id().await.unwrap();
    record_owned_agent_provider_worker(joined, &handle, &mut report(&handle), &mut owners, &drains)
        .await
        .unwrap();
    let (stop, persistence) = writer(handle.clone());
    retire_agent_provider_workers(
        &mut workers,
        &handle,
        &drains,
        &mut owners,
        &mut ProviderCleanupFailures::default(),
    )
    .await
    .unwrap();
    stop.store(true, Ordering::Release);
    persistence.await.unwrap();
    assert!(owners.is_empty());
    assert!(producer.joined_outcome().is_none());
    assert!(
        producer
            .refusal_acknowledgement()
            .unwrap()
            .unwrap()
            .acknowledges(&producer)
    );
    assert!(producer.transfer_acknowledgement().unwrap().is_none());
    let alias = NativeFilesystemProducer::new(offers[0].attempt().clone());
    assert!(
        handle
            .claim_native_filesystem_producer(alias)
            .await
            .is_err()
    );
    assert!(!root.0.join("native-files/f0").exists());
    drop(finish(&handle, actor).await);
}

/// The supervisor stop prefix remains usable while the driver state mutex is
/// held. Registration racing after stop closes before the first claim gate and
/// does not require access to that async mutex or another actor request.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_stop_is_independent_of_driver_lock_and_fences_late_registration() {
    let (root, service, offers) = Box::pin(fixture(1)).await;
    let (handle, actor) = actor(service);
    let _ = handle
        .drain_agent_provider_dispatch_side_effects(64)
        .await
        .unwrap();
    let retirement = AgentProviderServiceRetirement::new(handle.clone());
    let mut state = retirement.work.state.lock().await;
    retirement.request_stop();
    let ProviderServiceState {
        workers, owners, ..
    } = &mut *state;
    let task = filesystem_ownership::spawn_filesystem_action_worker(
        workers,
        owners,
        handle.clone(),
        offers[0].clone(),
    )
    .unwrap();
    let producer = worker_ownership::filesystem_owner_for_tests(owners, task.id()).unwrap();
    assert!(producer.is_closed().unwrap());
    assert!(!producer.is_claimed().unwrap());
    let alias = NativeFilesystemProducer::new(offers[0].attempt().clone());
    assert!(
        handle
            .claim_native_filesystem_producer(alias)
            .await
            .is_err()
    );
    assert!(!root.0.join("native-files/f0").exists());
    drop(state);
    let (stop, persistence) = writer(handle.clone());
    retirement.retire().await.unwrap();
    stop.store(true, Ordering::Release);
    persistence.await.unwrap();
    assert!(retirement.work.state.lock().await.owners.is_empty());
    assert!(producer.joined_outcome().is_none());
    assert!(
        producer
            .refusal_acknowledgement()
            .unwrap()
            .unwrap()
            .acknowledges(&producer)
    );
    drop(finish(&handle, actor).await);
}

/// The second action can finish before the first. Its cancelled monitor must
/// not block root monitor draining on predecessor publication. All actual joins
/// and fact projection recover concurrently, with every sibling fenced first.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_sibling_recovery_does_not_deadlock_ordered_publication() {
    use crate::host::async_runtime::native_filesystem::execute_for_tests;
    let (root, service, offers) = Box::pin(fixture(2)).await;
    let (handle, actor) = actor(service);
    let _ = handle.recover_native_filesystem_producers().await.unwrap();
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    /// Releases the controlled real blocking worker even on assertion unwind.
    struct Release(std::sync::mpsc::Sender<()>);
    impl Drop for Release {
        /// Unblocks only this worker's owned test checkpoint.
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    let mut ready = Vec::new();
    let mut releases = Vec::new();
    let mut tasks = Vec::new();
    let mut producers = Vec::new();
    for (index, offer) in offers.iter().enumerate() {
        let producer = NativeFilesystemProducer::new(offer.attempt().clone());
        let executing = producer.clone();
        let context = handle.clone();
        let runtime = tokio::runtime::Handle::current();
        let recorder = producer.progress_recorder();
        let (entered, observed) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        ready.push(observed);
        releases.push(Release(release));
        tasks.push(
            worker_ownership::spawn_owned_filesystem_agent_worker(
                &mut workers,
                &mut owners,
                producer.clone(),
                async move {
                    assert!(
                        context
                            .claim_native_filesystem_producer(executing.clone())
                            .await?
                    );
                    assert!(
                        executing
                            .start(move |dispatch| {
                                if index == 0 {
                                    let actual =
                                        execute_for_tests(dispatch, context, runtime, recorder);
                                    entered.send(()).unwrap();
                                    wait.recv().unwrap();
                                    actual
                                } else {
                                    entered.send(()).unwrap();
                                    wait.recv().unwrap();
                                    execute_for_tests(dispatch, context, runtime, recorder)
                                }
                            })
                            .await?
                    );
                    std::future::pending::<Result<AsyncAgentProviderWorkerResult>>().await
                },
            )
            .unwrap(),
        );
        producers.push(producer);
    }
    for observed in ready {
        tokio::time::timeout(Duration::from_secs(10), observed)
            .await
            .unwrap()
            .unwrap();
    }
    owners.filesystem_stops().request_stop();
    assert!(
        producers
            .iter()
            .all(|producer| producer.is_closed().unwrap())
    );
    tasks[1].abort();
    let joined_second = workers.join_next_with_id().await.unwrap();
    // The first native worker still holds its actual result behind the gate.
    // Returning promptly here is essential: recovery must not serially await
    // second-action publication before the first monitor can be retired.
    tokio::time::timeout(
        Duration::from_secs(5),
        record_owned_agent_provider_worker(
            joined_second,
            &handle,
            &mut report(&handle),
            &mut owners,
            &drains,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(owners.len(), 2);
    assert!(!root.0.join("native-files/f1").exists());
    let (stop, persistence) = writer(handle.clone());
    drop(releases);
    tokio::time::timeout(
        Duration::from_secs(10),
        retire_agent_provider_workers(
            &mut workers,
            &handle,
            &drains,
            &mut owners,
            &mut ProviderCleanupFailures::default(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(owners.is_empty());
    assert!(producers.iter().all(|producer| {
        producer
            .transfer_acknowledgement()
            .unwrap()
            .is_some_and(|ack| ack.acknowledges(producer))
    }));
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        b"root-0\n"
    );
    assert!(!root.0.join("native-files/f1").exists());
    stop.store(true, Ordering::Release);
    persistence.await.unwrap();
    drop(finish(&handle, actor).await);
}

/// Missing original delivery is recovered by the sole-driver startup request.
/// A timer cannot duplicate an already offered unclaimed descriptor, and recovery
/// returns the same real source rather than fabricating another transaction.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_recovers_lost_offer_without_timer_duplicate() {
    let (root, service, offers) = Box::pin(fixture(1)).await;
    let (handle, actor) = actor(service);
    handle
        .queue_runtime_side_effects(vec![RuntimeSideEffect::DispatchNativeFilesystemAction {
            offer: offers[0].clone(),
        }])
        .await
        .unwrap();
    let lost = handle
        .drain_agent_provider_dispatch_side_effects(64)
        .await
        .unwrap();
    assert_eq!(
        lost.iter()
            .filter(|effect| matches!(
                effect,
                RuntimeSideEffect::DispatchNativeFilesystemAction { .. }
            ))
            .count(),
        1
    );
    drop(lost);
    assert!(
        handle
            .queue_provider_poll_timer_if_needed(7, 1)
            .await
            .unwrap()
    );
    let timers = handle.drain_timer_side_effects(64).await.unwrap();
    let key = timers
        .into_iter()
        .find_map(|effect| match effect {
            RuntimeSideEffect::ScheduleTimer { key, .. }
                if key.kind == crate::runtime::RuntimeTimerKind::ProviderPoll =>
            {
                Some(key)
            }
            _ => None,
        })
        .unwrap();
    let mut batch = crate::runtime::RuntimeEventBatch::new();
    batch.push(RuntimeEvent::Timer(crate::runtime::TimerEvent {
        key,
        now_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64,
    }));
    handle.submit_runtime_events(batch).await.unwrap();
    assert!(
        !handle
            .drain_agent_provider_dispatch_side_effects(64)
            .await
            .unwrap()
            .iter()
            .any(|effect| matches!(
                effect,
                RuntimeSideEffect::DispatchNativeFilesystemAction { .. }
            ))
    );
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    filesystem_ownership::recover_filesystem_workers(&handle, &mut workers, &mut owners, &drains)
        .await
        .unwrap();
    assert_eq!(owners.len(), 1);
    let id = *owners.keys().next().unwrap();
    let producer = worker_ownership::filesystem_owner_for_tests(&owners, id).unwrap();
    assert_eq!(producer.attempt(), offers[0].attempt());
    let (stop, persistence) = writer(handle.clone());
    let joined = tokio::time::timeout(Duration::from_secs(10), workers.join_next_with_id())
        .await
        .unwrap()
        .unwrap();
    record_owned_agent_provider_worker(joined, &handle, &mut report(&handle), &mut owners, &drains)
        .await
        .unwrap();
    assert!(owners.is_empty());
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        b"root-0\n"
    );
    assert!(
        handle
            .recover_native_filesystem_producers()
            .await
            .unwrap()
            .is_empty()
    );
    stop.store(true, Ordering::Release);
    persistence.await.unwrap();
    drop(finish(&handle, actor).await);
}

/// A replacement observer receives the actual previously registered producer
/// allocation and handle. Even after a lost monitor and stop, it adopts the
/// original real result once; reconstructing a producer would lose this proof.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_recovery_uses_registered_original_worker() {
    use crate::host::async_runtime::native_filesystem::execute_for_tests;
    let (root, service, offers) = Box::pin(fixture(1)).await;
    let (handle, actor) = actor(service);
    let _ = handle.recover_native_filesystem_producers().await.unwrap();
    let mut old_workers = JoinSet::new();
    let mut old_owners = AgentProviderWorkerOwners::default();
    let drains: ProviderObservationDrains = Default::default();
    let producer = NativeFilesystemProducer::new(offers[0].attempt().clone());
    let executing = producer.clone();
    let context = handle.clone();
    let runtime = tokio::runtime::Handle::current();
    let recorder = producer.progress_recorder();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    /// Releases the real result checkpoint even if a later control fails.
    struct Release(std::sync::mpsc::Sender<()>);
    impl Drop for Release {
        /// The exact worker owns this receiver; no unrelated process is signalled.
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    let release = Release(release);
    let old = worker_ownership::spawn_owned_filesystem_agent_worker(
        &mut old_workers,
        &mut old_owners,
        producer.clone(),
        async move {
            assert!(
                context
                    .claim_native_filesystem_producer(executing.clone())
                    .await?
            );
            assert!(
                executing
                    .start(move |dispatch| {
                        let actual = execute_for_tests(dispatch, context, runtime, recorder);
                        entered.send(()).unwrap();
                        wait.recv().unwrap();
                        actual
                    })
                    .await?
            );
            std::future::pending::<Result<AsyncAgentProviderWorkerResult>>().await
        },
    )
    .unwrap();
    ready.await.unwrap();
    old.abort();
    producer.close().unwrap();
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    filesystem_ownership::recover_filesystem_workers(&handle, &mut workers, &mut owners, &drains)
        .await
        .unwrap();
    assert_eq!(owners.len(), 1);
    let recovered =
        worker_ownership::filesystem_owner_for_tests(&owners, *owners.keys().next().unwrap())
            .unwrap();
    assert!(recovered.same(&producer));
    let (stop, persistence) = writer(handle.clone());
    drop(release);
    let joined = tokio::time::timeout(Duration::from_secs(10), workers.join_next_with_id())
        .await
        .unwrap()
        .unwrap();
    record_owned_agent_provider_worker(joined, &handle, &mut report(&handle), &mut owners, &drains)
        .await
        .unwrap();
    assert!(owners.is_empty());
    let old_join = old_workers.join_next_with_id().await.unwrap();
    record_owned_agent_provider_worker(
        old_join,
        &handle,
        &mut report(&handle),
        &mut old_owners,
        &drains,
    )
    .await
    .unwrap();
    assert!(old_owners.is_empty());
    assert!(
        producer
            .transfer_acknowledgement()
            .unwrap()
            .unwrap()
            .acknowledges(&recovered)
    );
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        b"root-0\n"
    );
    stop.store(true, Ordering::Release);
    persistence.await.unwrap();
    drop(finish(&handle, actor).await);
}

/// A genuinely cancelled recovery observer retains its original failure even
/// after another observer completes the exact original transfer. Both normal
/// draining and final retirement must release acknowledged root custody after
/// joining that failed observer, without replaying the committed mutation.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_late_ack_releases_failed_recovery_without_hiding_error() {
    for final_retirement in [false, true] {
        let (root, service, offers) = Box::pin(fixture(1)).await;
        let (handle, actor) = actor(service);
        let mut workers = JoinSet::new();
        let mut owners = AgentProviderWorkerOwners::default();
        let drains: ProviderObservationDrains = Default::default();
        let task = filesystem_ownership::spawn_filesystem_action_worker(
            &mut workers,
            &mut owners,
            handle.clone(),
            offers[0].clone(),
        )
        .unwrap();
        let producer = worker_ownership::filesystem_owner_for_tests(&owners, task.id()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while producer.joined_outcome().is_none() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        let joined = workers.join_next_with_id().await.unwrap();
        record_owned_agent_provider_worker(
            joined,
            &handle,
            &mut report(&handle),
            &mut owners,
            &drains,
        )
        .await
        .unwrap();
        let recovery = worker_ownership::filesystem_recovery_for_tests(&owners, task.id()).unwrap();
        recovery.abort_recovery_for_tests().await;
        let original = recovery.observe_recovery(&handle).await.unwrap_err();
        assert!(original.message().contains("recovery observer failed"));
        assert!(producer.transfer_acknowledgement().unwrap().is_none());
        assert_eq!(owners.len(), 1);
        let (stop, persistence) = writer(handle.clone());
        tokio::time::timeout(
            Duration::from_secs(10),
            filesystem_ownership::retire_filesystem_owner(&handle, &producer),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            producer
                .transfer_acknowledgement()
                .unwrap()
                .unwrap()
                .acknowledges(&producer)
        );
        let error = if final_retirement {
            retire_agent_provider_workers(
                &mut workers,
                &handle,
                &drains,
                &mut owners,
                &mut ProviderCleanupFailures::default(),
            )
            .await
            .unwrap_err()
        } else {
            worker_ownership::drain_filesystem_recoveries(&handle, &mut owners)
                .await
                .unwrap_err()
        };
        assert!(error.message().contains("recovery observer failed"));
        assert!(owners.is_empty());
        assert_eq!(
            std::fs::read(root.0.join("native-files/f0")).unwrap(),
            b"root-0\n"
        );
        stop.store(true, Ordering::Release);
        persistence.await.unwrap();
        drop(finish(&handle, actor).await);
    }
}

/// The real provider builder and supervisor retain filesystem work through
/// cancellation of both the service wrapper and its outer supervision observer.
/// An independently owned real writer isolates provider custody from the pending
/// production persistence shutdown-order change. The actual descriptor result is
/// held after its commit, so stop cannot masquerade as an unexecuted action.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_supervisor_cancellation_retains_actual_driver_and_transfer() {
    use crate::host::async_runtime::native_filesystem::execute_for_tests;
    let (root, runtime_service, offers) = Box::pin(fixture(1)).await;
    let (handle, actor) = actor(runtime_service);
    let service = crate::host::async_runtime::provider::build_async_agent_provider_service(
        "filesystem-root-supervisor",
        handle.clone(),
        AsyncAgentProviderServiceConfig::new(1).unwrap(),
    )
    .unwrap();
    let retirement = service.agent_provider_retirement.as_ref().unwrap().clone();
    let producer = NativeFilesystemProducer::new(offers[0].attempt().clone());
    let executing = producer.clone();
    let context = handle.clone();
    let runtime = tokio::runtime::Handle::current();
    let recorder = producer.progress_recorder();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    /// Always releases this original blocking worker on fixture unwind.
    struct Release(std::sync::mpsc::Sender<()>);
    impl Drop for Release {
        /// No task other than the captured worker receives this signal.
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    let release = Release(release);
    {
        let mut state = retirement.work.state.lock().await;
        let ProviderServiceState {
            workers, owners, ..
        } = &mut *state;
        worker_ownership::spawn_owned_filesystem_agent_worker(
            workers,
            owners,
            producer.clone(),
            async move {
                assert!(
                    context
                        .claim_native_filesystem_producer(executing.clone())
                        .await?
                );
                assert!(
                    executing
                        .start(move |dispatch| {
                            let actual = execute_for_tests(dispatch, context, runtime, recorder);
                            entered.send(()).unwrap();
                            gate.recv().unwrap();
                            actual
                        })
                        .await?
                );
                std::future::pending::<Result<AsyncAgentProviderWorkerResult>>().await
            },
        )
        .unwrap();
    }
    ready.await.unwrap();
    let (stop, persistence) = writer(handle.clone());
    let primary =
        crate::host::async_runtime::AsyncRuntimeService::new("filesystem-primary", async {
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
    tokio::time::timeout(Duration::from_secs(10), async {
        while !retirement.driver_started_for_tests() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    cancel.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !producer.is_closed().unwrap() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut supervision)
            .await
            .is_err()
    );
    supervision.abort();
    assert!(supervision.await.unwrap_err().is_cancelled());
    let mut cleanup = Box::pin(retirement.retire());
    assert!(futures_util::poll!(cleanup.as_mut()).is_pending());
    drop(cleanup);
    assert!(producer.transfer_acknowledgement().unwrap().is_none());
    drop(release);
    tokio::time::timeout(Duration::from_secs(10), retirement.retire())
        .await
        .unwrap()
        .unwrap();
    assert!(retirement.work.state.lock().await.owners.is_empty());
    assert!(
        producer
            .transfer_acknowledgement()
            .unwrap()
            .unwrap()
            .acknowledges(&producer)
    );
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        b"root-0\n"
    );
    stop.store(true, Ordering::Release);
    persistence.await.unwrap();
    drop(finish(&handle, actor).await);
}

/// Real supervised persistence remains available for final original source
/// emitted after native join. A rescue writer only reaps the pre-fix failure;
/// requiring it always fails this test after all genuine workers retire.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_supervised_persistence_outlives_native_producer_retirement() {
    Box::pin(qualify_supervised_filesystem_persistence(
        u64::MAX,
        PersistenceShutdownScenario::Normal,
    ))
    .await;
}

/// Finite normal polling releases the wrapper without terminating its actual
/// writer before held producer retirement creates the original final records.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_finite_persistence_budget_preserves_final_drain() {
    Box::pin(qualify_supervised_filesystem_persistence(
        1,
        PersistenceShutdownScenario::Normal,
    ))
    .await;
}

/// Cancelling supervision and both provider/writer cleanup observers conserves
/// the same actual handles; resumed retirement obtains the original exact ack.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_supervised_persistence_survives_cancelled_cleanup_observers() {
    Box::pin(qualify_supervised_filesystem_persistence(
        u64::MAX,
        PersistenceShutdownScenario::CancelledObservers,
    ))
    .await;
}

/// Actual writer task failure must observe native join, report unavailable
/// original custody without false ack, and allow original-source-only recovery.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_failed_persistence_retains_source_for_replacement_writer() {
    Box::pin(qualify_supervised_filesystem_persistence(
        u64::MAX,
        PersistenceShutdownScenario::WriterFailure,
    ))
    .await;
}

/// Writer failure after finite wrapper completion still requires an actual
/// retained join; readiness alone cannot certify unavailable or successful I/O.
#[tokio::test(flavor = "current_thread")]
async fn filesystem_root_failed_persistence_after_finite_wrapper_remains_observable() {
    Box::pin(qualify_supervised_filesystem_persistence(
        1,
        PersistenceShutdownScenario::WriterFailure,
    ))
    .await;
}

/// Test variation changes only the owned observation/failure boundary.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PersistenceShutdownScenario {
    /// Observe ordinary supervised producer-before-writer retirement.
    Normal,
    /// Drop original outer and cleanup observers, then resume actual joins.
    CancelledObservers,
    /// Cancel the actual writer and recover with its original registered source.
    WriterFailure,
}

/// Shared actual provider/descriptor/writer fixture for five lifetime owners.
async fn qualify_supervised_filesystem_persistence(
    max_polls: u64,
    scenario: PersistenceShutdownScenario,
) {
    use crate::host::async_runtime::native_filesystem::execute_for_tests;
    let (root, runtime_service, offers) = Box::pin(fixture(1)).await;
    let (handle, actor) = actor(runtime_service);
    let service = crate::host::async_runtime::provider::build_async_agent_provider_service(
        "filesystem-root-supervisor",
        handle.clone(),
        AsyncAgentProviderServiceConfig::new(1).unwrap(),
    )
    .unwrap();
    let retirement = service.agent_provider_retirement.as_ref().unwrap().clone();
    let producer = NativeFilesystemProducer::new(offers[0].attempt().clone());
    let executing = producer.clone();
    let context = handle.clone();
    let runtime = tokio::runtime::Handle::current();
    let recorder = producer.progress_recorder();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    /// Always releases this original blocking worker on fixture unwind.
    struct Release(std::sync::mpsc::Sender<()>);
    impl Drop for Release {
        /// No task other than the captured worker receives this signal.
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    let release = Release(release);
    {
        let mut state = retirement.work.state.lock().await;
        let ProviderServiceState {
            workers, owners, ..
        } = &mut *state;
        worker_ownership::spawn_owned_filesystem_agent_worker(
            workers,
            owners,
            producer.clone(),
            async move {
                assert!(
                    context
                        .claim_native_filesystem_producer(executing.clone())
                        .await?
                );
                assert!(
                    executing
                        .start(move |dispatch| {
                            let actual = execute_for_tests(dispatch, context, runtime, recorder);
                            entered.send(()).unwrap();
                            gate.recv().unwrap();
                            actual
                        })
                        .await?
                );
                std::future::pending::<Result<AsyncAgentProviderWorkerResult>>().await
            },
        )
        .unwrap();
    }
    ready.await.unwrap();
    let persistence = crate::host::async_runtime::build_async_persistence_side_effect_service(
        "filesystem-persistence",
        handle.clone(),
        crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
            max_polls,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
    )
    .unwrap();
    let writer_owner = persistence.persistence_retirement.as_ref().unwrap().clone();
    let primary =
        crate::host::async_runtime::AsyncRuntimeService::new("filesystem-primary", async {
            std::future::pending::<()>().await;
            Ok(crate::host::async_runtime::AsyncRuntimeServiceExit::completed(0))
        });
    let (cancel, cancelled) = tokio::sync::oneshot::channel();
    let mut supervision = tokio::spawn(
        crate::host::async_runtime::supervise_async_runtime_services(
            vec![service, persistence, primary],
            async {
                let _ = cancelled.await;
            },
        ),
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while !retirement.driver_started_for_tests() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    cancel.send(()).unwrap();
    if scenario == PersistenceShutdownScenario::WriterFailure {
        writer_owner.abort_driver_for_tests();
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while !producer.is_closed().unwrap() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut supervision)
            .await
            .is_err()
    );
    let stranded = match scenario {
        PersistenceShutdownScenario::CancelledObservers => {
            supervision.abort();
            assert!(supervision.await.unwrap_err().is_cancelled());
            let mut writer_join = Box::pin(writer_owner.retire());
            assert!(futures_util::poll!(writer_join.as_mut()).is_pending());
            drop(writer_join);
            let mut provider_join = Box::pin(retirement.retire());
            assert!(futures_util::poll!(provider_join.as_mut()).is_pending());
            drop(provider_join);
            assert!(producer.transfer_acknowledgement().unwrap().is_none());
            drop(release);
            tokio::time::timeout(Duration::from_secs(10), retirement.retire())
                .await
                .unwrap()
                .unwrap();
            let actual = tokio::time::timeout(Duration::from_secs(10), writer_owner.retire())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(actual.failed, 0);
            assert!(actual.completed > 0);
            false
        }
        PersistenceShutdownScenario::WriterFailure => {
            drop(release);
            let error = tokio::time::timeout(Duration::from_secs(10), &mut supervision)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert!(error.message().contains("persistence"));
            assert!(producer.joined_outcome().is_some());
            assert!(producer.transfer_acknowledgement().unwrap().is_none());
            assert_eq!(retirement.work.state.lock().await.owners.len(), 1);
            // A replacement writer reconciles original claimed source. Recovery
            // receives the ACTUAL registered producer, never reruns the patch.
            let replacement =
                crate::host::async_runtime::provider::build_async_agent_provider_service(
                    "replacement-provider",
                    handle.clone(),
                    AsyncAgentProviderServiceConfig::new(1).unwrap(),
                )
                .unwrap();
            let replacement_writer =
                crate::host::async_runtime::build_async_persistence_side_effect_service(
                    "replacement-persistence",
                    handle.clone(),
                    crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
                        max_polls: u64::MAX,
                        drain_limit: 64,
                        idle_interval: Duration::from_millis(1),
                    },
                )
                .unwrap();
            let primary = crate::host::async_runtime::AsyncRuntimeService::new(
                "replacement-primary",
                async {
                    std::future::pending::<()>().await;
                    Ok(crate::host::async_runtime::AsyncRuntimeServiceExit::completed(0))
                },
            );
            let (cancel, cancelled) = tokio::sync::oneshot::channel();
            let mut recovered = tokio::spawn(
                crate::host::async_runtime::supervise_async_runtime_services(
                    vec![replacement, replacement_writer, primary],
                    async {
                        let _ = cancelled.await;
                    },
                ),
            );
            tokio::select! {
                result = &mut recovered => panic!("replacement exited before transfer: {result:?}"),
                transferred = tokio::time::timeout(Duration::from_secs(10), async {
                    while producer.transfer_acknowledgement().unwrap().is_none() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                }) => {
                    if transferred.is_err() {
                        let metrics = handle.metrics().await.unwrap();
                        panic!("replacement transfer stalled: head={:?}, queue depth={}",
                            metrics.persistence_queue_head, metrics.side_effect_queue_depth);
                    }
                }
            }
            cancel.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(10), recovered)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let mut state = retirement.work.state.lock().await;
            let error = worker_ownership::drain_filesystem_recoveries(&handle, &mut state.owners)
                .await
                .unwrap_err();
            assert!(error.message().contains("persistence driver"));
            false
        }
        PersistenceShutdownScenario::Normal => {
            drop(release);
            let completed = tokio::time::timeout(Duration::from_secs(10), &mut supervision).await;
            let stranded = completed.is_err();
            let result = match completed {
                Ok(result) => result,
                Err(_) => {
                    let (stop, rescue) = writer(handle.clone());
                    let result = tokio::time::timeout(Duration::from_secs(10), &mut supervision)
                        .await
                        .unwrap();
                    stop.store(true, Ordering::Release);
                    rescue.await.unwrap();
                    result
                }
            };
            let report = result.unwrap().unwrap();
            assert!(
                report
                    .services
                    .iter()
                    .find(|service| service.name == "filesystem-persistence")
                    .unwrap()
                    .exit
                    .work_units
                    > 0
            );
            stranded
        }
    };
    assert!(retirement.work.state.lock().await.owners.is_empty());
    assert!(
        producer
            .transfer_acknowledgement()
            .unwrap()
            .unwrap()
            .acknowledges(&producer)
    );
    assert_eq!(
        std::fs::read(root.0.join("native-files/f0")).unwrap(),
        b"root-0\n"
    );
    drop(finish(&handle, actor).await);
    assert!(
        !stranded,
        "supervised persistence stopped before original producer transfer"
    );
}

/// Original queued allocation identity and reference-cycle boundaries.
mod enrollment;
/// Positive no-dispatch canonical and checked-storage handoff.
mod refusal;
