//! Async-runtime tests owned by timers behavior.

use super::super::*;

/// Verifies the production daemon timer clock uses the Unix-millisecond epoch
/// shared by shell transaction and foreign-bootstrap timestamps. A zero-based
/// clock makes timeout subtraction saturate at zero, so an SSH bootstrap can
/// remain pending forever while its already-due timer is repeatedly rearmed.
#[test]
fn async_runtime_daemon_default_timer_clock_matches_runtime_deadlines() {
    let before = crate::runtime::current_unix_millis();
    let config = AsyncRuntimeDaemonConfig::default();
    let after = crate::runtime::current_unix_millis();

    assert!(
        (before..=after).contains(&config.timer_base_now_ms),
        "default timer base must be a current Unix-millisecond timestamp: before={before} base={} after={after}",
        config.timer_base_now_ms
    );
    assert_eq!(config.message_base_now_ms, config.timer_base_now_ms);
}

/// Verifies that timer side effects are consumed by the timer worker rather
/// than remaining as inert actor queue entries. The scheduled provider-poll
/// timer must re-enter the actor as a typed `TimerEvent`, which then produces a
/// provider-dispatch side effect through the same path used by direct timer
/// ingress.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn async_timer_side_effect_service_fires_scheduled_timers() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "summarize the pane")
        .unwrap();
    let pending = service.pending_agent_provider_tasks();
    assert_eq!(pending.len(), 1);
    let expected_agent = AgentId::opaque(pending[0].agent_id.clone()).unwrap();
    let expected_turn = pending[0].turn_id.clone();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let key = RuntimeTimerKey::new(RuntimeTimerKind::ProviderPoll, "agent-provider", 1);
        let queued = handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::ScheduleTimer { key, delay_ms: 1 }])
            .await
            .unwrap();
        assert_eq!(queued, 1);

        let timer = run_async_runtime_timer_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 4,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            100,
            |polls, _| polls >= 4,
        );
        let clock = async {
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_millis(1)).await;
        };
        let (report, ()) = tokio::join!(timer, clock);
        let report = report.unwrap();
        assert_eq!(report.drained, 1);
        assert_eq!(report.scheduled, 1);
        assert_eq!(report.fired, 1);
        assert_eq!(report.submitted_events, 1);
        assert_eq!(report.applied_events, 1);

        let dispatches = handle
            .drain_agent_provider_dispatch_side_effects(8)
            .await
            .unwrap();
        assert_eq!(
            dispatches,
            vec![RuntimeSideEffect::DispatchAgentProvider {
                agent_id: expected_agent,
                turn_id: expected_turn,
            }]
        );
        handle.shutdown().await.unwrap();
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert!(exit.commands_processed >= 3);
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies the timer worker claims its dedicated FIFO route without scanning
/// or consuming unrelated provider dispatch work in the compatibility queue.
#[tokio::test(flavor = "current_thread")]
async fn async_timer_drain_preserves_unrelated_provider_dispatch() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();

    let client = async {
        handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::DispatchAgentProvider {
                    agent_id: AgentId::opaque("agent-%1").unwrap(),
                    turn_id: "turn-timer-route".to_string(),
                },
                RuntimeSideEffect::ScheduleTimer {
                    key: RuntimeTimerKey::new(RuntimeTimerKind::ProviderPoll, "route", 1),
                    delay_ms: 1,
                },
            ])
            .await
            .unwrap();

        assert_eq!(handle.drain_timer_side_effects(1).await.unwrap().len(), 1);
        assert_eq!(
            handle
                .drain_agent_provider_dispatch_side_effects(1)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::DispatchAgentProvider {
                agent_id: AgentId::opaque("agent-%1").unwrap(),
                turn_id: "turn-timer-route".to_string(),
            }]
        );
        handle.shutdown().await.unwrap();
    };

    let ((), _) = tokio::join!(client, actor.run());
}

/// Verifies that cancelled runtime timers are removed before they can emit
/// stale events. This prevents old readiness, shell transaction, or resize
/// generations from racing later actor state after a newer timer supersedes
/// them.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn async_timer_side_effect_service_cancels_scheduled_timers() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();

    let client = async {
        let key = RuntimeTimerKey::new(RuntimeTimerKind::CursorBlink, "primary", 9);
        let absolute = RuntimeTimerKey::new(RuntimeTimerKind::CursorBlink, "absolute", 10);
        let queued = handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::ScheduleTimer {
                    key: key.clone(),
                    delay_ms: 1,
                },
                RuntimeSideEffect::CancelTimer { key },
                RuntimeSideEffect::ScheduleTimerAt {
                    key: absolute.clone(),
                    deadline: tokio::time::Instant::now() + Duration::from_millis(1),
                },
                RuntimeSideEffect::CancelTimer { key: absolute },
            ])
            .await
            .unwrap();
        assert_eq!(queued, 4);

        let timer = run_async_runtime_timer_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 2,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            0,
            |polls, _| polls >= 2,
        );
        let clock = async {
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_millis(1)).await;
        };
        let (report, ()) = tokio::join!(timer, clock);
        let report = report.unwrap();
        assert_eq!(report.drained, 4);
        assert_eq!(report.scheduled, 2);
        assert_eq!(report.cancelled, 2);
        assert_eq!(report.fired, 0);
        assert_eq!(report.submitted_events, 0);
        handle.shutdown().await.unwrap();
    };

    let ((), exit) = tokio::join!(client, actor.run());
    assert!(exit.commands_processed >= 4);
    assert_eq!(exit.metrics.runtime_timer_schedules_queued, 2);
    assert_eq!(exit.metrics.runtime_timer_cancellations_queued, 2);
}
