//! Request-bound lifecycle recovery through genuine actor-owned provider leases.
//!
//! Each response uses real preparation, policy planning and completion ingress.
//! Original parents consume canonical evidence before their next admitted
//! inference. Workflows cover one-slot scheduling, ordinary correlated replies,
//! exact lifecycle outcomes and overlapping native-result custody. Typed provider
//! persistence executes against fixture-owned stores and settles through its
//! real generation. The native overlap case also checks original bookkeeping;
//! these seams do not claim full archive-worker coverage.

use super::*;
use crate::host::async_runtime::actor::coalesce::async_runtime_current_unix_millis;

mod cycle;
mod integrated_budget;
mod stall;

/// An exact owned terminal outcome may arrive while the original parent owns
/// an actual native command result. It must neither settle that Running action
/// nor admit a concurrent provider. The real native callback completes first;
/// only then may a genuine parent claim consume both exact result sources and
/// perform useful typed persistence before completing the same original task.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_owned_outcome_preserves_running_native_result_gate() {
    let (mut actor, parent, child, mut generations, _) =
        actor_fixture_with_lifetime(2, Vec::new(), mez_agent::SubagentLifetime::Persistent).await;
    let message = request(&mut actor, &parent, &child.agent_id, &mut generations).await;
    park(&mut actor, &parent, &message, &mut generations).await;
    unrelated_mail(&mut actor, &parent);
    step(
        &mut actor,
        &parent,
        vec![AgentAction {
            id: "native-pending".into(),
            payload: AgentActionPayload::ShellCommand {
                summary: "Read independent native evidence".into(),
                command: "printf NATIVE_SIBLING_RESULT".into(),
                interactive: false,
                stateful: false,
                timeout_ms: None,
            },
        }],
        &mut generations,
    )
    .await;
    let result = actor.service.agent_turn_executions()[&parent.turn_id].action_results[0].clone();
    assert_eq!(result.status, mez_agent::ActionStatus::Running);
    let native = actor
        .service
        .claim_native_shell_action(&parent.turn_id, &result.action_id)
        .unwrap()
        .unwrap();
    assert!(!native.capability_probe_only);
    let outcome = crate::runtime::execute_native_shell_dispatch(native);
    step(
        &mut actor,
        &child,
        vec![done(
            "owned-native-child-final",
            "NATIVE_SIBLING_CHILD_RESULT",
        )],
        &mut generations,
    )
    .await;
    actor
        .service
        .deliver_pending_runtime_agent_messages(async_runtime_current_unix_millis())
        .unwrap();
    assert_eq!(
        actor.service.agent_turn_executions()[&parent.turn_id].action_results[0],
        result
    );
    assert!(
        !actor
            .service
            .agent_provider_task_is_pending(&parent.turn_id)
    );
    assert_eq!(actor.service.tracked_message_request_usage().0.0, 1);
    assert!(actor.service.complete_native_shell_action(outcome).unwrap());
    let mut candidates = actor.service.claim_bookkeeping_candidates();
    assert_eq!(candidates.len(), 1);
    let work = candidates.remove(0);
    let read = work.clone();
    let history = tokio::task::spawn_blocking(move || read.execute())
        .await
        .unwrap();
    assert!(history.is_ok(), "{history:?}");
    assert!(
        !Box::pin(
            actor.handle_request(AsyncRuntimeRequest::CompleteBookkeepingCandidate {
                work,
                history,
            })
        )
        .await
    );
    admit_receipts(&mut actor).await;
    actor
        .service
        .deliver_pending_runtime_agent_messages(async_runtime_current_unix_millis())
        .unwrap();
    let (dispatch, persisted) = step(
        &mut actor,
        &parent,
        vec![record_evidence()],
        &mut generations,
    )
    .await;
    assert!(persisted > 0);
    assert_memory_saved(&actor, &parent);
    assert_eq!(
        dispatch
            .context
            .durable()
            .blocks()
            .iter()
            .filter(
                |block| block.source == mez_agent::ContextSourceKind::ActionResult
                    && block.content.contains("NATIVE_SIBLING_RESULT")
            )
            .count(),
        1
    );
    let handoffs = dispatch
        .context
        .durable()
        .blocks()
        .iter()
        .filter(|block| block.label.starts_with("request-handoff:"))
        .collect::<Vec<_>>();
    assert_eq!(handoffs.len(), 1);
    assert!(handoffs[0].content.contains("owned-child-completion:"));
    assert_eq!(
        dispatch
            .context
            .durable()
            .blocks()
            .iter()
            .filter(|block| { block.content.contains("NATIVE_SIBLING_CHILD_RESULT") })
            .count(),
        1
    );
    assert_eq!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    step(
        &mut actor,
        &parent,
        vec![done(
            "native-parent-done",
            "used both exact native and owned results",
        )],
        &mut generations,
    )
    .await;
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Completed
    );
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 2);
    assert_eq!(generations, (1..=7).collect());
    assert_eq!(
        actor
            .service
            .message_service()
            .snapshot_state()
            .unwrap()
            .accepted_messages
            .iter()
            .filter(|row| row.envelope.id == message)
            .count(),
        1
    );
}

/// A real provider response blocks on Ask, releases its sole scheduler slot,
/// and resumes only after the primary's actual approval. Failure after accepted
/// send publication must retain the Succeeded result in its original transcript
/// handoff even when scheduler startup retires the live turn. Reusing that exact
/// decision cannot resend or change the accepted request's frozen intent.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_approved_send_retains_result_after_late_publication_failure() {
    let (mut actor, parent, child, mut generations, primary) =
        actor_fixture_with_lifetime(1, Vec::new(), mez_agent::SubagentLifetime::Persistent).await;
    let peer = actor
        .service
        .ensure_runtime_message_identity(
            "agent-late-approved-send-peer",
            None,
            "worker",
            &[],
            async_runtime_current_unix_millis(),
        )
        .unwrap();
    actor
        .service
        .set_pane_approval_policy_override(&parent.pane_id, Some(mez_agent::ApprovalPolicy::Ask));
    let mut action = send(
        "late-approved-send",
        peer.agent_id.as_str(),
        "LATE_APPROVED_SEND",
    );
    if let AgentActionPayload::SendMessage { expect_reply, .. } = &mut action.payload {
        *expect_reply = true;
    }
    step(&mut actor, &parent, vec![action], &mut generations).await;
    assert_eq!(
        actor.service.agent_turn_executions()[&parent.turn_id].action_results[0].status,
        mez_agent::ActionStatus::Blocked
    );
    let approval = actor
        .service
        .blocked_approvals()
        .pending()
        .into_iter()
        .find(|approval| {
            approval.pane_id == parent.pane_id && approval.action_kind == "send_message"
        })
        .unwrap()
        .clone();
    step(
        &mut actor,
        &child,
        vec![done("idle-before-approval", "initial child finished")],
        &mut generations,
    )
    .await;
    actor
        .service
        .fail_next_approved_message_late_publication_for_tests();
    let mut connection =
        crate::control::ControlConnectionState::trusted_existing_client(primary.clone());
    let body = serde_json::json!({"jsonrpc":"2.0", "id":"late-approved-send",
        "method":"approval/decide", "params":{"approval_id":approval.id,
        "decision":"approve", "idempotency_key":"late-approved-send"}})
    .to_string();
    let input = crate::control::encode_control_body(&body);
    let (output, _) = actor
        .service
        .handle_control_input_for_connection(&input, 4096, &mut connection)
        .unwrap();
    let (error, _) = crate::control::decode_control_frame(&output, 4096).unwrap();
    assert!(
        error.contains("approved message late publication failure"),
        "{error}"
    );
    let decided = actor
        .service
        .blocked_approvals()
        .get(&approval.id)
        .unwrap()
        .clone();
    assert_eq!(
        decided.decision,
        Some(mez_agent::permissions::ApprovalDecision::Approve)
    );
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Failed
    );
    assert!(
        !actor
            .service
            .agent_turn_executions()
            .contains_key(&parent.turn_id)
    );
    assert!(
        !actor
            .service
            .agent_provider_task_is_pending(&parent.turn_id)
    );
    let state = actor.service.message_service().snapshot_state().unwrap();
    let accepted = state
        .accepted_messages
        .iter()
        .filter(|row| row.envelope.payload == "LATE_APPROVED_SEND")
        .collect::<Vec<_>>();
    assert_eq!(accepted.len(), 1);
    let message = accepted[0].envelope.id.clone();
    let snapshot = actor
        .service
        .retained_completion_snapshot_for_tests(&parent.turn_id)
        .unwrap()
        .expect("the original transcript must retain its accepted result through cleanup");
    let snapshot: serde_json::Value = serde_json::from_slice(&snapshot).unwrap();
    assert_eq!(snapshot["turn"], parent.turn_id);
    assert_eq!(snapshot["conversation"], parent.conversation_id);
    let results = snapshot["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["role"] == "tool")
        .filter_map(|entry| entry["content"].as_str())
        .filter(|content| {
            content.contains(&message)
                && content.contains("send_message")
                && content.contains("succeeded")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        results.len(),
        1,
        "late publication lost the canonical Succeeded result after actual acceptance"
    );
    let (_, data) = results[0].split_once("\ndata: ").unwrap();
    let result: serde_json::Value = serde_json::from_str(data).unwrap();
    assert_eq!(result["message_id"], message);
    assert_eq!(result["expect_reply"], true);
    assert_eq!(
        actor
            .service
            .resume_approved_blocked_agent_action(&approval.id, &decided, &primary,)
            .unwrap(),
        None
    );
    assert_eq!(
        actor.service.message_service().snapshot_state().unwrap(),
        state
    );
    assert_eq!(generations, (1..=3).collect());
}

/// A preceding append is writer work, not another provider phase. Run it only
/// after the ordered lane grants its original selected journal and witness.
async fn settle_head_append(actor: &mut DialogueActor) -> bool {
    if !matches!(
        actor
            .side_effect_routes
            .inspect_queued_persistence_for_tests(1)
            .as_slice(),
        [RuntimeSideEffect::PersistTranscriptEntries { .. }]
    ) {
        return false;
    }
    let mut offers = actor.drain_persistence_attempts(1, false, true).unwrap();
    let Some((effect, attempt)) = offers.pop() else {
        return false;
    };
    let RuntimeSideEffect::PersistTranscriptEntries { store, path, batch } = effect else {
        unreachable!("the ordered append head changed before the drain");
    };
    assert!(attempt.is_some(), "append must retain the original witness");
    let event = crate::host::async_runtime::side_effects::execute_ordinary_append(
        store, path, batch, attempt,
    )
    .await;
    assert!(
        matches!(&event, PersistenceEvent::TranscriptClaim { outcome, .. }
        if matches!(outcome.as_ref(), PersistenceEvent::TranscriptCompleted { .. })),
        "{event:?}"
    );
    let mut events = RuntimeEventBatch::new();
    events.push(RuntimeEvent::Persistence(event));
    assert_eq!(
        actor
            .apply_runtime_event_batch(events)
            .await
            .unwrap()
            .applied,
        1
    );
    true
}

/// Advances only the head maintenance and presentation writes. Retention can
/// recur after a child retires, not just when the actor starts.
async fn settle_dialogue_history_predecessors(actor: &mut DialogueActor) {
    let conversation = actor
        .service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    super::super::replay_epoch_publication::settle_receipt_prerequisite_writes(
        actor,
        &conversation,
    )
    .await;
}

/// Runs existing append-receipt admission and dispatches only actual worker
/// requests received through bounded actor ingress. A notifier and watchdog
/// replace sleeps; no invented success acknowledgement releases the lane.
async fn admit_receipts(actor: &mut DialogueActor) {
    let _ = actor.start_transcript_receipt_admission(
        0,
        crate::host::async_runtime::actor::TranscriptReceiptReply::Startup,
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while actor.side_effect_routes.has_held_transcript_receipts() {
            settle_dialogue_history_predecessors(actor).await;
            if settle_head_append(actor).await {
                continue;
            }
            let notify = actor.request_ingress_notify.clone();
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let request = {
                let mut ingress = actor.request_ingress.lock().unwrap();
                ingress
                    .normal_requests
                    .pop_front()
                    .or_else(|| ingress.maintenance_requests.pop_front())
                    .or_else(|| ingress.urgent_requests.pop_front())
                    .or_else(|| ingress.interactive_requests.pop_front())
            };
            if let Some(request) = request {
                if let AsyncRuntimeRequest::CompleteTranscriptReceipts { results, .. } =
                    &request.envelope.request
                {
                    assert!(!results.is_empty());
                    assert!(
                        results.iter().all(|(_, result)| result.is_ok()),
                        "{results:?}"
                    );
                }
                assert!(!Box::pin(actor.handle_request(request.envelope.request)).await);
            } else {
                notified.await;
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        let head = actor
            .side_effect_routes
            .inspect_queued_persistence_for_tests(1);
        panic!(
            "actual transcript receipt admission must finish; queued head: {:?}",
            head.first().map(std::mem::discriminant)
        );
    });
}

/// Executes actual provider-persistence work and its typed settlement, including
/// fork preparation. Other persistence families are outside this worker seam;
/// they cannot manufacture a provider settlement or grant a request dependency.
pub(super) async fn settle_provider_work(actor: &mut DialogueActor) -> usize {
    Box::pin(settle_provider_work_observing_child(actor, None)).await
}

async fn settle_provider_work_observing_child(
    actor: &mut DialogueActor,
    expected: Option<(&str, u64, &(String, String), bool)>,
) -> usize {
    let mut settled = 0;
    for _ in 0..64 {
        admit_receipts(actor).await;
        settle_dialogue_history_predecessors(actor).await;
        if settle_head_append(actor).await {
            continue;
        }
        let effects = actor.drain_persistence_side_effects(1).unwrap();
        let found = !effects.is_empty();
        for effect in effects {
            if let RuntimeSideEffect::SettleAgentProviderPersistence { work } = effect {
                assert!(settled < 8, "provider persistence failed to quiesce");
                let outcome = tokio::task::spawn_blocking(move || {
                    crate::runtime::execute_agent_provider_persistence_work(*work)
                })
                .await
                .unwrap()
                .unwrap();
                let child = expected.filter(|(turn, generation, _, _)| {
                    *turn == outcome.turn.turn_id && *generation == outcome.generation
                });
                if let Some((turn, _, root, attributed)) = child {
                    assert!(actor.service.has_joined_subagent_dependency(turn));
                    assert_eq!(
                        actor.service.budget_joined_result_pending_for_tests(root),
                        attributed
                    );
                }
                let mut batch = RuntimeEventBatch::new();
                batch.push(RuntimeEvent::AgentProvider(
                    AgentProviderEvent::PersistenceSettled {
                        outcome: Box::new(outcome),
                    },
                ));
                assert_eq!(
                    actor
                        .apply_runtime_event_batch(batch)
                        .await
                        .unwrap()
                        .applied,
                    1
                );
                if let Some((turn, _, root, _)) = child {
                    assert!(!actor.service.has_joined_subagent_dependency(turn));
                    assert!(!actor.service.budget_joined_result_pending_for_tests(root));
                    // The supervised writer owns the child append and its
                    // acknowledgment from here. Do not drain that offer here.
                    return settled + 1;
                }
                settled += 1;
            }
        }
        if !found {
            assert!(
                expected.is_none(),
                "original child persistence event was not applied"
            );
            return settled;
        }
    }
    panic!("provider persistence failed to reach a bounded quiescent boundary");
}

/// Admits exactly one real lease, applies its response and settles any resulting
/// typed provider persistence. Duplicate ingress must not repeat accepted effects.
async fn step(
    actor: &mut DialogueActor,
    turn: &mez_agent::AgentTurnRecord,
    mut actions: Vec<AgentAction>,
    generations: &mut std::collections::BTreeSet<u64>,
) -> (crate::runtime::RuntimeAgentProviderDispatch, usize) {
    for (index, action) in actions.iter_mut().enumerate() {
        action.id = format!("action-{}", index + 1);
    }
    let dispatch = claim(actor, turn).await;
    assert!(generations.insert(dispatch.claim_generation));
    let execution = execute(&dispatch, &response(actions)).await;
    assert_eq!(complete(actor, &dispatch, execution.clone()).await, 1);
    assert_eq!(complete(actor, &dispatch, execution).await, 0);
    let settled = settle_provider_work(actor).await;
    (dispatch, settled)
}

/// Tracks a genuine accepted send and reads its runtime-returned message ID.
async fn request(
    actor: &mut DialogueActor,
    parent: &mez_agent::AgentTurnRecord,
    peer: &str,
    generations: &mut std::collections::BTreeSet<u64>,
) -> String {
    let mut action = send("request-send", peer, "ACTOR_EXACT_REQUEST");
    if let AgentActionPayload::SendMessage { expect_reply, .. } = &mut action.payload {
        *expect_reply = true;
    }
    step(actor, parent, vec![action], generations).await;
    let execution = &actor.service.agent_turn_executions()[&parent.turn_id];
    let result = execution
        .action_results
        .iter()
        .find(|r| r.action_type == "send_message")
        .unwrap();
    assert_eq!(result.status, mez_agent::ActionStatus::Succeeded);
    let value: serde_json::Value =
        serde_json::from_str(result.structured_content_json.as_deref().unwrap()).unwrap();
    value["message_id"].as_str().unwrap().into()
}

/// Parks on the accepted ID in a separate provider batch, freeing the one slot.
async fn park(
    actor: &mut DialogueActor,
    parent: &mez_agent::AgentTurnRecord,
    message: &str,
    generations: &mut std::collections::BTreeSet<u64>,
) {
    step(
        actor,
        parent,
        vec![AgentAction {
            id: "request-wait".into(),
            payload: AgentActionPayload::Wait {
                for_message: Some(message.into()),
                from_agent: None,
            },
        }],
        generations,
    )
    .await;
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Blocked
    );
}

/// Verifies exact typed wait settlement before a later response replaces the
/// stored execution. Ordinary bridge mail alone cannot produce this witness.
fn assert_outcome(
    actor: &DialogueActor,
    parent: &mez_agent::AgentTurnRecord,
    reason: &str,
    progress: bool,
) {
    let execution = &actor.service.agent_turn_executions()[&parent.turn_id];
    let waits: Vec<_> = execution
        .action_results
        .iter()
        .filter(|r| r.action_type == "wait")
        .collect();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].status, mez_agent::ActionStatus::Succeeded);
    let value: serde_json::Value =
        serde_json::from_str(waits[0].structured_content_json.as_deref().unwrap()).unwrap();
    assert_eq!(value["state"], reason);
    assert_eq!(value["dependency_satisfied"], true);
    assert_eq!(value["progress_witness"], progress);
}

/// Budget exhaustion fences reacquisition, not settlement of an accepted reply.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_exhausted_root_settles_original_reply_without_reacquiring() {
    for (enroll_before_wait, storeless) in [(true, false), (false, false), (true, true)] {
        Box::pin(qualify_exhausted_request_wait(
            enroll_before_wait,
            storeless,
            false,
        ))
        .await;
    }
}

/// A sufficient durable lift clears only the numeric hold. The selected
/// request must still settle before the original parent becomes runnable.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_budget_lift_does_not_settle_pending_wait() {
    Box::pin(qualify_exhausted_request_wait(true, false, true)).await;
}

async fn qualify_exhausted_request_wait(
    enroll_before_wait: bool,
    storeless: bool,
    lift_before_reply: bool,
) {
    use mez_agent::messaging::{Envelope, MessageScope, Recipient};

    let (mut actor, parent, _, mut generations, primary) = Box::pin(actor_fixture_with_lifetime(
        2,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
    ))
    .await;
    let peer = actor
        .service
        .ensure_runtime_message_identity(
            "agent-independent-budget-answerer",
            None,
            "worker",
            &[],
            async_runtime_current_unix_millis(),
        )
        .unwrap();
    let message = Box::pin(request(
        &mut actor,
        &parent,
        peer.agent_id.as_str(),
        &mut generations,
    ))
    .await;
    // Keep the real in-flight claim unchanged. Only the membership at the
    // moment the actor selects the wait edge differs between the two cases.
    let dispatch = Box::pin(claim(&mut actor, &parent)).await;
    assert!(generations.insert(dispatch.claim_generation));
    let execution = Box::pin(execute(
        &dispatch,
        &response(vec![AgentAction {
            id: "action-1".into(),
            payload: AgentActionPayload::Wait {
                for_message: Some(message.clone()),
                from_agent: None,
            },
        }]),
    ))
    .await;
    if enroll_before_wait {
        Box::pin(enroll_original_root(&mut actor, &parent)).await;
    }
    if storeless {
        actor
            .service
            .set_storeless_turn_history_for_tests(parent.turn_id.clone());
        assert!(
            actor
                .service
                .agent_turn_transcript_store(&parent.turn_id)
                .is_none()
        );
        assert!(actor.service.runtime_budget_membership_is_ready(&parent));
    }
    assert_eq!(
        Box::pin(complete(&mut actor, &dispatch, execution)).await,
        1
    );
    Box::pin(settle_provider_work(&mut actor)).await;
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Blocked
    );
    assert_ne!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );

    let root = Box::pin(exhaust_original_root(&mut actor, &parent)).await;
    assert_eq!(
        actor.service.budget_request_wait_pending_for_tests(&root),
        enroll_before_wait
    );
    let work = actor
        .service
        .prepare_budget_activity_read(&parent.turn_id)
        .unwrap()
        .unwrap();
    let read = tokio::task::spawn_blocking(move || work.execute())
        .await
        .unwrap();
    assert!(actor.service.apply_budget_activity_read(*read));
    let report = actor
        .service
        .runtime_budget_root_report(&root)
        .expect("exhausted root report");
    assert_eq!(
        report.state,
        if enroll_before_wait {
            crate::runtime::RuntimeBudgetRootState::BudgetExhaustedDraining
        } else {
            crate::runtime::RuntimeBudgetRootState::BudgetExhaustedQuiescent
        }
    );
    assert!(report.exhausted_input);
    assert_eq!(
        report.pending_components.contains(&"targeted wait"),
        enroll_before_wait
    );
    assert!(report.limits.is_some());
    let notice = format!(
        "sessiontokenbudgetdraining;root{};originaltargetedwaitsettlementpending",
        root.1
    );
    let screen: String = actor
        .service
        .pane_screen(&parent.pane_id)
        .unwrap()
        .normal_content_lines()
        .join("\n")
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '│')
        .collect();
    assert_eq!(
        screen.matches(&notice).count(),
        usize::from(enroll_before_wait),
        "{screen}"
    );
    assert_eq!(
        screen.matches("BudgetExhausted/Draining").count(),
        usize::from(enroll_before_wait),
        "{screen}"
    );
    assert_eq!(
        screen.matches("BudgetExhausted/Quiescent").count(),
        usize::from(!enroll_before_wait),
        "{screen}"
    );
    assert!(
        report.coverage.input_complete && report.coverage.output_complete,
        "verified root coverage missing: {:?}",
        report.coverage
    );
    // Manual terminal control remains usable while the root is draining.
    actor
        .service
        .execute_terminal_command(&primary, "list-panes")
        .unwrap();
    if lift_before_reply {
        Box::pin(lift_original_wait_budget(&actor, &parent)).await;
        Box::pin(refresh_original_wait_budget(&mut actor, &parent)).await;
        assert!(
            actor
                .service
                .budget_activity_observed_unlimited_input_for_tests(&parent.turn_id)
        );
        assert_ne!(
            actor.service.tracked_message_request_usage(),
            ((0, 0, 0), 0)
        );
        assert_eq!(
            actor
                .service
                .agent_turn_ledger()
                .turn(&parent.turn_id)
                .unwrap()
                .state,
            AgentTurnState::Blocked
        );
        assert_original_wait_offers(&actor, &parent, 0);
    }
    let now = async_runtime_current_unix_millis();
    actor
        .service
        .message_service_mut()
        .accept_at_with_scope(
            &peer.agent_id,
            Envelope {
                protocol: "mmp/1",
                id: "original-reply-under-budget-hold".into(),
                message_type: "send".into(),
                time: format!("fixture:{now}"),
                sender: peer.clone(),
                recipient: Recipient::Agent(AgentId::opaque(parent.agent_id.clone()).unwrap()),
                correlation_id: Some(message),
                ttl_ms: None,
                content_type: "text/plain; charset=utf-8".into(),
                payload: "ORIGINAL_ANSWER_WHILE_EXHAUSTED".into(),
                extension_fields: Vec::new(),
            },
            MessageScope::Session,
            now,
        )
        .unwrap();
    for _ in 0..2 {
        actor
            .service
            .deliver_pending_runtime_agent_messages(now)
            .unwrap();
    }
    assert_outcome(&actor, &parent, "reply", true);
    assert!(!actor.service.budget_request_wait_pending_for_tests(&root));
    let context = &actor.service.agent_turn_contexts()[&parent.turn_id];
    assert_eq!(
        context
            .blocks()
            .iter()
            .filter(|b| b.content.contains("ORIGINAL_ANSWER_WHILE_EXHAUSTED"))
            .count(),
        1
    );
    assert_eq!(
        context
            .blocks()
            .iter()
            .filter(|b| b.label.starts_with("request-handoff:"))
            .count(),
        1
    );
    assert_eq!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    if lift_before_reply {
        for _ in 0..2 {
            Box::pin(refresh_original_wait_budget(&mut actor, &parent)).await;
            assert_original_wait_offers(&actor, &parent, 1);
        }
        return;
    }
    let report = actor
        .service
        .runtime_budget_root_report(&root)
        .expect("settled exhausted root report");
    assert_eq!(
        report.state,
        crate::runtime::RuntimeBudgetRootState::BudgetExhaustedQuiescent
    );
    assert!(report.is_quiescent());
    assert!(report.pending_components.is_empty());
    // Repeated settlement sweeps must not duplicate the proved transition.
    actor.service.refresh_budget_drain_transition_notices();
    let screen: String = actor
        .service
        .pane_screen(&parent.pane_id)
        .unwrap()
        .normal_content_lines()
        .join("\n")
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '│')
        .collect();
    assert_eq!(
        screen.matches("BudgetExhausted/Quiescent").count(),
        1,
        "{screen}"
    );
    Box::pin(assert_budget_held_reacquisition(&mut actor, &parent)).await;
    Box::pin(lift_original_wait_budget(&actor, &parent)).await;
    for _ in 0..2 {
        Box::pin(refresh_original_wait_budget(&mut actor, &parent)).await;
        assert_original_wait_offers(&actor, &parent, 1);
    }
}

/// Counts only provider offers for the original parent, not independent work.
fn assert_original_wait_offers(
    actor: &DialogueActor,
    parent: &mez_agent::AgentTurnRecord,
    count: usize,
) {
    assert_eq!(
        actor
            .service
            .pending_agent_provider_tasks()
            .iter()
            .filter(|offer| offer.turn_id == parent.turn_id)
            .count(),
        count,
        "unexpected provider offer count for the original parent"
    );
}

/// Changes only the fixture root's durable input limit, not its wait or usage.
async fn lift_original_wait_budget(actor: &DialogueActor, parent: &mez_agent::AgentTurnRecord) {
    use crate::storage::token_usage::TokenUsageStore;
    use crate::storage::token_usage::budget::operations::BudgetPolicyOperation;
    use mez_agent::token_budget::{BudgetOverride, TokenLimit};

    let store = TokenUsageStore::new(actor.1.join("usage.sqlite"));
    let conversation = parent.conversation_id.clone();
    tokio::task::spawn_blocking(move || {
        let (member, _) = store.budget_membership(&conversation).unwrap().unwrap();
        store.commit_budget_policy(&BudgetPolicyOperation {
            id: "wait-fixture-lift-original".into(),
            namespace: member.namespace,
            root: member.root,
            input: Some(BudgetOverride::Explicit(TokenLimit::Unlimited)),
            output: None,
        })
    })
    .await
    .unwrap()
    .unwrap();
}

/// Uses the ordinary actor adoption and scheduler wake after an off-actor read.
async fn refresh_original_wait_budget(
    actor: &mut DialogueActor,
    parent: &mez_agent::AgentTurnRecord,
) {
    let work = actor
        .service
        .prepare_budget_activity_read(&parent.turn_id)
        .unwrap()
        .unwrap();
    let read = tokio::task::spawn_blocking(move || work.execute())
        .await
        .unwrap();
    let (reply, received) = tokio::sync::oneshot::channel();
    assert!(
        !Box::pin(
            actor.handle_request(AsyncRuntimeRequest::ApplyBudgetActivityRead {
                read,
                wake_provider: true,
                reply,
            })
        )
        .await
    );
    assert!(received.await.unwrap().unwrap());
}

/// Installs a real numeric hold without changing the original conversation or
/// pretending that the work issued before test assembly was budget-accounted.
async fn exhaust_original_root(
    actor: &mut DialogueActor,
    parent: &mez_agent::AgentTurnRecord,
) -> (String, String) {
    use crate::storage::token_usage::TokenUsageStore;
    use crate::storage::token_usage::budget::operations::BudgetPolicyOperation;
    use mez_agent::token_budget::{BudgetLimits, BudgetOverride, TokenLimit};
    let store = TokenUsageStore::new(actor.1.join("usage.sqlite"));
    if !actor.service.runtime_budget_assembly_enabled() {
        Box::pin(enroll_original_root(actor, parent)).await;
    }
    let (member, _) = store
        .budget_membership(&parent.conversation_id)
        .unwrap()
        .unwrap();
    if store
        .budget_policy_projection()
        .unwrap()
        .committed
        .is_none()
    {
        publish_initial_policy(actor, parent);
    }
    let limit = TokenLimit::Limited(store.budget_account(&member.root).unwrap().known.input);
    let root = (member.namespace.clone(), member.root.as_str().to_owned());
    store
        .commit_budget_policy(&BudgetPolicyOperation {
            id: "wait-fixture-exhaust-original".into(),
            namespace: member.namespace,
            root: member.root,
            input: Some(BudgetOverride::Explicit(limit)),
            output: None,
        })
        .unwrap();
    let work = actor
        .service
        .prepare_budget_activity_read(&parent.turn_id)
        .unwrap()
        .unwrap();
    let read = tokio::task::spawn_blocking(move || work.execute())
        .await
        .unwrap();
    assert!(actor.service.apply_budget_activity_read(*read));
    assert!(
        actor
            .service
            .budget_activity_has_only_numeric_hold_for_tests(&parent.turn_id)
    );
    assert_eq!(
        actor
            .service
            .budget_activity_observed_limits_for_tests(&parent.turn_id),
        Some(BudgetLimits {
            input: limit,
            output: TokenLimit::Unlimited
        })
    );
    root
}

pub(super) fn publish_initial_policy(actor: &DialogueActor, parent: &mez_agent::AgentTurnRecord) {
    use crate::storage::token_usage::TokenUsageStore;
    use crate::storage::token_usage::budget::policy_projection::{
        BudgetConfigPolicy, BudgetPolicyPublication,
    };
    use mez_agent::token_budget::{BudgetLimits, BudgetReceiptId};

    let store = TokenUsageStore::new(actor.1.join("usage.sqlite"));
    let (member, _) = store
        .budget_membership(&parent.conversation_id)
        .unwrap()
        .unwrap();
    let initial = BudgetPolicyPublication {
        namespace: member.namespace,
        id: BudgetReceiptId::new("wait-fixture-initial-policy").unwrap(),
        expected_revision: 0,
        previous_digest: "a".repeat(64),
        proposed: BudgetConfigPolicy {
            source: "primary".into(),
            digest: "b".repeat(64),
            limits: BudgetLimits::default(),
        },
        supersedes: None,
    };
    store.begin_budget_policy_publication(&initial).unwrap();
    store
        .reconcile_budget_policy_publication(&initial, &initial.proposed.digest)
        .unwrap();
}

pub(super) async fn settle_original_spawn(
    actor: &mut DialogueActor,
    parent: &mez_agent::AgentTurnRecord,
) {
    use crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig;
    use crate::host::async_runtime::persistence_retirement::ProviderPhaseCustody;
    use crate::host::async_runtime::side_effects::run_async_persistence_side_effect_service_with_retirement;

    assert!(
        actor
            .service
            .agent_provider_persistence_generation(&parent.turn_id)
            .is_some()
    );
    let handle = actor.3.clone();
    let notify = actor.request_ingress_notify.clone();
    let custody = ProviderPhaseCustody::default();
    let mut writer = Box::pin(run_async_persistence_side_effect_service_with_retirement(
        &handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: 16,
            ..Default::default()
        },
        |_, _| true,
        || true,
        Some(&custody),
    ));
    let report = loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let request = {
            let mut ingress = actor.request_ingress.lock().unwrap();
            ingress
                .urgent_requests
                .pop_front()
                .or_else(|| ingress.interactive_requests.pop_front())
                .or_else(|| ingress.dequeue_normal_request())
                .or_else(|| ingress.maintenance_requests.pop_front())
        };
        if let Some(request) = request {
            assert!(!Box::pin(actor.handle_request(request.envelope.request)).await);
        } else {
            tokio::select! {
                result = &mut writer => break result.unwrap(),
                _ = notified => {},
            }
        }
    };
    assert_eq!(report.failed, 0, "{report:?}");
    assert!(report.polls < 16, "startup writer reached its poll limit");
}

pub(super) async fn enroll_original_root(
    actor: &mut DialogueActor,
    parent: &mez_agent::AgentTurnRecord,
) {
    use crate::storage::token_usage::TokenUsageStore;
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(&actor.1, std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = TokenUsageStore::new(actor.1.join("usage.sqlite"));
    store.initialize(1).unwrap();
    actor.service.set_token_usage_store(store);
    actor.service.enable_runtime_budget_membership_for_tests();
    let membership = actor
        .service
        .prepare_runtime_budget_membership(&parent.turn_id)
        .unwrap()
        .expect("original turn has a membership source");
    let prepared = tokio::task::spawn_blocking(move || membership.execute())
        .await
        .unwrap();
    actor
        .service
        .apply_runtime_budget_membership(prepared)
        .unwrap();
}

async fn assert_budget_held_reacquisition(
    actor: &mut DialogueActor,
    parent: &mez_agent::AgentTurnRecord,
) {
    assert_eq!(
        actor
            .service
            .agent_scheduler()
            .reacquiring_turns()
            .filter(|work| work.turn_id == parent.turn_id
                && work.conversation_id == parent.conversation_id)
            .count(),
        1,
        "settlement must preserve the original turn's queued reacquisition"
    );
    // Reacquisition changes scheduler ownership, not the ledger state. Only
    // the subsequent eligible scheduler start can advance the ledger.
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Blocked
    );
    let (reply, receiver) = tokio::sync::oneshot::channel();
    assert!(
        !Box::pin(
            actor.handle_request(AsyncRuntimeRequest::PrepareConfiguredAgentProviderTask {
                agent_id: AgentId::opaque(parent.agent_id.clone()).unwrap(),
                turn_id: parent.turn_id.clone(),
                reply,
            })
        )
        .await
    );
    assert!(receiver.await.unwrap().unwrap().is_none());
}

/// Original task completion must settle the spawn action without interpreting
/// that dependency result as a grant to run its exhausted parent or proof of
/// native cleanup. Hold the exact PTY termination after child persistence.
#[tokio::test(flavor = "current_thread")]
async fn joined_dialogue_actor_exhausted_parent_settles_original_task() {
    Box::pin(qualify_exhausted_parent(false, false)).await;
}

#[tokio::test(flavor = "current_thread")]
async fn joined_dialogue_actor_exhausted_parent_settles_writer_qualified_task() {
    Box::pin(qualify_exhausted_parent(true, false)).await;
}

/// A terminal provider error queues bookkeeping without a prepared read.
#[tokio::test(flavor = "current_thread")]
async fn joined_dialogue_actor_exhausted_parent_settles_failed_child_archive() {
    Box::pin(qualify_exhausted_parent(true, true)).await;
}

async fn qualify_exhausted_parent(enroll_before_spawn: bool, failed: bool) {
    use crate::host::async_runtime::client::{
        queue_independent_title, settle_independent_title_in_fixture,
    };
    use crate::host::async_runtime::pane_io::join_transferred_pane_for_tests;
    use crate::host::async_runtime::{AsyncPaneProcessIo, AsyncPtyPaneProcessIo};
    use futures_util::FutureExt;

    let (mut actor, parent, child, _, primary) = Box::pin(actor_fixture_with_storage(
        2,
        Vec::new(),
        mez_agent::SubagentLifetime::Task,
        true,
        enroll_before_spawn,
    ))
    .await;
    actor.2 = true;
    let process = actor
        .service
        .take_running_pane_process_for_adapter(&child.pane_id)
        .unwrap();
    let pid = process.primary_pid();
    let instance = actor
        .service
        .adapter_owned_pane_process_instance(&child.pane_id)
        .unwrap();
    let marker = if failed {
        "ORIGINAL_JOINED_FAILURE_WHILE_EXHAUSTED"
    } else {
        "ORIGINAL_JOINED_RESULT_WHILE_EXHAUSTED"
    };
    let observation = std::panic::AssertUnwindSafe(Box::pin(async {
        let dispatch = Box::pin(claim(&mut actor, &child)).await;
        let execution = if failed {
            None
        } else {
            Some(
                Box::pin(execute(
                    &dispatch,
                    &response(vec![done("budget-child-final", marker)]),
                ))
                .await,
            )
        };
        assert!(actor.service.has_joined_subagent_dependency(&child.turn_id));
        let root = Box::pin(exhaust_original_root(&mut actor, &parent)).await;
        if !enroll_before_spawn {
            // This fixture enables budgeting after the child claim. Publish the
            // inherited membership through its actual capture/adoption port.
            actor
                .service
                .capture_runtime_budget_inheritance(&parent.conversation_id, &child.pane_id)
                .unwrap();
            let membership = actor
                .service
                .prepare_runtime_budget_membership(&child.turn_id)
                .unwrap()
                .unwrap();
            let prepared = tokio::task::spawn_blocking(move || membership.execute())
                .await
                .unwrap();
            actor
                .service
                .apply_runtime_budget_membership(prepared)
                .unwrap();
        }
        // A ready parent and child now cannot relabel a previously unowned join.
        assert!(actor.service.runtime_budget_membership_is_ready(&child));
        assert_eq!(
            actor.service.budget_joined_result_pending_for_tests(&root),
            enroll_before_spawn
        );
        // The child already owns a membership slot. Terminal result and
        // cleanup must not need another allocation from the admission pool.
        actor
            .service
            .fill_runtime_budget_captures_for_tests(&child.conversation_id, false);
        assert_eq!(actor.service.runtime_budget_capture_count_for_tests(), 4096);
        assert!(actor.service.has_joined_subagent_dependency(&child.turn_id));
        if let Some(execution) = execution {
            assert_eq!(
                Box::pin(complete(&mut actor, &dispatch, execution.clone())).await,
                1
            );
            assert_eq!(
                Box::pin(complete(&mut actor, &dispatch, execution)).await,
                0
            );
            // Saved success settles the original checked read before handoff.
            assert!(actor.service.has_joined_subagent_dependency(&child.turn_id));
            let generation = actor
                .service
                .agent_provider_persistence_generation(&child.turn_id)
                .expect("original child owns a pending persistence generation");
            Box::pin(settle_provider_work_observing_child(
                &mut actor,
                Some((&child.turn_id, generation, &root, enroll_before_spawn)),
            ))
            .await;
        } else {
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Failed {
                agent_id: AgentId::opaque(child.agent_id.clone()).unwrap(),
                turn_id: child.turn_id.clone(),
                claim_generation: dispatch.claim_generation,
                kind: "forbidden".into(),
                message: marker.into(),
                provider_failure_json: None,
                provider_raw_text: None,
                provider_output_limit_state: None,
            }));
            assert_eq!(
                actor
                    .apply_runtime_event_batch(batch.clone())
                    .await
                    .unwrap()
                    .applied,
                1
            );
            assert_eq!(
                actor
                    .apply_runtime_event_batch(batch)
                    .await
                    .unwrap()
                    .applied,
                0
            );
        }
        assert!(!actor.service.has_joined_subagent_dependency(&child.turn_id));
        assert!(!actor.service.budget_joined_result_pending_for_tests(&root));
        assert!(!actor.service.agent_provider_task_is_owned(&child.turn_id));
        let context = &actor.service.agent_turn_contexts()[&parent.turn_id];
        let results: Vec<_> = context
            .blocks()
            .iter()
            .filter(|block| {
                block.source == mez_agent::ContextSourceKind::ActionResult
                    && block.label == "action result actor-spawn"
            })
            .collect();
        assert_eq!(results.len(), 1);
        assert!(
            results[0].content.contains(marker),
            "{}",
            results[0].content
        );
        Box::pin(assert_budget_held_reacquisition(&mut actor, &parent)).await;
        actor
            .queue_deferred_pane_io_side_effects_from_service()
            .unwrap();
        actor
            .service
            .execute_terminal_command(&primary, "list-panes")
            .unwrap();
        let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
        assert_eq!(rustix::process::test_kill_process(pid), Ok(()));
        // Negative reducer control only: the real worker must still supply
        // the matching generation through the actor request below.
        let mut foreign = instance.clone();
        foreign.generation += 1;
        actor.service.record_budget_child_native_join(&foreign);
        assert_eq!(
            actor
                .service
                .budget_child_cleanup_for_tests(&root, &child, &instance),
            (!failed).then_some((true, false)),
        );
        root
    }))
    .catch_unwind()
    .await;

    let root = match observation {
        Ok(root) => root,
        Err(panic) => {
            if let Ok(mut backend) = AsyncPtyPaneProcessIo::new(child.pane_id.clone(), process) {
                let _ = backend.terminate(true).await;
            }
            std::panic::resume_unwind(panic);
        }
    };
    let mut handle = actor.3.clone();
    handle.budget_activity_maintenance_enabled = true;
    let notify = actor.request_ingress_notify.clone();
    let custody =
        crate::host::async_runtime::persistence_retirement::ProviderPhaseCustody::default();
    let writer = crate::host::async_runtime::side_effects::run_async_persistence_side_effect_service_with_retirement(
        &handle,
        crate::host::async_runtime::AsyncRuntimeSideEffectServiceConfig {
            drain_limit: 1,
            max_polls: 128,
            ..Default::default()
        },
        |_, _| true,
        || true,
        Some(&custody),
    );
    tokio::pin!(writer);
    let mut child_ack = None;
    let store = crate::storage::transcript::AgentTranscriptStore::new(actor.1.join("transcripts"));
    let child_path = store.transcript_path(&child.conversation_id).unwrap();
    let result_row = |row: &mez_agent::TranscriptEntry| {
        row.turn_id == child.turn_id && row.content.contains(marker)
    };
    let archive = std::panic::AssertUnwindSafe(Box::pin(async {
        {
            // Process every predecessor normally. With a one-effect drain the
            // exact child ACK is independent of other writer completions.
            loop {
                let request = tokio::select! {
                    request = super::super::completion_source_handoff::next_completion(&mut actor) => request,
                    report = &mut writer => panic!("writer finished without the original child ACK: {report:?}"),
                };
                if let AsyncRuntimeRequest::SubmitRuntimeEvents { batch, .. } = &request
                    && let [RuntimeEvent::Persistence(PersistenceEvent::TranscriptClaim { claim_id, outcome, .. })] = batch.events.as_slice()
                    && let PersistenceEvent::TranscriptCompleted { path, batch, .. } = outcome.as_ref()
                    && batch.conversation_id() == child.conversation_id
                    && batch.entries().iter().any(&result_row)
                {
                    assert_eq!(path, &child_path);
                    assert!(actor.side_effect_routes.owns_claimed_transcript_id(*claim_id, batch, path));
                    assert!(store.inspect(&child.conversation_id).unwrap().iter().any(&result_row));
                    let identity = (*claim_id, batch.clone());
                    child_ack = Some((request, identity));
                    break;
                }
                assert!(!Box::pin(actor.handle_request(request)).await);
            }
        }
    }))
    .catch_unwind()
    .await;
    if let Err(panic) = archive {
        if let Ok(mut backend) = AsyncPtyPaneProcessIo::new(child.pane_id.clone(), process) {
            let _ = backend.terminate(true).await;
        }
        std::panic::resume_unwind(panic);
    }
    let pending_before_reap = child_ack.as_ref().map(|(_, (_, batch))| {
        actor
            .service
            .budget_completion_append_pending_for_tests(&root, &child_path, batch)
    });
    if failed {
        // A failed child leaves its pane open for inspection. This is owned
        // fixture teardown, not evidence of an automatic production close.
        let mut backend = AsyncPtyPaneProcessIo::new(child.pane_id.clone(), process).unwrap();
        backend.terminate(true).await.unwrap();
    } else {
        let joined = Box::pin(join_transferred_pane_for_tests(
            &handle,
            instance.clone(),
            process,
        ));
        tokio::pin!(joined);
        let mut adopted = Vec::new();
        let report = loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let request = {
                let mut ingress = actor.request_ingress.lock().unwrap();
                ingress
                    .urgent_requests
                    .pop_front()
                    .or_else(|| ingress.interactive_requests.pop_front())
                    .or_else(|| ingress.dequeue_normal_request())
                    .or_else(|| ingress.maintenance_requests.pop_front())
            };
            if let Some(request) = request {
                let request = request.envelope.request;
                let receipt = matches!(
                    &request,
                    AsyncRuntimeRequest::AcceptJoinedNativePaneRetirement { .. }
                );
                let before = actor
                    .service
                    .budget_child_cleanup_for_tests(&root, &child, &instance);
                assert!(!Box::pin(actor.handle_request(request)).await);
                if receipt {
                    let after = actor
                        .service
                        .budget_child_cleanup_for_tests(&root, &child, &instance);
                    adopted.push((before, after));
                }
            } else {
                tokio::select! {
                    report = &mut joined => break report.unwrap(),
                    _ = notified => {},
                }
            }
        };
        assert_eq!(report.clean_native_joins, 1);
        assert_eq!(adopted, vec![(Some((true, false)), None)]);
    }
    if let Some((request, (claim_id, batch))) = child_ack {
        let pending_after_reap =
            actor
                .service
                .budget_completion_append_pending_for_tests(&root, &child_path, &batch);
        let member =
            crate::storage::token_usage::TokenUsageStore::new(actor.1.join("usage.sqlite"))
                .budget_membership(&parent.conversation_id)
                .unwrap()
                .unwrap()
                .0;
        // A failed child deliberately keeps its pane slot for inspection.
        // The success cases have a free slot for independent provider work.
        let title = (!failed).then(|| queue_independent_title(&mut actor.service, &primary));
        let independent = async {
            handle
                .execute_terminal_command(primary.clone(), "list-panes".into())
                .await
                .unwrap();
            if let Some(title) = title {
                settle_independent_title_in_fixture(&handle, &member, title).await;
            }
        };
        tokio::pin!(independent);
        loop {
            tokio::select! {
                biased;
                () = &mut independent => break,
                request = super::super::completion_source_handoff::next_completion(&mut actor) => {
                    assert!(!Box::pin(actor.handle_request(request)).await);
                }
            }
        }
        assert_eq!(
            actor
                .service
                .budget_completion_append_pending_for_tests(&root, &child_path, &batch),
            pending_after_reap
        );
        assert!(
            actor
                .side_effect_routes
                .owns_claimed_transcript_id(claim_id, &batch, &child_path)
        );
        let AsyncRuntimeRequest::SubmitRuntimeEvents { batch: events, .. } = &request else {
            unreachable!("held a tagged writer completion")
        };
        let duplicate = events.clone();
        if enroll_before_spawn {
            let [RuntimeEvent::Persistence(PersistenceEvent::TranscriptClaim { outcome, .. })] =
                events.events.as_slice()
            else {
                unreachable!("held one tagged transcript completion")
            };
            let transition = actor
                .apply_runtime_persistence_event(outcome.as_ref().clone())
                .unwrap();
            assert!(!transition.applied && transition.side_effects.is_empty());
            assert!(actor.side_effect_routes.owns_claimed_transcript_id(
                claim_id,
                &batch,
                &child_path
            ));
            assert!(actor.service.budget_completion_append_pending_for_tests(
                &root,
                &child_path,
                &batch
            ));
        }
        assert!(!Box::pin(actor.handle_request(request)).await);
        assert!(!actor.side_effect_routes.owns_claimed_transcript_id(
            claim_id,
            &batch,
            &child_path
        ));
        assert!(!actor.service.budget_completion_append_pending_for_tests(
            &root,
            &child_path,
            &batch
        ));
        assert_eq!(
            actor
                .apply_runtime_event_batch(duplicate)
                .await
                .unwrap()
                .applied,
            0
        );
        let report = loop {
            tokio::select! {
                result = &mut writer => break result.unwrap(),
                request = super::super::completion_source_handoff::next_completion(&mut actor) => {
                    assert!(!Box::pin(actor.handle_request(request)).await);
                }
            }
        };
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(report.polls < 128, "writer reached its poll limit");
        assert_eq!(
            pending_before_reap,
            Some(enroll_before_spawn),
            "saved child append must use its issued join's root"
        );
        assert_eq!(
            pending_after_reap, enroll_before_spawn,
            "native retirement changed the child archive obligation"
        );
    }
    let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
    assert_eq!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    );
    actor.service.record_budget_child_native_join(&instance);
    assert_eq!(
        actor
            .service
            .budget_child_cleanup_for_tests(&root, &child, &instance),
        None
    );
    assert!(
        actor
            .service
            .budget_activity_has_only_numeric_hold_for_tests(&parent.turn_id)
    );
    Box::pin(assert_budget_held_reacquisition(&mut actor, &parent)).await;
    // This actor is driven directly; no request dispatch or worker registration
    // follows this point. Join the history tasks while their store still exists.
    let history = actor.history_workers_for_tests.take().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), history.join())
        .await
        .expect("fixture history retirement timed out")
        .unwrap();
    actor.2 = false;
}

/// Requires successful useful work from the actual settled worker result,
/// rather than interpreting the existence of a persistence event as success.
fn assert_memory_saved(actor: &DialogueActor, parent: &mez_agent::AgentTurnRecord) {
    let execution = &actor.service.agent_turn_executions()[&parent.turn_id];
    assert_eq!(execution.action_results.len(), 1);
    assert_eq!(execution.action_results[0].action_type, "memory_store");
    assert_eq!(
        execution.action_results[0].status,
        mez_agent::ActionStatus::Succeeded,
        "{:?}",
        execution.action_results[0]
    );
}

/// Gives the continued parent useful durable work through the actual typed
/// persistence owner, rather than treating mere scheduler wake as completion.
fn record_evidence() -> AgentAction {
    AgentAction {
        id: "request-evidence".into(),
        payload: AgentActionPayload::MemoryStore {
            kind: "fact".into(),
            priority: Some(50),
            scope: Some("global".into()),
            keywords: vec!["request-actor".into()],
            content: "used exact lifecycle evidence to finish original task".into(),
            expires_in_days: Some(1),
        },
    }
}

/// One real scheduler slot must run the original parent, its exact persistent
/// child and the same continued parent. The child emits only a final result,
/// never a send_message response. Actual terminal evidence reaches the parent's
/// claimed context once, and a normal memory action crosses typed persistence
/// before the same task completes; duplicate ingress grants no second handoff.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_owned_success_without_reply_finishes_same_parent() {
    let (mut actor, parent, child, mut generations, _) =
        actor_fixture_with_lifetime(1, Vec::new(), mez_agent::SubagentLifetime::Persistent).await;
    let message = request(&mut actor, &parent, &child.agent_id, &mut generations).await;
    park(&mut actor, &parent, &message, &mut generations).await;
    let (dispatch, _) = step(
        &mut actor,
        &child,
        vec![done("request-child-result", "ACTOR_OWNED_TERMINAL_OUTPUT")],
        &mut generations,
    )
    .await;
    assert!(
        dispatch
            .context
            .durable()
            .blocks()
            .iter()
            .any(|b| b.content.contains("ACTOR_EXACT_REQUEST"))
    );
    actor
        .service
        .deliver_pending_runtime_agent_messages(async_runtime_current_unix_millis())
        .unwrap();
    assert_outcome(&actor, &parent, "peer_terminal", true);
    let (resumed, persisted) = step(
        &mut actor,
        &parent,
        vec![record_evidence()],
        &mut generations,
    )
    .await;
    assert!(
        persisted > 0,
        "useful continuation must actually settle provider persistence; enabled={} execution={:?}",
        resumed.memory_actions_enabled,
        actor
            .service
            .agent_turn_executions()
            .get(&parent.turn_id)
            .map(|e| &e.action_results)
    );
    assert_eq!(resumed.turn.turn_id, parent.turn_id);
    assert_eq!(
        resumed
            .context
            .durable()
            .blocks()
            .iter()
            .filter(|b| b.source == mez_agent::ContextSourceKind::PeerMessage
                && b.label.starts_with("request-handoff:")
                && b.content.contains("owned-child-completion:")
                && b.content.contains(&child.turn_id))
            .count(),
        1
    );
    assert_memory_saved(&actor, &parent);
    // The bridge and selected handoff can refer to the exact native result,
    // but neither may add another copy of its output to provider context.
    assert_eq!(
        resumed
            .context
            .durable()
            .blocks()
            .iter()
            .filter(|b| b.content.contains("ACTOR_OWNED_TERMINAL_OUTPUT"))
            .count(),
        1
    );
    assert_eq!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    step(
        &mut actor,
        &parent,
        vec![done("request-parent-final", "used owned output")],
        &mut generations,
    )
    .await;
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Completed
    );
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 2);
    assert_eq!(generations, (1..=6).collect());
}

/// An unrelated owned task completion cannot satisfy a selected nonowned
/// registration. Genuine retirement then supplies only opaque unavailability,
/// permits useful alternative work through typed persistence and completes the
/// same parent. No private peer task, output or process information is exposed.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_nonowned_retirement_permits_same_parent_alternative() {
    let (mut actor, parent, child, mut generations, _) =
        actor_fixture_with_lifetime(1, Vec::new(), mez_agent::SubagentLifetime::Persistent).await;
    let peer = actor
        .service
        .ensure_runtime_message_identity(
            "agent-actor-independent-peer",
            None,
            "worker",
            &[],
            async_runtime_current_unix_millis(),
        )
        .unwrap();
    let message = request(
        &mut actor,
        &parent,
        peer.agent_id.as_str(),
        &mut generations,
    )
    .await;
    park(&mut actor, &parent, &message, &mut generations).await;
    step(
        &mut actor,
        &child,
        vec![done(
            "request-unrelated-child",
            "PRIVATE_UNRELATED_CHILD_OUTPUT",
        )],
        &mut generations,
    )
    .await;
    actor
        .service
        .deliver_pending_runtime_agent_messages(async_runtime_current_unix_millis())
        .unwrap();
    // Ordinary unrelated mail may resume inference but never consumes the edge.
    assert_ne!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    if actor
        .service
        .agent_turn_ledger()
        .turn(&parent.turn_id)
        .unwrap()
        .state
        == AgentTurnState::Running
    {
        park(&mut actor, &parent, &message, &mut generations).await;
    }
    assert!(
        actor
            .service
            .retire_runtime_message_identity_after_native_commits(&peer.agent_id)
            .unwrap()
    );
    actor
        .service
        .deliver_pending_runtime_agent_messages(async_runtime_current_unix_millis())
        .unwrap();
    assert_outcome(&actor, &parent, "peer_unavailable", false);
    let (resumed, persisted) = step(
        &mut actor,
        &parent,
        vec![record_evidence()],
        &mut generations,
    )
    .await;
    assert!(
        persisted > 0,
        "enabled={} execution={:?}",
        resumed.memory_actions_enabled,
        actor
            .service
            .agent_turn_executions()
            .get(&parent.turn_id)
            .map(|e| &e.action_results)
    );
    assert_memory_saved(&actor, &parent);
    assert_eq!(resumed.turn.turn_id, parent.turn_id);
    let outcomes: Vec<_> = resumed
        .context
        .durable()
        .blocks()
        .iter()
        .filter(|b| {
            b.source == mez_agent::ContextSourceKind::PeerMessage
                && b.label.starts_with("request-handoff:")
                && b.content
                    .contains("The selected original dependency is unavailable")
        })
        .collect();
    assert_eq!(outcomes.len(), 1);
    assert!(
        !outcomes[0]
            .content
            .contains("PRIVATE_UNRELATED_CHILD_OUTPUT")
    );
    assert!(!outcomes[0].content.contains(&child.turn_id));
    assert_eq!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    step(
        &mut actor,
        &parent,
        vec![done(
            "request-alternative-final",
            "completed useful alternative after unavailable peer",
        )],
        &mut generations,
    )
    .await;
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Completed
    );
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 2);
    assert_eq!(generations, (1..=6).collect());
}

/// Commits genuine unrelated peer mail through authenticated lower acceptance.
/// The fresh registration has no request correlation or lifecycle authority.
fn unrelated_mail(actor: &mut DialogueActor, parent: &mez_agent::AgentTurnRecord) {
    use mez_agent::messaging::{Envelope, MessageScope, Recipient};
    let now = async_runtime_current_unix_millis();
    let sender = actor
        .service
        .ensure_runtime_message_identity("agent-actor-unrelated-observer", None, "worker", &[], now)
        .unwrap();
    actor
        .service
        .message_service_mut()
        .accept_at_with_scope(
            &sender.agent_id,
            Envelope {
                protocol: "mmp/1",
                id: "actor-unrelated-mail".into(),
                message_type: "send".into(),
                time: format!("fixture:{now}"),
                sender: sender.clone(),
                recipient: Recipient::Agent(AgentId::opaque(parent.agent_id.clone()).unwrap()),
                correlation_id: None,
                ttl_ms: None,
                content_type: "text/plain; charset=utf-8".into(),
                payload: "UNRELATED_ACTIVE_COORDINATION".into(),
                extension_fields: Vec::new(),
            },
            MessageScope::Session,
            now,
        )
        .unwrap();
    actor
        .service
        .deliver_pending_runtime_agent_messages(now)
        .unwrap();
}

/// Independent canonical-source failures at the real actor boundary.
#[derive(Clone, Copy)]
enum RetirementFault {
    /// Ordinary committed reference with no injected source failure.
    None,
    /// Another genuine context event cannot stand in for the selected source.
    ReferenceMismatch,
    /// The original context owner is temporarily unavailable, then restored.
    ContextUnavailable,
}

/// Unrelated model mail may resume the original targeted Wait but cannot erase
/// its selected dependency. If that exact peer retires during an admitted model
/// request, canonical evidence must fence the old response at completion. The
/// next real claim consumes the outcome, performs useful persisted work and
/// completes the SAME task without replaying a send or concurrent inference.
async fn active_retirement(fault: RetirementFault) {
    let (mut actor, parent, child, mut generations, _) =
        actor_fixture_with_lifetime(1, Vec::new(), mez_agent::SubagentLifetime::Persistent).await;
    let peer = actor
        .service
        .ensure_runtime_message_identity(
            "agent-actor-active-dependency",
            None,
            "worker",
            &[],
            async_runtime_current_unix_millis(),
        )
        .unwrap();
    let message = request(
        &mut actor,
        &parent,
        peer.agent_id.as_str(),
        &mut generations,
    )
    .await;
    park(&mut actor, &parent, &message, &mut generations).await;
    step(
        &mut actor,
        &child,
        vec![done("active-unrelated-child", "unrelated child done")],
        &mut generations,
    )
    .await;
    unrelated_mail(&mut actor, &parent);
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Running
    );
    assert_ne!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    let obsolete = claim(&mut actor, &parent).await;
    assert!(generations.insert(obsolete.claim_generation));
    assert!(
        !obsolete
            .context
            .durable()
            .blocks()
            .iter()
            .any(|b| b.label.starts_with("request-handoff:"))
    );
    let execution = execute(
        &obsolete,
        &response(vec![done("obsolete-final", "STALE_WITHOUT_RETIREMENT")]),
    )
    .await;
    let original_context = if matches!(fault, RetirementFault::ContextUnavailable) {
        Some(
            actor
                .service
                .agent_turn_contexts_mut()
                .remove(&parent.turn_id)
                .unwrap(),
        )
    } else {
        None
    };
    assert!(
        actor
            .service
            .retire_runtime_message_identity_after_native_commits(&peer.agent_id)
            .unwrap()
    );
    actor
        .service
        .deliver_pending_runtime_agent_messages(async_runtime_current_unix_millis())
        .unwrap();
    let mut handoff = None;
    if original_context.is_none() {
        assert_eq!(
            actor.service.agent_turn_contexts()[&parent.turn_id]
                .blocks()
                .iter()
                .filter(|b| b.label.starts_with("request-handoff:"))
                .count(),
            1,
            "selected retirement was not staged at the active owner's safe context boundary"
        );
        let source = actor.service.agent_turn_contexts()[&parent.turn_id]
            .chronology()
            .iter()
            .find(|event| event.block().label.starts_with("request-handoff:"))
            .unwrap()
            .sequence();
        assert!(
            actor.service.agent_turn_contexts()[&parent.turn_id].peer_message_is_pending(source)
        );
        if matches!(fault, RetirementFault::ReferenceMismatch) {
            let unrelated = actor.service.agent_turn_contexts()[&parent.turn_id]
                .chronology()
                .iter()
                .find(|event| {
                    event.block().source == mez_agent::ContextSourceKind::PeerMessage
                        && event
                            .block()
                            .content
                            .contains("UNRELATED_ACTIVE_COORDINATION")
                })
                .unwrap()
                .sequence();
            actor
                .service
                .replace_request_handoff_reference_for_test(&parent.turn_id, unrelated)
                .unwrap();
        }
        handoff = Some(source);
    } else {
        assert!(
            !actor
                .service
                .agent_turn_contexts()
                .contains_key(&parent.turn_id)
        );
    }
    assert_eq!(complete(&mut actor, &obsolete, execution.clone()).await, 1);
    assert_eq!(complete(&mut actor, &obsolete, execution).await, 0);
    settle_provider_work(&mut actor).await;
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Running,
        "an old provider response completed the task without seeing selected retirement"
    );
    if original_context.is_none() {
        assert!(
            !actor.service.agent_turn_contexts()[&parent.turn_id]
                .blocks()
                .iter()
                .any(|block| block.content.contains("STALE_WITHOUT_RETIREMENT"))
        );
    } else {
        assert!(
            !actor
                .service
                .agent_turn_contexts()
                .contains_key(&parent.turn_id)
        );
    }
    assert_ne!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    if !matches!(fault, RetirementFault::None) {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        assert!(
            !actor
                .handle_request(AsyncRuntimeRequest::PrepareConfiguredAgentProviderTask {
                    agent_id: AgentId::opaque(parent.agent_id.clone()).unwrap(),
                    turn_id: parent.turn_id.clone(),
                    reply,
                })
                .await
        );
        assert!(
            receiver.await.unwrap().unwrap().is_none(),
            "an unavailable or mismatched canonical source must defer provider preparation"
        );
        assert_ne!(
            actor.service.tracked_message_request_usage(),
            ((0, 0, 0), 0)
        );
        if let Some(original) = original_context {
            actor
                .service
                .agent_turn_contexts_mut()
                .insert(parent.turn_id.clone(), original);
            actor
                .service
                .deliver_pending_runtime_agent_messages(async_runtime_current_unix_millis())
                .unwrap();
            let context = &actor.service.agent_turn_contexts()[&parent.turn_id];
            assert_eq!(
                context
                    .blocks()
                    .iter()
                    .filter(|block| block.label.starts_with("request-handoff:"))
                    .count(),
                1
            );
            handoff = Some(
                context
                    .chronology()
                    .iter()
                    .find(|event| event.block().label.starts_with("request-handoff:"))
                    .unwrap()
                    .sequence(),
            );
        } else {
            actor
                .service
                .replace_request_handoff_reference_for_test(&parent.turn_id, handoff.unwrap())
                .unwrap();
        }
    }
    let handoff = handoff.unwrap();
    let resumed = claim(&mut actor, &parent).await;
    assert!(generations.insert(resumed.claim_generation));
    assert_ne!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0),
        "issuing a new request is not accepted outcome consumption"
    );
    assert!(actor.service.agent_turn_contexts()[&parent.turn_id].peer_message_is_pending(handoff));
    let mut evidence = record_evidence();
    evidence.id = "action-1".into();
    let execution = execute(&resumed, &response(vec![evidence])).await;
    assert_eq!(complete(&mut actor, &resumed, execution.clone()).await, 1);
    assert_eq!(complete(&mut actor, &resumed, execution).await, 0);
    let persisted = settle_provider_work(&mut actor).await;
    assert!(persisted > 0);
    assert!(!actor.service.agent_turn_contexts()[&parent.turn_id].peer_message_is_pending(handoff));
    assert_memory_saved(&actor, &parent);
    assert_eq!(resumed.turn.turn_id, parent.turn_id);
    assert_eq!(
        resumed
            .context
            .durable()
            .blocks()
            .iter()
            .filter(|b| b.source == mez_agent::ContextSourceKind::PeerMessage
                && b.label.starts_with("request-handoff:")
                && b.content.contains("unavailable"))
            .count(),
        1
    );
    assert_eq!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    step(
        &mut actor,
        &parent,
        vec![done(
            "active-final",
            "used selected retirement for useful alternative",
        )],
        &mut generations,
    )
    .await;
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Completed
    );
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 2);
    assert_eq!(generations, (1..=7).collect());
}

/// A selected retirement that arrives during actual inference must fence that
/// older response, remain pinned through the replacement claim, and be consumed
/// only by its accepted response before useful same-parent completion.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_retirement_during_unrelated_continuation_fences_old_response() {
    active_retirement(RetirementFault::None).await;
}

/// A stale local handoff pointer to a different genuine peer event must neither
/// consume the selected dependency nor admit a model request. Actual source
/// repair restores normal admission without a new send, task or forged ACK.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_active_source_fault_retains_custody_until_exact_repair() {
    active_retirement(RetirementFault::ReferenceMismatch).await;
}

/// A missing canonical context during actual inference cannot allow an old
/// completion to settle the selected request or admit a replacement provider.
/// Restoring the SAME original context lets normal delivery stage its one
/// outcome, then genuine claim/typed persistence consumes it on the same task.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_unavailable_context_fences_completion_until_original_restored() {
    active_retirement(RetirementFault::ContextUnavailable).await;
}

/// An accepted ordinary provider response observes the exact native event,
/// even if its chosen action is to park for a different answer.
#[tokio::test(flavor = "current_thread")]
async fn owned_child_completion_observed_before_plain_wait_does_not_wake_it() {
    let (mut actor, parent, child, mut generations, primary) =
        actor_fixture_with_lifetime(2, Vec::new(), mez_agent::SubagentLifetime::Persistent).await;
    actor.service.fail_next_subagent_result_accept_for_tests();
    actor
        .service
        .complete_running_agent_turn_and_start_ready(
            &child,
            AgentTurnState::Completed,
            "native state-only completion before parent wait",
        )
        .unwrap();
    let label = format!("owned-child-completion:{}", child.turn_id);
    let (dispatch, _) = step(
        &mut actor,
        &parent,
        vec![AgentAction {
            id: "plain-after-observed-child-result".into(),
            payload: AgentActionPayload::Wait {
                for_message: None,
                from_agent: None,
            },
        }],
        &mut generations,
    )
    .await;
    let admitted = dispatch.context.durable();
    let sequence = admitted
        .chronology()
        .iter()
        .find(|event| event.block().label == label)
        .expect("real dispatch must contain the original completion event")
        .sequence();
    assert!(admitted.peer_message_is_pending(sequence));
    actor
        .service
        .deliver_pending_runtime_agent_messages(async_runtime_current_unix_millis())
        .unwrap();
    let live = &actor.service.agent_turn_contexts()[&parent.turn_id];
    assert!(!live.peer_message_is_pending(sequence));
    assert_eq!(
        live.chronology()
            .iter()
            .filter(|event| event.block().label == label)
            .count(),
        1
    );
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Blocked
    );
    assert!(
        !actor
            .service
            .agent_provider_task_is_pending(&parent.turn_id)
    );
    actor
        .service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
}

/// A genuine scheduler/lifecycle completion can end the captured child without
/// ever issuing a child provider request. The actor must still claim the SAME
/// original parent with exactly one terminal handoff, successful typed durable
/// work and final completion. Five actual leases prove no synthetic child
/// inference, new task, automatic request resend or duplicate wake is required.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_state_only_success_finishes_same_parent_without_child_inference() {
    let (mut actor, parent, child, mut generations, _) =
        actor_fixture_with_lifetime(1, Vec::new(), mez_agent::SubagentLifetime::Persistent).await;
    let message = request(&mut actor, &parent, &child.agent_id, &mut generations).await;
    park(&mut actor, &parent, &message, &mut generations).await;
    assert!(
        !actor
            .service
            .agent_turn_executions()
            .contains_key(&child.turn_id)
    );
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&child.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Running
    );
    actor
        .service
        .complete_running_agent_turn_and_start_ready(
            &child,
            AgentTurnState::Completed,
            "native state-only completion",
        )
        .unwrap();
    actor
        .service
        .deliver_pending_runtime_agent_messages(async_runtime_current_unix_millis())
        .unwrap();
    assert_outcome(&actor, &parent, "peer_terminal", true);
    let (dispatch, persisted) = step(
        &mut actor,
        &parent,
        vec![record_evidence()],
        &mut generations,
    )
    .await;
    assert!(persisted > 0);
    assert_memory_saved(&actor, &parent);
    assert_eq!(dispatch.turn.turn_id, parent.turn_id);
    let references: Vec<_> = dispatch
        .context
        .durable()
        .blocks()
        .iter()
        .filter(|block| {
            block.source == mez_agent::ContextSourceKind::PeerMessage
                && block.label.starts_with("request-handoff:")
        })
        .collect();
    assert_eq!(references.len(), 1);
    assert!(references[0].content.contains("owned-child-completion:"));
    assert_eq!(
        dispatch
            .context
            .durable()
            .blocks()
            .iter()
            .filter(|block| { block.content.contains("completed without provider output") })
            .count(),
        1
    );
    assert!(references[0].content.contains(&child.turn_id));
    assert_eq!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    step(
        &mut actor,
        &parent,
        vec![done(
            "state-only-parent-final",
            "used the real terminal occurrence",
        )],
        &mut generations,
    )
    .await;
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Completed
    );
    assert!(
        !actor
            .service
            .agent_turn_executions()
            .contains_key(&child.turn_id)
    );
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 2);
    assert_eq!(generations, (1..=5).collect());
}

/// A selected response accepted before sender retirement may still await the
/// delivery sweep while an unrelated-mail continuation is in flight. Actual
/// pending custody must fence the old response even with no new context event;
/// it cannot count as progress, ACK or satisfaction until canonical commit.
/// After real delivery, the same parent consumes the reply and completes via
/// typed persistence without replaying its request or creating another task.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_pending_original_reply_fences_completion_before_canonical_commit() {
    use mez_agent::messaging::{Envelope, MessageScope, Recipient};
    let (mut actor, parent, child, mut generations, _) =
        actor_fixture_with_lifetime(1, Vec::new(), mez_agent::SubagentLifetime::Persistent).await;
    let peer = actor
        .service
        .ensure_runtime_message_identity(
            "agent-actor-retiring-answerer",
            None,
            "worker",
            &[],
            async_runtime_current_unix_millis(),
        )
        .unwrap();
    let message = request(
        &mut actor,
        &parent,
        peer.agent_id.as_str(),
        &mut generations,
    )
    .await;
    park(&mut actor, &parent, &message, &mut generations).await;
    step(
        &mut actor,
        &child,
        vec![done("pending-unrelated-child", "unrelated child done")],
        &mut generations,
    )
    .await;
    unrelated_mail(&mut actor, &parent);
    let obsolete = claim(&mut actor, &parent).await;
    assert!(generations.insert(obsolete.claim_generation));
    let before = obsolete.context.durable().event_sequence_high_water_mark();
    let execution = execute(
        &obsolete,
        &response(vec![done(
            "pending-obsolete-final",
            "OBSOLETE_BEFORE_AUTHENTIC_REPLY",
        )]),
    )
    .await;
    let now = async_runtime_current_unix_millis();
    actor
        .service
        .message_service_mut()
        .accept_at_with_scope(
            &peer.agent_id,
            Envelope {
                protocol: "mmp/1",
                id: "actual-original-interval-answer".into(),
                message_type: "send".into(),
                time: format!("fixture:{now}"),
                sender: peer.clone(),
                recipient: Recipient::Agent(AgentId::opaque(parent.agent_id.clone()).unwrap()),
                correlation_id: Some(message),
                ttl_ms: None,
                content_type: "text/plain; charset=utf-8".into(),
                payload: "ACTUAL_AUTHENTIC_ANSWER".into(),
                extension_fields: Vec::new(),
            },
            MessageScope::Session,
            now,
        )
        .unwrap();
    assert!(
        actor
            .service
            .retire_runtime_message_identity_after_native_commits(&peer.agent_id)
            .unwrap()
    );
    assert_eq!(
        actor.service.agent_turn_contexts()[&parent.turn_id].event_sequence_high_water_mark(),
        before
    );
    assert_eq!(complete(&mut actor, &obsolete, execution.clone()).await, 1);
    assert_eq!(complete(&mut actor, &obsolete, execution).await, 0);
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Running
    );
    assert!(
        !actor.service.agent_turn_contexts()[&parent.turn_id]
            .blocks()
            .iter()
            .any(|block| block.content.contains("OBSOLETE_BEFORE_AUTHENTIC_REPLY"))
    );
    assert!(
        !actor.service.agent_turn_contexts()[&parent.turn_id]
            .blocks()
            .iter()
            .any(|block| block.label.starts_with("request-handoff:"))
    );
    assert_ne!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    let (reply, receiver) = tokio::sync::oneshot::channel();
    assert!(
        !actor
            .handle_request(AsyncRuntimeRequest::PrepareConfiguredAgentProviderTask {
                agent_id: AgentId::opaque(parent.agent_id.clone()).unwrap(),
                turn_id: parent.turn_id.clone(),
                reply
            })
            .await
    );
    assert!(
        receiver.await.unwrap().unwrap().is_none(),
        "pending acceptance must not fabricate canonical input or an inference request"
    );
    actor
        .service
        .deliver_pending_runtime_agent_messages(async_runtime_current_unix_millis())
        .unwrap();
    let (dispatch, persisted) = step(
        &mut actor,
        &parent,
        vec![record_evidence()],
        &mut generations,
    )
    .await;
    assert!(persisted > 0);
    assert_memory_saved(&actor, &parent);
    assert_eq!(
        dispatch
            .context
            .durable()
            .blocks()
            .iter()
            .filter(|block| block.label.starts_with("request-handoff:")
                && block.content.contains("state=reply"))
            .count(),
        1
    );
    assert!(
        dispatch
            .context
            .durable()
            .blocks()
            .iter()
            .any(|block| block.content.contains("ACTUAL_AUTHENTIC_ANSWER"))
    );
    assert_eq!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    step(
        &mut actor,
        &parent,
        vec![done(
            "pending-parent-final",
            "used authentic reply after retirement",
        )],
        &mut generations,
    )
    .await;
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Completed
    );
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 2);
    assert_eq!(generations, (1..=7).collect());
}

/// An actual one-slot provider claim may accept its tracked send before an idle
/// receiver fails canonical admission. That fault must remain receiver work:
/// the SAME parent receives a successful accepted-ID result, parks on it, then
/// consumes the original registration's real reply and performs typed durable
/// work. No sender failure/retry, duplicate receive task or synthetic lease can
/// replace the original accepted effect, even across duplicate event ingress.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_accepted_send_survives_receiver_commit_fault() {
    let (mut actor, parent, initial, mut generations, _) =
        actor_fixture_with_lifetime(1, Vec::new(), mez_agent::SubagentLifetime::Persistent).await;
    step(
        &mut actor,
        &parent,
        vec![AgentAction {
            id: "prepare-idle-recipient".into(),
            payload: AgentActionPayload::Wait {
                for_message: None,
                from_agent: None,
            },
        }],
        &mut generations,
    )
    .await;
    step(
        &mut actor,
        &initial,
        vec![done(
            "initial-recipient-done",
            "idle before actual tracked acceptance",
        )],
        &mut generations,
    )
    .await;
    unrelated_mail(&mut actor, &parent);
    actor
        .service
        .fail_next_peer_message_receive_after_context_storage_for_tests();
    let message = request(&mut actor, &parent, &initial.agent_id, &mut generations).await;
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Running
    );
    assert_eq!(
        actor.service.agent_turn_executions()[&parent.turn_id].action_results[0].status,
        mez_agent::ActionStatus::Succeeded
    );
    let diagnostic = actor
        .service
        .agent_pane_trace_log_text(&parent.pane_id)
        .unwrap();
    assert!(diagnostic.contains("deferred after acceptance"));
    assert!(diagnostic.contains("after context storage"));
    actor
        .service
        .apply_peer_message_delivery_timer(async_runtime_current_unix_millis(), 77)
        .unwrap();
    let recipient = actor
        .service
        .agent_turn_ledger()
        .latest_turn_for_pane(&initial.pane_id)
        .unwrap()
        .clone();
    assert_ne!(recipient.turn_id, initial.turn_id);
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 3);
    assert_eq!(
        actor.service.agent_turn_contexts()[&recipient.turn_id]
            .blocks()
            .iter()
            .filter(
                |block| block.source == mez_agent::ContextSourceKind::PeerMessage
                    && block.label.contains(&message)
            )
            .count(),
        1
    );
    park(&mut actor, &parent, &message, &mut generations).await;
    step(
        &mut actor,
        &recipient,
        vec![
            AgentAction {
                id: "actual-reply-after-receiver-recovery".into(),
                payload: AgentActionPayload::SendMessage {
                    expect_reply: false,
                    recipient: format!("agent:{}", parent.agent_id),
                    scope: Some("session".into()),
                    content_type: "text/plain; charset=utf-8".into(),
                    payload: "ACTUAL_REPLY_AFTER_PARTIAL_SEND".into(),
                    correlation_id: Some(message.clone()),
                },
            },
            done(
                "recovered-recipient-done",
                "replied once after receiver recovery",
            ),
        ],
        &mut generations,
    )
    .await;
    assert_outcome(&actor, &parent, "reply", true);
    let (dispatch, persisted) = step(
        &mut actor,
        &parent,
        vec![record_evidence()],
        &mut generations,
    )
    .await;
    assert!(persisted > 0);
    assert_memory_saved(&actor, &parent);
    assert!(
        dispatch
            .context
            .durable()
            .blocks()
            .iter()
            .any(|block| block.content.contains("ACTUAL_REPLY_AFTER_PARTIAL_SEND"))
    );
    assert_eq!(
        dispatch
            .context
            .durable()
            .blocks()
            .iter()
            .filter(|block| block.label.starts_with("request-handoff:"))
            .count(),
        1
    );
    assert_eq!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );
    assert_eq!(
        actor
            .service
            .message_service()
            .snapshot_state()
            .unwrap()
            .accepted_messages
            .iter()
            .filter(|row| row.envelope.id == message)
            .count(),
        1
    );
    step(
        &mut actor,
        &parent,
        vec![done(
            "partial-send-parent-final",
            "used real reply after receiver recovery",
        )],
        &mut generations,
    )
    .await;
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Completed
    );
    assert_eq!(actor.service.agent_turn_ledger().turns().len(), 3);
    assert_eq!(generations, (1..=8).collect());
}
