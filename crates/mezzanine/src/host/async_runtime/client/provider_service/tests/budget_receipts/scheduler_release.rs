//! Missed-notice recovery before a queued turn owns a provider task.

use super::*;
use crate::host::async_runtime::AsyncRuntimeSessionActor;
use mez_agent::token_budget::TokenLimit;

#[tokio::test]
async fn budget_maintenance_releases_scheduler_only_turn_after_durable_lift() {
    Box::pin(qualify_scheduler_release(ReleaseMode::Explicit)).await;
}

#[tokio::test]
async fn budget_maintenance_releases_scheduler_only_turn_after_durable_lift_under_pressure() {
    Box::pin(qualify_scheduler_release(
        ReleaseMode::ExplicitUnderPressure,
    ))
    .await;
}

#[tokio::test]
async fn budget_maintenance_periodic_driver_releases_scheduler_only_turn() {
    Box::pin(qualify_scheduler_release(
        ReleaseMode::PeriodicUnderPressure,
    ))
    .await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReleaseMode {
    Explicit,
    ExplicitUnderPressure,
    PeriodicUnderPressure,
}

async fn qualify_scheduler_release(mode: ReleaseMode) {
    let saturated = mode != ReleaseMode::Explicit;
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits {
        input: TokenLimit::limited(0).unwrap(),
        output: TokenLimit::Unlimited,
    })
    .await;
    let primary = service
        .session()
        .clients()
        .iter()
        .find(|client| service.session().is_attached_primary(&client.id))
        .unwrap()
        .id
        .clone();
    let original = dispatch.turn.turn_id.clone();
    let work = service
        .prepare_budget_activity_read(&original)
        .unwrap()
        .unwrap();
    let read = tokio::task::spawn_blocking(move || work.execute())
        .await
        .unwrap();
    assert!(service.apply_budget_activity_read(*read));
    let original = dispatch.turn.clone();
    drop(dispatch);
    service
        .complete_running_agent_turn_and_start_ready(
            &original,
            AgentTurnState::Interrupted,
            "fixture retirement before budget lift",
        )
        .unwrap();
    assert!(!service.agent_work_is_scheduled(&original.turn_id));
    // The interrupted turn owns a transcript write independent of the budget
    // hold. Settle it before testing whether the lift alone wakes the prompt.
    for work in service.claim_bookkeeping_candidates() {
        let (work, outcome) = tokio::task::spawn_blocking(move || {
            let outcome = work.execute();
            (work, outcome)
        })
        .await
        .unwrap();
        assert!(
            service
                .complete_bookkeeping_candidate(work, outcome)
                .unwrap()
        );
    }
    assert!(service.runtime_agent_surface_blocked_panes().is_empty());
    service
        .execute_agent_shell_command(&primary, "retain a scheduler-only prompt")
        .unwrap();
    let [queued] = service.agent_scheduler().queued_turns().collect::<Vec<_>>()[..] else {
        panic!("expected exactly one scheduler-only prompt");
    };
    let turn = queued.turn_id.clone();
    let conversation = queued.conversation_id.clone();
    service.cancel_agent_session_title_task(&conversation);
    assert!(service.budget_activity_has_only_numeric_hold_for_tests(&turn));
    assert!(service.pending_agent_provider_tasks().is_empty());

    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let control = async {
        let outcome = async {
            if mode != ReleaseMode::PeriodicUnderPressure {
                handle.refresh_held_provider_budget_activity().await?;
            }
            let held = handle
                .drain_agent_provider_dispatch_side_effects(64)
                .await?;
            tokio::task::spawn_blocking(move || -> Result<()> {
                let projection = store.budget_policy_projection()?;
                let lift = BudgetPolicyPublication {
                    namespace: member.namespace,
                    id: BudgetReceiptId::new("scheduler-only-lift").unwrap(),
                    expected_revision: projection.revision,
                    previous_digest: "b".repeat(64),
                    proposed: BudgetConfigPolicy {
                        source: "primary".into(),
                        digest: "c".repeat(64),
                        limits: BudgetLimits::default(),
                    },
                    supersedes: None,
                };
                store.begin_budget_policy_publication(&lift)?;
                store.reconcile_budget_policy_publication(&lift, &lift.proposed.digest)?;
                Ok(())
            })
            .await
            .map_err(|error| crate::error::MezError::invalid_state(error.to_string()))??;
            if saturated {
                handle.fill_budget_readiness_timer_lane_for_tests().await?;
            }
            // No notice, explicit read of this turn, prompt, or provider claim.
            if mode == ReleaseMode::PeriodicUnderPressure {
                drive_periodic_release(&handle, &turn).await?;
            } else {
                handle.refresh_held_provider_budget_activity().await?;
            }
            let running = handle.agent_turn_is_running(&turn).await?;
            let before_drain = if saturated {
                let blocked = handle
                    .drain_agent_provider_dispatch_side_effects(64)
                    .await?;
                let timers = handle.drain_timer_side_effects(1).await?;
                Some((blocked, timers))
            } else {
                None
            };
            let released = handle
                .drain_agent_provider_dispatch_side_effects(64)
                .await?;
            if mode != ReleaseMode::PeriodicUnderPressure {
                handle.refresh_held_provider_budget_activity().await?;
            }
            let repeated = handle
                .drain_agent_provider_dispatch_side_effects(64)
                .await?;
            Ok::<_, crate::error::MezError>((held, running, before_drain, released, repeated))
        }
        .await;
        (outcome, handle.shutdown().await)
    };
    let ((outcome, shutdown), mut exit) = tokio::join!(control, actor.run());
    shutdown.unwrap();
    let observed_lift = exit
        .service
        .budget_activity_observed_unlimited_input_for_tests(&turn);
    exit.service.terminate_all_pane_processes().unwrap();
    drop(exit);
    root.cleanup();
    let (held, running, before_drain, released, repeated) = outcome.unwrap();
    assert!(held.is_empty());
    assert!(observed_lift, "maintenance must observe the committed lift");
    assert!(
        running,
        "the ordinary scheduler must start the original prompt"
    );
    if let Some((blocked, timers)) = before_drain {
        assert!(blocked.is_empty(), "the full lane must defer the offer");
        assert_eq!(timers.len(), 1, "a real drain must free capacity");
    }
    assert!(
        matches!(released.as_slice(),
            [RuntimeSideEffect::DispatchAgentProvider { turn_id, .. }] if turn_id == &turn
        ),
        "maintenance must offer only the original prompt: {released:?}"
    );
    assert!(
        repeated.is_empty(),
        "maintenance must not duplicate the offer"
    );
}

/// Keep committed capacity full throughout the actual provider driver run.
/// Stop and join the driver before draining any timers, so even the released
/// prompt cannot reach provider preparation or transport in this fixture.
async fn drive_periodic_release(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    turn: &str,
) -> Result<()> {
    let stop = std::sync::atomic::AtomicBool::new(false);
    let driver = super::super::super::run_async_agent_provider_service(
        handle,
        AsyncAgentProviderServiceConfig::new(1)?,
        |_, _| stop.load(Ordering::Acquire),
    );
    let observe = async {
        let released = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !handle.agent_turn_is_running(turn).await? {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Ok::<_, crate::error::MezError>(())
        })
        .await;
        stop.store(true, Ordering::Release);
        released.map_err(|_| {
            crate::error::MezError::invalid_state(
                "periodic budget maintenance did not release the turn",
            )
        })?
    };
    let (report, released) = tokio::join!(driver, observe);
    let report = report?;
    assert_eq!(report.executions, 0);
    released
}
