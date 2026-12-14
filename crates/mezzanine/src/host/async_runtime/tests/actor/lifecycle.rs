//! Async-runtime tests owned by lifecycle behavior.

use super::super::*;
use crate::host::async_runtime::{AsyncRuntimeRequest, AsyncRuntimeRequestEnvelope};
use crate::runtime::{PersistenceEvent, current_unix_millis};
use mez_agent::messaging::{Envelope, MessageScope};
use mez_core::ids::PaneId;
use mez_terminal::TerminalScreen;

mod manual_compaction_preparation;
mod shutdown_admission;

/// Verifies that typed runtime events can cross the async actor boundary through
/// the same serialized request channel used by legacy compatibility requests.
/// Non-mutating event families are accepted without side effects, while later
/// tests cover mutating pane output. Keeping both paths explicit prevents the
/// event channel from silently accepting events that should have state effects.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_accepts_runtime_event_batches_in_order() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();
    let client_id = ClientId::parse('c', "c1").unwrap();
    let mut batch = RuntimeEventBatch::new();
    batch.push(RuntimeEvent::Client(ClientEvent::Resize {
        client_id,
        size: Size::new(100, 30).unwrap(),
    }));
    batch.push(RuntimeEvent::Pane(PaneEvent::InputWritten {
        pane_id: "%1".to_string(),
        bytes: 12,
    }));

    let client = async {
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 2);
        assert_eq!(report.applied, 0);
        assert_eq!(report.families, vec!["client", "pane"]);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.commands_processed, 2);
}

/// Verifies actor construction reconciles restored actionable peer mail into
/// exactly one dedicated delivery wakeup without waiting for a new control
/// frame or an explicit service sweep.
///
/// Snapshot restore installs MMP state before the async actor owns adapters and
/// timer bookkeeping. The constructor must therefore evaluate the same
/// actionable-work predicate used by ordinary ingress after installing those
/// adapters. Draining timer effects twice proves the actor records the startup
/// schedule as active rather than repeatedly publishing duplicate wakeups.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_startup_arms_peer_delivery_timer_for_restored_mail() {
    let mut service = test_service();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let now_ms = current_unix_millis();
    let recipient = service
        .ensure_runtime_message_identity(
            "agent-%1",
            PaneId::opaque("%1".to_string()),
            "agent",
            &[],
            now_ms,
        )
        .unwrap();
    service
        .message_service_mut()
        .subscribe_from_retained_start(&recipient.agent_id)
        .unwrap();
    let sender = service
        .ensure_runtime_message_identity("agent-restored-sender", None, "agent", &[], now_ms)
        .unwrap();
    service
        .message_service_mut()
        .accept_at_with_scope(
            &sender.agent_id,
            Envelope {
                protocol: "mmp/1",
                id: "restored-startup-mail".to_string(),
                message_type: "send".to_string(),
                time: format!("runtime:{now_ms}"),
                sender: sender.clone(),
                recipient: mez_agent::messaging::Recipient::Agent(recipient.agent_id),
                correlation_id: None,
                ttl_ms: None,
                content_type: "text/plain; charset=utf-8".to_string(),
                payload: "restored mail needs an actor wakeup".to_string(),
                extension_fields: Vec::new(),
            },
            MessageScope::Session,
            now_ms,
        )
        .unwrap();

    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let timers = handle.drain_timer_side_effects(8).await.unwrap();
        assert_eq!(
            timers
                .iter()
                .filter(|effect| matches!(
                    effect,
                    RuntimeSideEffect::ScheduleTimer { key, .. }
                        if key.kind == RuntimeTimerKind::PeerMessageDelivery
                ))
                .count(),
            1,
            "restored actionable mail must schedule one peer delivery timer: {timers:?}"
        );
        assert!(
            handle.drain_timer_side_effects(8).await.unwrap().is_empty(),
            "the startup timer must remain actor-owned rather than be duplicated"
        );
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.commands_processed, 3);
}

/// Verifies actor construction also wakes a restored v6 receiver receipt whose
/// delivery cursor has already acknowledged its canonical peer context event.
///
/// The transport queue is intentionally empty after the cursor advances, so
/// this case cannot depend on unacknowledged mail to make progress. The
/// restored receipt remains the actionable source until durable presentation
/// settles it; startup must therefore queue the same single delivery timer as
/// ordinary receipt retry reconciliation without requiring a manual sweep.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_startup_arms_peer_delivery_timer_for_restored_v6_receipt() {
    let mut service = test_service();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let now_ms = current_unix_millis();
    let recipient = service
        .ensure_runtime_message_identity(
            "agent-%1",
            PaneId::opaque("%1".to_string()),
            "agent",
            &[],
            now_ms,
        )
        .unwrap();
    service
        .message_service_mut()
        .subscribe_from_retained_start(&recipient.agent_id)
        .unwrap();
    let sender = service
        .ensure_runtime_message_identity("agent-restored-sender", None, "agent", &[], now_ms)
        .unwrap();
    let delivery = service
        .message_service_mut()
        .accept_at_with_scope(
            &sender.agent_id,
            Envelope {
                protocol: "mmp/1",
                id: "restored-v6-receipt".to_string(),
                message_type: "send".to_string(),
                time: format!("runtime:{now_ms}"),
                sender: sender.clone(),
                recipient: mez_agent::messaging::Recipient::Agent(recipient.agent_id.clone()),
                correlation_id: None,
                ttl_ms: None,
                content_type: "text/plain; charset=utf-8".to_string(),
                payload: "restored receipt needs a presentation retry".to_string(),
                extension_fields: Vec::new(),
            },
            MessageScope::Session,
            now_ms,
        )
        .unwrap();
    service
        .message_service()
        .receive_subscribed(&recipient.agent_id, now_ms, 1)
        .unwrap();
    service
        .message_service_mut()
        .advance_subscription(&recipient.agent_id, delivery.sequence)
        .unwrap();
    service
        .restore_snapshot_unsettled_received_peer_message_presentations(&[
            crate::storage::snapshot::SnapshotUnsettledPeerPresentation {
                occurrence: Default::default(),
                identity: format!(
                    "peer-message recipient={} sequence={} id=restored-v6-receipt",
                    recipient.agent_id, delivery.sequence
                ),
                recipient_agent_id: recipient.agent_id.to_string(),
                pane_id: "%1".to_string(),
                conversation_id,
                turn_id: "restored-turn".to_string(),
                sequence: delivery.sequence,
                peer_label: "sender".to_string(),
                direct_parent: false,
                content_type: "text/plain; charset=utf-8".to_string(),
                payload: "restored receipt needs a presentation retry".to_string(),
                presentation_eligible: true,
                live_rendered: true,
            },
        ])
        .unwrap();

    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let timers = handle.drain_timer_side_effects(8).await.unwrap();
        assert_eq!(
            timers
                .iter()
                .filter(|effect| matches!(
                    effect,
                    RuntimeSideEffect::ScheduleTimer { key, .. }
                        if key.kind == RuntimeTimerKind::PeerMessageDelivery
                ))
                .count(),
            1,
            "a restored v6 receipt must schedule one peer delivery timer: {timers:?}"
        );
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.commands_processed, 2);
}

/// Verifies peer delivery timing remains separate from a receiver presentation
/// write that the persistence worker has already accepted.
///
/// An acknowledged receipt needs no delivery wakeup while its durable write is
/// in flight: retrying then would spin without changing the write's outcome.
/// The final failure must re-arm exactly one timer so the retained receipt can
/// retry, while a subsequent durable completion settles the receipt and leaves
/// the actor quiescent. This exercises the actor-owned timer boundary rather
/// than relying on a direct service transition.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_peer_presentation_retry_timer_waits_for_write_and_settles() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-peer-presentation-timer-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_service();
    service.set_agent_transcript_store(store.clone());
    service.use_transcript_effect_adapter();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(80, 12).unwrap(), 100).unwrap(),
    );
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let now_ms = current_unix_millis();
    let recipient = service
        .ensure_runtime_message_identity(
            "agent-%1",
            PaneId::opaque("%1".to_string()),
            "agent",
            &[],
            now_ms,
        )
        .unwrap();
    service
        .message_service_mut()
        .subscribe_from_retained_start(&recipient.agent_id)
        .unwrap();
    let sender = service
        .ensure_runtime_message_identity("agent-presentation-sender", None, "agent", &[], now_ms)
        .unwrap();
    service
        .message_service_mut()
        .accept_at_with_scope(
            &sender.agent_id,
            Envelope {
                protocol: "mmp/1",
                id: "actor-presentation-retry".to_string(),
                message_type: "send".to_string(),
                time: format!("runtime:{now_ms}"),
                sender: sender.clone(),
                recipient: mez_agent::messaging::Recipient::Agent(recipient.agent_id.clone()),
                correlation_id: None,
                ttl_ms: None,
                content_type: "text/plain; charset=utf-8".to_string(),
                payload: "presentation write owns this retry boundary".to_string(),
                extension_fields: Vec::new(),
            },
            MessageScope::Session,
            now_ms,
        )
        .unwrap();
    assert_eq!(
        service
            .deliver_pending_runtime_agent_messages(now_ms)
            .unwrap(),
        1
    );
    let receive_identity = format!(
        "peer-message recipient={} sequence=1 id=actor-presentation-retry",
        recipient.agent_id
    );
    let mut pending_effects = service
        .drain_transcript_persistence_transition()
        .side_effects
        .into_iter()
        .filter(|effect| matches!(effect, RuntimeSideEffect::PersistPresentationEntries { .. }))
        .collect::<Vec<_>>();
    let receipt_effect_index = pending_effects
        .iter()
        .position(|effect| {
            let RuntimeSideEffect::PersistPresentationEntries { entries, .. } = effect else {
                unreachable!("only presentation writes were retained");
            };
            entries.iter().any(|entry| {
                entry
                    .source_text
                    .as_deref()
                    .is_some_and(|source| source.contains(receive_identity.as_str()))
            })
        })
        .expect("receipt presentation must be in flight before actor startup");
    let receipt_effect = pending_effects.remove(receipt_effect_index);
    for effect in &pending_effects {
        let RuntimeSideEffect::PersistPresentationEntries {
            path,
            entries,
            attempt,
            ..
        } = effect
        else {
            unreachable!("only presentation writes were retained");
        };
        let bytes = store.append_presentation_many(entries).unwrap();
        service
            .apply_persistence_transition(PersistenceEvent::PresentationCompleted {
                conversation_id: conversation_id.clone(),
                path: path.clone(),
                attempts: vec![*attempt],
                entries: entries.len(),
                bytes,
            })
            .unwrap();
    }
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let startup = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                ..Default::default()
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!((startup.completed, startup.failed), (1, 0));
        handle
            .queue_runtime_side_effects(vec![receipt_effect])
            .await
            .unwrap();
        let mut offered = handle.drain_persistence_attempts(1).await.unwrap();
        let Some((
            RuntimeSideEffect::PersistPresentationEntries {
                path,
                entries,
                attempt,
                ..
            },
            Some(witness),
        )) = offered.pop()
        else {
            panic!("expected the original witnessed peer presentation write");
        };
        assert!(
            handle
                .drain_timer_side_effects(8)
                .await
                .unwrap()
                .iter()
                .all(|effect| !matches!(
                    effect,
                    RuntimeSideEffect::ScheduleTimer { key, .. }
                        if key.kind == RuntimeTimerKind::PeerMessageDelivery
                )),
            "an in-flight presentation write must not arm peer delivery"
        );
        drop(witness.physical);
        let mut failed = RuntimeEventBatch::new();
        failed.push(RuntimeEvent::Persistence(
            PersistenceEvent::TranscriptClaim {
                claim_id: witness.claim_id,
                attempt: Some(witness.occurrence),
                outcome: Box::new(PersistenceEvent::PresentationFailed {
                    conversation_id: conversation_id.clone(),
                    path,
                    attempts: vec![attempt],
                    entries: entries.len(),
                    stage: crate::runtime::PresentationAppendFailureStage::Uncertain,
                    evidence: None,
                    error: "injected write failure".to_string(),
                }),
            },
        ));
        assert_eq!(
            handle.submit_runtime_events(failed).await.unwrap().applied,
            1
        );
        let retry_timer = handle
            .drain_timer_side_effects(8)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimer { key, .. }
                    if key.kind == RuntimeTimerKind::PeerMessageDelivery =>
                {
                    Some(key)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(retry_timer.len(), 1, "a final write failure arms one retry");
        let mut retry = RuntimeEventBatch::new();
        retry.push(RuntimeEvent::Timer(TimerEvent {
            key: retry_timer[0].clone(),
            now_ms: now_ms.saturating_add(1_000),
        }));
        assert_eq!(
            handle.submit_runtime_events(retry).await.unwrap().applied,
            0
        );
        assert!(
            handle.drain_timer_side_effects(8).await.unwrap().is_empty(),
            "the retry write is in flight and must not re-arm delivery"
        );
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                ..Default::default()
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!(
            (
                report.drained,
                report.completed,
                report.failed,
                report.applied_events
            ),
            (1, 1, 0, 1)
        );
        assert!(
            handle.drain_timer_side_effects(8).await.unwrap().is_empty(),
            "a settled receipt must leave peer delivery quiescent"
        );
        handle.shutdown().await.unwrap();
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that status-line refresh timers are owned per attached client and
/// generation checked before repainting. Runtime status fields such as uptime
/// and local datetime update periodically, but a cancelled or superseded timer
/// must not create an extra frame when an older deadline fires late.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_ignores_stale_status_refresh_timer_events() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let stale_key = RuntimeTimerKey::new(RuntimeTimerKind::StatusRefresh, primary.as_str(), 1);
        let active_key = RuntimeTimerKey::new(RuntimeTimerKind::StatusRefresh, primary.as_str(), 2);
        handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::ScheduleTimer {
                    key: stale_key.clone(),
                    delay_ms: 1000,
                },
                RuntimeSideEffect::CancelTimer {
                    key: stale_key.clone(),
                },
                RuntimeSideEffect::ScheduleTimer {
                    key: active_key.clone(),
                    delay_ms: 1000,
                },
            ])
            .await
            .unwrap();
        let scheduled = handle.drain_timer_side_effects(8).await.unwrap();
        assert_eq!(scheduled.len(), 3);

        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Timer(TimerEvent {
            key: stale_key,
            now_ms: 1000,
        }));
        batch.push(RuntimeEvent::Timer(TimerEvent {
            key: active_key,
            now_ms: 1000,
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 2);
        assert_eq!(report.applied, 1);
        assert_eq!(report.side_effects, 2);
        let side_effects = handle.drain_runtime_side_effects(8).await.unwrap();
        assert_eq!(side_effects.len(), 2);
        assert_eq!(
            side_effects[0],
            RuntimeSideEffect::RenderClient {
                client_id: primary.clone(),
                reason: RenderInvalidationReason::StatusLine,
            }
        );
        let RuntimeSideEffect::ScheduleTimer { key, delay_ms } = &side_effects[1] else {
            panic!("expected status refresh reschedule: {side_effects:?}");
        };
        assert_eq!(key.kind, RuntimeTimerKind::StatusRefresh);
        assert_eq!(key.owner_id, primary.to_string());
        assert_eq!(*delay_ms, 1000);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.commands_processed, 5);
}

/// Verifies timer bookkeeping follows side-effect order when one generation is
/// cancelled and then scheduled again in the same actor enqueue operation.
/// The final schedule is authoritative, so its timer event must be accepted.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_honors_cancel_then_reschedule_timer_order() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let key = RuntimeTimerKey::new(RuntimeTimerKind::StatusRefresh, primary.as_str(), 1);
        handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::CancelTimer { key: key.clone() },
                RuntimeSideEffect::ScheduleTimer {
                    key: key.clone(),
                    delay_ms: 1000,
                },
            ])
            .await
            .unwrap();
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Timer(TimerEvent { key, now_ms: 1000 }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.applied, 1);
        handle.shutdown().await.unwrap();
    };

    let ((), _) = tokio::join!(client, actor.run());
}

/// Verifies a quiet zen-mode focus label expires through the existing
/// generation-checked status timer and does not leave a zero-delay reschedule.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_expires_zen_focus_label_without_terminal_activity() {
    let mut session = crate::test_support::runtime::SessionFixture::new().build();
    let primary = session.attach_primary("primary", true).unwrap();
    let observer = session
        .attach_observer_with_terminal("observer", None, 1)
        .unwrap();
    let mut service =
        crate::test_support::runtime::RuntimeServiceFixture::new().build_with_session(session);
    service
        .execute_terminal_command(
            &primary,
            "set-option terminal.zen_focus_label_duration_ms 60000",
        )
        .unwrap();
    service.drain_deferred_effects_transition();
    service.set_terminal_zen_mode_for_tests(true);
    service
        .execute_terminal_command(&primary, "new-window second")
        .unwrap();
    let appearance = service.drain_deferred_effects_transition().side_effects;
    for client_id in [&primary, &observer] {
        assert!(appearance.contains(&RuntimeSideEffect::RenderClient {
            client_id: client_id.clone(),
            reason: RenderInvalidationReason::Overlay,
        }));
    }
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let snapshot = handle
            .render_iroh_client_snapshot(primary.clone(), false)
            .await
            .unwrap()
            .expect("attached primary should render its pending focus label");
        assert!(!snapshot.presentation_ids.is_empty());
        handle
            .acknowledge_zen_focus_label_presentations(
                primary.clone(),
                snapshot.presentation_ids,
                crate::runtime::current_unix_millis(),
            )
            .await
            .unwrap();
        let timer_effects = handle.drain_timer_side_effects(4).await.unwrap();
        let key = timer_effects
            .iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimer { key, .. }
                    if key.kind == RuntimeTimerKind::StatusRefresh =>
                {
                    Some(key.clone())
                }
                _ => None,
            })
            .expect("committed focus-label presentation should schedule expiry");
        let expiry_ms = key.generation;
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Timer(TimerEvent {
            key,
            now_ms: expiry_ms,
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        let effects = handle.drain_runtime_side_effects(4).await.unwrap();
        assert_eq!(effects.len(), 2, "expiry must refresh source and observer");
        for client_id in [primary, observer] {
            assert!(effects.contains(&RuntimeSideEffect::RenderClient {
                client_id,
                reason: RenderInvalidationReason::StatusLine,
            }));
        }
        handle.shutdown().await.unwrap();
    };

    let ((), _) = tokio::join!(client, actor.run());
}

/// An already accepted expiry may wake before a replacement's deadline. It
/// must preserve the replacement, schedule the remaining lifetime, and reject
/// duplicate old deliveries without repainting or leaving a timer loop.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_zen_focus_replacement_survives_old_timer() {
    let mut session = crate::test_support::runtime::SessionFixture::new().build();
    let primary = session.attach_primary("primary", true).unwrap();
    let observer = session
        .attach_observer_with_terminal("observer", None, 1)
        .unwrap();
    let mut service =
        crate::test_support::runtime::RuntimeServiceFixture::new().build_with_session(session);
    service
        .execute_terminal_command(&primary, "zen on; new-window original")
        .unwrap();
    let config = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap();
    let (_, original_ids) = service
        .render_client_view_for_client_with_resolved_config_and_receipts(
            &primary,
            ClientViewRole::Primary,
            Size::new(80, 24).unwrap(),
            &config,
        )
        .unwrap();
    let original_presented_at = crate::runtime::current_unix_millis();
    assert!(service.acknowledge_zen_focus_label_presentations(
        &primary,
        &original_ids,
        original_presented_at,
    ));
    let effects = service
        .client_status_refresh_timer_transition(
            primary.as_str(),
            None,
            crate::runtime::current_unix_millis(),
        )
        .unwrap()
        .side_effects;
    let old = effects
        .iter()
        .find_map(|effect| match effect {
            RuntimeSideEffect::ScheduleTimer { key, .. } => Some(key.clone()),
            _ => None,
        })
        .unwrap();
    service
        .execute_terminal_command(
            &primary,
            "set-option terminal.zen_focus_label_duration_ms 60000; new-window replacement",
        )
        .unwrap();
    service.drain_deferred_effects_transition();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        handle.queue_runtime_side_effects(effects).await.unwrap();
        handle.drain_timer_side_effects(16).await.unwrap();
        let replacement = handle
            .render_iroh_client_snapshot(primary.clone(), false)
            .await
            .unwrap()
            .expect("attached primary should render replacement label");
        assert!(!replacement.presentation_ids.is_empty());
        handle
            .acknowledge_zen_focus_label_presentations(
                primary.clone(),
                replacement.presentation_ids,
                crate::runtime::current_unix_millis(),
            )
            .await
            .unwrap();
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Timer(TimerEvent {
            key: old.clone(),
            now_ms: old.generation,
        }));
        assert_eq!(
            handle.submit_runtime_events(batch).await.unwrap().applied,
            0
        );
        let timers = handle.drain_timer_side_effects(16).await.unwrap();
        let next = timers
            .iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimer { key, delay_ms }
                    if key.kind == RuntimeTimerKind::StatusRefresh =>
                {
                    assert!(key.generation > old.generation);
                    assert!(*delay_ms > 0 && *delay_ms <= 60_000);
                    Some(key.clone())
                }
                _ => None,
            })
            .expect("replacement needs a later expiry");
        for client_id in [&primary, &observer] {
            let frame = handle
                .render_iroh_client_snapshot(client_id.clone(), false)
                .await
                .unwrap()
                .unwrap();
            assert!(
                frame
                    .view
                    .lines
                    .iter()
                    .any(|line| line.contains("replacement"))
            );
        }
        handle.drain_render_side_effects(16).await.unwrap();
        let mut duplicate = RuntimeEventBatch::new();
        duplicate.push(RuntimeEvent::Timer(TimerEvent {
            key: old,
            now_ms: u64::MAX,
        }));
        let report = handle.submit_runtime_events(duplicate).await.unwrap();
        assert_eq!(report.applied, 0);
        assert_eq!(report.side_effects, 0);
        let mut expiry = RuntimeEventBatch::new();
        expiry.push(RuntimeEvent::Timer(TimerEvent {
            now_ms: next.generation,
            key: next,
        }));
        assert_eq!(
            handle.submit_runtime_events(expiry).await.unwrap().applied,
            1
        );
        for client_id in [&primary, &observer] {
            let frame = handle
                .render_iroh_client_snapshot(client_id.clone(), false)
                .await
                .unwrap()
                .unwrap();
            assert!(
                !frame
                    .view
                    .lines
                    .iter()
                    .any(|line| line.contains("replacement"))
            );
        }
        handle.shutdown().await.unwrap();
    };
    tokio::join!(client, actor.run());
}

/// Verifies every effective alternate-screen switch is promoted to a full
/// redraw, including multiple switches whose final mode is unchanged.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_uses_full_redraw_invalidation_for_alternate_screen_exit_output() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut enter = RuntimeEventBatch::new();
        enter.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: b"\x1b[?1049halt".to_vec(),
        }));
        let report = handle.submit_runtime_events(enter).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(
            handle.drain_render_side_effects(8).await.unwrap(),
            vec![RuntimeSideEffect::RenderClient {
                client_id: primary.clone(),
                reason: RenderInvalidationReason::FullRedraw,
            }]
        );

        let mut same_mode_batch = RuntimeEventBatch::new();
        same_mode_batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: b"\x1b[?1049lback\x1b[?1049halt-again".to_vec(),
        }));
        let report = handle.submit_runtime_events(same_mode_batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(
            handle.drain_render_side_effects(8).await.unwrap(),
            vec![RuntimeSideEffect::RenderClient {
                client_id: primary.clone(),
                reason: RenderInvalidationReason::FullRedraw,
            }]
        );

        let mut exit_batch = RuntimeEventBatch::new();
        exit_batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: b"\x1b[?1049lback".to_vec(),
        }));
        let report = handle.submit_runtime_events(exit_batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(
            handle.drain_render_side_effects(8).await.unwrap(),
            vec![RuntimeSideEffect::RenderClient {
                client_id: primary,
                reason: RenderInvalidationReason::FullRedraw,
            }]
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies manual `/compact` publishes visible compaction state and queues a
/// provider-side compaction dispatch instead of blocking the actor while the
/// model request runs. This protects the terminal UI from invisible synchronous
/// compaction work.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_compact_command_queues_compaction_dispatch() {
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "async-compact-context-window".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: r#"[agents]
default_provider = "openai"
default_model_profile = "async-compact-test"
[providers.openai]
kind = "openai"
models = ["gpt-compact-test"]
default_model = "gpt-compact-test"
[model_profiles.async-compact-test]
provider = "openai"
model = "gpt-compact-test"
context_window_tokens = 128000
"#
            .to_string(),
        }])
        .unwrap();
    let transcript_root = std::env::temp_dir().join(format!(
        "mez-async-compact-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&transcript_root).unwrap();
    let transcript_store = AgentTranscriptStore::new(transcript_root);
    for sequence in 1..=3 {
        transcript_store
            .append(&mez_agent::transcript::TranscriptEntry {
                conversation_id: "async-compact".to_string(),
                sequence,
                created_at_unix_seconds: sequence,
                role: mez_agent::transcript::TranscriptRole::User,
                turn_id: format!("turn-{sequence}"),
                agent_id: "agent-%1".to_string(),
                pane_id: "%1".to_string(),
                content: format!(
                    "literal compaction reference {sequence} {}",
                    "source ".repeat(5_000)
                ),
            })
            .unwrap();
    }
    service.set_agent_transcript_store(transcript_store);
    let history_started = std::sync::Arc::new(tokio::sync::Notify::new());
    let history_release = std::sync::Arc::new(tokio::sync::Notify::new());
    service.set_prompt_history_preparation_probe_for_tests(
        history_started.clone(),
        history_release.clone(),
    );
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "async-compact", 3)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let response = handle
            .execute_agent_shell_command(primary.clone(), "/compact".to_string())
            .await
            .unwrap();
        assert!(response.contains("state=preparing"), "{response}");
        let dispatches = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let dispatches = handle
                    .drain_agent_provider_dispatch_side_effects(8)
                    .await
                    .unwrap();
                if dispatches.iter().any(|effect| {
                    matches!(effect, RuntimeSideEffect::DispatchAgentCompaction { .. })
                }) {
                    break dispatches;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(dispatches.iter().any(|effect| matches!(
            effect,
            RuntimeSideEffect::DispatchAgentCompaction { pane_id, .. } if pane_id == "%1"
        )));
        let steering = handle
            .execute_agent_shell_command(primary.clone(), "continue after cancellation".to_string())
            .await
            .unwrap();
        assert!(
            steering.contains("\"command\":\"compacting\""),
            "{steering}"
        );
        let stopped = handle
            .execute_agent_shell_command(primary.clone(), "/stop".to_string())
            .await
            .unwrap();
        assert!(stopped.contains("compaction_cancelled=true"), "{stopped}");
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            history_started.notified(),
        )
        .await
        .expect("actor must dispatch resumed prompt history without more input");
        history_release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let pending = handle.pending_agent_provider_tasks().await.unwrap();
                if !pending.is_empty() {
                    break pending;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("resumed history preparation must reach provider dispatch");
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    let config = exit
        .service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap();
    assert_eq!(
        config
            .frame_context
            .panes
            .get("%1")
            .and_then(|pane| pane.agent_status.as_deref()),
        Some("thinking")
    );
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that async hook worker results are no longer accepted-only events.
/// The worker event model currently carries diagnostics rather than full hook
/// pipeline continuation state, so the actor applies completion and failure
/// events as replayable session diagnostics while preserving event ordering for
/// subscribers.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_applies_hook_completion_events_to_event_log() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service_with_event_log())
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Hook(AsyncHookEvent::Completed {
            hook_id: "hook-1".to_string(),
            exit_code: Some(0),
            output_preview: "ok".to_string(),
        }));
        batch.push(RuntimeEvent::Hook(AsyncHookEvent::Failed {
            hook_id: "hook-2".to_string(),
            error: "worker channel closed".to_string(),
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 2);
        assert_eq!(report.applied, 2);
        assert_eq!(report.side_effects, 0);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), exit) = tokio::join!(client, actor.run());
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries)
        .iter()
        .map(|event| event.payload.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(events.contains(r#""async_hook":"completed""#), "{events}");
    assert!(events.contains(r#""hook_id":"hook-1""#), "{events}");
    assert!(events.contains(r#""exit_code":0"#), "{events}");
    assert!(events.contains(r#""output_preview":"ok""#), "{events}");
    assert!(events.contains(r#""async_hook":"failed""#), "{events}");
    assert!(events.contains(r#""hook_id":"hook-2""#), "{events}");
    assert!(
        events.contains(r#""error":"worker channel closed""#),
        "{events}"
    );
    assert_eq!(exit.commands_processed, 2);
}

/// Verifies that actor metrics track typed event ingress, side-effect queue
/// depth, high-water marks, drains, and worker notifications at the serialized
/// runtime boundary. These counters are the Phase 0 instrumentation surface for
/// replacing tick polling with event producers without losing visibility into
/// wakeups and retained work.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_metrics_track_event_and_side_effect_activity() {
    let mut service = test_service_with_event_log();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: b"metrics-output\n".to_vec(),
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(report.side_effects, 1);

        let queued = handle.metrics().await.unwrap();
        assert_eq!(queued.commands_processed, 2);
        assert_eq!(queued.runtime_event_batches, 1);
        assert_eq!(queued.runtime_events_accepted, 1);
        assert_eq!(queued.runtime_events_applied, 1);
        assert_eq!(queued.runtime_event_batch_sizes.observations, 1);
        assert_eq!(queued.runtime_event_batch_sizes.min, Some(1));
        assert_eq!(queued.runtime_event_batch_sizes.max, Some(1));
        assert_eq!(queued.runtime_side_effects_queued, 1);
        assert_eq!(queued.runtime_side_effects_drained, 0);
        assert!(
            queued.runtime_side_effect_enqueue_sizes.observations >= 1,
            "actor construction may reconcile startup side effects before this event"
        );
        assert_eq!(queued.runtime_side_effect_enqueue_sizes.max, Some(1));
        assert_eq!(queued.pane_output_chunks, 1);
        assert_eq!(
            queued.pane_output_bytes,
            u64::try_from(b"metrics-output\n".len()).unwrap()
        );
        assert_eq!(queued.pane_output_chunk_bytes.observations, 1);
        assert_eq!(
            queued.pane_output_chunk_bytes.max,
            Some(u64::try_from(b"metrics-output\n".len()).unwrap())
        );
        assert_eq!(queued.side_effect_queue_depth, 1);
        assert_eq!(queued.side_effect_queue_high_water, 1);
        assert_eq!(queued.side_effect_queue_depth_samples.max, Some(1));
        assert_eq!(queued.side_effect_delivery_notifications, 1);

        assert_eq!(
            handle.drain_runtime_side_effects(8).await.unwrap(),
            vec![RuntimeSideEffect::RenderClient {
                client_id: primary,
                reason: RenderInvalidationReason::PaneOutput,
            }]
        );

        let drained = handle.metrics().await.unwrap();
        assert_eq!(drained.commands_processed, 4);
        assert_eq!(drained.runtime_side_effects_drained, 1);
        assert!(drained.runtime_side_effect_drain_sizes.observations >= 1);
        assert_eq!(drained.runtime_side_effect_drain_sizes.max, Some(1));
        assert_eq!(drained.side_effect_queue_depth, 0);
        assert_eq!(drained.side_effect_queue_high_water, 1);
        assert!(drained.side_effect_queue_depth_samples.observations >= 2);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.metrics.commands_processed, 5);
    assert_eq!(exit.metrics.runtime_event_batches, 1);
    assert_eq!(exit.metrics.runtime_side_effects_drained, 1);
    assert_eq!(exit.metrics.pane_output_chunks, 1);
    assert_eq!(
        exit.metrics.pane_output_bytes,
        u64::try_from(b"metrics-output\n".len()).unwrap()
    );
    assert_eq!(exit.metrics.runtime_event_batch_sizes.max, Some(1));
    assert_eq!(exit.metrics.runtime_side_effect_enqueue_sizes.max, Some(1));
    assert_eq!(exit.metrics.runtime_side_effect_drain_sizes.max, Some(1));
    assert_eq!(
        exit.metrics.pane_output_chunk_bytes.max,
        Some(u64::try_from(b"metrics-output\n".len()).unwrap())
    );
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that compatibility-style service methods called through the async
/// actor defer registry persistence into a single worker side effect. Primary
/// disconnect paths can request registry persistence internally, and the actor
/// must not add a duplicate registry write for the same event batch.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_defers_compatibility_registry_updates_once() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-registry-compat-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let registry = SessionRegistry::new(root.clone(), current_effective_uid());
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.set_session_registry(registry.clone());
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Client(ClientEvent::Disconnected {
            client_id: primary,
            reason: "test disconnect".to_string(),
        }));
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);

        let effects = handle.drain_persistence_side_effects(8).await.unwrap();
        let registry_effects = effects
            .iter()
            .filter(|effect| matches!(effect, RuntimeSideEffect::PersistRegistry { .. }))
            .count();
        assert_eq!(registry_effects, 1);
        handle.queue_runtime_side_effects(effects).await.unwrap();

        let persistence = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 3,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!(persistence.drained, 1);
        assert_eq!(persistence.completed, 1);
        assert_eq!(persistence.failed, 0);
        assert_eq!(registry.list().unwrap().len(), 1);
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert!(exit.commands_processed >= 6);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that supervisor shutdown events are applied through typed runtime
/// ingress even when there is no active primary client. This is the async
/// supervisor path for forced daemon shutdown, failed critical services, and
/// signal handling where the multiplexer must terminate live panes and remove the
/// registry record without routing through a primary-owned control command.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_applies_forced_shutdown_events_without_primary() {
    let mut service = test_service_with_event_log();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .detach_primary(&primary, Size::new(80, 24).unwrap())
        .unwrap();
    assert_eq!(service.lifecycle_state(), RuntimeLifecycleState::Detached);

    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Shutdown(ShutdownEvent {
            reason: "test supervisor shutdown".to_string(),
            force: true,
            failed: false,
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(report.side_effects, 0);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Killed
        );
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(
        exit.service.lifecycle_state(),
        RuntimeLifecycleState::Killed
    );
    assert!(exit.service.session().windows().is_empty());
    assert!(
        exit.service
            .session()
            .clients()
            .iter()
            .all(|client| client.state != ClientState::Attached)
    );
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(events.iter().any(|event| {
        event.payload.contains(r#""lifecycle":"shutdown""#)
            && event.payload.contains("test supervisor shutdown")
    }));
    assert_eq!(exit.commands_processed, 2);
}

/// Verifies that non-forced supervisor shutdown requests apply through the
/// same typed runtime event ingress as forced shutdown without detaching the
/// primary client or killing panes. This covers graceful supervisor paths where
/// peer services should observe the stopping lifecycle before any later forced
/// cleanup decision.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_applies_graceful_shutdown_events() {
    let mut service = test_service_with_event_log();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Shutdown(ShutdownEvent {
            reason: "test graceful shutdown".to_string(),
            force: false,
            failed: false,
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(report.side_effects, 1);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Stopping
        );
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(
        exit.service.lifecycle_state(),
        RuntimeLifecycleState::Stopping
    );
    assert!(
        exit.service
            .session()
            .clients()
            .iter()
            .any(|client| client.state == ClientState::Attached)
    );
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries)
        .iter()
        .map(|event| event.payload.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(events.contains(r#""lifecycle":"stopping""#), "{events}");
    assert!(
        events.contains(r#""shutdown_reason":"test graceful shutdown""#),
        "{events}"
    );
    assert!(events.contains(r#""force":false"#), "{events}");
    assert_eq!(exit.commands_processed, 2);
}

/// Verifies that supervisor failure shutdown events are represented as failed
/// runtime state rather than being collapsed into graceful stopping or forced
/// kill semantics. This gives the Tokio supervisor a typed failure path for
/// critical-service failures while still recording a replayable lifecycle
/// diagnostic and notifying attached clients through render side effects.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_applies_failed_shutdown_events() {
    let mut service = test_service_with_event_log();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Shutdown(ShutdownEvent {
            reason: "critical service failed".to_string(),
            force: false,
            failed: true,
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(report.side_effects, 1);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Failed
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert_eq!(
        exit.service.lifecycle_state(),
        RuntimeLifecycleState::Failed
    );
    assert_eq!(
        exit.service.session().state,
        mez_mux::session::SessionState::Failed
    );
    let events = exit
        .service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries)
        .iter()
        .map(|event| event.payload.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(events.contains(r#""lifecycle":"failed""#), "{events}");
    assert!(
        events.contains(r#""shutdown_reason":"critical service failed""#),
        "{events}"
    );
    assert!(events.contains(r#""force":false"#), "{events}");
    assert_eq!(exit.commands_processed, 2);
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that actor-applied lifecycle events defer configured program hooks
/// as hook-worker side effects. Completed lifecycle hooks should never spawn
/// hook processes inside the actor.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_defers_completed_program_hooks_to_hook_worker() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-hook-deferral-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let payload_path = root.join("detach.json");
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: format!(
                "[hooks.detach]\nevent = \"client_detach\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", \"cat > \\\"$1\\\"\", \"hook\", \"{}\"]\non_failure = \"warn\"\n",
                payload_path.display()
            ),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Client(ClientEvent::Disconnected {
            client_id: primary,
            reason: "test disconnect".to_string(),
        }));
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert!(report.side_effects >= 1);

        let effects = handle.drain_hook_side_effects(8).await.unwrap();
        assert_eq!(effects.len(), 1);
        assert!(matches!(
            &effects[0],
            RuntimeSideEffect::RunProgramHook {
                plan,
                triggering_event_completed: true,
                ..
            }
                if plan.hook_id == "detach"
        ));
        assert!(!payload_path.exists());
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert!(exit.commands_processed >= 3);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies slow configuration preparation does not monopolize the actor and
/// that a concurrent mutation makes the prepared candidate stale.
///
/// The lifecycle request must complete while the reload worker remains
/// deliberately delayed. A live override then advances the generation before
/// settlement, so the stale disk candidate must fail without overwriting the
/// newer history limit.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_rejects_stale_config_reload_without_blocking_lifecycle() {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::storage::snapshot::SnapshotRepository;

    let root = std::env::temp_dir().join(format!(
        "mez-async-config-reload-stale-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("config.toml");
    std::fs::write(&path, "[history]\nlines = 4\n").unwrap();
    let snapshots = SnapshotRepository::new(root.join("snapshots"));
    let preparation_started = StdArc::new(tokio::sync::Notify::new());
    let preparation_release = StdArc::new(tokio::sync::Notify::new());
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: std::fs::read_to_string(&path).unwrap(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 10)
        .unwrap();
    service.set_config_reload_preparation_probe_for_tests(
        preparation_started.clone(),
        preparation_release.clone(),
    );
    std::fs::write(&path, "[history]\nlines = 2\n").unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let reload_handle = handle.clone();
        let reload_primary = primary.clone();
        let reload = tokio::spawn(async move {
            reload_handle
                .handle_control_input_for_connection_with_snapshots(
                    encode_control_body(
                        r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"slow-reload"}}"#,
                    ),
                    4096,
                    ControlConnectionState::trusted_existing_client(reload_primary),
                    snapshots,
                )
                .await
                .unwrap()
        });
        tokio::time::timeout(Duration::from_secs(1), preparation_started.notified())
            .await
            .expect("config reload preparation should enter the delayed worker");

        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), handle.lifecycle_state())
                .await
                .expect("lifecycle request should not wait for config preparation")
                .unwrap(),
            RuntimeLifecycleState::Running
        );

        let mutation = handle
            .handle_control_input_for_connection(
                encode_control_body(
                    r#"{"jsonrpc":"2.0","id":"set","method":"config/set","params":{"path":"history.lines","value":9,"idempotency_key":"newer-live-override"}}"#,
                ),
                4096,
                ControlConnectionState::trusted_existing_client(primary),
            )
            .await
            .unwrap();
        let (mutation_body, _) = decode_control_frame(&mutation.output, 4096).unwrap();
        assert!(
            mutation_body.contains(r#""applied":true"#),
            "{mutation_body}"
        );

        preparation_release.notify_one();
        let reload = reload.await.unwrap();
        let (reload_body, _) = decode_control_frame(&reload.output, 4096).unwrap();
        assert!(
            reload_body.contains("prepared configuration reload is stale"),
            "{reload_body}"
        );
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.service.terminal_history_limit(), 9);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies an invalid asynchronously prepared candidate leaves live state unchanged.
///
/// Invalid disk text must fail before actor settlement, preserving both the
/// currently installed layers and the runtime history projection.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_invalid_config_reload_preserves_live_state() {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::storage::snapshot::SnapshotRepository;

    let root = std::env::temp_dir().join(format!(
        "mez-async-config-reload-invalid-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("config.toml");
    std::fs::write(&path, "[history]\nlines = 4\n").unwrap();
    let snapshots = SnapshotRepository::new(root.join("snapshots"));
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: std::fs::read_to_string(&path).unwrap(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 10)
        .unwrap();
    std::fs::write(&path, "[history\nlines = not-valid\n").unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let reload = handle
            .handle_control_input_for_connection_with_snapshots(
                encode_control_body(
                    r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"invalid-reload"}}"#,
                ),
                4096,
                ControlConnectionState::trusted_existing_client(primary),
                snapshots,
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&reload.output, 4096).unwrap();
        assert!(body.contains(r#""error""#), "{body}");
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.service.terminal_history_limit(), 4);
    assert_eq!(
        exit.service.config_layers()[0].text,
        "[history]\nlines = 4\n"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies a history-only actor reload preserves unrelated live MCP state.
///
/// The MCP registry may contain session discovery and availability facts that
/// are more recent than configuration text. A typed reload delta must avoid
/// rebuilding that registry when only terminal history settings changed.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_config_reload_preserves_unaffected_mcp_state() {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::storage::snapshot::SnapshotRepository;

    let root = std::env::temp_dir().join(format!(
        "mez-async-config-reload-mcp-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("config.toml");
    let initial = "[history]\nlines = 4\n[mcp_servers.fixture]\ncommand = \"mcp-fixture\"\n";
    std::fs::write(&path, initial).unwrap();
    let snapshots = SnapshotRepository::new(root.join("snapshots"));
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: initial.to_string(),
        }])
        .unwrap();
    service
        .mcp_registry_mut()
        .mark_available("fixture", Vec::new(), 1)
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 10)
        .unwrap();
    std::fs::write(
        &path,
        "[history]\nlines = 2\n[mcp_servers.fixture]\ncommand = \"mcp-fixture\"\n",
    )
    .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let reload = handle
            .handle_control_input_for_connection_with_snapshots(
                encode_control_body(
                    r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"history-only-reload"}}"#,
                ),
                4096,
                ControlConnectionState::trusted_existing_client(primary),
                snapshots,
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&reload.output, 4096).unwrap();
        assert!(body.contains(r#""operation":"reload""#), "{body}");
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.service.terminal_history_limit(), 2);
    assert_eq!(
        exit.service.mcp_registry().list_servers()[0].status,
        mez_agent::mcp::McpServerStatus::Available
    );
    let _ = std::fs::remove_dir_all(root);
}

/// A forked control spawn reads parent history outside the actor, then installs
/// one child and returns the same child for a repeated idempotency key.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_fork_spawn_reads_history_and_reuses_cached_response() {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::storage::snapshot::SnapshotRepository;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-async-fork-history-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.join("transcripts"));
    let snapshots = SnapshotRepository::new(root.join("snapshots"));
    let mut service = test_service();
    service.set_agent_transcript_store(store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(Some("cat")).unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    store
        .append(&TranscriptEntry {
            conversation_id: conversation.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "parent-turn".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "frozen parent row".to_string(),
        })
        .unwrap();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let input = encode_control_body(
            r#"{"jsonrpc":"2.0","id":"fork","method":"agent/spawn","params":{"parent_agent":{"agent_id":"agent-%1"},"placement":{"mode":"new-pane"},"role":"explorer","session":"fork","prompt":"inspect inherited history","skip_initial_turn":true,"idempotency_key":"fork-once"}}"#,
        );
        super::super::actor_fixture::settle_startup_retention(&handle).await;
        let connection = ControlConnectionState::trusted_existing_client(primary);
        let first = handle
            .handle_control_input_for_connection_with_snapshots(
                input.clone(),
                4096,
                connection,
                snapshots.clone(),
            )
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&first.output, 4096).unwrap();
        assert!(body.contains("\"result\""), "{body}");
        // A completed retry must use the cached child even if its parent
        // archive is no longer readable; it must not launch another read.
        std::fs::remove_file(store.transcript_path(&conversation).unwrap()).unwrap();
        let second = handle
            .handle_control_input_for_connection_with_snapshots(
                input,
                4096,
                first.connection,
                snapshots,
            )
            .await
            .unwrap();
        let (second_body, _) = decode_control_frame(&second.output, 4096).unwrap();
        assert_eq!(second_body, body);
        handle.shutdown().await.unwrap();
        body
    };
    let (body, mut exit) = tokio::join!(client, actor.run());
    let response: serde_json::Value = serde_json::from_str(&body).unwrap();
    let child_pane = response["result"]["pane"]["pane_id"].as_str().unwrap();
    let child_conversation = &exit
        .service
        .agent_shell_store()
        .get(child_pane)
        .unwrap()
        .session_id;
    assert_eq!(
        store
            .pending_append_receipts()
            .unwrap()
            .iter()
            .flat_map(|batch| batch.iter())
            .filter(|row| &row.conversation_id == child_conversation)
            .map(|row| row.content.as_str())
            .collect::<Vec<_>>(),
        ["frozen parent row"]
    );
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that actor-owned control dispatch can route snapshot requests
/// through a configured repository. The async daemon control service uses this
/// path when serving live `mez snapshot` requests, so `snapshot/list` must not
/// fail with the repository-missing error that applies to generic control
/// dispatch.
/// A blocked parent archive lock must delay only the fork worker, not the actor.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_fork_history_lock_does_not_block_lifecycle() {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::storage::snapshot::SnapshotRepository;
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    let root = std::env::temp_dir().join(format!(
        "mez-fork-lock-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.join("transcripts"));
    let mut service = test_service();
    service.set_agent_transcript_store(store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(Some("cat")).unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    store
        .append(&TranscriptEntry {
            conversation_id: conversation.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "parent-turn".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "locked parent row".to_string(),
        })
        .unwrap();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();
    let worker_started = StdArc::new(tokio::sync::Notify::new());
    service.set_fork_history_started_for_tests(worker_started.clone());
    let lock_path = store
        .root()
        .join(".conversation-locks")
        .join(format!("{conversation}.lock"));
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        super::super::actor_fixture::settle_startup_retention(&handle).await;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
        let fork_handle = handle.clone();
        let fork = tokio::spawn(async move {
            fork_handle.handle_control_input_for_connection_with_snapshots(
                encode_control_body(r#"{"jsonrpc":"2.0","id":"fork-lock","method":"agent/spawn","params":{"parent_agent":{"agent_id":"agent-%1"},"placement":{"mode":"new-pane"},"role":"explorer","session":"fork","prompt":"inspect","skip_initial_turn":true,"idempotency_key":"fork-lock"}}"#),
                4096, ControlConnectionState::trusted_existing_client(primary),
                SnapshotRepository::new(root.join("snapshots")),
            ).await.unwrap()
        });
        tokio::time::timeout(Duration::from_secs(5), worker_started.notified())
            .await
            .expect("fork history worker should start before lifecycle inspection");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), handle.lifecycle_state())
                .await
                .unwrap()
                .unwrap(),
            RuntimeLifecycleState::Running
        );
        assert!(
            !fork.is_finished(),
            "fork read must wait on the parent archive lock"
        );
        drop(lock);
        let result = tokio::time::timeout(Duration::from_secs(5), fork)
            .await
            .unwrap()
            .unwrap();
        let (body, _) = decode_control_frame(&result.output, 4096).unwrap();
        assert!(body.contains("\"result\""), "{body}");
        handle.shutdown().await.unwrap();
    };
    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that actor-owned control dispatch can route snapshot requests
/// through a configured repository. The async daemon control service uses this
/// path when serving live `mez snapshot` requests, so `snapshot/list` must not
/// fail with the repository-missing error that applies to generic control
/// dispatch.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_handles_control_requests_with_snapshot_repository() {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::storage::snapshot::SnapshotRepository;

    let root = std::env::temp_dir().join(format!(
        "mez-async-control-snapshots-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let snapshots = SnapshotRepository::new(root.join("snapshots"));
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 10)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut connection = ControlConnectionState::trusted_existing_client(primary.clone());
        let input = encode_control_body(
            r#"{"jsonrpc":"2.0","id":"snapshot-list","method":"snapshot/list","params":{}}"#,
        );
        let result = handle
            .handle_control_input_for_connection_with_snapshots(
                input,
                4096,
                connection,
                snapshots.clone(),
            )
            .await
            .unwrap();
        connection = result.connection;
        let (body, consumed) = decode_control_frame(&result.output, 4096).unwrap();
        assert_eq!(consumed, result.output.len());
        assert!(body.contains(r#""id":"snapshot-list""#), "{body}");
        assert!(body.contains(r#""snapshots":[]"#), "{body}");
        assert!(!body.contains("runtime snapshot repository is not configured"));

        let input = encode_control_body(
            r#"{"jsonrpc":"2.0","id":"snapshot-create","method":"snapshot/create","params":{"target":{"default":true},"name":"manual","idempotency_key":"async-snapshot-create"}}"#,
        );
        let result = handle
            .handle_control_input_for_connection_with_snapshots(
                input,
                4096,
                connection,
                snapshots.clone(),
            )
            .await
            .unwrap();
        connection = result.connection;
        let (body, _) = decode_control_frame(&result.output, 4096).unwrap();
        assert!(body.contains(r#""id":"snapshot-create""#), "{body}");
        assert!(body.contains(r#""name":"manual""#), "{body}");
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        let snapshot_id = response["result"]["snapshot"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let input = encode_control_body(&format!(
            r#"{{"jsonrpc":"2.0","id":"snapshot-resume","method":"snapshot/resume","params":{{"snapshot_id":"{}","idempotency_key":"async-snapshot-resume"}}}}"#,
            snapshot_id
        ));
        let result = handle
            .handle_control_input_for_connection_with_snapshots(
                input,
                4096,
                connection,
                snapshots.clone(),
            )
            .await
            .unwrap();
        connection = result.connection;
        let (body, _) = decode_control_frame(&result.output, 4096).unwrap();
        assert!(body.contains(r#""id":"snapshot-resume""#), "{body}");
        assert!(body.contains(r#""resumed":true"#), "{body}");
        assert!(body.contains(r#""primary_client_id""#), "{body}");

        let input = encode_control_body(&format!(
            r#"{{"jsonrpc":"2.0","id":"snapshot-delete","method":"snapshot/delete","params":{{"snapshot_id":"{}","idempotency_key":"async-snapshot-delete"}}}}"#,
            snapshot_id
        ));
        let result = handle
            .handle_control_input_for_connection_with_snapshots(input, 4096, connection, snapshots)
            .await
            .unwrap();
        let (body, _) = decode_control_frame(&result.output, 4096).unwrap();
        assert!(body.contains(r#""id":"snapshot-delete""#), "{body}");
        assert!(body.contains(r#""deleted":true"#), "{body}");
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert!(
        exit.commands_processed >= 8,
        "snapshot control should use a request plus completion actor command per operation: {:?}",
        exit.commands_processed
    );
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies mixed control batches preserve response order while snapshot I/O
/// is handed off one frame at a time. A non-snapshot frame before and after a
/// snapshot request must not force the repository operation back into the
/// serialized actor or reorder the connection's responses.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_orders_mixed_snapshot_control_batches() {
    use crate::control::{decode_control_frame, encode_control_body};
    use crate::storage::snapshot::SnapshotRepository;

    let root = std::env::temp_dir().join(format!(
        "mez-async-control-snapshot-batch-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let snapshots = SnapshotRepository::new(root.join("snapshots"));
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 10)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut input = encode_control_body(
            r#"{"jsonrpc":"2.0","id":"session-before","method":"session/get","params":{}}"#,
        );
        input.extend_from_slice(&encode_control_body(
            r#"{"jsonrpc":"2.0","id":"snapshot-middle","method":"snapshot/list","params":{}}"#,
        ));
        input.extend_from_slice(&encode_control_body(
            r#"{"jsonrpc":"2.0","id":"session-after","method":"session/get","params":{}}"#,
        ));
        let result = handle
            .handle_control_input_for_connection_with_snapshots(
                input.clone(),
                4096,
                ControlConnectionState::trusted_existing_client(primary),
                snapshots,
            )
            .await
            .unwrap();
        assert_eq!(result.consumed, input.len());

        let mut offset = 0usize;
        let mut ids = Vec::new();
        while offset < result.output.len() {
            let (body, consumed) = decode_control_frame(&result.output[offset..], 4096).unwrap();
            let response: serde_json::Value = serde_json::from_str(&body).unwrap();
            ids.push(response["id"].as_str().unwrap().to_string());
            offset = offset.saturating_add(consumed);
        }
        assert_eq!(ids, ["session-before", "snapshot-middle", "session-after"]);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), _) = tokio::join!(client, actor.run());
    let _ = std::fs::remove_dir_all(root);
}

/// Builds an actor fixture whose pane process was recreated from a layout.
///
/// Restored pane processes must use the same event-driven readiness path as
/// newly created panes, so tests retain the restarted process identity and an
/// attached primary client for render-invalidation assertions.
fn restored_pane_prompt_actor_fixture() -> (RuntimeSessionService, ClientId, String, u32) {
    let shell = crate::host::shell::ResolvedShell::new(
        PathBuf::from("/bin/sh"),
        crate::host::shell::ShellSource::ShellEnv,
    );
    let original = Session::new_default(shell.clone(), Size::new(80, 24).unwrap()).unwrap();
    let payload = crate::storage::snapshot::SessionSnapshotPayload::from_session(&original);
    let restore_input = crate::storage::snapshot::session_restore_input(&payload).unwrap();
    let restored = Session::from_restore_input(shell, restore_input).unwrap();
    let mut service = RuntimeSessionService::new(
        restored,
        PathBuf::from("/tmp/mez-async-restored-prompt.sock"),
        1,
    )
    .unwrap();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "restored-prompt-pane-shell".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nshell_mode = \"pane\"\n[permissions]\nsandbox = \"policy-only\"\n"
                .to_string(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let start = service
        .restart_restored_pane_processes(Some("cat >/dev/null"))
        .unwrap()
        .into_iter()
        .next()
        .expect("restored fixture should restart one pane");
    assert_eq!(
        service.pane_readiness_state(&start.pane_id),
        mez_agent::PaneReadinessState::Unknown
    );
    (service, primary, start.pane_id, start.primary_pid)
}

/// Verifies a restored pane remains unmanaged across a split prompt sequence.
///
/// Prompt markers and visible bytes may advance passive readiness, but no
/// bootstrap write or timeout may be created before explicit agent entry.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_preserves_split_prompt_without_startup_bootstrap() {
    let (service, primary, restored_pane_id, primary_pid) = restored_pane_prompt_actor_fixture();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut processes = handle
            .take_running_pane_processes_for_adapter(8)
            .await
            .unwrap();
        assert_eq!(processes.len(), 1);
        let (pane_id, mut process) = processes.pop().unwrap();
        assert_eq!(pane_id, restored_pane_id);
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::ForegroundProcess {
            pane_id: pane_id.clone(),
            process_name: "sh".to_string(),
            process_group_id: primary_pid,
            current_working_directory: None,
        }));
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert!(
            handle
                .drain_pane_io_side_effects(pane_id.as_str(), 8)
                .await
                .unwrap()
                .is_empty(),
            "foreground metadata must not dispatch bootstrap before prompt evidence"
        );

        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: pane_id.clone(),
            bytes: b"\x1b]133;A\x1b\\".to_vec(),
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);

        assert!(
            handle
                .drain_pane_io_side_effects(pane_id.as_str(), 8)
                .await
                .unwrap()
                .is_empty(),
            "prompt start must not dispatch bootstrap before visible PS1 bytes"
        );
        assert!(
            handle.drain_timer_side_effects(8).await.unwrap().is_empty(),
            "prompt start must not schedule a bootstrap timeout"
        );

        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: pane_id.clone(),
            bytes: b"split-prompt> ".to_vec(),
        }));
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(
            handle.drain_render_side_effects(8).await.unwrap(),
            vec![RuntimeSideEffect::RenderClient {
                client_id: primary.clone(),
                reason: RenderInvalidationReason::PaneOutput,
            }]
        );
        assert!(
            handle
                .drain_pane_io_side_effects(pane_id.as_str(), 8)
                .await
                .unwrap()
                .is_empty(),
            "visible prompt bytes alone must not dispatch bootstrap"
        );

        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: pane_id.clone(),
            bytes: b"\x1b]133;B\x1b\\".to_vec(),
        }));
        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);

        let pane_effects = handle
            .drain_pane_io_side_effects(pane_id.as_str(), 8)
            .await
            .unwrap();
        assert!(
            pane_effects.is_empty(),
            "prompt completion must not write bootstrap input before agent entry: {pane_effects:?}"
        );

        let timer_effects = handle.drain_timer_side_effects(8).await.unwrap();
        assert!(
            timer_effects.is_empty(),
            "prompt completion must not schedule bootstrap timeout before agent entry: {timer_effects:?}"
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        let _ = process.terminate(Duration::from_millis(10));
        pane_id
    };

    let (pane_id, mut exit) = tokio::join!(client, actor.run());
    let visible_content = exit
        .service
        .pane_screen(pane_id.as_str())
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        visible_content.contains("split-prompt>"),
        "PS1 emitted between prompt start and end must remain visible: {visible_content:?}"
    );
    assert!(exit.service.terminate_all_pane_processes().is_ok());
}

/// Verifies a restored prompt and its OSC 133 end marker can share one chunk
/// without arming startup bootstrap.
///
/// The visible bytes must invalidate the client and remain retained, while the
/// prompt marker alone must not authorize generated shell input.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_preserves_same_batch_prompt_without_startup_bootstrap() {
    let (service, primary, restored_pane_id, _primary_pid) = restored_pane_prompt_actor_fixture();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut processes = handle
            .take_running_pane_processes_for_adapter(8)
            .await
            .unwrap();
        let (pane_id, mut process) = processes.pop().unwrap();
        assert_eq!(pane_id, restored_pane_id);
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: pane_id.clone(),
            bytes: b"same-batch> \x1b]133;B\x1b\\".to_vec(),
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(
            handle.drain_render_side_effects(8).await.unwrap(),
            vec![RuntimeSideEffect::RenderClient {
                client_id: primary,
                reason: RenderInvalidationReason::PaneOutput,
            }]
        );
        assert!(
            handle
                .drain_pane_io_side_effects(pane_id.as_str(), 8)
                .await
                .unwrap()
                .is_empty(),
            "prompt end must not dispatch bootstrap before explicit agent entry"
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        let _ = process.terminate(Duration::from_millis(10));
        pane_id
    };

    let (pane_id, mut exit) = tokio::join!(client, actor.run());
    let visible_content = exit
        .service
        .pane_screen(pane_id.as_str())
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        visible_content.contains("same-batch>"),
        "{visible_content:?}"
    );
    assert!(exit.service.terminate_all_pane_processes().is_ok());
}

/// Verifies delayed output from an unintegrated restored shell still renders.
///
/// Ordinary PTY output must independently invalidate the attached client
/// without foreground metadata, prompt markers, input, or synchronous waits.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_renders_delayed_unintegrated_restored_output() {
    let (service, primary, restored_pane_id, _primary_pid) = restored_pane_prompt_actor_fixture();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut processes = handle
            .take_running_pane_processes_for_adapter(8)
            .await
            .unwrap();
        let (pane_id, mut process) = processes.pop().unwrap();
        assert_eq!(pane_id, restored_pane_id);
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: pane_id.clone(),
            bytes: b"delayed-unintegrated-output\n".to_vec(),
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(
            handle.drain_render_side_effects(8).await.unwrap(),
            vec![RuntimeSideEffect::RenderClient {
                client_id: primary,
                reason: RenderInvalidationReason::PaneOutput,
            }]
        );
        assert!(
            handle
                .drain_pane_io_side_effects(pane_id.as_str(), 8)
                .await
                .unwrap()
                .is_empty(),
            "ordinary output must not authorize bootstrap"
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        let _ = process.terminate(Duration::from_millis(10));
        pane_id
    };

    let (pane_id, mut exit) = tokio::join!(client, actor.run());
    let visible_content = exit
        .service
        .pane_screen(pane_id.as_str())
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        visible_content.contains("delayed-unintegrated-output"),
        "{visible_content:?}"
    );
    assert!(exit.service.terminate_all_pane_processes().is_ok());
}

/// Verifies that an attached agent-shell exit immediately restores ordinary
/// pane input without scheduling cleanup that continues to mediate the parent
/// shell after agent visibility becomes hidden.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_agent_shell_exit_restores_unmediated_process_input() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    service.start_initial_pane_process(Some("cat")).unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.enter_agent_subshell("%1");
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let application = handle
            .apply_attached_terminal_step_plan(
                primary.clone(),
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ExecuteMux(
                        MuxAction::ToggleAgentShell,
                    )],
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(application.mux_actions_applied, 1);

        let input = handle
            .apply_attached_terminal_step_plan(
                primary,
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(b"x".to_vec())],
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(input.forwarded_bytes, 1);

        let timers = handle.drain_timer_side_effects(8).await.unwrap();
        assert!(
            timers.iter().all(|effect| !matches!(
                effect,
                RuntimeSideEffect::ScheduleTimer { key, .. }
                    if key.kind == RuntimeTimerKind::IdleCleanup
            )),
            "agent-shell exit must not schedule parent-return cleanup: {timers:?}"
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert_eq!(
        exit.service.presented_pane_surface("%1"),
        crate::runtime::PaneSurfaceKind::Process
    );
    assert!(!exit.service.pane_bootstrap_is_pending_for_tests("%1"));
    assert!(exit.service.terminate_all_pane_processes().is_ok());
}

/// Verifies async actor rejects requests after shutdown.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_rejects_requests_after_shutdown() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();
    let retained_handle = handle.clone();

    let client = async {
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), _exit) = tokio::join!(client, actor.run());
    let error = retained_handle.lifecycle_state().await.unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::InvalidState);
}

/// Verifies an unterminated synchronized pane update schedules a
/// pane-epoch recovery timer, force-releases on its typed event, and ignores
/// the stale epoch after a repeated begin.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_synchronized_output_timer_force_releases_and_ignores_stale_epoch() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut begin = RuntimeEventBatch::new();
        begin.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: b"\x1b[?2026hrepaint".to_vec(),
        }));
        assert_eq!(
            handle.submit_runtime_events(begin).await.unwrap().applied,
            1
        );

        let timers = handle.drain_timer_side_effects(8).await.unwrap();
        // Actual actor/worker handoff may consume part of the original second.
        // Paused-clock owner tests separately assert the exact remaining delay.
        let first_key = timers
            .iter()
            .filter_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimer { key, delay_ms }
                    if key.kind == RuntimeTimerKind::SynchronizedOutput
                        && (1..=1_000).contains(delay_ms) =>
                {
                    Some(key.clone())
                }
                _ => None,
            })
            .next()
            .expect("missing synchronized output timer");
        assert_eq!(first_key.generation, 1);

        let mut repeat = RuntimeEventBatch::new();
        repeat.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: b"\x1b[?2026h".to_vec(),
        }));
        handle.submit_runtime_events(repeat).await.unwrap();
        let timers = handle.drain_timer_side_effects(8).await.unwrap();
        let second_key = timers
            .iter()
            .filter_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimer { key, .. }
                    if key.kind == RuntimeTimerKind::SynchronizedOutput =>
                {
                    Some(key.clone())
                }
                _ => None,
            })
            .next()
            .expect("missing rearmed synchronized output timer");
        assert_eq!(second_key.generation, 2);

        let mut stale = RuntimeEventBatch::new();
        stale.push(RuntimeEvent::Timer(TimerEvent {
            key: first_key,
            now_ms: 1_000,
        }));
        assert_eq!(
            handle.submit_runtime_events(stale).await.unwrap().applied,
            0
        );

        let mut timeout = RuntimeEventBatch::new();
        timeout.push(RuntimeEvent::Timer(TimerEvent {
            key: second_key,
            now_ms: 2_000,
        }));
        assert_eq!(
            handle.submit_runtime_events(timeout).await.unwrap().applied,
            1
        );
        assert_eq!(
            handle.drain_render_side_effects(8).await.unwrap(),
            vec![RuntimeSideEffect::RenderClient {
                client_id: primary,
                reason: RenderInvalidationReason::FullRedraw,
            }]
        );
        handle.shutdown().await.unwrap();
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies a normal synchronized-output end cancels its pane recovery timer
/// and publishes only the compositor's ordinary release invalidation.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_synchronized_output_normal_release_cancels_timer() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut begin = RuntimeEventBatch::new();
        begin.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: b"\x1b[?2026h\r\x1b[2Jpartial".to_vec(),
        }));
        handle.submit_runtime_events(begin).await.unwrap();
        let timers = handle.drain_timer_side_effects(8).await.unwrap();
        let key = timers
            .iter()
            .filter_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimer { key, .. }
                    if key.kind == RuntimeTimerKind::SynchronizedOutput =>
                {
                    Some(key.clone())
                }
                _ => None,
            })
            .next()
            .expect("missing synchronized-output timer");

        let mut end = RuntimeEventBatch::new();
        end.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: b"\x1b[?2026l".to_vec(),
        }));
        assert_eq!(handle.submit_runtime_events(end).await.unwrap().applied, 1);
        assert!(handle.drain_timer_side_effects(8).await.unwrap().iter().any(
            |effect| matches!(effect, RuntimeSideEffect::CancelTimer { key: cancelled } if cancelled == &key)
        ));
        assert_eq!(
            handle.drain_render_side_effects(8).await.unwrap(),
            vec![RuntimeSideEffect::RenderClient {
                client_id: primary,
                reason: RenderInvalidationReason::PaneOutput,
            }]
        );
        handle.shutdown().await.unwrap();
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies actor-task cancellation closes lane admission so retained handles
/// reject later requests instead of waiting for a reply without a consumer.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_abort_closes_request_admission() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();
    let task = tokio::spawn(actor.run());

    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(handle.lifecycle_state().await.is_err());
}

/// Verifies the public metrics handle reports live scheduler backlog rather
/// than only counters copied before queued lane work is observed.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_metrics_reports_live_scheduler_backlog() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();
    for _ in 0..5 {
        let (reply, _) = tokio::sync::oneshot::channel();
        handle
            .sender
            .try_send(AsyncRuntimeRequestEnvelope::new(
                AsyncRuntimeRequest::LifecycleState { reply },
            ))
            .unwrap();
    }

    let client = async {
        let metrics = handle.metrics().await.unwrap();
        assert!(metrics.actor_normal_queue_depth > 0);
        assert!(metrics.actor_ingress_queue_depth >= metrics.actor_normal_queue_depth);
        handle.shutdown().await.unwrap();
    };

    let ((), _exit) = tokio::join!(client, actor.run());
}
