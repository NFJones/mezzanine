//! Stalled tracked waits through real actor timer and provider ingress.

use super::*;
use mez_agent::messaging::{Envelope, MessageScope, Recipient};

/// An empty checked bookkeeping adoption clears the last independent hold
/// without producing an append callback. Its own actor request must rearm the
/// dormant wait; an obsolete copy of that completion must not rearm it again.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_stall_rearms_on_empty_checked_bookkeeping() {
    Box::pin(qualify_empty_bookkeeping()).await;
}

/// Drives real read, claim, adoption and timer boundaries with a silent peer.
async fn qualify_empty_bookkeeping() {
    let (mut actor, parent, _, mut generations, _) = Box::pin(actor_fixture_with_storage(
        2,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
        true,
        false,
    ))
    .await;
    let peer = actor
        .service
        .ensure_runtime_message_identity(
            "agent-stall-empty-bookkeeping",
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
    Box::pin(park(&mut actor, &parent, &message, &mut generations)).await;
    let parked = actor
        .service
        .request_stall_park_time_for_test(&parent.turn_id)
        .unwrap();
    let due = parked + 120_000;
    actor
        .service
        .queue_empty_bookkeeping_candidate_for_tests(&parent)
        .unwrap();
    let mut candidates = actor.service.claim_bookkeeping_candidates();
    assert_eq!(candidates.len(), 1);
    let work = candidates.pop().unwrap();
    let read = work.clone();
    let history = tokio::task::spawn_blocking(move || read.execute())
        .await
        .unwrap()
        .unwrap();
    Box::pin(tick(&mut actor, due)).await;
    actor.drain_timer_side_effects(usize::MAX).unwrap();
    assert!(actor.timers.peer_message_delivery.is_none());
    assert!(!actor.service.has_request_stall_recheck());
    assert!(!actor.service.has_pending_peer_messages(due));
    assert_original_wait_offers(&actor, &parent, 0);

    let stale = work.clone();
    let stale_history = history.clone();
    assert!(
        !Box::pin(
            actor.handle_request(AsyncRuntimeRequest::CompleteBookkeepingCandidate {
                work,
                history: Ok(history),
            })
        )
        .await
    );
    let armed = actor
        .timers
        .peer_message_delivery
        .clone()
        .expect("checked adoption must arm the timer");
    assert_original_wait_offers(&actor, &parent, 0);
    let epoch = actor.service.request_stall_settlement_epoch();
    assert!(
        !Box::pin(
            actor.handle_request(AsyncRuntimeRequest::CompleteBookkeepingCandidate {
                work: stale,
                history: Ok(stale_history),
            })
        )
        .await
    );
    assert_eq!(actor.service.request_stall_settlement_epoch(), epoch);
    assert_eq!(actor.timers.peer_message_delivery.as_ref(), Some(&armed));
    assert_eq!(
        actor
            .service
            .request_stall_park_time_for_test(&parent.turn_id),
        Some(parked)
    );
    assert_eq!(Box::pin(tick(&mut actor, due + 1_000)).await, armed);
    assert_original_wait_offers(&actor, &parent, 1);
    let dispatch = Box::pin(claim(&mut actor, &parent)).await;
    assert_eq!(dispatch.turn.turn_id, parent.turn_id);
    assert_eq!(
        dispatch
            .context
            .durable()
            .blocks()
            .iter()
            .filter(|block| {
                block
                    .content
                    .contains("The requested answer is delayed or unknown.")
            })
            .count(),
        1
    );
}

/// An idle live recipient supplies no reply or terminal result. The timer may
/// release the original wait once for reassessment, but it must neither claim
/// the dependency is satisfied nor restart the requester's task.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_stall_reassesses_original_turn_once() {
    Box::pin(qualify_idle_recipient(false)).await;
}

/// A genuine reply accepted while a delay receipt is waiting on capacity
/// owns the eventual continuation; the delay never enters provider context.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_stall_pending_delay_yields_to_reply() {
    Box::pin(qualify_idle_recipient(true)).await;
}

/// An exact child provider claim remains authoritative past the stall
/// boundary. Even an ordinary delivery sweep must not offer a diagnostic
/// continuation in its place; the real settlement wakes the original parent.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_stall_defers_to_live_owned_claim() {
    Box::pin(qualify_live_owned_claim(false)).await;
}

/// An issued native shell dispatch keeps its exact owner across the injected
/// deadline. Its subsequent real result settles once without waking the parent.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_stall_defers_to_issued_native_shell() {
    Box::pin(qualify_live_owned_claim(true)).await;
}

/// A real approval hold is not an idle peer wait. The actual approval
/// decision makes the retained edge eligible for another check but must not
/// count as progress or wake the parent while the child still owns work.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_stall_defers_to_blocked_approval() {
    Box::pin(qualify_blocked_approval()).await;
}

/// Drives the native approval and provider boundaries with an inert recipient.
async fn qualify_blocked_approval() {
    let (mut actor, parent, child, mut generations, primary) = Box::pin(
        actor_fixture_with_lifetime(1, Vec::new(), mez_agent::SubagentLifetime::Persistent),
    )
    .await;
    let sink = actor
        .service
        .ensure_runtime_message_identity(
            "agent-stall-approval-sink",
            None,
            "worker",
            &[],
            async_runtime_current_unix_millis(),
        )
        .unwrap();
    let message = Box::pin(request(
        &mut actor,
        &parent,
        &child.agent_id,
        &mut generations,
    ))
    .await;
    Box::pin(park(&mut actor, &parent, &message, &mut generations)).await;
    actor
        .service
        .set_pane_approval_policy_override(&child.pane_id, Some(mez_agent::ApprovalPolicy::Ask));
    Box::pin(step(
        &mut actor,
        &child,
        vec![send(
            "approval-send",
            sink.agent_id.as_str(),
            "APPROVAL_FIXTURE",
        )],
        &mut generations,
    ))
    .await;
    assert!(
        actor
            .service
            .agent_turn_has_blocked_approval(&child.turn_id)
    );
    let due = actor
        .service
        .request_stall_park_time_for_test(&parent.turn_id)
        .unwrap()
        + 120_000;
    Box::pin(tick(&mut actor, due)).await;
    assert_original_wait_offers(&actor, &parent, 0);
    assert!(!actor.service.has_request_stall_recheck());
    actor.drain_timer_side_effects(usize::MAX).unwrap();
    assert!(!actor.service.has_request_stall_recheck());

    let id = actor.service.blocked_agent_approval_ids_by_turn()[&child.turn_id][0].clone();
    let connection = crate::control::ControlConnectionState::trusted_existing_client(primary);
    let body = serde_json::json!({"jsonrpc":"2.0", "id":"stall-approval",
        "method":"approval/decide", "params":{"approval_id":id,
        "decision":"approve", "idempotency_key":"stall-approval"}})
    .to_string();
    let (reply, receiver) = tokio::sync::oneshot::channel();
    assert!(
        !Box::pin(
            actor.handle_request(AsyncRuntimeRequest::HandleControlInput {
                input: crate::control::encode_control_body(&body),
                max_content_length: 4096,
                connection,
                retain_connection_cleanup: false,
                caller_lifetime: None,
                reply,
            })
        )
        .await
    );
    Box::pin(settle_provider_work(&mut actor)).await;
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), receiver)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .output;
    let (body, _) = crate::control::decode_control_frame(&output, 4096).unwrap();
    let response_body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(response_body.get("error").is_none(), "{response_body}");
    assert!(
        !actor
            .service
            .agent_turn_has_blocked_approval(&child.turn_id)
    );
    assert!(actor.service.has_request_stall_recheck());
    assert!(actor.service.agent_provider_task_is_pending(&child.turn_id));
    assert_eq!(
        actor
            .service
            .request_stall_progress_time_for_test(&parent.turn_id),
        Some(0)
    );
    actor.queue_request_stall_timer_if_needed().unwrap();
    Box::pin(tick(&mut actor, due + 1_000)).await;
    assert_original_wait_offers(&actor, &parent, 0);
    assert_eq!(
        actor.service.agent_turn_executions()[&parent.turn_id].action_results[0].status,
        mez_agent::ActionStatus::Running
    );
}

/// A captured child that is itself waiting can still commit settled action
/// evidence. Only new, nonempty output earns another delayed continuation;
/// neither a fresh action ID nor a different execution marker earns one.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_stall_rearms_on_changed_committed_output() {
    Box::pin(qualify_changed_output()).await;
}

/// A due timer cannot admit the paused turn, and a callback from before
/// Stop cannot revive its retired wait even after the full delay elapses.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_stall_respects_pause_and_stop() {
    Box::pin(qualify_pause_and_stop()).await;
}

/// A full side-effect lane must not turn a committed provider park into a
/// failed submission. Draining that lane must enroll the original check.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_stall_retries_timer_after_lane_drain() {
    Box::pin(qualify_timer_lane_pressure()).await;
}

/// Even when the initial timer was admitted and fired, its replacement is
/// optional. Refusing the replacement must preserve the actual park and
/// allow a later lane drain to arm one fresh callback, without replay.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_stall_retries_callback_rearm_after_lane_drain() {
    Box::pin(qualify_callback_lane_pressure()).await;
}

/// Drives the original timer at the last ineligible instant under pressure.
async fn qualify_callback_lane_pressure() {
    use crate::runtime::{RuntimeTimerKey, RuntimeTimerKind};

    let (mut actor, parent, _, mut generations, _) = Box::pin(actor_fixture_with_lifetime(
        2,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
    ))
    .await;
    let peer = actor
        .service
        .ensure_runtime_message_identity(
            "agent-stall-callback-pressure",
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
    Box::pin(park(&mut actor, &parent, &message, &mut generations)).await;
    let parked = actor
        .service
        .request_stall_park_time_for_test(&parent.turn_id)
        .unwrap();
    let due = parked + 120_000;
    assert!(!actor.service.has_pending_peer_messages(due - 1));
    let original = actor.timers.peer_message_delivery.clone().unwrap();
    actor.drain_timer_side_effects(usize::MAX).unwrap();
    actor.seed_budget_timer_pressure_for_tests(
        RuntimeTimerKey::new(
            RuntimeTimerKind::PanePipeHealth,
            "stall-callback-pressure",
            1,
        ),
        0,
    );
    let usage = actor.service.tracked_message_request_usage();
    assert_eq!(Box::pin(tick(&mut actor, due - 1)).await, original);
    assert!(actor.timers.peer_message_delivery.is_none());
    assert!(actor.service.has_request_stall_recheck());
    assert_eq!(
        actor
            .service
            .request_stall_park_time_for_test(&parent.turn_id),
        Some(parked)
    );
    assert_original_wait_offers(&actor, &parent, 0);
    let drained = actor.drain_timer_side_effects(usize::MAX).unwrap();
    assert!(drained.iter().any(|effect| matches!(effect,
        RuntimeSideEffect::ScheduleTimer { key, .. } if key.owner_id == "stall-callback-pressure"
    )));
    let replacement = actor.timers.peer_message_delivery.clone().unwrap();
    assert_ne!(replacement, original);
    let mut stale = RuntimeEventBatch::new();
    stale.push(RuntimeEvent::Timer(TimerEvent {
        key: original,
        now_ms: due,
    }));
    assert_eq!(
        actor
            .apply_runtime_event_batch(stale)
            .await
            .unwrap()
            .applied,
        0
    );
    assert_eq!(
        actor.timers.peer_message_delivery.as_ref(),
        Some(&replacement)
    );
    assert_original_wait_offers(&actor, &parent, 0);
    assert_eq!(Box::pin(tick(&mut actor, due)).await, replacement);
    assert_original_wait_offers(&actor, &parent, 1);
    assert_eq!(actor.service.tracked_message_request_usage(), usage);
    let dispatch = Box::pin(claim(&mut actor, &parent)).await;
    assert_eq!(dispatch.turn.turn_id, parent.turn_id);
    assert!(generations.insert(dispatch.claim_generation));
    assert_eq!(
        dispatch
            .context
            .durable()
            .blocks()
            .iter()
            .filter(|block| {
                block
                    .content
                    .contains("The requested answer is delayed or unknown.")
            })
            .count(),
        1
    );
}

async fn qualify_timer_lane_pressure() {
    use crate::runtime::{RuntimeTimerKey, RuntimeTimerKind};

    let (mut actor, parent, _, mut generations, _) = Box::pin(actor_fixture_with_lifetime(
        2,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
    ))
    .await;
    let peer = actor
        .service
        .ensure_runtime_message_identity(
            "agent-stall-timer-pressure",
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
    if actor.timers.peer_message_delivery.is_some() {
        Box::pin(tick(&mut actor, async_runtime_current_unix_millis())).await;
    }
    assert!(actor.timers.peer_message_delivery.is_none());
    let dispatch = Box::pin(claim(&mut actor, &parent)).await;
    assert!(generations.insert(dispatch.claim_generation));
    let execution = Box::pin(execute(
        &dispatch,
        &response(vec![AgentAction {
            id: "action-1".into(),
            payload: AgentActionPayload::Wait {
                for_message: Some(message),
                from_agent: None,
            },
        }]),
    ))
    .await;
    actor.seed_budget_timer_pressure_for_tests(
        RuntimeTimerKey::new(RuntimeTimerKind::PanePipeHealth, "stall-pressure", 1),
        16,
    );
    assert_eq!(
        Box::pin(complete(&mut actor, &dispatch, execution)).await,
        1
    );
    assert!(actor.service.has_request_stall_recheck());
    assert!(actor.timers.peer_message_delivery.is_none());
    assert_original_wait_offers(&actor, &parent, 0);
    let drained = actor.drain_timer_side_effects(usize::MAX).unwrap();
    assert!(drained.iter().any(|effect| matches!(effect,
        RuntimeSideEffect::ScheduleTimer { key, .. } if key.owner_id == "stall-pressure"
    )));
    let due = actor
        .service
        .request_stall_park_time_for_test(&parent.turn_id)
        .unwrap()
        + 120_000;
    Box::pin(tick(&mut actor, due)).await;
    assert_original_wait_offers(&actor, &parent, 1);
    let (resumed, persisted) = Box::pin(step(
        &mut actor,
        &parent,
        vec![record_evidence()],
        &mut generations,
    ))
    .await;
    assert_eq!(resumed.turn.turn_id, parent.turn_id);
    assert!(persisted > 0);
    assert_memory_saved(&actor, &parent);
    Box::pin(step(
        &mut actor,
        &parent,
        vec![done(
            "stall-pressure-done",
            "completed independent work without an answer",
        )],
        &mut generations,
    ))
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
}

async fn qualify_pause_and_stop() {
    let (mut actor, parent, _, mut generations, primary) = Box::pin(actor_fixture_with_lifetime(
        2,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
    ))
    .await;
    let peer = actor
        .service
        .ensure_runtime_message_identity(
            "agent-stall-pause-fixture",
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
    Box::pin(park(&mut actor, &parent, &message, &mut generations)).await;
    let due = actor
        .service
        .request_stall_park_time_for_test(&parent.turn_id)
        .unwrap()
        + 120_000;
    let target = actor
        .service
        .capture_agent_lifecycle_target(&primary, &parent.pane_id)
        .unwrap();
    actor
        .service
        .pause_agent_lifecycle_target(&primary, &target)
        .unwrap();
    let key = Box::pin(tick(&mut actor, due)).await;
    assert_original_wait_offers(&actor, &parent, 0);
    assert!(!actor.service.has_request_stall_recheck());
    let target = actor
        .service
        .capture_agent_lifecycle_target(&primary, &parent.pane_id)
        .unwrap();
    actor
        .service
        .interrupt_agent_lifecycle_target(&primary, &target)
        .unwrap();
    let mut stale = RuntimeEventBatch::new();
    stale.push(RuntimeEvent::Timer(TimerEvent {
        key,
        now_ms: due + 1_000,
    }));
    assert_eq!(
        actor
            .apply_runtime_event_batch(stale)
            .await
            .unwrap()
            .applied,
        0
    );
    assert_original_wait_offers(&actor, &parent, 0);
    assert!(
        actor
            .service
            .request_stall_park_time_for_test(&parent.turn_id)
            .is_none()
    );
    assert_eq!(
        actor
            .service
            .agent_turn_ledger()
            .turn(&parent.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Interrupted
    );
}

async fn qualify_changed_output() {
    let (mut actor, parent, child, mut generations, _) = Box::pin(actor_fixture_with_lifetime(
        2,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
    ))
    .await;
    let message = Box::pin(request(
        &mut actor,
        &parent,
        &child.agent_id,
        &mut generations,
    ))
    .await;
    Box::pin(park(&mut actor, &parent, &message, &mut generations)).await;
    Box::pin(step(
        &mut actor,
        &child,
        vec![AgentAction {
            id: "plain-child-wait".into(),
            payload: AgentActionPayload::Wait {
                for_message: None,
                from_agent: None,
            },
        }],
        &mut generations,
    ))
    .await;
    let parked_at = actor
        .service
        .request_stall_park_time_for_test(&parent.turn_id)
        .unwrap();
    Box::pin(tick(&mut actor, parked_at + 120_000)).await;
    assert_original_wait_offers(&actor, &parent, 1);
    Box::pin(park(&mut actor, &parent, &message, &mut generations)).await;
    assert!(!actor.service.has_request_stall_recheck());

    // Use the real commit path with bounded native result payloads, without
    // launching a process or manufacturing a second task incarnation.
    let commit = |actor: &mut DialogueActor, id: &str, output: &str| {
        let result = mez_agent::ActionResult::succeeded(
            &child,
            &AgentAction {
                id: id.into(),
                payload: AgentActionPayload::ShellCommand {
                    summary: "Read evidence".into(),
                    command: "printf evidence".into(),
                    interactive: false,
                    stateful: false,
                    timeout_ms: None,
                },
            },
            vec![format!("incidental wrapper {id}")],
            Some(
                serde_json::json!({
                    "terminal_observation": {"marker": id, "combined_output_preview": output}
                })
                .to_string(),
            ),
        );
        assert_eq!(
            actor
                .service
                .commit_settled_action_results_context(&child.turn_id, &[result])
                .unwrap(),
            1
        );
    };

    commit(&mut actor, "stall-empty-output", " ");
    assert!(!actor.service.has_request_stall_recheck());
    commit(&mut actor, "stall-changed-output", "qualified evidence");
    let progress_at = actor
        .service
        .request_stall_progress_time_for_test(&parent.turn_id)
        .unwrap();
    assert!(progress_at >= parked_at);
    assert!(actor.queue_request_stall_timer_if_needed().unwrap());
    Box::pin(tick(&mut actor, progress_at + 119_999)).await;
    assert_original_wait_offers(&actor, &parent, 0);
    Box::pin(tick(&mut actor, progress_at + 120_000)).await;
    assert_original_wait_offers(&actor, &parent, 1);
    Box::pin(park(&mut actor, &parent, &message, &mut generations)).await;
    commit(&mut actor, "stall-unchanged-output", "qualified evidence");
    assert!(!actor.service.has_request_stall_recheck());
    assert_original_wait_offers(&actor, &parent, 0);

    use mez_agent::issues::{
        IssueKind, IssueQuery, IssueRecord, IssueState, issue_query_action_result,
        issue_query_freshness_skip_action_result,
    };
    let query = IssueQuery::new("/repo".into(), None, None, Some(10)).unwrap();
    let action = |id: &str| AgentAction {
        id: id.into(),
        payload: AgentActionPayload::IssueQuery {
            kind: None,
            state: None,
            text: None,
            limit: None,
            refresh: false,
        },
    };
    let mut issue = IssueRecord {
        id: "tracked-issue".into(),
        project: "/repo".into(),
        kind: IssueKind::Task,
        state: IssueState::Open,
        priority: 10,
        title: "Original issue evidence".into(),
        body: None,
        notes: None,
        depends_on: Vec::new(),
        created_at_unix_seconds: 1,
        updated_at_unix_seconds: 1,
    };
    let commit_issue_result = |actor: &mut DialogueActor, result| {
        assert_eq!(
            actor
                .service
                .commit_settled_action_results_context(&child.turn_id, &[result])
                .unwrap(),
            1
        );
    };
    for result in [
        issue_query_freshness_skip_action_result(
            &child,
            &action("stall-query-skip"),
            &query,
            "previous-query",
        ),
        issue_query_action_result(&child, &action("stall-query-empty"), &query, &[]),
    ] {
        commit_issue_result(&mut actor, result);
        assert!(!actor.service.has_request_stall_recheck());
    }
    commit_issue_result(
        &mut actor,
        issue_query_action_result(
            &child,
            &action("stall-query-original"),
            &query,
            std::slice::from_ref(&issue),
        ),
    );
    let issue_due = actor
        .service
        .request_stall_progress_time_for_test(&parent.turn_id)
        .unwrap()
        + 120_000;
    assert!(actor.queue_request_stall_timer_if_needed().unwrap());
    Box::pin(tick(&mut actor, issue_due)).await;
    assert_original_wait_offers(&actor, &parent, 1);
    Box::pin(park(&mut actor, &parent, &message, &mut generations)).await;

    issue.updated_at_unix_seconds += 1;
    commit_issue_result(
        &mut actor,
        issue_query_action_result(
            &child,
            &action("stall-query-metadata"),
            &query,
            std::slice::from_ref(&issue),
        ),
    );
    assert!(!actor.service.has_request_stall_recheck());
    issue.title = "Changed evidence with the same record count".into();
    commit_issue_result(
        &mut actor,
        issue_query_action_result(&child, &action("stall-query-changed"), &query, &[issue]),
    );
    assert!(actor.service.has_request_stall_recheck());
}

async fn qualify_live_owned_claim(native_shell: bool) {
    let (mut actor, parent, child, mut generations, _) = Box::pin(actor_fixture_with_lifetime(
        1,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
    ))
    .await;
    let message = Box::pin(request(
        &mut actor,
        &parent,
        &child.agent_id,
        &mut generations,
    ))
    .await;
    Box::pin(park(&mut actor, &parent, &message, &mut generations)).await;
    let dispatch = Box::pin(claim(&mut actor, &child)).await;
    assert!(generations.insert(dispatch.claim_generation));
    let now = actor
        .service
        .request_stall_park_time_for_test(&parent.turn_id)
        .unwrap()
        + 120_000;
    Box::pin(tick(&mut actor, now)).await;
    assert!(!actor.service.has_request_stall_recheck());
    assert_original_wait_offers(&actor, &parent, 0);
    assert_eq!(
        actor.service.agent_turn_executions()[&parent.turn_id].action_results[0].status,
        mez_agent::ActionStatus::Running
    );

    if native_shell {
        Box::pin(qualify_issued_shell(
            &mut actor, &parent, &child, &dispatch, now,
        ))
        .await;
        return;
    }
    let execution = Box::pin(execute(
        &dispatch,
        &response(vec![done("action-1", "STALL_LIVE_EXACT_CHILD_RESULT")]),
    ))
    .await;
    assert_eq!(
        Box::pin(complete(&mut actor, &dispatch, execution)).await,
        1
    );
    Box::pin(settle_provider_work(&mut actor)).await;
    actor
        .service
        .deliver_pending_runtime_agent_messages(now)
        .unwrap();
    assert_outcome(&actor, &parent, "peer_terminal", true);
    assert_original_wait_offers(&actor, &parent, 1);
    let (resumed, _) = Box::pin(step(
        &mut actor,
        &parent,
        vec![done(
            "stall-live-parent-done",
            "used the exact child result",
        )],
        &mut generations,
    ))
    .await;
    assert!(
        resumed
            .context
            .durable()
            .blocks()
            .iter()
            .any(|block| { block.content.contains("STALL_LIVE_EXACT_CHILD_RESULT") })
    );
}

/// Uses the existing native worker boundary; no subprocess remains live while
/// the clock is advanced, but the original issued dispatch is still owned.
async fn qualify_issued_shell(
    actor: &mut DialogueActor,
    parent: &mez_agent::AgentTurnRecord,
    child: &mez_agent::AgentTurnRecord,
    dispatch: &crate::runtime::RuntimeAgentProviderDispatch,
    now: u64,
) {
    let execution = Box::pin(execute(
        dispatch,
        &response(vec![AgentAction {
            id: "action-1".into(),
            payload: AgentActionPayload::ShellCommand {
                summary: "Read native fixture evidence".into(),
                command: "printf STALL_NATIVE_EVIDENCE".into(),
                interactive: false,
                stateful: false,
                timeout_ms: Some(2_000),
            },
        }]),
    ))
    .await;
    assert_eq!(Box::pin(complete(actor, dispatch, execution)).await, 1);
    Box::pin(settle_provider_work(actor)).await;
    let id = actor.service.agent_turn_executions()[&child.turn_id].action_results[0]
        .action_id
        .clone();
    let native = actor
        .service
        .claim_native_shell_action(&child.turn_id, &id)
        .unwrap()
        .unwrap();
    assert!(!native.capability_probe_only);
    assert_eq!(
        actor
            .service
            .agent_worker_attempts_for_turn(&child.turn_id)
            .len(),
        1
    );
    Box::pin(tick(actor, now + 1_000)).await;
    assert_original_wait_offers(actor, parent, 0);
    assert!(!actor.service.has_request_stall_recheck());
    let outcome = crate::runtime::execute_native_shell_dispatch(native);
    let mut batch = RuntimeEventBatch::new();
    batch.push(RuntimeEvent::NativeShell(outcome));
    assert_eq!(
        actor
            .apply_runtime_event_batch(batch)
            .await
            .unwrap()
            .applied,
        1
    );
    assert!(
        actor
            .service
            .agent_worker_attempts_for_turn(&child.turn_id)
            .is_empty()
    );
    let result = &actor.service.agent_turn_executions()[&child.turn_id].action_results[0];
    assert_eq!(result.action_id, id);
    assert_eq!(result.status, mez_agent::ActionStatus::Succeeded);
    assert!(result.content_text().contains("STALL_NATIVE_EVIDENCE"));
    assert_original_wait_offers(actor, parent, 0);
}

async fn qualify_idle_recipient(reply_before_admission: bool) {
    let (mut actor, parent, _, mut generations, _) = Box::pin(actor_fixture_with_lifetime(
        2,
        Vec::new(),
        mez_agent::SubagentLifetime::Persistent,
    ))
    .await;
    let peer = actor
        .service
        .ensure_runtime_message_identity(
            "agent-silent-stall-fixture",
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
    Box::pin(park(&mut actor, &parent, &message, &mut generations)).await;
    let parked_at = actor
        .service
        .request_stall_park_time_for_test(&parent.turn_id)
        .unwrap();
    let key = Box::pin(tick(&mut actor, parked_at + 119_999)).await;
    assert_original_wait_offers(&actor, &parent, 0);
    let replacement = actor.timers.peer_message_delivery.clone().unwrap();
    assert_ne!(key, replacement);
    let mut stale = RuntimeEventBatch::new();
    stale.push(RuntimeEvent::Timer(TimerEvent {
        key,
        now_ms: parked_at + 120_000,
    }));
    assert_eq!(
        actor
            .apply_runtime_event_batch(stale)
            .await
            .unwrap()
            .applied,
        0
    );
    assert_eq!(
        actor.timers.peer_message_delivery.as_ref(),
        Some(&replacement)
    );
    assert_original_wait_offers(&actor, &parent, 0);
    actor
        .service
        .configure_agent_scheduler_queue_limits(1, 1)
        .unwrap();
    Box::pin(tick(&mut actor, parked_at + 120_000)).await;
    assert_original_wait_offers(&actor, &parent, 0);
    assert_eq!(
        actor.service.agent_turn_executions()[&parent.turn_id].action_results[0].status,
        mez_agent::ActionStatus::Running
    );
    if reply_before_admission {
        let now = parked_at + 121_000;
        actor
            .service
            .message_service_mut()
            .accept_at_with_scope(
                &peer.agent_id,
                Envelope {
                    protocol: "mmp/1",
                    id: "reply-before-stall-admission".into(),
                    message_type: "send".into(),
                    time: format!("fixture:{now}"),
                    sender: peer.clone(),
                    recipient: Recipient::Agent(AgentId::opaque(parent.agent_id.clone()).unwrap()),
                    correlation_id: Some(message),
                    ttl_ms: None,
                    content_type: "text/plain; charset=utf-8".into(),
                    payload: "STALL_REPLY_PRECEDENCE".into(),
                    extension_fields: Vec::new(),
                },
                MessageScope::Session,
                now,
            )
            .unwrap();
        Box::pin(tick(&mut actor, now)).await;
        assert_original_wait_offers(&actor, &parent, 0);
        actor
            .service
            .configure_agent_scheduler_queue_limits(1, usize::MAX)
            .unwrap();
        Box::pin(tick(&mut actor, now + 1_000)).await;
        assert_outcome(&actor, &parent, "reply", true);
        assert_original_wait_offers(&actor, &parent, 1);
        let dispatch = Box::pin(claim(&mut actor, &parent)).await;
        assert_eq!(dispatch.turn.turn_id, parent.turn_id);
        let blocks = dispatch.context.durable().blocks();
        assert!(
            blocks
                .iter()
                .any(|block| block.content.contains("STALL_REPLY_PRECEDENCE"))
        );
        assert!(!blocks.iter().any(|block| {
            block.content.contains("answer_delayed")
                || block
                    .content
                    .contains("The requested answer is delayed or unknown.")
        }));
        return;
    }
    actor
        .service
        .configure_agent_scheduler_queue_limits(1, usize::MAX)
        .unwrap();
    let context = actor
        .service
        .agent_turn_contexts_mut()
        .remove(&parent.turn_id)
        .unwrap();
    Box::pin(tick(&mut actor, parked_at + 121_000)).await;
    assert_original_wait_offers(&actor, &parent, 0);
    assert_eq!(
        actor.service.agent_turn_executions()[&parent.turn_id].action_results[0].status,
        mez_agent::ActionStatus::Running
    );
    assert!(
        actor
            .service
            .agent_turn_contexts_mut()
            .insert(parent.turn_id.clone(), context)
            .is_none()
    );
    let offered_key = Box::pin(tick(&mut actor, parked_at + 122_000)).await;
    assert_original_wait_offers(&actor, &parent, 1);

    let wait = &actor.service.agent_turn_executions()[&parent.turn_id].action_results[0];
    assert_eq!(wait.action_type, "wait");
    assert_eq!(wait.status, mez_agent::ActionStatus::Succeeded);
    let outcome: serde_json::Value =
        serde_json::from_str(wait.structured_content_json.as_deref().unwrap()).unwrap();
    assert_eq!(outcome["state"], "answer_delayed");
    assert_eq!(outcome["dependency_satisfied"], false);
    assert_eq!(outcome["progress_witness"], false);
    assert_ne!(
        actor.service.tracked_message_request_usage(),
        ((0, 0, 0), 0)
    );

    let mut stale = RuntimeEventBatch::new();
    stale.push(RuntimeEvent::Timer(TimerEvent {
        key: offered_key,
        now_ms: parked_at + 122_001,
    }));
    assert_eq!(
        actor
            .apply_runtime_event_batch(stale)
            .await
            .unwrap()
            .applied,
        0
    );
    assert_original_wait_offers(&actor, &parent, 1);
    let (resumed, persisted) = Box::pin(step(
        &mut actor,
        &parent,
        vec![record_evidence()],
        &mut generations,
    ))
    .await;
    assert_eq!(resumed.turn.turn_id, parent.turn_id);
    assert!(persisted > 0);
    assert_memory_saved(&actor, &parent);
    let usage = actor.service.tracked_message_request_usage();
    Box::pin(park(&mut actor, &parent, &message, &mut generations)).await;
    let tomorrow = parked_at + 24 * 60 * 60 * 1000;
    assert!(!actor.service.has_request_stall_recheck());
    if actor.timers.peer_message_delivery.is_some() {
        Box::pin(tick(&mut actor, tomorrow)).await;
    }
    assert_original_wait_offers(&actor, &parent, 0);
    assert_eq!(actor.service.tracked_message_request_usage(), usage);
    let now = async_runtime_current_unix_millis();
    actor
        .service
        .message_service_mut()
        .accept_at_with_scope(
            &peer.agent_id,
            Envelope {
                protocol: "mmp/1",
                id: "stall-fixture-late-reply".into(),
                message_type: "send".into(),
                time: format!("fixture:{now}"),
                sender: peer.clone(),
                recipient: Recipient::Agent(AgentId::opaque(parent.agent_id.clone()).unwrap()),
                correlation_id: Some(message),
                ttl_ms: None,
                content_type: "text/plain; charset=utf-8".into(),
                payload: "STALL_FIXTURE_AUTHENTIC_LATE_REPLY".into(),
                extension_fields: Vec::new(),
            },
            MessageScope::Session,
            now,
        )
        .unwrap();
    actor
        .queue_peer_message_delivery_timer_if_needed(now)
        .unwrap();
    Box::pin(tick(&mut actor, now)).await;
    assert_outcome(&actor, &parent, "reply", true);
    assert_original_wait_offers(&actor, &parent, 1);
    let (dispatch, _) = Box::pin(step(
        &mut actor,
        &parent,
        vec![done(
            "stall-reassessment-finished",
            "finished independent work",
        )],
        &mut generations,
    ))
    .await;
    assert_eq!(dispatch.turn.turn_id, parent.turn_id);
    assert!(
        dispatch
            .context
            .durable()
            .blocks()
            .iter()
            .any(|block| { block.content.contains("STALL_FIXTURE_AUTHENTIC_LATE_REPLY") })
    );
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
}

/// Fire the actually armed actor timer at a supplied time without sleeping.
async fn tick(actor: &mut DialogueActor, now_ms: u64) -> crate::runtime::RuntimeTimerKey {
    let key = actor
        .timers
        .peer_message_delivery
        .clone()
        .expect("a stalled tracked wait must keep a local recheck scheduled");
    let mut batch = RuntimeEventBatch::new();
    batch.push(RuntimeEvent::Timer(TimerEvent {
        key: key.clone(),
        now_ms,
    }));
    actor.apply_runtime_event_batch(batch).await.unwrap();
    key
}
