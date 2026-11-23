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

#[tokio::test]
async fn budget_maintenance_rotates_past_an_independent_exhausted_root() {
    Box::pin(qualify_independent_scheduler_release()).await;
}

#[tokio::test]
async fn budget_scheduler_release_preserves_authenticated_pause_in_both_orders() {
    for budget_first in [true, false] {
        Box::pin(qualify_scheduler_pause_release(budget_first)).await;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReleaseMode {
    Explicit,
    ExplicitUnderPressure,
    PeriodicUnderPressure,
    PartialLift { input_first: bool },
    Stopped,
}

#[tokio::test]
async fn budget_maintenance_does_not_restart_a_stopped_scheduler_turn() {
    Box::pin(qualify_scheduler_release(ReleaseMode::Stopped)).await;
}

#[tokio::test]
async fn budget_maintenance_requires_both_exhausted_dimensions_to_be_lifted() {
    for input_first in [true, false] {
        Box::pin(qualify_scheduler_release(ReleaseMode::PartialLift {
            input_first,
        }))
        .await;
    }
}

async fn qualify_scheduler_release(mode: ReleaseMode) {
    let saturated = matches!(
        mode,
        ReleaseMode::ExplicitUnderPressure | ReleaseMode::PeriodicUnderPressure
    );
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        root,
    } = prepared_case(BudgetLimits {
        input: TokenLimit::limited(0).unwrap(),
        output: if matches!(mode, ReleaseMode::PartialLift { .. }) {
            TokenLimit::Limited(0)
        } else {
            TokenLimit::Unlimited
        },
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
    let original = dispatch.turn.clone();
    drop(dispatch);
    observe_hold_and_retire_fixture_turn(&mut service, &original).await;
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

    if mode == ReleaseMode::Stopped {
        let target = service
            .capture_agent_lifecycle_target(&primary, &original.pane_id)
            .unwrap();
        assert_eq!(target.turn_id.as_deref(), Some(turn.as_str()));
        let stopped = service
            .interrupt_agent_lifecycle_target(&primary, &target)
            .unwrap();
        assert_eq!(stopped.turn_id, turn);
        assert!(stopped.scheduler_cancelled);
        assert_eq!(stopped.interrupted_shell_transactions, 0);
        assert!(!service.agent_work_is_scheduled(&turn));
    }

    qualify_single_scheduler_release(service, store, member, root, turn, mode, saturated).await;
}

async fn observe_hold_and_retire_fixture_turn(
    service: &mut RuntimeSessionService,
    original: &mez_agent::AgentTurnRecord,
) {
    let work = service
        .prepare_budget_activity_read(&original.turn_id)
        .unwrap()
        .unwrap();
    let read = tokio::task::spawn_blocking(move || work.execute())
        .await
        .unwrap();
    assert!(service.apply_budget_activity_read(*read));
    service
        .complete_running_agent_turn_and_start_ready(
            original,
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
}

/// Observe a real policy lift without relying on the maintenance scan, which
/// deliberately skips human-paused turns. The scheduler must still honor Pause.
async fn qualify_scheduler_pause_release(budget_first: bool) {
    use crate::storage::token_usage::budget::operations::BudgetPolicyOperation;
    use crate::storage::token_usage::new_token_usage_event_id;
    use mez_agent::token_budget::BudgetOverride;

    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits {
        input: TokenLimit::Limited(0),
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
    let original = dispatch.turn.clone();
    drop(dispatch);
    observe_hold_and_retire_fixture_turn(&mut service, &original).await;
    service
        .execute_agent_shell_command(&primary, "retain a paused scheduler prompt")
        .unwrap();
    let [queued] = service.agent_scheduler().queued_turns().collect::<Vec<_>>()[..] else {
        panic!("expected one scheduler-held prompt");
    };
    let turn = queued.turn_id.clone();
    service.cancel_agent_session_title_task(&member.conversation);
    let target = service
        .capture_agent_lifecycle_target(&primary, &original.pane_id)
        .unwrap();
    assert_eq!(target.turn_id.as_deref(), Some(turn.as_str()));
    let generation = service
        .pause_agent_lifecycle_target(&primary, &target)
        .unwrap();
    assert!(service.agent_turn_is_human_paused(&turn));
    assert!(service.budget_activity_has_only_numeric_hold_for_tests(&turn));

    let resume = |service: &mut RuntimeSessionService| {
        assert!(
            service
                .resume_agent_lifecycle_target(&primary, &target, generation)
                .unwrap()
        );
    };
    if !budget_first {
        resume(&mut service);
        assert!(!service.agent_turn_is_human_paused(&turn));
        assert!(service.budget_activity_has_only_numeric_hold_for_tests(&turn));
        assert_eq!(
            service.agent_turn_ledger().turn(&turn).unwrap().state,
            AgentTurnState::Queued
        );
        assert!(service.pending_agent_provider_tasks().is_empty());
    }

    tokio::task::spawn_blocking(move || {
        store.commit_budget_policy(&BudgetPolicyOperation {
            id: new_token_usage_event_id(),
            namespace: member.namespace,
            root: member.root,
            input: Some(BudgetOverride::Explicit(TokenLimit::Unlimited)),
            output: None,
        })
    })
    .await
    .unwrap()
    .unwrap();
    let work = service
        .prepare_budget_activity_read(&turn)
        .unwrap()
        .unwrap();
    let read = tokio::task::spawn_blocking(move || work.execute())
        .await
        .unwrap();
    assert!(service.apply_budget_activity_read(*read));
    assert!(service.budget_activity_observed_unlimited_input_for_tests(&turn));
    let started = service.start_ready_agent_turns().unwrap();
    if budget_first {
        assert_eq!(started, 0);
        assert!(service.agent_turn_is_human_paused(&turn));
        assert_eq!(
            service.agent_turn_ledger().turn(&turn).unwrap().state,
            AgentTurnState::Queued
        );
        assert!(service.pending_agent_provider_tasks().is_empty());
        resume(&mut service);
    } else {
        assert_eq!(started, 1);
    }
    assert!(!service.agent_turn_is_human_paused(&turn));
    assert_eq!(service.start_ready_agent_turns().unwrap(), 0);
    let pending = service.pending_agent_provider_tasks();
    let [offer] = pending.as_slice() else {
        panic!("expected one provider task for the released prompt");
    };
    assert_eq!(offer.turn_id, turn);
    service.terminate_all_pane_processes().unwrap();
    drop(service);
    root.cleanup();
}

async fn qualify_single_scheduler_release(
    service: RuntimeSessionService,
    store: TokenUsageStore,
    member: BudgetMembership,
    mut root: super::super::budget_custody::FixtureRoot,
    turn: String,
    mode: ReleaseMode,
    saturated: bool,
) {
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let control = async {
        let outcome = async {
            if mode != ReleaseMode::PeriodicUnderPressure {
                handle.refresh_held_provider_budget_activity().await?;
            }
            let held = handle
                .drain_agent_provider_dispatch_side_effects(64)
                .await?;
            if let ReleaseMode::PartialLift { input_first } = mode {
                use crate::storage::token_usage::budget::operations::BudgetPolicyOperation;
                use crate::storage::token_usage::new_token_usage_event_id;
                use mez_agent::token_budget::BudgetOverride;

                let writer = store.clone();
                let namespace = member.namespace.clone();
                let root_id = member.root.clone();
                tokio::task::spawn_blocking(move || {
                    let unlimited = BudgetOverride::Explicit(TokenLimit::Unlimited);
                    writer.commit_budget_policy(&BudgetPolicyOperation {
                        id: new_token_usage_event_id(),
                        namespace,
                        root: root_id,
                        input: input_first.then_some(unlimited),
                        output: (!input_first).then_some(unlimited),
                    })
                })
                .await
                .map_err(|error| crate::error::MezError::invalid_state(error.to_string()))??;
                // Exercise the same scheduler wake used for a full lift.
                handle.refresh_held_provider_budget_activity().await?;
                let (lifted, held_limit) = (TokenLimit::Unlimited, TokenLimit::Limited(0));
                let expected = if input_first {
                    BudgetLimits {
                        input: lifted,
                        output: held_limit,
                    }
                } else {
                    BudgetLimits {
                        input: held_limit,
                        output: lifted,
                    }
                };
                let observed = handle
                    .budget_activity_observed_limits_for_tests(&turn)
                    .await?;
                let still_held = handle
                    .budget_activity_has_only_numeric_hold_for_tests(&turn)
                    .await?;
                let offers = handle
                    .drain_agent_provider_dispatch_side_effects(64)
                    .await?;
                if observed != Some(expected)
                    || !still_held
                    || !offers.is_empty()
                    || handle.agent_turn_is_running(&turn).await?
                {
                    return Err(crate::error::MezError::invalid_state(
                        "lifting one exhausted dimension must leave the original turn held",
                    ));
                }
            }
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
                if mode == ReleaseMode::Stopped {
                    // Maintenance cannot select a retired turn. Read its
                    // root explicitly, then use the normal adoption wake.
                    if !handle
                        .reconcile_budget_activity_for_tests(&turn, true)
                        .await?
                    {
                        return Err(crate::error::MezError::invalid_state(
                            "post-Stop policy read was not adopted",
                        ));
                    }
                }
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
    let remains_interrupted = exit
        .service
        .agent_turn_ledger()
        .turn(&turn)
        .is_some_and(|record| record.state == AgentTurnState::Interrupted)
        && !exit.service.agent_work_is_scheduled(&turn)
        && exit.service.pending_agent_provider_tasks().is_empty();
    exit.service.terminate_all_pane_processes().unwrap();
    drop(exit);
    root.cleanup();
    let (held, running, before_drain, released, repeated) = outcome.unwrap();
    assert!(held.is_empty());
    assert!(observed_lift, "the actor must observe the committed lift");
    if mode == ReleaseMode::Stopped {
        assert!(remains_interrupted);
        assert!(!running);
        assert!(released.is_empty());
        assert!(repeated.is_empty());
        return;
    }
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

/// The first candidate remains exhausted, so a scan that always starts at the
/// first turn can never release the independently lifted second root.
async fn qualify_independent_scheduler_release() {
    use crate::storage::token_usage::budget::operations::BudgetPolicyOperation;
    use crate::storage::token_usage::new_token_usage_event_id;
    use mez_agent::token_budget::BudgetOverride;

    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits {
        input: TokenLimit::Limited(0),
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
    let original = dispatch.turn.clone();
    drop(dispatch);
    observe_hold_and_retire_fixture_turn(&mut service, &original).await;
    service
        .execute_agent_shell_command(&primary, "retain first root prompt")
        .unwrap();
    let pane = service
        .session_mut_for_tests()
        .split_active_pane(&primary, mez_mux::layout::SplitDirection::Vertical)
        .unwrap();
    let second_conversation = service
        .agent_shell_store_mut()
        .enter_or_resume(pane.as_str())
        .unwrap()
        .session_id
        .clone();
    service
        .execute_agent_shell_command(&primary, "enroll second root")
        .unwrap();
    let second = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.conversation_id == second_conversation)
        .unwrap()
        .clone();
    let membership = service
        .prepare_runtime_budget_membership(&second.turn_id)
        .unwrap()
        .unwrap();
    let enrolled = tokio::task::spawn_blocking(move || membership.execute())
        .await
        .unwrap();
    service.apply_runtime_budget_membership(enrolled).unwrap();
    let (second_member, _) = store
        .budget_membership(&second_conversation)
        .unwrap()
        .unwrap();
    assert_ne!(member.root, second_member.root);
    observe_hold_and_retire_fixture_turn(&mut service, &second).await;
    service
        .execute_agent_shell_command(&primary, "retain second root prompt")
        .unwrap();
    service.cancel_agent_session_title_task(&member.conversation);
    service.cancel_agent_session_title_task(&second_conversation);
    let mut queued = service.agent_scheduler().queued_turns().collect::<Vec<_>>();
    queued.sort_by_key(|turn| turn.turn_id.as_str());
    let [first, later] = queued.as_slice() else {
        panic!("expected exactly two scheduler-only prompts");
    };
    let first_turn = first.turn_id.clone();
    let later_turn = later.turn_id.clone();
    let lifted = if later.conversation_id == member.conversation {
        member
    } else {
        assert_eq!(later.conversation_id, second_conversation);
        second_member
    };
    assert!(service.budget_activity_has_only_numeric_hold_for_tests(&first_turn));
    assert!(service.budget_activity_has_only_numeric_hold_for_tests(&later_turn));
    assert!(service.pending_agent_provider_tasks().is_empty());
    tokio::task::spawn_blocking(move || {
        store.commit_budget_policy(&BudgetPolicyOperation {
            id: new_token_usage_event_id(),
            namespace: lifted.namespace,
            root: lifted.root,
            input: Some(BudgetOverride::Explicit(TokenLimit::Unlimited)),
            output: None,
        })
    })
    .await
    .unwrap()
    .unwrap();

    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let control = async {
        let outcome = async {
            handle.refresh_held_provider_budget_activity().await?;
            let first_sweep = handle
                .drain_agent_provider_dispatch_side_effects(64)
                .await?;
            handle.refresh_held_provider_budget_activity().await?;
            let second_sweep = handle
                .drain_agent_provider_dispatch_side_effects(64)
                .await?;
            handle.refresh_held_provider_budget_activity().await?;
            let third_sweep = handle
                .drain_agent_provider_dispatch_side_effects(64)
                .await?;
            Ok::<_, crate::error::MezError>((first_sweep, second_sweep, third_sweep))
        }
        .await;
        (outcome, handle.shutdown().await)
    };
    let ((outcome, shutdown), mut exit) = tokio::join!(control, actor.run());
    let first_held = exit
        .service
        .budget_activity_has_only_numeric_hold_for_tests(&first_turn);
    let later_lifted = exit
        .service
        .budget_activity_observed_unlimited_input_for_tests(&later_turn);
    exit.service.terminate_all_pane_processes().unwrap();
    drop(exit);
    root.cleanup();

    shutdown.unwrap();
    let (first, second, third) = outcome.unwrap();
    assert!(first_held, "the untouched root must stay exhausted");
    assert!(
        later_lifted,
        "the original later root must observe its lift"
    );
    assert!(first.is_empty());
    assert!(matches!(second.as_slice(),
        [RuntimeSideEffect::DispatchAgentProvider { turn_id, .. }] if turn_id == &later_turn));
    assert!(third.is_empty(), "rotation must not duplicate the offer");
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
