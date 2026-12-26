//! Actual terminal settlement, existing history lane and guarded next iteration.
//! An offline final response requests another goal iteration without native
//! actions or paid inference. Original typed history crosses the real worker.

use super::super::*;
use super::loop_source_admission::Lease;
use super::replay_epoch_publication::setup;
use crate::host::async_runtime::client::{
    queue_independent_title, settle_independent_title_in_fixture,
};
use crate::integrations::agent::provider::ModelProvider;
use crate::runtime::{RuntimeAgentHistoryPreparationDispatch, RuntimeSessionService};
use futures_util::FutureExt;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

struct UnmetGoal(AtomicUsize);
struct RecoveredGoal(AtomicUsize);

impl ModelProvider for RecoveredGoal {
    fn provider_id(&self) -> &str {
        "runtime-batch"
    }

    fn send_request(&self, _: &mez_agent::ModelRequest) -> Result<mez_agent::ModelResponse> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let text = "new work after archive recovery\n[loop goal: met]";
        Ok(mez_agent::ModelResponse {
            provider: "runtime-batch".into(),
            model: "test".into(),
            raw_text: text.into(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "offline successor goal assessment".into(),
                actions: vec![mez_agent::AgentAction {
                    id: "successor-goal-assessment".into(),
                    payload: mez_agent::AgentActionPayload::Say {
                        status: mez_agent::SayStatus::Final,
                        text: text.into(),
                        content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.into(),
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        })
    }
}

impl ModelProvider for UnmetGoal {
    fn provider_id(&self) -> &str {
        "runtime-batch"
    }
    fn send_request(&self, _: &mez_agent::ModelRequest) -> Result<mez_agent::ModelResponse> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(mez_agent::ModelResponse {
            provider: "runtime-batch".into(),
            model: "test".into(),
            raw_text: "one actual completed iteration\n[loop goal: unmet]".into(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "offline goal assessment".into(),
                actions: vec![mez_agent::AgentAction {
                    id: "goal-assessment".into(),
                    payload: mez_agent::AgentActionPayload::Say {
                        status: mez_agent::SayStatus::Final,
                        text: "one actual completed iteration\n[loop goal: unmet]".into(),
                        content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.into(),
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        })
    }
}

/// Only source preparation is async during the deterministic first provider
/// execution. That real terminal cleanup queues the next iteration; it must
/// leave the running slot empty and inference count at one until source ACK.
fn queued(
    probe: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
) -> (
    crate::test_support::replay_epoch::Fixture,
    RuntimeSessionService,
    ClientId,
    String,
) {
    queued_with_policy(probe, false)
}

/// The same actual terminal producer runs against saved and frozen NoStore
/// ownership. NoStore captures before rebinding and never claims durable ACK.
fn queued_with_policy(
    probe: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    ephemeral: bool,
) -> (
    crate::test_support::replay_epoch::Fixture,
    RuntimeSessionService,
    ClientId,
    String,
) {
    queued_with_setup(probe, ephemeral, |_| {})
}

fn queued_with_setup(
    probe: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    ephemeral: bool,
    configure: impl FnOnce(&mut RuntimeSessionService),
) -> (
    crate::test_support::replay_epoch::Fixture,
    RuntimeSessionService,
    ClientId,
    String,
) {
    let (fixture, mut service, primary) = setup();
    configure(&mut service);
    if ephemeral {
        let frozen = service.freeze_agent_replay_history("%1").unwrap().unwrap();
        let target = String::from(mez_agent::ContextBlockOccurrenceId::allocate());
        service
            .bind_ephemeral_replay_history("%1", &target, &frozen, None)
            .unwrap();
    }
    service
        .execute_agent_shell_command(
            &primary,
            "/loop --limit 3 --goal 'finish the objective' inspect exact reuse source",
        )
        .unwrap();
    let predecessor = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .running_turn_id
        .clone()
        .unwrap();
    let profile = service
        .agent_turn_model_profile(&predecessor)
        .unwrap()
        .clone();
    service.use_agent_source_preparation_adapter();
    if let Some((started, release)) = probe {
        service.set_prompt_history_preparation_probe_for_tests(started, release);
    }
    let provider = UnmetGoal(AtomicUsize::new(0));
    let execution = service
        .execute_agent_turn_with_provider(&predecessor, &provider, profile)
        .unwrap();
    assert_eq!(
        execution.terminal_state,
        mez_agent::AgentTurnState::Completed
    );
    assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    assert_eq!(service.agent_loop_state("%1").unwrap().iteration, 2);
    assert!(
        service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .running_turn_id
            .is_none()
    );
    (fixture, service, primary, predecessor)
}

fn take(service: &mut RuntimeSessionService) -> crate::runtime::LoopSourceWork {
    let mut pending = service.take_pending_agent_history_preparations();
    assert_eq!(pending.len(), 1);
    let RuntimeAgentHistoryPreparationDispatch::LoopContinuation(work) = pending.remove(0) else {
        panic!("internal continuation was submitted as a user prompt");
    };
    assert!(service.claim_loop_continuation_source(&work).unwrap());
    work
}

/// Unlike `queued`, terminal persistence is asynchronous before the predecessor
/// completes. Its unchecked snapshot must fence, not destroy, the next iteration.
fn waiting_for_bookkeeping() -> (
    crate::test_support::replay_epoch::Fixture,
    RuntimeSessionService,
    ClientId,
    String,
) {
    let (fixture, mut service, primary, predecessor) = start_bookkeeping_turn();
    finish_bookkeeping_turn(&mut service, &predecessor);
    (fixture, service, primary, predecessor)
}

fn start_bookkeeping_turn() -> (
    crate::test_support::replay_epoch::Fixture,
    RuntimeSessionService,
    ClientId,
    String,
) {
    start_bookkeeping_turn_with_setup(|_, _| {})
}

fn start_bookkeeping_turn_with_setup(
    configure: impl FnOnce(&mut RuntimeSessionService, &std::path::Path),
) -> (
    crate::test_support::replay_epoch::Fixture,
    RuntimeSessionService,
    ClientId,
    String,
) {
    let (fixture, mut service, primary) = setup();
    configure(&mut service, &fixture.root);
    service
        .execute_agent_shell_command(
            &primary,
            "/loop --limit 3 --goal 'finish the objective' retain settled work",
        )
        .unwrap();
    let predecessor = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .running_turn_id
        .clone()
        .unwrap();
    (fixture, service, primary, predecessor)
}

fn finish_bookkeeping_turn(service: &mut RuntimeSessionService, predecessor: &str) {
    let profile = service
        .agent_turn_model_profile(predecessor)
        .unwrap()
        .clone();
    service.use_agent_source_preparation_adapter();
    service.use_transcript_effect_adapter();
    let provider = UnmetGoal(AtomicUsize::new(0));
    service
        .execute_agent_turn_with_provider(predecessor, &provider, profile)
        .unwrap();
    assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    assert!(
        service.agent_loop_state("%1").is_some(),
        "async terminal bookkeeping destroyed the pending loop"
    );
    assert!(
        service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .running_turn_id
            .is_none()
    );
    assert!(service.take_pending_agent_history_preparations().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_waits_for_terminal_bookkeeping() {
    let (_fixture, mut service, primary, predecessor) = waiting_for_bookkeeping();
    assert_eq!(
        service
            .agent_turn_ledger()
            .turn(&predecessor)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Completed
    );
    // A waiting continuation consumes neither source capacity nor another turn.
    let held = (0..8)
        .map(|_| service.reserve_agent_source_preparation().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(service.agent_turn_ledger().turns().len(), 1);
    service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    assert!(service.agent_loop_state("%1").is_none());
    drop(held);
}

/// A real fake-provider iteration stays fenced until the original append is
/// accounted for. Dropping the writer callback must not cause a second append
/// or let a late callback start a second successor.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_recovers_lost_archive_ack() {
    Box::pin(recover_reuse_archive(
        ProviderReadDelivery::Ordinary,
        RecoveryAfterCommit::Continue,
    ))
    .await;
}

/// Expire the real terminal persistence generation before its read can claim.
/// The old descriptor must be inert; the original completed iteration, not a
/// synthetic failed response, must feed the archive and the next iteration.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_recovers_withdrawn_terminal_read() {
    Box::pin(recover_reuse_archive(
        ProviderReadDelivery::Withdrawn,
        RecoveryAfterCommit::Continue,
    ))
    .await;
}

/// The original terminal read finished but its delivery was lost. Expiry must
/// adopt that checked result rather than substitute a failed execution, and its
/// later delivery must not queue another archive or restore the predecessor.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_recovers_returned_terminal_read() {
    Box::pin(recover_reuse_archive(
        ProviderReadDelivery::Returned,
        RecoveryAfterCommit::Continue,
    ))
    .await;
}

/// A receipt for a committed archive that subsequently disappears must not
/// authorize a successor, even if the original success callback arrives late.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_quarantines_missing_committed_archive() {
    Box::pin(recover_reuse_archive(
        ProviderReadDelivery::Ordinary,
        RecoveryAfterCommit::Missing,
    ))
    .await;
}

/// The sibling's checked fork source must reach its original actor-owned
/// budget claim through the ordered writer, not the compatibility drain.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_quarantine_allows_budgeted_sibling_fork() {
    Box::pin(recover_reuse_archive_with_sibling_fork(
        ProviderReadDelivery::Ordinary,
        RecoveryAfterCommit::Missing,
        Some(SiblingFork::Publish),
    ))
    .await;
}

/// Expiry during the original leased write refuses late adoption. Both the
/// issued publication and its compensation leave actor ingress responsive.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_budgeted_sibling_fork_rolls_back_off_actor_after_expiry() {
    Box::pin(recover_reuse_archive_with_sibling_fork(
        ProviderReadDelivery::Ordinary,
        RecoveryAfterCommit::Missing,
        Some(SiblingFork::Expire),
    ))
    .await;
}

/// A failed checked read still settles the original budgeted spawn behind
/// another conversation's quarantine, without reserving a child destination.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_quarantine_allows_budgeted_sibling_fork_read_refusal() {
    Box::pin(recover_reuse_archive_with_sibling_fork(
        ProviderReadDelivery::Ordinary,
        RecoveryAfterCommit::Missing,
        Some(SiblingFork::RefuseRead),
    ))
    .await;
}

/// A task fork must consume an explicit empty projection without trying to
/// acquire its own still-held destination lease during prompt enrollment.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_budgeted_sibling_fork_starts_empty_task() {
    let (fixture, mut service, primary) = setup();
    let (source, _) = queue_independent_title(&mut service, &primary);
    service.use_agent_source_preparation_adapter();
    service.use_transcript_effect_adapter();
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    Box::pin(
        super::replay_epoch_publication::settle_receipt_prerequisite_writes(&mut actor, &source),
    )
    .await;
    Box::pin(offer_budgeted_sibling_fork(
        &mut actor,
        &handle,
        &primary,
        &fixture.root,
        SiblingFork::EmptyTask,
    ))
    .await;
}

/// Stop cancels the waiting successor, not the physical archive obligation.
/// Both a verified receipt and the late original callback leave it cancelled.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_stop_does_not_revive_successor_after_reconciliation() {
    Box::pin(recover_reuse_archive(
        ProviderReadDelivery::Ordinary,
        RecoveryAfterCommit::Stop,
    ))
    .await;
}

/// Expire the original independent reader while it is waiting on a real
/// transcript lease. The timeout must free the shell without rewriting the
/// original archive, and the reader's late error must not reclaim the turn.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_quarantines_issued_terminal_read() {
    Box::pin(recover_reuse_archive(
        ProviderReadDelivery::Issued,
        RecoveryAfterCommit::Continue,
    ))
    .await;
}

/// Hold one real SQLite action at the writer lock, let the original worker
/// commit, then withhold only its result across the original generation's
/// deadline. Neither timeout nor Stop may adopt or repeat the committed action.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_quarantines_committed_sqlite_before_late_delivery() {
    Box::pin(sqlite_at_original_deadline(true, false)).await;
}

/// Replace the shell binding after the original SQLite action committed but
/// before delivering its result. Expiry must deny reuse of the old history,
/// without failing or rebinding the replacement conversation.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_fences_committed_sqlite_after_replacement() {
    Box::pin(sqlite_at_original_deadline(true, true)).await;
}

/// The identical original SQLite descriptor is still unclaimed at timeout.
/// A later delivery must withdraw without opening the database or issuing the
/// mutation. This is not the lost-result case and grants no successor.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_withdraws_unclaimed_sqlite_at_original_deadline() {
    Box::pin(sqlite_at_original_deadline(false, false)).await;
}

/// A queued metadata lookup has not issued an action. Expiring its original
/// offer must release the shell, preserve the archive, and leave late delivery
/// inert while the user starts a fresh conversation on the same pane.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_withdraws_unclaimed_metadata_at_original_deadline() {
    let (fixture, mut service, primary, id) = start_bookkeeping_turn();
    service.use_agent_source_preparation_adapter();
    service.use_transcript_effect_adapter();
    service.enable_runtime_budget_membership_for_tests();
    let turn = service.agent_turn_ledger().turn(&id).unwrap().clone();
    let provider = UnmetGoal(AtomicUsize::new(0));
    let request = crate::integrations::agent::context::assemble_model_request(
        service.agent_turn_model_profile(&id).unwrap(),
        provider.api_compatibility(),
        &turn,
        &service.agent_turn_contexts()[&id],
    )
    .unwrap();
    let action = mez_agent::AgentAction {
        id: "unissued-reuse-lookup".into(),
        payload: mez_agent::AgentActionPayload::ListAgents {
            agent_type: None,
            scope: None,
        },
    };
    let pending = mez_agent::ActionResult::running(&turn, &action, Vec::new(), None);
    let mut response = provider.send_request(&request).unwrap();
    response.action_batch.as_mut().unwrap().actions = vec![action];
    let execution = mez_agent::AgentTurnExecution {
        request,
        response,
        action_results: vec![pending],
        final_turn: false,
        terminal_state: mez_agent::AgentTurnState::Running,
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
    };
    service
        .record_claimed_agent_provider_generation_for_tests(&id, 1)
        .unwrap();
    let (_, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let workers = actor.retain_history_workers_for_tests();
    let before = fixture.store.inspect(&turn.conversation_id).unwrap();
    let mut completion = RuntimeEventBatch::new();
    completion.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
        agent_id: AgentId::opaque(turn.agent_id.clone()).unwrap(),
        turn_id: id.clone(),
        claim_generation: 1,
        execution: Box::new(execution),
    }));
    assert_eq!(
        Box::pin(actor.apply_runtime_event_batch(completion))
            .await
            .unwrap()
            .applied,
        1
    );
    Box::pin(
        super::replay_epoch_publication::settle_receipt_prerequisite_writes(
            &mut actor,
            &turn.conversation_id,
        ),
    )
    .await;
    let Some((RuntimeSideEffect::SettleAgentProviderPersistence { work }, None)) = actor
        .drain_persistence_attempts(1, false, true)
        .unwrap()
        .pop()
    else {
        panic!("original budgeted lookup must be offered");
    };
    assert!(work.is_metadata_phase() && work.issuance.local_metadata_route().is_some());
    assert!(work.issuance.unclaimed());
    let (key, deadline) = actor
        .drain_timer_side_effects(128)
        .unwrap()
        .into_iter()
        .find_map(|effect| match effect {
            RuntimeSideEffect::ScheduleTimerAt { key, deadline }
                if key.kind == RuntimeTimerKind::ProviderPersistence
                    && key.owner_id == id
                    && key.generation == work.generation =>
            {
                Some((key, deadline))
            }
            _ => None,
        })
        .expect("original lookup deadline");
    assert!(expire_original_sqlite_timer(&mut actor, key, deadline).await);
    assert!(work.issuance.withdrawn());
    assert!(actor.service.agent_loop_state("%1").is_none());
    assert!(
        actor
            .service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .running_turn_id
            .is_none()
    );
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
    assert_eq!(
        actor.service.agent_turn_ledger().turn(&id).unwrap().state,
        mez_agent::AgentTurnState::Failed
    );
    assert!(actor.service.check_agent_history_admission("%1").is_ok());
    assert!(actor.service.claim_bookkeeping_candidates().is_empty());
    let (reply, prepared) = tokio::sync::oneshot::channel();
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::PrepareBudgetPersistenceClaim { work, reply }),
    )
    .await;
    assert!(matches!(
        prepared.await.unwrap(),
        crate::runtime::RuntimeBudgetNativeClaimPreparation::Refused
    ));
    actor
        .service
        .execute_agent_shell_command(&primary, "/new")
        .unwrap();
    assert_ne!(
        actor
            .service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .session_id,
        turn.conversation_id
    );
    assert_eq!(
        fixture.store.inspect(&turn.conversation_id).unwrap(),
        before
    );
    workers.join().await.unwrap();
}

async fn sqlite_at_original_deadline(commit: bool, replace: bool) {
    const CONTENT: &str = "Original SQLite mutation from timed-out reuse iteration.";
    let (fixture, mut service, primary, predecessor) =
        start_bookkeeping_turn_with_setup(|service, root| {
            service.set_config_root(root.to_path_buf());
            let mut layers = service.config_layers().to_vec();
            layers[0].text.push_str("\n[memory]\nenabled=true\n");
            service.replace_config_layers(layers).unwrap();
            service.set_pane_approval_policy_override(
                "%1",
                Some(mez_agent::ApprovalPolicy::AutoAllow),
            );
        });
    let turn = service
        .agent_turn_ledger()
        .turn(&predecessor)
        .unwrap()
        .clone();
    let profile = service.agent_turn_model_profile(&predecessor).unwrap();
    let provider = UnmetGoal(AtomicUsize::new(0));
    let request = crate::integrations::agent::context::assemble_model_request(
        profile,
        provider.api_compatibility(),
        &turn,
        &service.agent_turn_contexts()[&predecessor],
    )
    .unwrap();
    let mut response = provider.send_request(&request).unwrap();
    let batch = response.action_batch.as_mut().unwrap();
    let say = mez_agent::ActionResult::succeeded(
        &turn,
        &batch.actions[0],
        vec![response.raw_text.clone()],
        None,
    );
    let memory = mez_agent::AgentAction {
        id: "original-sqlite-mutation".into(),
        payload: mez_agent::AgentActionPayload::MemoryStore {
            kind: "fact".into(),
            priority: Some(50),
            scope: Some("global".into()),
            keywords: vec!["reuse-timeout-fixture".into()],
            content: CONTENT.into(),
            expires_in_days: Some(1),
        },
    };
    let pending = mez_agent::ActionResult::running(&turn, &memory, Vec::new(), None);
    batch.actions.push(memory);
    let mut action_results = vec![say, pending];
    if commit {
        let target = service.message_service_mut().register_agent(
            None,
            None,
            "reuse-timeout-target",
            vec![],
        );
        service
            .message_service_mut()
            .subscribe(&target.agent_id)
            .unwrap();
        let send = mez_agent::AgentAction {
            id: "original-stored-send".into(),
            payload: mez_agent::AgentActionPayload::SendMessage {
                expect_reply: false,
                recipient: format!("agent:{}", target.agent_id),
                scope: Some("session".into()),
                content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.into(),
                payload: "Original stored prefix for the SQLite timeout".into(),
                correlation_id: None,
            },
        };
        action_results.insert(
            1,
            mez_agent::ActionResult::running(&turn, &send, Vec::new(), None),
        );
        batch.actions.insert(1, send);
    }
    let execution = mez_agent::AgentTurnExecution {
        request,
        response,
        action_results,
        final_turn: true,
        terminal_state: mez_agent::AgentTurnState::Running,
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
    };
    service
        .record_claimed_agent_provider_generation_for_tests(&predecessor, 1)
        .unwrap();
    let (_, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let workers = actor.retain_history_workers_for_tests();
    Box::pin(
        super::replay_epoch_publication::settle_receipt_prerequisite_writes(
            &mut actor,
            &turn.conversation_id,
        ),
    )
    .await;
    if commit {
        let root = crate::host::async_runtime::mmp_custody::MmpCustodyRoot::open(
            fixture.root.join("reuse-stored-prefix"),
            "reuse-stored-prefix".into(),
            Default::default(),
            tokio::runtime::Handle::current(),
        );
        root.observe().await.unwrap();
        actor.register_message_custody(root).unwrap();
        actor
            .enable_message_payload_spill(Default::default())
            .unwrap();
        actor.poll_message_custody_for_tests();
        actor.observe_message_custody_for_tests().await.unwrap();
    }
    let mut completion = RuntimeEventBatch::new();
    completion.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
        agent_id: AgentId::opaque(turn.agent_id.clone()).unwrap(),
        turn_id: predecessor.clone(),
        claim_generation: 1,
        execution: Box::new(execution),
    }));
    assert_eq!(
        Box::pin(actor.apply_runtime_event_batch(completion))
            .await
            .unwrap()
            .applied,
        1
    );
    if commit {
        assert!(
            actor
                .service
                .completion_source_group_for_tests(&predecessor)
                .is_some()
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            actor.pump_message_custody_for_crash_test();
            actor.observe_message_custody_for_tests().await.unwrap();
        })
        .await
        .expect("original message custody observation");
        assert!(actor.service.pending_stored_message_actions().is_empty());
    }
    let before = fixture.store.inspect(&turn.conversation_id).unwrap();
    Box::pin(super::replay_epoch_publication::settle_replay_prerequisite_writes(&mut actor)).await;
    let (key, deadline) = actor
        .drain_timer_side_effects(128)
        .unwrap()
        .into_iter()
        .find_map(|effect| match effect {
            RuntimeSideEffect::ScheduleTimerAt { key, deadline }
                if key.kind == RuntimeTimerKind::ProviderPersistence
                    && key.owner_id == predecessor =>
            {
                Some((key, deadline))
            }
            _ => None,
        })
        .expect("original persistence deadline");
    let mut offers = actor
        .drain_persistence_attempts(128, false, true)
        .unwrap()
        .into_iter()
        .filter_map(|(effect, _)| match effect {
            RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
            _ => None,
        });
    let work = offers.next().expect("original SQLite worker offer");
    assert!(offers.next().is_none());
    assert_eq!(work.generation, key.generation);
    assert_eq!(work.turn.turn_id, predecessor);
    assert!(work.fork_read.is_none() && work.bookkeeping_read.is_none());
    let group = commit.then(|| {
        let send = &work.execution.action_results[1];
        assert_eq!(send.action_id, "original-stored-send");
        let canonical = actor.service.agent_turn_executions()[&predecessor].clone();
        assert_eq!(
            canonical.action_results[1].status,
            mez_agent::ActionStatus::Running
        );
        let (_, group) = actor
            .service
            .completion_source_group_for_tests(&predecessor)
            .unwrap();
        (group, canonical)
    });
    let path = fixture.root.join("memory.sqlite");
    assert_eq!(work.memory_store.as_ref().unwrap().path(), path);
    if !commit {
        assert!(work.issuance.unclaimed());
        assert!(!path.exists());
        assert!(expire_original_sqlite_timer(&mut actor, key, deadline).await);
        assert!(work.issuance.withdrawn());
        let withdrawn = crate::runtime::execute_agent_provider_persistence_work(*work).unwrap();
        assert!(withdrawn.withdrawn_delivery);
        assert!(withdrawn.memory_results.is_empty() && withdrawn.issue_results.is_empty());
        assert!(!path.exists());
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
        assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
        assert_eq!(
            actor
                .service
                .agent_turn_ledger()
                .turn(&predecessor)
                .unwrap()
                .state,
            mez_agent::AgentTurnState::Failed
        );
        assert!(
            actor
                .service
                .agent_shell_store()
                .get("%1")
                .unwrap()
                .running_turn_id
                .is_none()
        );
        assert!(
            actor
                .service
                .bookkeeping_failure_for_tests(&turn.conversation_id)
                .is_none()
        );
        assert_eq!(
            fixture.store.inspect(&turn.conversation_id).unwrap(),
            before
        );
        assert!(actor.service.agent_loop_state("%1").is_none());
        assert!(
            actor
                .service
                .take_pending_agent_history_preparations()
                .is_empty()
        );
        workers.join().await.unwrap();
        return;
    }
    let lock = rusqlite::Connection::open(&path).unwrap();
    lock.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;")
        .unwrap();
    let (contended, observed) = tokio::sync::oneshot::channel();
    let (resume, release) = std::sync::mpsc::channel();
    work.issuance
        .gate_memory_contention_for_tests(crate::storage::memory::MemoryContentionGate {
            contended,
            release,
        });
    let issuance = work.issuance.clone();
    let worker = tokio::spawn(
        crate::host::async_runtime::side_effects::settle_agent_provider_persistence(work),
    );
    tokio::time::timeout(Duration::from_secs(5), observed)
        .await
        .unwrap()
        .unwrap();
    assert!(issuance.claimed());
    assert!(
        issuance
            .timeout_progress()
            .starts_with("stage=worker_running ")
    );
    lock.execute_batch("ROLLBACK;").unwrap();
    drop(lock);
    resume.send(()).unwrap();
    // Keep the completed, genuine outcome in this delivery slot. An independent
    // connection proves the mutation committed *before* the timer is fired.
    let outcome = worker.await.unwrap().unwrap().unwrap();
    let durable =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let read_rows = || {
        let mut statement = durable
            .prepare("SELECT content FROM memory_records")
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let expected = [format!("{CONTENT}\n\nKeywords: reuse-timeout-fixture")];
    assert_eq!(read_rows(), expected);
    assert!(outcome.execution_failure.is_none());
    assert_eq!(outcome.memory_results.len(), 1);
    assert_eq!(
        outcome.memory_results[0].1.action_id,
        "original-sqlite-mutation"
    );
    assert_eq!(
        outcome.memory_results[0].1.status,
        mez_agent::ActionStatus::Succeeded
    );
    assert!(outcome.issue_results.is_empty());
    assert!(
        issuance
            .timeout_progress()
            .starts_with("stage=awaiting_actor ")
    );
    if replace {
        let shell = actor.service.agent_shell_store_mut();
        shell.remove_session("%1").unwrap();
        let replacement = shell.enter_or_resume("%1").unwrap().session_id.clone();
        assert_ne!(replacement, turn.conversation_id);
        assert!(!expire_original_sqlite_timer(&mut actor, key, deadline).await);
        assert!(
            actor
                .service
                .bookkeeping_failure_for_tests(&turn.conversation_id)
                .is_some()
        );
        assert!(actor.service.check_agent_history_admission("%1").is_ok());
        for _ in 0..2 {
            assert!(
                !Box::pin(actor.apply_runtime_agent_provider_event(
                    AgentProviderEvent::PersistenceSettled {
                        outcome: Box::new(outcome.clone())
                    },
                ))
                .await
                .unwrap()
                .applied
            );
        }
        let shell = actor.service.agent_shell_store().get("%1").unwrap();
        assert_eq!(shell.session_id, replacement);
        assert!(shell.running_turn_id.is_none());
        assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
        assert_eq!(
            actor
                .service
                .agent_turn_ledger()
                .turn(&predecessor)
                .unwrap()
                .state,
            mez_agent::AgentTurnState::Interrupted
        );
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
        assert_eq!(read_rows(), expected);
        assert_eq!(
            fixture.store.inspect(&turn.conversation_id).unwrap(),
            before
        );
        workers.join().await.unwrap();
        return;
    }
    assert!(expire_original_sqlite_timer(&mut actor, key, deadline).await);
    let (group, canonical) = group.unwrap();
    let (retained, _, cause) = actor
        .service
        .original_completion_source_for_tests(&predecessor, &group)
        .expect("negative retirement must keep the original execution and context");
    assert_eq!(retained, canonical);
    assert!(cause.unwrap().message().contains("persistence_timeout"));
    let evidence = actor.service.completion_evidence_for_tests(&predecessor);
    assert_eq!(
        evidence["completion_settlement"]["task_result_milestone"],
        "Accepted"
    );
    assert_eq!(
        evidence["completion_settlement"]["scheduler_milestone"],
        "Accepted"
    );
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&predecessor)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Failed
    );
    // Assert actual shell release before Stop has any opportunity to clear it.
    assert!(
        actor
            .service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .running_turn_id
            .is_none()
    );
    assert!(actor.service.agent_loop_state("%1").is_none());
    assert!(actor.service.check_agent_history_admission("%1").is_err());
    actor
        .service
        .execute_terminal_command(&primary, "list-panes")
        .unwrap();
    actor
        .service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    for _ in 0..2 {
        assert!(
            !Box::pin(actor.apply_runtime_agent_provider_event(
                AgentProviderEvent::PersistenceSettled {
                    outcome: Box::new(outcome.clone())
                },
            ))
            .await
            .unwrap()
            .applied
        );
        assert!(
            actor
                .service
                .retained_persistence_outcome_matches_for_tests(&outcome)
        );
    }
    assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    assert_eq!(read_rows(), expected);
    assert_eq!(
        fixture.store.inspect(&turn.conversation_id).unwrap(),
        before
    );
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
    assert!(actor.service.claim_bookkeeping_candidates().is_empty());
    assert!(
        actor
            .service
            .take_pending_agent_history_preparations()
            .is_empty()
    );
    workers.join().await.unwrap();
}

/// Delivers the scheduled generation at its captured deadline without sleeping
/// through the production timeout or minting a new deadline.
async fn expire_original_sqlite_timer(
    actor: &mut AsyncRuntimeSessionActor,
    key: RuntimeTimerKey,
    deadline: tokio::time::Instant,
) -> bool {
    tokio::time::pause();
    tokio::time::advance(deadline.saturating_duration_since(tokio::time::Instant::now())).await;
    let result = actor.apply_runtime_timer_event(TimerEvent { key, now_ms: 1 });
    tokio::time::resume();
    result.unwrap().applied
}

/// A valid nonempty archive is not enough when its committed frontier falls
/// short of the captured history. Pre-claim withdrawal must preserve that
/// same frontier, not recapture the shorter archive as an admissible source.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_refuses_a_shortened_nonempty_archive() {
    for delivery in [
        ProviderReadDelivery::Ordinary,
        ProviderReadDelivery::Withdrawn,
    ] {
        Box::pin(recover_reuse_archive(
            delivery,
            RecoveryAfterCommit::ShortPrefix,
        ))
        .await;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProviderReadDelivery {
    Ordinary,
    Withdrawn,
    Returned,
    Issued,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryAfterCommit {
    Continue,
    Missing,
    Stop,
    ShortPrefix,
}

async fn recover_reuse_archive(delivery: ProviderReadDelivery, after_commit: RecoveryAfterCommit) {
    Box::pin(recover_reuse_archive_with_sibling_fork(
        delivery,
        after_commit,
        None,
    ))
    .await;
}

async fn recover_reuse_archive_with_sibling_fork(
    delivery: ProviderReadDelivery,
    after_commit: RecoveryAfterCommit,
    sibling_fork: Option<SiblingFork>,
) {
    let (fixture, mut service, primary, predecessor) = start_bookkeeping_turn();
    let conversation = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let short_prefix = if after_commit == RecoveryAfterCommit::ShortPrefix {
        let row = mez_agent::TranscriptEntry {
            conversation_id: conversation.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::TranscriptRole::User,
            turn_id: "earlier-turn".into(),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: "Surviving committed prefix".into(),
        };
        fixture.store.append(&row).unwrap();
        let existing = fixture.store.inspect(&conversation).unwrap();
        assert_eq!(existing, [row]);
        // Model one previously admitted row whose durable frame is gone.
        // Keep the actual remaining archive valid so absence is not the error.
        service
            .agent_shell_store_mut()
            .record_transcript_entries("%1", 2)
            .unwrap();
        Some(existing)
    } else {
        None
    };
    if delivery == ProviderReadDelivery::Ordinary {
        finish_bookkeeping_turn(&mut service, &predecessor);
    }
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let workers = actor.retain_history_workers_for_tests();
    if delivery != ProviderReadDelivery::Ordinary {
        let turn = actor
            .service
            .agent_turn_ledger()
            .turn(&predecessor)
            .unwrap()
            .clone();
        let profile = actor
            .service
            .agent_turn_model_profile(&predecessor)
            .unwrap()
            .clone();
        let provider = UnmetGoal(AtomicUsize::new(0));
        let request = crate::integrations::agent::context::assemble_model_request(
            &profile,
            provider.api_compatibility(),
            &turn,
            &actor.service.agent_turn_contexts()[&predecessor],
        )
        .unwrap();
        let response = provider.send_request(&request).unwrap();
        let action = &response.action_batch.as_ref().unwrap().actions[0];
        let result = mez_agent::ActionResult::succeeded(
            &turn,
            action,
            vec![response.raw_text.clone()],
            None,
        );
        let execution = mez_agent::AgentTurnExecution {
            request,
            response,
            action_results: vec![result],
            final_turn: true,
            terminal_state: mez_agent::AgentTurnState::Completed,
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: Default::default(),
        };
        actor
            .service
            .record_claimed_agent_provider_generation_for_tests(&predecessor, 1)
            .unwrap();
        let mut completion = RuntimeEventBatch::new();
        completion.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
            agent_id: AgentId::opaque(turn.agent_id).unwrap(),
            turn_id: predecessor.clone(),
            claim_generation: 1,
            execution: Box::new(execution),
        }));
        assert_eq!(
            Box::pin(actor.apply_runtime_event_batch(completion))
                .await
                .unwrap()
                .applied,
            1
        );
        let work = actor
            .side_effect_routes
            .inspect_queued_persistence_for_tests(128)
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::SettleAgentProviderPersistence { work }
                    if work.turn.turn_id == predecessor =>
                {
                    Some(work)
                }
                _ => None,
            })
            .expect("original terminal read was queued");
        assert!(work.issuance.unclaimed());
        let key = RuntimeTimerKey::new(
            RuntimeTimerKind::ProviderPersistence,
            &predecessor,
            work.generation,
        );
        let issued = if delivery == ProviderReadDelivery::Issued {
            let before = fixture.store.inspect(&conversation).unwrap();
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(
                    fixture
                        .store
                        .root()
                        .join(".conversation-locks")
                        .join(format!("{conversation}.lock")),
                )
                .unwrap();
            rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
            let (reply, received) = tokio::sync::oneshot::channel();
            Box::pin(actor.handle_request(AsyncRuntimeRequest::TakeProviderBookkeeping { reply }))
                .await;
            let original = received.await.unwrap().expect("independent reader offer");
            assert_eq!(original.issuance, work.issuance);
            let contention = fixture
                .store
                .observe_fork_lock_contention_for_tests(&conversation);
            let worker = tokio::task::spawn_blocking(move || {
                crate::runtime::execute_agent_provider_persistence_work(*original)
            });
            tokio::task::spawn_blocking(move || contention.recv_timeout(Duration::from_secs(5)))
                .await
                .unwrap()
                .unwrap();
            assert!(
                work.issuance
                    .timeout_progress()
                    .starts_with("stage=worker_running ")
            );
            assert!(!worker.is_finished());
            Some((lock, worker, before))
        } else {
            None
        };
        let returned = (delivery == ProviderReadDelivery::Returned).then(|| {
            let outcome =
                crate::runtime::execute_agent_provider_persistence_work(*work.clone()).unwrap();
            assert!(!outcome.withdrawn_delivery && outcome.bookkeeping_history.is_some());
            outcome
        });
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(121)).await;
        assert!(
            actor
                .apply_runtime_timer_event(TimerEvent { key, now_ms: 1 })
                .unwrap()
                .applied
        );
        tokio::time::resume();
        if let Some((lock, mut worker, before)) = issued {
            let joined = tokio::time::timeout(Duration::from_secs(5), &mut worker).await;
            drop(lock);
            let error = match joined {
                Ok(result) => result.unwrap().unwrap_err(),
                Err(timeout) => {
                    let _ = worker.await;
                    panic!("reader did not retire while the original lease was held: {timeout}");
                }
            };
            assert!(
                error
                    .message()
                    .contains("cancelled while waiting for the transcript lock")
            );
            assert_eq!(provider.0.load(Ordering::SeqCst), 1);
            assert_eq!(
                actor
                    .service
                    .agent_turn_ledger()
                    .turn(&predecessor)
                    .unwrap()
                    .state,
                mez_agent::AgentTurnState::Failed
            );
            assert!(
                actor
                    .service
                    .agent_shell_store()
                    .get("%1")
                    .unwrap()
                    .running_turn_id
                    .is_none()
            );
            assert!(actor.service.agent_loop_state("%1").is_none());
            assert!(actor.service.check_agent_history_admission("%1").is_err());
            assert!(actor.service.claim_bookkeeping_candidates().is_empty());
            actor
                .service
                .execute_agent_shell_command(&primary, "/stop")
                .unwrap();
            assert!(
                !Box::pin(actor.apply_runtime_agent_provider_event(
                    AgentProviderEvent::PersistenceFailed {
                        turn_id: predecessor.clone(),
                        generation: work.generation,
                        provider_id: work.provider_id.clone(),
                        kind: "persistence".into(),
                        message: error.message().into(),
                    }
                ))
                .await
                .unwrap()
                .applied
            );
            assert_eq!(fixture.store.inspect(&conversation).unwrap(), before);
            assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
            assert!(
                actor
                    .service
                    .take_pending_agent_history_preparations()
                    .is_empty()
            );
            workers.join().await.unwrap();
            return;
        }
        if let Some(outcome) = returned {
            assert!(
                !Box::pin(actor.apply_runtime_agent_provider_event(
                    AgentProviderEvent::PersistenceSettled {
                        outcome: Box::new(outcome)
                    },
                ))
                .await
                .unwrap()
                .applied
            );
            actor.queue_fitting_deferred_service_side_effects().unwrap();
            let _ = actor.start_transcript_receipt_admission(
                0,
                super::super::TranscriptReceiptReply::Startup,
            );
        } else {
            let withdrawn = crate::runtime::execute_agent_provider_persistence_work(*work).unwrap();
            assert!(withdrawn.withdrawn_delivery);
        }
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            actor
                .service
                .agent_turn_ledger()
                .turn(&predecessor)
                .unwrap()
                .state,
            mez_agent::AgentTurnState::Completed
        );
    }
    let pending_receipt = if delivery == ProviderReadDelivery::Ordinary
        && after_commit == RecoveryAfterCommit::Continue
    {
        let before = fixture.store.inspect(&conversation).unwrap();
        let (release, predecessor) = tokio::sync::oneshot::channel();
        actor.transcript_receipt_predecessor = Some(predecessor);
        Some((release, before))
    } else {
        None
    };
    if delivery != ProviderReadDelivery::Returned {
        let work = actor.service.claim_bookkeeping_candidates().pop().unwrap();
        let history = work.execute();
        if short_prefix.is_some() {
            assert!(
                history
                    .as_ref()
                    .unwrap_err()
                    .message()
                    .contains("prefix is missing or shortened")
            );
        }
        Box::pin(
            actor.handle_request(AsyncRuntimeRequest::CompleteBookkeepingCandidate {
                work,
                history,
            }),
        )
        .await;
    }
    if let Some(short_prefix) = short_prefix {
        assert!(actor.service.agent_loop_state("%1").is_none());
        assert!(actor.service.check_agent_history_admission("%1").is_err());
        assert!(
            actor
                .service
                .take_pending_agent_history_preparations()
                .is_empty()
        );
        assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
        assert!(actor.drain_parallel_append().unwrap().is_empty());
        assert_eq!(fixture.store.inspect(&conversation).unwrap(), short_prefix);
        workers.join().await.unwrap();
        return;
    }
    assert!(actor.service.check_agent_history_admission("%1").is_err());
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
    super::replay_epoch_publication::settle_receipt_prerequisite_writes(&mut actor, &conversation)
        .await;
    if let Some((release, before)) = pending_receipt {
        assert!(actor.transcript_receipt_predecessor.is_none());
        assert!(actor.drain_parallel_append().unwrap().is_empty());
        assert_eq!(fixture.store.inspect(&conversation).unwrap(), before);
        assert!(actor.service.check_agent_history_admission("%1").is_err());
        assert!(
            actor
                .service
                .take_pending_agent_history_preparations()
                .is_empty()
        );
        assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
        release.send(()).unwrap();
    }
    let completion = super::completion_source_handoff::next_completion(&mut actor).await;
    assert!(
        matches!(&completion, AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. }
        if !results.is_empty() && results.iter().all(|(_, result)| result.is_ok()))
    );
    Box::pin(actor.handle_request(completion)).await;
    let (effect, attempt) = actor.drain_parallel_append().unwrap().pop().unwrap();
    let RuntimeSideEffect::PersistTranscriptEntries { store, path, batch } = effect else {
        panic!("expected the exact terminal append");
    };
    let before = store.inspect(&conversation).unwrap();
    let late = Box::pin(
        crate::host::async_runtime::side_effects::execute_ordinary_append(
            store.clone(),
            path.clone(),
            batch.clone(),
            attempt,
        ),
    )
    .await;
    assert!(
        matches!(&late, PersistenceEvent::TranscriptClaim { outcome, .. }
        if matches!(outcome.as_ref(), PersistenceEvent::TranscriptCompleted { .. }))
    );
    let committed = store.inspect(&conversation).unwrap();
    assert_eq!(&committed[..before.len()], &before);
    assert_eq!(&committed[before.len()..], batch.entries());
    assert!(batch.entries().iter().any(|row| row.turn_id == predecessor));
    assert!(actor.service.check_agent_history_admission("%1").is_err());
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
    match after_commit {
        RecoveryAfterCommit::Continue => {}
        RecoveryAfterCommit::Missing => {
            // Admit a real follow-on journal while the original RAW callback
            // is still owed. It must never receive its own append offer.
            let mut follower = committed.last().unwrap().clone();
            follower.sequence += 1;
            follower.content = "unoffered follower behind the original claim".into();
            let follower =
                crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![follower])
                    .unwrap();
            let (reply, admitted) = tokio::sync::oneshot::channel();
            Box::pin(
                actor.handle_request(AsyncRuntimeRequest::QueueRuntimeSideEffects {
                    side_effects: vec![RuntimeSideEffect::PersistTranscriptEntries {
                        store: store.clone(),
                        path: path.clone(),
                        batch: follower.clone(),
                    }],
                    reply,
                }),
            )
            .await;
            let receipt = super::completion_source_handoff::next_completion(&mut actor).await;
            Box::pin(actor.handle_request(receipt)).await;
            assert_eq!(admitted.await.unwrap().unwrap(), 1);
            assert!(actor.drain_parallel_append().unwrap().is_empty());
            assert_eq!(store.inspect(&conversation).unwrap(), committed);
            std::fs::remove_file(&path).unwrap();
        }
        RecoveryAfterCommit::ShortPrefix => unreachable!("short archive cannot propose an append"),
        RecoveryAfterCommit::Stop => {
            actor
                .service
                .execute_agent_shell_command(&primary, "/stop")
                .unwrap();
            assert!(actor.service.agent_loop_state("%1").is_none());
        }
    }

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(3)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (reply, result) = tokio::sync::oneshot::channel();
            Box::pin(
                actor.handle_request(AsyncRuntimeRequest::DrainPersistenceAttempts {
                    limit: 1,
                    separate_bookkeeping: false,
                    parallel_append_only: true,
                    ordered_writer: true,
                    final_drain: false,
                    audit_batch_finished: None,
                    reply,
                }),
            )
            .await;
            let (offers, _) = result.await.unwrap().unwrap();
            assert!(
                offers.is_empty(),
                "the original append must not be reoffered"
            );
            if actor
                .service
                .bookkeeping_failure_for_tests(&conversation)
                .is_some()
                || actor.service.check_agent_history_admission("%1").is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        actor
            .service
            .bookkeeping_failure_for_tests(&conversation)
            .is_some(),
        after_commit == RecoveryAfterCommit::Missing
    );
    assert!(
        !Box::pin(actor.apply_runtime_event(RuntimeEvent::Persistence(late)))
            .await
            .unwrap()
            .applied
    );
    if after_commit != RecoveryAfterCommit::Continue {
        assert!(actor.service.agent_loop_state("%1").is_none());
        assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
        if after_commit == RecoveryAfterCommit::Missing {
            assert!(!path.exists());
            assert!(actor.service.check_agent_history_admission("%1").is_err());
            assert!(
                actor
                    .side_effect_routes
                    .retains_transcript_claim_for_tests(&batch, &path)
            );
            Box::pin(append_in_sibling_after_quarantine(
                &mut actor,
                &primary,
                &conversation,
            ))
            .await;
            if let Some(fork) = sibling_fork {
                Box::pin(offer_budgeted_sibling_fork(
                    &mut actor,
                    &handle,
                    &primary,
                    &fixture.root,
                    fork,
                ))
                .await;
            }
            assert!(!path.exists());
            assert!(actor.service.check_agent_history_admission("%1").is_err());
        } else {
            assert_eq!(store.inspect(&conversation).unwrap(), committed);
        }
        workers.join().await.unwrap();
        return;
    }
    let completion = super::completion_source_handoff::next_completion(&mut actor).await;
    assert!(
        matches!(&completion, AsyncRuntimeRequest::CompleteLoopContinuationSource { result, .. } if result.is_ok())
    );
    Box::pin(actor.handle_request(completion)).await;
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 2);
    assert_eq!(actor.service.agent_loop_state("%1").unwrap().iteration, 2);
    assert_eq!(store.inspect(&conversation).unwrap(), committed);
    let successor = actor
        .service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .running_turn_id
        .clone()
        .unwrap();
    assert_ne!(successor, predecessor);
    let profile = actor
        .service
        .agent_turn_model_profile(&successor)
        .unwrap()
        .clone();
    let provider = RecoveredGoal(AtomicUsize::new(0));
    let execution = actor
        .service
        .execute_agent_turn_with_provider(&successor, &provider, profile)
        .unwrap();
    assert_eq!(
        execution.terminal_state,
        mez_agent::AgentTurnState::Completed
    );
    assert_eq!(execution.action_results.len(), 1);
    assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    let work = actor.service.claim_bookkeeping_candidates().pop().unwrap();
    assert_eq!(work.candidate.turn.turn_id, successor);
    let history = work.execute();
    assert!(history.is_ok(), "{history:?}");
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteBookkeepingCandidate { work, history }),
    )
    .await;
    super::replay_epoch_publication::settle_receipt_prerequisite_writes(&mut actor, &conversation)
        .await;
    let receipt = super::completion_source_handoff::next_completion(&mut actor).await;
    assert!(
        matches!(&receipt, AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. }
        if results.len() == 1 && results[0].1.is_ok())
    );
    Box::pin(actor.handle_request(receipt)).await;
    let (effect, attempt) = actor.drain_parallel_append().unwrap().pop().unwrap();
    let RuntimeSideEffect::PersistTranscriptEntries { store, path, batch } = effect else {
        panic!("expected the successor's terminal append");
    };
    let event = Box::pin(
        crate::host::async_runtime::side_effects::execute_ordinary_append(
            store.clone(),
            path,
            batch.clone(),
            attempt,
        ),
    )
    .await;
    assert!(
        Box::pin(actor.apply_runtime_event(RuntimeEvent::Persistence(event)))
            .await
            .unwrap()
            .applied
    );
    let rows = store.inspect(&conversation).unwrap();
    assert_eq!(&rows[..committed.len()], &committed);
    assert_eq!(&rows[committed.len()..], batch.entries());
    assert!(batch.entries().iter().all(|row| row.turn_id == successor));
    assert!(actor.service.agent_loop_state("%1").is_none());
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 2);
    assert!(actor.drain_parallel_append().unwrap().is_empty());
    workers.join().await.unwrap();
}

/// Publish both live bindings in one checkpoint before admitting the sibling's
/// real receipt. Neither operation can recreate the quarantined archive.
async fn append_in_sibling_after_quarantine(
    actor: &mut AsyncRuntimeSessionActor,
    primary: &ClientId,
    quarantined: &str,
) {
    let (conversation, _) = queue_independent_title(&mut actor.service, primary);
    let store = actor.service.agent_transcript_store().unwrap().clone();
    let session_id = actor.service.session().id.to_string();
    actor.service.checkpoint_agent_session_metadata().unwrap();
    actor.queue_fitting_deferred_service_side_effects().unwrap();
    let rows = (1..=129)
        .map(|sequence| mez_agent::TranscriptEntry {
            conversation_id: conversation.clone(),
            sequence,
            created_at_unix_seconds: 1,
            role: mez_agent::TranscriptRole::User,
            turn_id: "independent-turn".into(),
            agent_id: "agent-%2".into(),
            pane_id: "%2".into(),
            content: "Independent conversation can write".into(),
        })
        .collect::<Vec<_>>();
    let batch =
        crate::storage::transcript::TranscriptAppendBatch::owned_rows(rows.clone()).unwrap();
    let path = store.transcript_path(&conversation).unwrap();
    let effect = RuntimeSideEffect::PersistTranscriptEntries {
        store: store.clone(),
        path: path.clone(),
        batch: batch.clone(),
    };
    let previous = actor.side_effect_routes.next_transcript_claim_id();
    let (reply, admission) = tokio::sync::oneshot::channel();
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::QueueRuntimeSideEffects {
            side_effects: vec![effect.clone()],
            reply,
        }),
    )
    .await;
    let claim = actor.side_effect_routes.next_transcript_claim_id();
    assert!(
        actor
            .side_effect_routes
            .receipt_waits_for_history_write(claim, &effect)
    );
    assert!(claim > previous);
    assert!(actor.drain_parallel_append().unwrap().is_empty());
    super::replay_epoch_publication::settle_receipt_prerequisite_writes(actor, quarantined).await;
    let records = store.load_agent_session_metadata(&session_id).unwrap();
    for id in [quarantined, &conversation] {
        assert!(records.iter().any(|record| record.conversation_id == id));
    }
    let completion = super::completion_source_handoff::next_completion(actor).await;
    assert!(
        matches!(&completion, AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. }
        if results.len() == 1 && results[0].0 == claim && results[0].1.is_ok())
    );
    Box::pin(actor.handle_request(completion)).await;
    assert_eq!(admission.await.unwrap().unwrap(), 1);
    assert!(actor.drain_parallel_append().unwrap().is_empty());
    let (
        RuntimeSideEffect::PersistTranscriptEntries {
            store: offered_store,
            path: offered_path,
            batch: offered_batch,
        },
        attempt,
    ) = actor
        .drain_persistence_attempts(1, false, true)
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("expected the sibling append");
    };
    assert!(offered_store.shares_handle_identity(&store));
    assert_eq!(offered_path, path);
    assert!(offered_batch.shares_ordinary_proposal(&batch));
    let event = Box::pin(
        crate::host::async_runtime::side_effects::execute_ordinary_append(
            offered_store,
            offered_path,
            offered_batch,
            attempt,
        ),
    )
    .await;
    assert!(
        matches!(&event, PersistenceEvent::TranscriptClaim { outcome, .. }
        if matches!(outcome.as_ref(), PersistenceEvent::TranscriptCompleted { .. }))
    );
    Box::pin(actor.apply_runtime_event(RuntimeEvent::Persistence(event)))
        .await
        .unwrap();
    assert!(
        !actor
            .side_effect_routes
            .retains_transcript_claim_for_tests(&batch, &path)
    );
    assert_eq!(store.inspect(&conversation).unwrap(), rows);
    assert!(actor.drain_parallel_append().unwrap().is_empty());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SiblingFork {
    Publish,
    Expire,
    EmptyTask,
    RefuseRead,
}

/// Run the exact original fork worker, then take the separate actor-owned
/// spawn offer and drive the existing budget query and claim ingress.
async fn offer_budgeted_sibling_fork(
    actor: &mut AsyncRuntimeSessionActor,
    handle: &AsyncRuntimeSessionHandle,
    primary: &ClientId,
    root: &std::path::Path,
    fork: SiblingFork,
) {
    use crate::runtime::RuntimeBudgetNativeClaimPreparation;
    use crate::storage::token_usage::{
        TokenUsageStore,
        budget::policy_projection::{BudgetConfigPolicy, BudgetPolicyPublication},
    };
    use mez_agent::token_budget::{BudgetLimits, BudgetReceiptId};
    use std::os::unix::fs::PermissionsExt;

    let expire = fork == SiblingFork::Expire;
    let empty = fork == SiblingFork::EmptyTask;
    let refuse_read = fork == SiblingFork::RefuseRead;
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
    actor.service.set_config_root(root.to_owned());
    let usage = TokenUsageStore::new(root.join("usage.sqlite"));
    usage.initialize(1).unwrap();
    actor.service.set_token_usage_store(usage.clone());
    actor.service.enable_runtime_budget_membership_for_tests();
    actor
        .service
        .execute_terminal_command(primary, "select-pane -t %2")
        .unwrap();
    if !empty {
        actor
            .service
            .agent_shell_store_mut()
            .record_transcript_entries("%2", 129)
            .unwrap();
    }
    actor
        .service
        .execute_agent_shell_command(primary, "Fork this independent history")
        .unwrap();
    let turn_id = actor
        .service
        .agent_shell_store()
        .get("%2")
        .unwrap()
        .running_turn_id
        .clone()
        .unwrap();
    let turn = actor
        .service
        .agent_turn_ledger()
        .turn(&turn_id)
        .unwrap()
        .clone();
    let enrollment = actor
        .service
        .prepare_runtime_budget_membership(&turn_id)
        .unwrap()
        .unwrap();
    let result = tokio::task::spawn_blocking(move || enrollment.execute())
        .await
        .unwrap();
    actor
        .service
        .apply_runtime_budget_membership(result)
        .unwrap();
    let member = usage
        .budget_membership(&turn.conversation_id)
        .unwrap()
        .unwrap()
        .0;
    let policy = BudgetPolicyPublication {
        namespace: member.namespace,
        id: BudgetReceiptId::new("reuse-sibling-fork-policy").unwrap(),
        expected_revision: 0,
        previous_digest: "a".repeat(64),
        proposed: BudgetConfigPolicy {
            source: "primary".into(),
            digest: "b".repeat(64),
            limits: BudgetLimits::default(),
        },
        supersedes: None,
    };
    usage.begin_budget_policy_publication(&policy).unwrap();
    usage
        .reconcile_budget_policy_publication(&policy, &policy.proposed.digest)
        .unwrap();
    let request = crate::integrations::agent::context::assemble_model_request(
        actor.service.agent_turn_model_profile(&turn_id).unwrap(),
        UnmetGoal(AtomicUsize::new(0)).api_compatibility(),
        &turn,
        &actor.service.agent_turn_contexts()[&turn_id],
    )
    .unwrap();
    let action = mez_agent::AgentAction {
        id: "original-sibling-fork".into(),
        payload: mez_agent::AgentActionPayload::SpawnAgent {
            role: "default".into(),
            placement: "new-window".into(),
            cooperation_mode: "explore-only".into(),
            read_scopes: None,
            write_scopes: None,
            session_mode: Some(mez_agent::SubagentSessionMode::Fork),
            size: None,
            reasoning_effort: None,
            lifetime: if empty {
                mez_agent::SubagentLifetime::Task
            } else {
                mez_agent::SubagentLifetime::Persistent
            },
            objective: (!empty).then(|| "independent fork fixture".into()),
            task_prompt: if empty {
                "Start from the empty checked archive".into()
            } else {
                String::new()
            },
        },
    };
    let pending = mez_agent::ActionResult::running(&turn, &action, Vec::new(), None);
    let discovery = mez_agent::AgentAction {
        id: "original-sibling-discovery".into(),
        payload: mez_agent::AgentActionPayload::ListAgents {
            agent_type: None,
            scope: None,
        },
    };
    let pending_discovery = mez_agent::ActionResult::running(&turn, &discovery, Vec::new(), None);
    let registry = mez_agent::AgentAction {
        id: "original-sibling-registry".into(),
        payload: mez_agent::AgentActionPayload::McpServerSearch {
            query: "fixture".into(),
            limit: None,
        },
    };
    let pending_registry = mez_agent::ActionResult::running(&turn, &registry, Vec::new(), None);
    let execution = mez_agent::AgentTurnExecution {
        request,
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".into(),
            model: "test".into(),
            raw_text: "offline sibling fork".into(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "fork the original sibling history".into(),
                actions: vec![registry, discovery, action],
            }),
            provider_transcript_events: Vec::new(),
        },
        action_results: vec![pending_registry, pending_discovery, pending],
        final_turn: false,
        terminal_state: mez_agent::AgentTurnState::Running,
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
    };
    actor
        .service
        .record_claimed_agent_provider_generation_for_tests(&turn_id, 1)
        .unwrap();
    let mut batch = RuntimeEventBatch::new();
    batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
        agent_id: AgentId::opaque(turn.agent_id).unwrap(),
        turn_id: turn_id.clone(),
        claim_generation: 1,
        execution: Box::new(execution),
    }));
    assert_eq!(
        Box::pin(actor.apply_runtime_event_batch(batch))
            .await
            .unwrap()
            .applied,
        1
    );
    let mut generation = 0;
    for phase in ["registry", "discovery", "read", "spawn"] {
        let metadata = phase != "read";
        Box::pin(super::replay_epoch_publication::settle_replay_prerequisite_writes(actor)).await;
        assert_eq!(actor.service.agent_shell_store().sessions().count(), 2);
        let queued = actor
            .side_effect_routes
            .first_nonrefused_persistence_for_tests();
        assert!(
            matches!(queued, Some(RuntimeSideEffect::SettleAgentProviderPersistence { work })
            if work.turn.turn_id == turn_id && work.is_metadata_phase() == metadata),
            "original {phase} phase must be queued, got {queued:?}"
        );
        let Some((RuntimeSideEffect::SettleAgentProviderPersistence { work }, None)) = actor
            .drain_persistence_attempts(1, false, true)
            .unwrap()
            .pop()
        else {
            panic!(
                "ordered writer must offer the original sibling fork phase, metadata={metadata}"
            );
        };
        assert!(work.generation > generation);
        generation = work.generation;
        if matches!(phase, "registry" | "discovery") || (phase == "spawn" && refuse_read) {
            let (action, index, status) = match phase {
                "registry" => (
                    "original-sibling-registry",
                    0,
                    mez_agent::ActionStatus::Succeeded,
                ),
                "discovery" => (
                    "original-sibling-discovery",
                    1,
                    mez_agent::ActionStatus::Succeeded,
                ),
                _ => ("original-sibling-fork", 2, mez_agent::ActionStatus::Failed),
            };
            assert!(work.issuance.local_metadata_route().is_some_and(|route| {
                work.execution
                    .response
                    .action_batch
                    .as_ref()
                    .unwrap()
                    .actions
                    .iter()
                    .any(|candidate| candidate.id == action && route.matches(candidate))
            }));
            assert!(work.issuance.fork_spawn_route().is_none());
            let (reply, prepared) = tokio::sync::oneshot::channel();
            Box::pin(
                actor.handle_request(AsyncRuntimeRequest::PrepareBudgetPersistenceClaim {
                    work,
                    reply,
                }),
            )
            .await;
            let RuntimeBudgetNativeClaimPreparation::Work(query) = prepared.await.unwrap() else {
                panic!("original discovery query was refused");
            };
            let claim = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            let (reply, finished) = tokio::sync::oneshot::channel();
            Box::pin(
                actor.handle_request(AsyncRuntimeRequest::FinishBudgetPersistenceClaim {
                    claim,
                    reply,
                }),
            )
            .await;
            assert!(finished.await.unwrap().unwrap().is_none());
            if phase == "spawn" {
                assert_eq!(actor.service.agent_shell_store().sessions().count(), 2);
                assert_ne!(
                    actor
                        .service
                        .agent_provider_persistence_generation(&turn_id),
                    Some(generation)
                );
                assert!(
                    actor.service.agent_turn_contexts()[&turn_id]
                        .blocks()
                        .iter()
                        .any(|block| block.content.contains("fork history preparation failed"))
                );
            } else {
                assert_eq!(
                    actor.service.agent_turn_executions()[&turn_id].action_results[index].status,
                    status
                );
            }
            continue;
        }
        if !metadata {
            assert!(work.fork_read.is_some() && work.budget_claim.is_none());
            let displaced = refuse_read.then(|| {
                let store = actor.service.agent_transcript_store().unwrap();
                let path = store.transcript_path(&turn.conversation_id).unwrap();
                let backup = root.join("held-sibling-archive");
                std::fs::rename(&path, &backup).unwrap();
                (path, backup)
            });
            let outcome = Box::pin(
                crate::host::async_runtime::side_effects::settle_agent_provider_persistence(work),
            )
            .await
            .unwrap()
            .unwrap();
            if let Some((path, backup)) = displaced {
                std::fs::rename(backup, path).unwrap();
            }
            assert_eq!(
                outcome.fork_snapshot.as_ref().unwrap().is_err(),
                refuse_read
            );
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::AgentProvider(
                AgentProviderEvent::PersistenceSettled {
                    outcome: Box::new(outcome),
                },
            ));
            assert_eq!(
                Box::pin(actor.apply_runtime_event_batch(batch))
                    .await
                    .unwrap()
                    .applied,
                1
            );
            continue;
        }
        assert!(work.fork_read.is_none() && work.budget_claim.is_some());
        let route = work
            .issuance
            .fork_spawn_route()
            .expect("exact fork route")
            .clone();
        let independent = crate::storage::transcript::AgentTranscriptStore::new(route.store.root());
        let source = route.source.as_deref().expect("durable sibling source");
        let inspect = |id| match independent.inspect(id) {
            Err(error)
                if empty
                    && crate::error::MezErrorKind::from(error.kind())
                        == crate::error::MezErrorKind::NotFound =>
            {
                Vec::new()
            }
            result => result.unwrap(),
        };
        let parent_rows = inspect(source);
        assert_eq!(parent_rows.is_empty(), empty);
        let (entered, publishing) = tokio::sync::oneshot::channel();
        let (release_publish, resume) = std::sync::mpsc::channel();
        let (rollback_entered, rolling_back) = tokio::sync::oneshot::channel();
        let (release_rollback, rollback_resume) = std::sync::mpsc::channel();
        let issuance = work.issuance.clone();
        issuance
            .hold_ordered_fork_for_tests(((entered, resume), (rollback_entered, rollback_resume)));
        let key = RuntimeTimerKey::new(RuntimeTimerKind::ProviderPersistence, &turn_id, generation);
        let custody = std::sync::Arc::new(
            crate::host::async_runtime::persistence_retirement::ProviderPhaseCustody::default(),
        );
        let worker = {
            let handle = handle.clone();
            let custody = custody.clone();
            tokio::spawn(async move { custody.execute(&handle, work).await })
        };
        Box::pin(pump_fork_actor(actor, publishing)).await.unwrap();
        assert!(!issuance.unclaimed());
        assert!(!issuance.withdrawn());
        assert_eq!(actor.service.agent_shell_store().sessions().count(), 2);
        assert!(!independent.root().join(&route.child).exists());
        assert!(
            independent
                .reserve_fresh_subagent_fork_target(&route.child)
                .is_err()
        );
        Box::pin(probe_fork_actor(actor, handle, primary)).await;
        if expire {
            let (scheduled, deadline) = actor
                .drain_timer_side_effects(128)
                .unwrap()
                .into_iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::ScheduleTimerAt {
                        key: scheduled,
                        deadline,
                    } if scheduled == key => Some((scheduled, deadline)),
                    _ => None,
                })
                .expect("original fork deadline");
            assert!(expire_original_sqlite_timer(actor, scheduled, deadline).await);
            assert!(
                !issuance.withdrawn(),
                "issued publication cannot become unissued"
            );
        }
        release_publish.send(()).unwrap();
        if expire {
            Box::pin(pump_fork_actor(actor, rolling_back))
                .await
                .unwrap();
            assert_eq!(actor.service.agent_shell_store().sessions().count(), 2);
            assert!(independent.root().join(&route.child).exists());
            Box::pin(probe_fork_actor(actor, handle, primary)).await;
            assert!(!worker.is_finished());
            release_rollback.send(()).unwrap();
            Box::pin(pump_fork_actor(actor, worker))
                .await
                .unwrap()
                .unwrap();
            assert!(!independent.root().join(&route.child).exists());
            assert_eq!(independent.inspect(source).unwrap(), parent_rows);
            continue;
        }
        Box::pin(pump_fork_actor(actor, worker))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(actor.service.agent_shell_store().sessions().count(), 3);
        assert!(
            actor
                .service
                .agent_shell_store()
                .sessions()
                .any(|child| child.session_id == route.child)
        );
        let child_rows = inspect(&route.child);
        assert_eq!(child_rows.len(), parent_rows.len());
        for (child, parent) in child_rows.iter().zip(parent_rows) {
            assert_eq!(child.conversation_id, route.child);
            assert_eq!(child.sequence, parent.sequence);
            assert_eq!(child.role, parent.role);
            assert_eq!(child.content, parent.content);
        }
        assert_eq!(
            independent.subagent_lifetime(&route.child).unwrap(),
            if empty {
                mez_agent::SubagentLifetime::Task
            } else {
                mez_agent::SubagentLifetime::Persistent
            }
        );
        if empty {
            assert!(
                actor
                    .service
                    .agent_turn_ledger()
                    .turns()
                    .iter()
                    .any(|turn| turn.conversation_id == route.child)
            );
        }
        assert!(
            !independent
                .has_unsettled_append_receipts(&route.child)
                .unwrap()
        );
    }
    let retirement = actor.service.native_pane_retirement_owner();
    actor.release_owned_native_panes();
    crate::host::async_runtime::drain_native_pane_retirement(
        &retirement,
        tokio::time::Instant::now() + Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(retirement.outstanding(), 0);
}

/// Drives the actual actor request reducer until the worker reaches its next
/// deterministic checkpoint; a watchdog turns a missing checkpoint into failure.
async fn pump_fork_actor<T>(
    actor: &mut AsyncRuntimeSessionActor,
    future: impl Future<Output = T>,
) -> T {
    tokio::pin!(future);
    loop {
        tokio::select! {
            biased;
            result = &mut future => return result,
            request = super::completion_source_handoff::next_completion(actor) => {
                assert!(!Box::pin(actor.handle_request(request)).await);
            }
        }
    }
}

/// Checks control and PTY ingress while the real ordered writer cannot return.
async fn probe_fork_actor(
    actor: &mut AsyncRuntimeSessionActor,
    handle: &AsyncRuntimeSessionHandle,
    primary: &ClientId,
) {
    Box::pin(pump_fork_actor(actor, async {
        handle
            .execute_terminal_command(primary.clone(), "list-panes".into())
            .await
            .unwrap();
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(crate::runtime::PaneEvent::Output {
            pane_id: "%1".into(),
            bytes: b"\r\nwriter held\r\n".to_vec(),
        }));
        assert_eq!(
            handle.submit_runtime_events(batch).await.unwrap().applied,
            1
        );
    }))
    .await;
}

/// Checked history adoption and physical append settlement are distinct. Drive
/// the actual actor receipt-admission worker, then hold its exact write claim.
async fn hold_waiting_append(
    actor: &mut AsyncRuntimeSessionActor,
) -> (
    crate::storage::transcript::AgentTranscriptStore,
    std::path::PathBuf,
    crate::storage::transcript::TranscriptAppendBatch,
    u64,
) {
    let mut candidates = actor.service.claim_bookkeeping_candidates();
    assert_eq!(candidates.len(), 1);
    let work = candidates.pop().unwrap();
    let conversation = work.candidate.turn.conversation_id.clone();
    let history = work.execute();
    assert!(history.is_ok(), "{history:?}");
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteBookkeepingCandidate { work, history }),
    )
    .await;
    hold_checked_loop_append(actor, &conversation).await
}

/// Drives receipt admission for a loop whose bookkeeping worker has returned.
pub(super) async fn hold_checked_loop_append(
    actor: &mut AsyncRuntimeSessionActor,
    conversation: &str,
) -> (
    crate::storage::transcript::AgentTranscriptStore,
    std::path::PathBuf,
    crate::storage::transcript::TranscriptAppendBatch,
    u64,
) {
    assert!(
        actor
            .service
            .waiting_loop_continuation_for_pane("%1")
            .is_some()
    );
    assert!(
        actor
            .service
            .take_pending_agent_history_preparations()
            .is_empty()
    );
    super::replay_epoch_publication::settle_receipt_prerequisite_writes(actor, conversation).await;
    let completion = super::completion_source_handoff::next_completion(actor).await;
    assert!(
        matches!(&completion, AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. }
        if !results.is_empty() && results.iter().all(|(_, result)| result.is_ok()))
    );
    Box::pin(actor.handle_request(completion)).await;
    let mut held = None;
    let mut others = Vec::new();
    for (effect, claim) in actor.drain_persistence_claims(128).unwrap() {
        match effect {
            RuntimeSideEffect::PersistTranscriptEntries { store, path, batch } => {
                assert!(held.replace((store, path, batch, claim.unwrap())).is_none());
            }
            effect => {
                assert!(claim.is_none());
                others.push(effect);
            }
        }
    }
    actor.admit_committed_side_effects(others).unwrap();
    held.expect("checked terminal append did not retain an actor claim")
}

/// Physical commit cannot retire the original required archive before its ACK.
#[tokio::test(flavor = "current_thread")]
async fn budget_terminal_append_drains_until_exact_actor_ack() {
    Box::pin(qualify_budget_terminal_append(true)).await;
}

/// A new budget root cannot acquire an archive obligation retroactively.
#[tokio::test(flavor = "current_thread")]
async fn budget_terminal_append_before_enrollment_is_not_attributed() {
    Box::pin(qualify_budget_terminal_append(false)).await;
}

async fn qualify_budget_terminal_append(enroll_before_archive: bool) {
    use crate::runtime::RuntimeBudgetLegacyChoice;
    use crate::storage::token_usage::TokenUsageStore;
    use crate::storage::token_usage::budget::operations::BudgetPolicyOperation;
    use crate::storage::token_usage::budget::policy_projection::{
        BudgetConfigPolicy, BudgetPolicyPublication,
    };
    use mez_agent::token_budget::{BudgetLimits, BudgetOverride, BudgetReceiptId, TokenLimit};
    use std::os::unix::fs::PermissionsExt;

    let (fixture, mut service, primary, predecessor) = start_bookkeeping_turn();
    if !enroll_before_archive {
        finish_bookkeeping_turn(&mut service, &predecessor);
    }
    std::fs::set_permissions(&fixture.root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let usage = TokenUsageStore::new(fixture.root.join("usage.sqlite"));
    usage.initialize(1).unwrap();
    service.set_token_usage_store(usage.clone());
    service.enable_runtime_budget_membership_for_tests();
    let probe = service
        .prepare_runtime_budget_membership(&predecessor)
        .unwrap()
        .unwrap();
    let result = tokio::task::spawn_blocking(move || probe.execute())
        .await
        .unwrap();
    assert!(service.apply_runtime_budget_membership(result).is_err());
    let choice = service
        .prepare_runtime_budget_legacy_resolution(
            &primary,
            "%1",
            RuntimeBudgetLegacyChoice::NewIndependent,
        )
        .unwrap();
    service
        .confirm_runtime_budget_legacy_resolution(&primary, choice)
        .unwrap();
    let enrollment = service
        .prepare_runtime_budget_membership(&predecessor)
        .unwrap()
        .unwrap();
    let result = tokio::task::spawn_blocking(move || enrollment.execute())
        .await
        .unwrap();
    service.apply_runtime_budget_membership(result).unwrap();
    if enroll_before_archive {
        finish_bookkeeping_turn(&mut service, &predecessor);
    }
    let member = usage
        .budget_membership(crate::test_support::replay_epoch::CONVERSATION)
        .unwrap()
        .unwrap()
        .0;
    let policy = BudgetPolicyPublication {
        namespace: member.namespace.clone(),
        id: BudgetReceiptId::new("terminal-append-fixture-policy").unwrap(),
        expected_revision: 0,
        previous_digest: "a".repeat(64),
        proposed: BudgetConfigPolicy {
            source: "primary".into(),
            digest: "b".repeat(64),
            limits: BudgetLimits::default(),
        },
        supersedes: None,
    };
    usage.begin_budget_policy_publication(&policy).unwrap();
    usage
        .reconcile_budget_policy_publication(&policy, &policy.proposed.digest)
        .unwrap();
    usage
        .commit_budget_policy(&BudgetPolicyOperation {
            id: "terminal-append-root-a-limit".into(),
            namespace: member.namespace.clone(),
            root: member.root.clone(),
            input: Some(BudgetOverride::Explicit(TokenLimit::Limited(0))),
            output: None,
        })
        .unwrap();
    let title = enroll_before_archive.then(|| queue_independent_title(&mut service, &primary));
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history_workers = actor.retain_history_workers_for_tests();
    // A failed probe can leave the exact claim or a producer in flight. Keep
    // the archive in that case rather than unlinking a live worker's store.
    let fixture = std::mem::ManuallyDrop::new(fixture);
    let observation = std::panic::AssertUnwindSafe(async {
        let (store, path, batch, claim_id) = Box::pin(hold_waiting_append(&mut actor)).await;
        let owns_claim = |actor: &AsyncRuntimeSessionActor| {
            actor
                .side_effect_routes
                .owns_claimed_transcript_id(claim_id, &batch, &path)
        };
        assert!(owns_claim(&actor));
        assert!(actor.service.check_agent_history_admission("%1").is_err());
        let saved_rows = || {
            store
                .inspect(batch.conversation_id())
                .unwrap()
                .iter()
                .filter(|row| {
                    row.turn_id == predecessor
                        && row.content.contains("one actual completed iteration")
                })
                .count()
        };
        assert_eq!(saved_rows(), 0);
        let worker = store.clone();
        let proposal = batch.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            worker.commit_accounted_transcript_batch(&proposal, claim_id)
        })
        .await
        .unwrap()
        .unwrap();
        assert!(saved_rows() > 0);
        assert!(owns_claim(&actor));
        for _ in 0..2 {
            let work = actor
                .service
                .prepare_budget_activity_read(&predecessor)
                .unwrap()
                .unwrap();
            let read = tokio::task::spawn_blocking(move || work.execute())
                .await
                .unwrap();
            assert!(actor.service.apply_budget_activity_read(*read));
        }
        assert!(
            actor
                .service
                .budget_activity_has_only_numeric_hold_for_tests(&predecessor)
        );
        let notice = format!(
            "sessiontokenbudgetdraining;root{};originalrequiredtranscriptsettlementpending",
            member.root.as_str()
        );
        let screen: String = actor
            .service
            .pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n")
            .chars()
            .filter(|ch| !ch.is_whitespace() && *ch != '│')
            .collect();
        assert_eq!(
            screen.matches(&notice).count(),
            usize::from(enroll_before_archive),
            "{screen}"
        );
        assert!(actor.service.check_agent_history_admission("%1").is_err());
        if let Some(title) = title {
            // Pump ordinary ingress on this same actor but never run the writer:
            // the exact claim is held outside the actor after the disk commit.
            let control_and_title = async {
                handle
                    .execute_terminal_command(primary.clone(), "list-panes".into())
                    .await
                    .unwrap();
                settle_independent_title_in_fixture(&handle, &member, title).await;
            };
            tokio::pin!(control_and_title);
            loop {
                tokio::select! {
                    biased;
                    () = &mut control_and_title => break,
                    request = super::completion_source_handoff::next_completion(&mut actor) => {
                        assert!(!Box::pin(actor.handle_request(request)).await);
                    }
                }
            }
            assert!(owns_claim(&actor));
            assert!(actor.service.check_agent_history_admission("%1").is_err());
            assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
        }
        let event = PersistenceEvent::TranscriptClaim {
            claim_id,
            attempt: None,
            outcome: Box::new(PersistenceEvent::TranscriptCompleted {
                conversation_id: batch.conversation_id().into(),
                first_sequence: batch.first_sequence(),
                batch: batch.clone(),
                path: path.clone(),
                bytes,
            }),
        };
        let PersistenceEvent::TranscriptClaim { outcome, .. } = &event else {
            unreachable!();
        };
        let foreign = PersistenceEvent::TranscriptClaim {
            claim_id: claim_id.checked_add(1).unwrap(),
            attempt: None,
            outcome: outcome.clone(),
        };
        let rejected = Box::pin(actor.apply_runtime_event(RuntimeEvent::Persistence(foreign)))
            .await
            .unwrap();
        assert!(!rejected.applied && rejected.side_effects.is_empty());
        assert!(owns_claim(&actor));
        assert!(actor.service.check_agent_history_admission("%1").is_err());

        // Run the production sweep with the membership pin temporarily hidden.
        // The real append claim is still held despite the physical write.
        drop(actor.service.fill_budget_activity_metadata_for_tests(false));
        assert_eq!(
            actor.service.budget_activity_metadata_count_for_tests(),
            4096
        );
        assert_eq!(
            actor
                .service
                .sweep_budget_activity_without_membership_for_tests(&member),
            enroll_before_archive,
            "only an archive attributed at creation may pin the original root",
        );

        let accepted =
            Box::pin(actor.apply_runtime_event(RuntimeEvent::Persistence(event.clone())))
                .await
                .unwrap();
        assert!(accepted.applied);
        assert!(!owns_claim(&actor));
        assert!(actor.service.check_agent_history_admission("%1").is_ok());
        if enroll_before_archive {
            assert!(
                !actor
                    .service
                    .sweep_budget_activity_without_membership_for_tests(&member)
            );
        }
        // The sweep removed only descriptive metadata. Refresh the numeric
        // observation before testing the successor's actual admission fence.
        let work = actor
            .service
            .prepare_budget_activity_read(&predecessor)
            .unwrap()
            .unwrap();
        let read = tokio::task::spawn_blocking(move || work.execute())
            .await
            .unwrap();
        assert!(actor.service.apply_budget_activity_read(*read));
        let completion = super::completion_source_handoff::next_completion(&mut actor).await;
        assert!(matches!(
            &completion,
            AsyncRuntimeRequest::CompleteLoopContinuationSource { result, .. } if result.is_ok()
        ));
        Box::pin(actor.handle_request(completion)).await;
        let duplicate = Box::pin(actor.apply_runtime_event(RuntimeEvent::Persistence(event)))
            .await
            .unwrap();
        assert!(!duplicate.applied && duplicate.side_effects.is_empty());
        assert!(!owns_claim(&actor));
        let turns = actor.service.agent_turn_ledger().turns();
        assert_eq!(turns.len(), 2, "the exact ACK wakes one continuation");
        let successor = turns
            .iter()
            .find(|turn| turn.turn_id != predecessor)
            .unwrap();
        assert_eq!(successor.conversation_id, batch.conversation_id());
        let (reply, response) = tokio::sync::oneshot::channel();
        let request = AsyncRuntimeRequest::PrepareConfiguredAgentProviderTask {
            agent_id: mez_core::ids::AgentId::opaque(successor.agent_id.clone()).unwrap(),
            turn_id: successor.turn_id.clone(),
            reply,
        };
        assert!(!Box::pin(actor.handle_request(request)).await);
        assert!(
            response.await.unwrap().unwrap().is_none(),
            "terminal ACK admitted inference for an exhausted root"
        );
        let saved = store.inspect(batch.conversation_id()).unwrap();
        for row in batch.entries() {
            assert_eq!(
                saved
                    .iter()
                    .filter(|saved| saved.sequence == row.sequence)
                    .count(),
                1
            );
        }
        assert!(
            actor
                .service
                .budget_activity_has_only_numeric_hold_for_tests(&predecessor)
        );
    })
    .catch_unwind()
    .await;
    actor.sender.close();
    drop(actor);
    let joined = tokio::time::timeout(Duration::from_secs(5), history_workers.join()).await;
    if observation.is_err() || !matches!(&joined, Ok(Ok(2..))) {
        eprintln!(
            "retained terminal append fixture at {}: history join {joined:?}",
            fixture.root.display()
        );
    } else {
        drop(std::mem::ManuallyDrop::into_inner(fixture));
    }
    if let Err(panic) = observation {
        std::panic::resume_unwind(panic);
    }
    assert!(matches!(joined, Ok(Ok(2..))), "{joined:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_resumes_once_after_exact_terminal_append() {
    let (_fixture, service, primary, predecessor) = waiting_for_bookkeeping();
    let (_, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let (store, path, batch, claim_id) = hold_waiting_append(&mut actor).await;
    assert!(actor.service.check_agent_history_admission("%1").is_err());
    // Unrelated control remains usable while no next-iteration turn exists.
    actor
        .service
        .execute_agent_shell_command(&primary, "/directive still responsive")
        .unwrap();
    actor.dispatch_pending_agent_prompt_history();
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
    // An actual partial commit must not release the wait or replay the turn.
    store.fail_transcript_append_after_first();
    let failed_store = store.clone();
    let failed_batch = batch.clone();
    let failure = tokio::task::spawn_blocking(move || {
        failed_store.commit_accounted_transcript_batch(&failed_batch, claim_id)
    })
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(
        crate::error::MezErrorKind::from(failure.kind()),
        crate::MezErrorKind::Io
    );
    actor
        .apply_runtime_event(RuntimeEvent::Persistence(
            PersistenceEvent::TranscriptClaim {
                claim_id,
                attempt: None,
                outcome: Box::new(PersistenceEvent::TranscriptFailed {
                    conversation_id: batch.conversation_id().into(),
                    first_sequence: batch.first_sequence(),
                    batch: batch.clone(),
                    path: path.clone(),
                    error: failure.to_string(),
                    evidence: None,
                    retryable: true,
                }),
            },
        ))
        .await
        .unwrap();
    assert!(
        actor
            .service
            .waiting_loop_continuation_for_pane("%1")
            .is_some()
    );
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
    let worker_store = store.clone();
    let worker_batch = batch.clone();
    let bytes = tokio::task::spawn_blocking(move || {
        worker_store.commit_accounted_transcript_batch(&worker_batch, claim_id)
    })
    .await
    .unwrap()
    .unwrap();
    let event = PersistenceEvent::TranscriptClaim {
        claim_id,
        attempt: None,
        outcome: Box::new(PersistenceEvent::TranscriptCompleted {
            conversation_id: batch.conversation_id().into(),
            first_sequence: batch.first_sequence(),
            batch: batch.clone(),
            path: path.clone(),
            bytes,
        }),
    };
    actor
        .apply_runtime_event(RuntimeEvent::Persistence(event.clone()))
        .await
        .unwrap();
    actor
        .apply_runtime_event(RuntimeEvent::Persistence(event))
        .await
        .unwrap();
    let completion = super::completion_source_handoff::next_completion(&mut actor).await;
    let (work, result) = match completion {
        AsyncRuntimeRequest::CompleteLoopContinuationSource { work, result } => (work, result),
        _ => panic!("terminal append did not wake the exact loop source"),
    };
    assert!(result.is_ok(), "{result:?}");
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteLoopContinuationSource {
            work: work.clone(),
            result,
        }),
    )
    .await;
    // A duplicate source callback cannot mint a third turn or replay effects.
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteLoopContinuationSource {
            work,
            result: Box::new(Err(crate::MezError::invalid_state("duplicate"))),
        }),
    )
    .await;
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 2);
    let saved = store.inspect(batch.conversation_id()).unwrap();
    assert_eq!(saved.len(), batch.entries().len());
    for row in batch.entries() {
        assert_eq!(saved.iter().filter(|saved| *saved == row).count(), 1);
    }
    let next = actor
        .service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .running_turn_id
        .as_ref()
        .unwrap();
    assert_eq!(actor.service.agent_loop_turn(next).unwrap().iteration, 2);
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&predecessor)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Completed
    );
    assert!(
        actor
            .service
            .waiting_loop_continuation_for_pane("%1")
            .is_none()
    );
    actor
        .service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_wait_rejects_replaced_ownership() {
    for change in [
        "stop",
        "config",
        "binding",
        "controller",
        "process",
        "shutdown",
    ] {
        let (_fixture, mut service, primary, predecessor) = waiting_for_bookkeeping();
        match change {
            "stop" => {
                service
                    .execute_agent_shell_command(&primary, "/stop")
                    .unwrap();
            }
            "config" => {
                service.replace_config_layers(Vec::new()).unwrap();
            }
            "binding" => {
                service
                    .agent_shell_store_mut()
                    .bind_conversation("%1", "replacement-wait-conversation", 0)
                    .unwrap();
            }
            "controller" => {
                let id = service.agent_loop_state("%1").unwrap().loop_id.clone();
                service.agent_loop_state_mut_by_id(&id).unwrap().iteration += 1;
            }
            "process" => {
                service.start_initial_pane_process(Some("cat")).unwrap();
            }
            "shutdown" => {
                service
                    .apply_supervisor_shutdown_event("waiting loop test", false)
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let resumed = service.resume_waiting_agent_loop_continuations();
        if change == "process" {
            service.terminate_all_pane_processes().unwrap();
        }
        resumed.unwrap();
        assert!(
            service.take_pending_agent_history_preparations().is_empty(),
            "{change}"
        );
        assert_eq!(service.agent_turn_ledger().turns().len(), 1, "{change}");
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&predecessor)
                .unwrap()
                .state,
            mez_agent::AgentTurnState::Completed
        );
        if change == "binding" {
            assert_eq!(
                service.agent_shell_store().get("%1").unwrap().session_id,
                "replacement-wait-conversation"
            );
        }
        if change == "controller" {
            assert_eq!(service.agent_loop_state("%1").unwrap().iteration, 3);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_wait_reports_failed_archive_without_retry() {
    let (_fixture, service, primary, predecessor) = waiting_for_bookkeeping();
    let (_, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let work = actor.service.claim_bookkeeping_candidates().pop().unwrap();
    Box::pin(
        actor.handle_request(AsyncRuntimeRequest::CompleteBookkeepingCandidate {
            work,
            history: Err(crate::MezError::invalid_state(
                "original archive unavailable",
            )),
        }),
    )
    .await;
    assert!(actor.service.agent_loop_state("%1").is_none());
    assert!(actor.service.check_agent_history_admission("%1").is_err());
    assert!(actor.service.claim_bookkeeping_candidates().is_empty());
    actor.dispatch_pending_agent_prompt_history();
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&predecessor)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Completed
    );
    let screen = actor
        .service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(screen.contains("stopped after iteration 1"), "{screen}");
    assert!(screen.contains("original archive unavailable"), "{screen}");
    actor
        .service
        .execute_agent_shell_command(&primary, "/directive unaffected control")
        .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_wait_reports_exhausted_append_without_replay() {
    let (_fixture, service, _, predecessor) = waiting_for_bookkeeping();
    let (_, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let (_, path, batch, claim_id) = hold_waiting_append(&mut actor).await;
    // Retryable/uncertain effects must remain fenced, not restart the iteration.
    for retryable in [true, false] {
        actor
            .apply_runtime_event(RuntimeEvent::Persistence(
                PersistenceEvent::TranscriptClaim {
                    claim_id,
                    attempt: None,
                    outcome: Box::new(PersistenceEvent::TranscriptFailed {
                        conversation_id: batch.conversation_id().into(),
                        first_sequence: batch.first_sequence(),
                        batch: batch.clone(),
                        path: path.clone(),
                        error: "injected physical append failure".into(),
                        evidence: None,
                        retryable,
                    }),
                },
            ))
            .await
            .unwrap();
        assert_eq!(actor.service.agent_loop_state("%1").is_some(), retryable);
        assert!(actor.service.check_agent_history_admission("%1").is_err());
        assert_eq!(actor.service.agent_turn_ledger().turns().len(), 1);
    }
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&predecessor)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Completed
    );
}

/// The actual actor's existing history drain starts the blocking source worker.
/// The physical flock excludes that read while actor control remains usable;
/// release admits exactly the next controller iteration without HTTP/actions.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_source_real_worker_keeps_actor_responsive() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (fixture, service, primary, predecessor) = queued(Some((started.clone(), release.clone())));
    let lease = Lease::hold(&fixture.root);
    let (handle, mut actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    let now = Instant::now();
    actor.dispatch_pending_agent_prompt_history();
    assert!(now.elapsed() < Duration::from_millis(500));
    let client = async {
        let claimed = tokio::time::timeout(Duration::from_secs(3), started.notified()).await;
        release.notify_one();
        let physical = tokio::time::timeout(Duration::from_secs(3), started.notified()).await;
        let alive = handle.lifecycle_state().await;
        let listed = handle
            .execute_terminal_command(primary, "list-panes".into())
            .await;
        let before = handle.pending_agent_provider_tasks().await;
        drop(lease);
        let ready = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let tasks = handle.pending_agent_provider_tasks().await.unwrap();
                if tasks.iter().any(|task| task.turn_id != predecessor) {
                    break tasks;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        let shutdown = handle.shutdown().await;
        (claimed, physical, alive, listed, before, ready, shutdown)
    };
    let ((claimed, physical, alive, listed, before, ready, shutdown), exit) =
        tokio::join!(client, actor.run());
    claimed.unwrap();
    physical.unwrap();
    alive.unwrap();
    listed.unwrap();
    shutdown.unwrap();
    assert!(
        before
            .unwrap()
            .iter()
            .all(|task| task.turn_id == predecessor)
    );
    let diagnostic = exit
        .service
        .pane_screen("%1")
        .map(|screen| {
            screen
                .normal_content_lines()
                .into_iter()
                .filter(|line| {
                    line.contains("loop:") || line.contains("failed") || line.contains("error")
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let next = ready
        .unwrap_or_else(|error| panic!("next iteration not ready: {error}; {diagnostic}"))
        .into_iter()
        .find(|task| task.turn_id != predecessor)
        .unwrap();
    assert_eq!(
        exit.service
            .agent_loop_turn(&next.turn_id)
            .unwrap()
            .iteration,
        2
    );
    assert_eq!(
        exit.service
            .agent_turn_ledger()
            .turn(&predecessor)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Completed
    );
    let context = &exit.service.agent_turn_contexts()[&next.turn_id];
    assert!(context.has_replay_owner());
    assert!(
        context
            .blocks()
            .iter()
            .any(|block| block.content.contains("[loop goal: unmet]"))
    );
}

/// Adoption cannot read the original source under its held lease. Duplicate
/// original reads/callbacks leave the already accepted next turn/controller intact.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_source_adoption_is_read_free_and_duplicate_is_inert() {
    let (fixture, service, _, predecessor) = queued(None);
    let (_, mut actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    let service = &mut actor.service;
    let work = take(service);
    let read = work.execute();
    let duplicate = work.execute();
    assert!(read.is_ok(), "{read:?}");
    let turns = service.agent_turn_ledger().turns().len();
    let lease = Lease::hold(&fixture.root);
    let now = Instant::now();
    let adopted = service.complete_loop_continuation_source(&work, read);
    let elapsed = now.elapsed();
    drop(lease);
    assert!(elapsed < Duration::from_millis(500));
    assert!(adopted.unwrap());
    let next = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .running_turn_id
        .clone()
        .unwrap();
    assert_ne!(next, predecessor);
    assert!(
        !service
            .complete_loop_continuation_source(&work, duplicate)
            .unwrap()
    );
    assert_eq!(service.agent_turn_ledger().turns().len(), turns + 1);
    assert_eq!(
        service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .running_turn_id
            .as_deref(),
        Some(next.as_str())
    );
    assert_eq!(service.agent_loop_state("%1").unwrap().iteration, 2);
}

/// The human first prompt may offer its configured hook; automatic history
/// adoption is not permission to offer that hook again.
#[tokio::test(flavor = "current_thread")]
async fn budget_loop_reuse_continuation_does_not_offer_unclaimed_submit_hook() {
    let (_fixture, mut service, _, predecessor) = queued_with_setup(None, false, |service| {
        let mut layers = service.config_layers().to_vec();
        layers[0].text.push_str(
            "\n[hooks.loop_submit_fixture]\nevent=\"user_prompt_submit\"\nprogram=\"/bin/true\"\non_failure=\"warn\"\n",
        );
        service.replace_config_layers(layers).unwrap();
        service.use_hook_effect_adapter();
    });
    let is_submit_hook = |effect: &RuntimeSideEffect| {
        matches!(effect,
            RuntimeSideEffect::RunProgramHook { plan, .. } if plan.hook_id == "loop_submit_fixture"
        )
    };
    assert_eq!(
        service
            .drain_program_hook_transition()
            .side_effects
            .iter()
            .filter(|effect| is_submit_hook(effect))
            .count(),
        1
    );
    service.enable_runtime_budget_membership_for_tests();
    let work = take(&mut service);
    let read = work.execute();
    assert!(
        service
            .complete_loop_continuation_source(&work, read)
            .unwrap()
    );
    let turns = service.agent_turn_ledger().turns();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].turn_id, predecessor);
    let offers = service.drain_program_hook_transition().side_effects;
    assert!(
        !offers.iter().any(is_submit_hook),
        "the automatic iteration has no independent submit-hook claim"
    );
}

/// Terminal export must retain each imported original occurrence in its source
/// domain and account new diagnostics once. The actual second history read
/// validates those rows against unchanged escrow and preserves their records.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_source_terminal_export_preserves_originals_and_accounts_recovery() {
    use crate::test_support::replay_epoch::CONVERSATION;
    use mez_agent::transcript::{TranscriptContextEvent, TranscriptContextRecord};
    let (fixture, mut service, _, predecessor) = queued(None);
    let original = fixture
        .source
        .context()
        .chronology()
        .iter()
        .find(|event| event.sequence() == fixture.instruction)
        .unwrap()
        .record()
        .occurrence_id();
    let rows = fixture.store.inspect(CONVERSATION).unwrap();
    let mut recovery = Vec::new();
    let mut users = 0;
    for row in rows
        .iter()
        .filter(|row| row.role == mez_agent::TranscriptRole::System)
    {
        let Some(record) = TranscriptContextRecord::from_transcript_content(&row.content).unwrap()
        else {
            assert!(
                TranscriptContextEvent::from_transcript_content(&row.content).is_none(),
                "unaccounted semantic row: {}",
                row.content
            );
            continue;
        };
        assert_ne!(
            record.record().occurrence_id(),
            original,
            "imported user occurrence was reattributed to the current producer"
        );
        match record.event() {
            TranscriptContextEvent::TaskAdmission { .. } => {
                users += 1;
                assert_eq!(row.turn_id, predecessor);
            }
            TranscriptContextEvent::ExecutionBlock {
                label,
                execution_group_id,
                ordinal,
                ..
            } if label == "canonical recovery facts" => {
                assert!(execution_group_id.is_some());
                assert_eq!(*ordinal, Some(1));
                recovery.push(record.record());
            }
            _ => {}
        }
    }
    assert_eq!(users, 1);
    assert_eq!(recovery.len(), 1);
    let before = std::fs::read(fixture.store.transcript_path(CONVERSATION).unwrap()).unwrap();
    let work = take(&mut service);
    assert!(work.execute().is_ok());
    assert!(work.execute().is_ok());
    assert_eq!(
        std::fs::read(fixture.store.transcript_path(CONVERSATION).unwrap()).unwrap(),
        before
    );
    let (identity, _) = fixture
        .store
        .load_replay_epoch(CONVERSATION, mez_agent::AgentContext::empty())
        .unwrap()
        .unwrap();
    assert_eq!(
        identity, fixture.identity,
        "terminal diagnostics must not publish a new head"
    );
}

/// Source failure retires the controller locally and preserves the completed
/// predecessor/binding. It cannot rerun that provider or poison inline control.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_source_corruption_is_local_failure() {
    let (fixture, mut service, primary, predecessor) = queued(None);
    let work = take(&mut service);
    std::fs::write(
        fixture
            .root
            .join(crate::test_support::replay_epoch::CONVERSATION)
            .join("compaction-epoch.json"),
        b"broken required source",
    )
    .unwrap();
    let read = work.execute();
    assert!(read.is_err());
    assert!(
        service
            .complete_loop_continuation_source(&work, read)
            .unwrap()
    );
    assert!(service.agent_loop_state("%1").is_none());
    assert_eq!(
        service
            .agent_turn_ledger()
            .turn(&predecessor)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Completed
    );
    assert!(
        service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .running_turn_id
            .is_none()
    );
    service
        .execute_agent_shell_command(&primary, "/directive unaffected inline control")
        .unwrap();
}

/// Exact cancellation/configuration/binding/controller fences remain live after
/// the read. Failure removes only the original controller; a different current
/// controller or independently replaced conversation is never adopted over.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_source_late_results_preserve_replacement_ownership() {
    for change in ["stop", "config", "binding", "controller"] {
        let (_fixture, mut service, primary, predecessor) = queued(None);
        let work = take(&mut service);
        let read = work.execute();
        assert!(read.is_ok(), "{change}: {read:?}");
        let turns = service.agent_turn_ledger().turns().len();
        match change {
            "stop" => {
                service
                    .execute_agent_shell_command(&primary, "/stop")
                    .unwrap();
            }
            "config" => {
                service.replace_config_layers(Vec::new()).unwrap();
            }
            "binding" => {
                service
                    .agent_shell_store_mut()
                    .bind_conversation("%1", "replacement-reuse-conversation", 0)
                    .unwrap();
            }
            "controller" => {
                let id = service.agent_loop_state("%1").unwrap().loop_id.clone();
                service.agent_loop_state_mut_by_id(&id).unwrap().iteration += 1;
            }
            _ => unreachable!(),
        }
        let _ = service
            .complete_loop_continuation_source(&work, read)
            .unwrap();
        assert_eq!(service.agent_turn_ledger().turns().len(), turns, "{change}");
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&predecessor)
                .unwrap()
                .state,
            mez_agent::AgentTurnState::Completed
        );
        assert!(
            service
                .agent_shell_store()
                .get("%1")
                .unwrap()
                .running_turn_id
                .is_none()
        );
        if change == "controller" {
            assert_eq!(service.agent_loop_state("%1").unwrap().iteration, 3);
        } else {
            assert!(service.agent_loop_state("%1").is_none(), "{change}");
        }
        if change == "binding" {
            assert_eq!(
                service.agent_shell_store().get("%1").unwrap().session_id,
                "replacement-reuse-conversation"
            );
        }
    }
}

/// A second pane can accept a genuine interruption candidate for the same
/// conversation after the primary worker read, without changing its binding
/// counters. That original chronology custody must still fence adoption.
#[tokio::test(flavor = "current_thread")]
async fn runtime_loop_reuse_source_rechecks_late_bookkeeping_at_adoption() {
    let (_fixture, service, primary, predecessor) = queued(None);
    let (_, mut actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    let service = &mut actor.service;
    let work = take(service);
    let read = work.execute();
    assert!(read.is_ok(), "{read:?}");
    let conversation = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let other = service
        .session_mut_for_tests()
        .split_active_pane(&primary, mez_mux::layout::SplitDirection::Vertical)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume(other.as_str())
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation(other.as_str(), &conversation, 0)
        .unwrap();
    service
        .session_mut_for_tests()
        .select_pane(&primary, other.as_str())
        .unwrap();
    service
        .begin_agent_prompt_history_preparation(
            primary.clone(),
            other.as_str(),
            "retain this actual interrupted secondary prompt",
        )
        .unwrap();
    let prompt = service
        .take_pending_agent_prompt_history_for_tests()
        .pop()
        .unwrap();
    assert!(service.claim_agent_prompt_history_preparation(&prompt));
    let history =
        crate::runtime::execute_runtime_agent_prompt_history_work(prompt.history_work.clone());
    assert!(
        service
            .complete_agent_prompt_history_preparation(&prompt, history)
            .unwrap()
    );
    service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    assert!(service.check_agent_history_admission("%1").is_err());
    assert!(
        service
            .validate_loop_source_work(&work)
            .unwrap_err()
            .message()
            .contains("bookkeeping must settle")
    );
    let turns = service.agent_turn_ledger().turns().len();
    assert!(
        service
            .complete_loop_continuation_source(&work, read)
            .unwrap()
    );
    assert!(service.agent_loop_state("%1").is_none());
    assert!(
        service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .running_turn_id
            .is_none()
    );
    assert_eq!(service.agent_turn_ledger().turns().len(), turns);
    assert_eq!(
        service
            .agent_turn_ledger()
            .turn(&predecessor)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Completed
    );
    assert_eq!(
        service.claim_bookkeeping_candidates().len(),
        1,
        "original unchecked candidate was consumed by loop failure"
    );
}

/// Actual NoStore terminal cleanup retains the latest canonical body. Reuse
/// continuation consumes its accounted recovery observation once without an
/// archive read/write or a durable head for the ephemeral target.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_source_no_store_preserves_latest_body_and_parent() {
    use crate::test_support::replay_epoch::CONVERSATION;
    let (fixture, mut service, _, predecessor) = queued_with_policy(None, true);
    let target = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    assert_ne!(target, CONVERSATION);
    assert!(service.agent_shell_store().get("%1").unwrap().ephemeral);
    let preview = service
        .agent_context_for_pane_prompt("%1", "inspect latest frozen body", 0)
        .unwrap();
    let recovery = preview
        .chronology()
        .iter()
        .filter(|event| {
            event.block().source == mez_agent::ContextSourceKind::CommittedEvidence
                && event.block().label == "canonical recovery facts"
        })
        .map(|event| (event.block().clone(), event.record()))
        .collect::<Vec<_>>();
    assert_eq!(recovery.len(), 1);
    let (_, mut actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    let work = take(&mut actor.service);
    let lease = Lease::hold(&fixture.root);
    let now = Instant::now();
    let read = work.execute();
    assert!(read.is_ok(), "{read:?}");
    actor
        .service
        .complete_loop_continuation_source(&work, read)
        .unwrap();
    assert!(now.elapsed() < Duration::from_millis(500));
    drop(lease);
    let next = actor
        .service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .running_turn_id
        .as_ref()
        .unwrap();
    assert_ne!(next, &predecessor);
    let context = &actor.service.agent_turn_contexts()[next];
    let actual = context
        .chronology()
        .iter()
        .filter(|event| {
            event.block().source == mez_agent::ContextSourceKind::CommittedEvidence
                && event.block().label == "canonical recovery facts"
        })
        .map(|event| (event.block().clone(), event.record()))
        .collect::<Vec<_>>();
    assert_eq!(actual, recovery);
    assert!(context.has_replay_owner());
    assert!(fixture.store.inspect(CONVERSATION).unwrap().is_empty());
    assert!(
        !fixture
            .root
            .join(&target)
            .join("compaction-epoch.json")
            .exists()
    );
    assert_eq!(
        fixture
            .store
            .load_replay_epoch(CONVERSATION, mez_agent::AgentContext::empty())
            .unwrap()
            .unwrap()
            .0,
        fixture.identity
    );
}

/// Exact stale-claim cancellation and actual runtime shutdown release retained
/// map entries when queued work retires, with no source read or new turn.
#[tokio::test(flavor = "current_thread")]
async fn runtime_loop_reuse_source_queued_cancellation_retires_without_read() {
    for shutdown in [false, true] {
        let (_fixture, service, _, _) = queued(None);
        let (_, mut actor) =
            AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
        let held = (0..7)
            .map(|_| actor.service.reserve_agent_source_preparation().unwrap())
            .collect::<Vec<_>>();
        let pending = actor
            .service
            .take_pending_agent_history_preparations()
            .pop()
            .unwrap();
        let RuntimeAgentHistoryPreparationDispatch::LoopContinuation(work) = pending else {
            panic!("internal continuation was submitted as a user prompt");
        };
        let turns = actor.service.agent_turn_ledger().turns().len();
        if shutdown {
            actor
                .service
                .apply_supervisor_shutdown_event("queued source cancellation test", false)
                .unwrap();
        } else {
            actor.service.replace_config_layers(Vec::new()).unwrap();
        }
        assert!(!actor.service.claim_loop_continuation_source(&work).unwrap());
        assert_eq!(actor.service.agent_turn_ledger().turns().len(), turns);
        if !shutdown {
            assert!(actor.service.agent_loop_state("%1").is_none());
        }
        drop(work);
        assert!(actor.service.reserve_agent_source_preparation().is_ok());
        drop(held);
    }
}

/// A cancelled physical reader retains its source slot until the actual work
/// and late result retire, including when the logical controller already ended.
#[tokio::test(flavor = "current_thread")]
async fn loop_reuse_source_cancelled_reader_retains_capacity() {
    let (fixture, service, primary, _) = queued(None);
    let (_, mut actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    let service = &mut actor.service;
    let held = (0..7)
        .map(|_| service.reserve_agent_source_preparation().unwrap())
        .collect::<Vec<_>>();
    let work = take(service);
    let lease = Lease::hold(&fixture.root);
    let (started, ready) = tokio::sync::oneshot::channel();
    let worker = tokio::task::spawn_blocking(move || {
        let _ = started.send(());
        let read = work.execute();
        (work, read)
    });
    ready.await.unwrap();
    service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    assert!(service.agent_loop_state("%1").is_none());
    let bounded = service.reserve_agent_source_preparation().is_err();
    let waiting = !worker.is_finished();
    drop(lease);
    let (work, read) = worker.await.unwrap();
    assert!(bounded && waiting);
    assert!(
        !service
            .complete_loop_continuation_source(&work, read)
            .unwrap()
    );
    drop(work);
    drop(held);
    assert!(service.reserve_agent_source_preparation().is_ok());
}
