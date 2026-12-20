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
    let (fixture, mut service, primary) = setup();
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
    for row in batch.entries() {
        assert_eq!(
            saved
                .iter()
                .filter(|saved| saved.sequence == row.sequence)
                .count(),
            1
        );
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
