//! The stored model send must not reach the physical message writer while denied.

use super::*;
use crate::host::async_runtime::{
    AsyncRuntimeSessionActor,
    mmp_custody::{CustodyWorkerStatus, MmpCustodyRoot},
};
use crate::storage::mmp_custody::MmpCustodyStore;

#[tokio::test]
async fn budget_stored_send_retains_original_until_lift() {
    Box::pin(qualify()).await;
}

#[tokio::test]
async fn budget_stored_send_parked_reader_does_not_spin_bridge_or_retire_early() {
    Box::pin(qualify_held_reader()).await;
}

async fn qualify_held_reader() {
    use mez_agent::messaging::{Envelope, Recipient};

    let Prepared {
        mut service,
        dispatch,
        store,
        mut root,
        ..
    } = prepared_case(BudgetLimits::default()).await;
    let path = root.0.as_ref().unwrap().join("held-message-custody");
    let owner = "budget-held-reader-fixture";
    let custody = MmpCustodyRoot::open(
        path.clone(),
        owner.into(),
        Default::default(),
        tokio::runtime::Handle::current(),
    );
    assert_eq!(custody.observe().await.unwrap(), CustodyWorkerStatus::Idle);
    let target = service
        .message_service_mut()
        .register_agent(None, None, "budget-target", vec![]);
    let turn = &dispatch.turn;
    let sender = service
        .ensure_runtime_message_identity(
            &turn.agent_id,
            None,
            "agent",
            &["agent-harness"],
            crate::runtime::current_unix_millis(),
        )
        .unwrap();
    let surface = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::SendMessage,
    ]);
    let execution = parsed_execution(
        &dispatch,
        serde_json::json!([{
            "type":"send_message", "recipient":format!("agent:{}", target.agent_id),
            "scope":"session", "content_type":"text/plain; charset=utf-8", "payload":"held original"
        }]),
        Some(surface),
    )
    .await;
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    actor.register_message_custody(custody.clone()).unwrap();
    let (entered, release) = actor.gate_stored_send_reader_for_tests();
    let history = actor.retain_history_workers_for_tests();
    let exercise = std::panic::AssertUnwindSafe(async {
        actor.service.apply_agent_provider_execution_async_for_tests(turn, &dispatch.model_profile, execution).await.unwrap();
        assert_eq!(actor.service.pending_stored_message_actions().len(), 1);
        actor.poll_message_custody_for_tests();
        tokio::time::timeout(Duration::from_secs(3), entered.notified()).await.expect("accounting reader entered");
        let now = crate::runtime::current_unix_millis();
        let bridge = Envelope {
            protocol: "mmp/1", id: "held-reader-later-bridge".into(),
            message_type: "task_status".into(), time: format!("runtime:{now}"),
            sender, recipient: Recipient::Agent(target.agent_id), correlation_id: None,
            ttl_ms: None, content_type: "application/json".into(),
            payload: serde_json::json!({"task_id":turn.turn_id,"state":"running","progress_percent":0,"summary":"held reader fixture"}).to_string(),
            extension_fields: vec![],
        };
        assert!(!actor.service.accept_runtime_bridge_message(turn, bridge, now).unwrap());
        assert!(actor.service.has_pending_stored_bridge_message());
        assert!(!actor.service.stored_bridge_message_has_priority());
        actor.poll_message_custody_for_tests();
        assert!(!actor.message_custody_wake_is_ready_for_tests(), "later bridge must not wake an idle root while the older reader is held");
        assert_eq!(custody.observe().await.unwrap(), CustodyWorkerStatus::Idle);
    }).catch_unwind().await;

    let mut shutdown = actor.begin_message_custody_shutdown_for_tests();
    actor.poll_message_custody_for_tests();
    let premature = shutdown.try_recv();
    let waited_for_reader = matches!(
        &premature,
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    );
    let released = release.send(());
    let (shutdown, mut exit) = tokio::join!(
        async {
            match premature {
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => shutdown.await.unwrap(),
                Ok(result) => result,
                Err(error) => panic!("shutdown reply lost: {error}"),
            }
        },
        actor.run()
    );
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    let panes = exit.service.terminate_all_pane_processes();
    drop((exit, custody, handle, dispatch, store));
    panes.unwrap();
    joined.unwrap().unwrap();
    shutdown.unwrap();
    let occurrences =
        MmpCustodyStore::open_existing(&path, owner, Default::default()).and_then(|disk| {
            disk.inventory_custody(mez_agent::messaging::MessageAcceptanceDecodeLimits {
                payload_bytes: 1024 * 1024,
                auxiliary_bytes: 1024 * 1024,
                recipient_count: 4096,
                recipient_bytes: 1024 * 1024,
            })
            .map(|inventory| inventory.occurrences.len())
        });
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
    assert!(
        waited_for_reader,
        "shutdown must wait for the actual accounting reader"
    );
    released.unwrap();
    assert_eq!(
        occurrences.unwrap(),
        0,
        "a retired send cannot start on a late grant"
    );
}

#[tokio::test]
async fn budget_stored_send_expired_retries_yield_to_later_queued_sources() {
    Box::pin(qualify_retry_order(false)).await;
}

#[tokio::test]
async fn budget_stored_send_backoff_keeps_same_channel_order() {
    Box::pin(qualify_retry_order(true)).await;
}

async fn qualify_retry_order(same_channel: bool) {
    let Prepared {
        mut service,
        dispatch,
        store,
        mut root,
        ..
    } = prepared_case(BudgetLimits::default()).await;
    service.enable_stored_message_actions().unwrap();
    let mut targets = (0..6)
        .map(|_| {
            service
                .message_service_mut()
                .register_agent(None, None, "budget-target", vec![])
                .agent_id
        })
        .collect::<Vec<_>>();
    targets.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let surface = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::SendMessage,
    ]);
    let actions = (0..6)
        .map(|index| {
            let target = &targets[if same_channel { 0 } else { index }];
            serde_json::json!({
                "type":"send_message", "recipient":format!("agent:{target}"),
                "scope":"session", "content_type":"text/plain; charset=utf-8",
                "payload":format!("original queued send {index}")
            })
        })
        .collect::<Vec<_>>();
    let execution = parsed_execution(&dispatch, serde_json::json!(actions), Some(surface)).await;
    let exercise = std::panic::AssertUnwindSafe(async {
        let queued = Box::pin(service.apply_agent_provider_execution_async_for_tests(
            &dispatch.turn,
            &dispatch.model_profile,
            execution,
        ))
        .await
        .unwrap();
        assert_eq!(queued.action_results.len(), 6);
        assert_eq!(service.staged_message_count_for_tests(), 6);
        assert_eq!(
            service.pending_stored_message_actions().len(),
            if same_channel { 1 } else { 6 }
        );
        let expected = queued
            .action_results
            .into_iter()
            .map(|r| r.action_id)
            .collect::<Vec<_>>();
        let start = std::time::Instant::now();
        if same_channel {
            assert_eq!(
                service.stored_send_retry_cycle_for_tests(start),
                Some(expected[0].clone())
            );
            assert!(
                service.stored_send_retry_cycle_for_tests(start).is_none(),
                "backoff exposed a later sibling"
            );
            assert_eq!(
                service.stored_send_retry_cycle_for_tests(start + Duration::from_secs(2)),
                Some(expected[0].clone())
            );
            return (Vec::new(), expected);
        }
        let actual = (0..12)
            .map(|step| {
                // Each previous retry is already due; backoff alone would choose
                // the oldest source on every step and starve the other five.
                service
                    .stored_send_retry_cycle_for_tests(start + Duration::from_secs(2 * step))
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(!service.message_service().has_unpublished_acceptance());
        (actual, expected)
    })
    .catch_unwind()
    .await;
    let stop = service.stop_stored_message_actions();
    let panes = service.terminate_all_pane_processes();
    drop((service, dispatch, store));
    stop.unwrap();
    panes.unwrap();
    root.cleanup();
    let (actual, expected) = exercise.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    if same_channel {
        return;
    }
    assert_eq!(actual.len(), expected.len() * 2);
    assert_eq!(&actual[..expected.len()], expected.as_slice());
    assert_eq!(&actual[expected.len()..], expected.as_slice());
}

async fn qualify() {
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let path = root.0.as_ref().unwrap().join("message-custody");
    let owner = "budget-stored-send-fixture";
    let custody = MmpCustodyRoot::open(
        path.clone(),
        owner.into(),
        Default::default(),
        tokio::runtime::Handle::current(),
    );
    assert_eq!(custody.observe().await.unwrap(), CustodyWorkerStatus::Idle);
    let target = service
        .message_service_mut()
        .register_agent(None, None, "budget-target", vec![]);
    service
        .message_service_mut()
        .subscribe(&target.agent_id)
        .unwrap();
    let surface = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::SendMessage,
    ]);
    let execution = parsed_execution(&dispatch, serde_json::json!([{
        "type":"send_message", "recipient":format!("agent:{}", target.agent_id),
        "scope":"session", "content_type":"text/plain; charset=utf-8", "payload":"original stored budget fixture"
    }]), Some(surface)).await;
    let turn = dispatch.turn.turn_id.clone();
    policy(
        &store,
        &member,
        TokenLimit::Limited(0),
        TokenLimit::Unlimited,
    )
    .await;
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    actor.register_message_custody(custody.clone()).unwrap();
    let denial = actor.observe_stored_send_denial_for_tests();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let exercise = std::panic::AssertUnwindSafe(async {
            let mut events = RuntimeEventBatch::new();
            events.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap(),
                turn_id: turn.clone(),
                claim_generation: dispatch.claim_generation,
                execution: Box::new(execution),
            }));
            assert_eq!(
                handle.submit_runtime_events(events).await.unwrap().applied,
                1
            );
            let (denied_turn, denied_action) = tokio::time::timeout(Duration::from_secs(5), denial)
                .await
                .expect("original stored send must reach a numeric denial")
                .unwrap();
            assert_eq!(denied_turn, turn);
            assert!(!denied_action.is_empty());
            assert!(
                handle
                    .message_fanout_ready_for(target.agent_id.clone(), u64::MAX, 10)
                    .await
                    .unwrap()
                    .is_none(),
                "a denied send reached physical acceptance"
            );
            assert!(handle.lifecycle_state().await.is_ok());
            policy(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if let Some(delivery) = handle
                        .message_fanout_ready_for(target.agent_id.clone(), u64::MAX, 10)
                        .await
                        .unwrap()
                    {
                        assert_eq!(delivery.messages, 1);
                        assert_eq!(delivery.recipient, target.agent_id);
                        let frame = String::from_utf8_lossy(&delivery.frame);
                        assert!(frame.contains(&format!("{turn}:{denied_action}")));
                        assert!(frame.contains("original stored budget fixture"));
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect(
                "original send must be delivered after a sufficient lift without another prompt",
            );
        })
        .catch_unwind()
        .await;
        (exercise, handle.shutdown().await)
    };
    let ((exercise, shutdown), mut exit) = tokio::join!(control, actor.run());
    let history = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    let pending = exit.service.has_pending_stored_message_actions();
    let panes = exit.service.terminate_all_pane_processes();
    drop((exit, custody, handle, dispatch, store));
    panes.unwrap();
    history.unwrap().unwrap();
    shutdown.unwrap();
    let occurrences =
        MmpCustodyStore::open_existing(&path, owner, Default::default()).and_then(|disk| {
            disk.inventory_custody(mez_agent::messaging::MessageAcceptanceDecodeLimits {
                payload_bytes: 1024 * 1024,
                auxiliary_bytes: 1024 * 1024,
                recipient_count: 4096,
                recipient_bytes: 1024 * 1024,
            })
            .map(|inventory| inventory.occurrences.len())
        });
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
    assert!(!pending);
    assert_eq!(occurrences.unwrap(), 1, "exactly one physical acceptance");
}
