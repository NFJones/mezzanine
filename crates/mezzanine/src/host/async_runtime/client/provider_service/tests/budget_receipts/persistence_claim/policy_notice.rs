//! A policy notice arriving during original query/result custody must survive
//! ordinary persistence claim completion, without relying on retry polling.

use super::*;
use crate::host::async_runtime::persistence_retirement::ProviderPhaseCustody;

#[tokio::test]
async fn budget_persistence_policy_notice_wakes_original_after_result_adoption() {
    for issue_phase in [false, true] {
        Box::pin(qualify(issue_phase, false)).await;
    }
}

/// A notice sent while the reader is prepared cannot override a newer lowering
/// observed by that same writer. A subsequent genuine lift must still recover.
#[tokio::test]
async fn budget_persistence_policy_notice_accepts_newer_denial_without_grant() {
    for issue_phase in [false, true] {
        Box::pin(qualify(issue_phase, true)).await;
    }
}

async fn qualify(issue_phase: bool, newer_denial: bool) {
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let path = root.0.as_ref().unwrap().clone();
    service.set_config_root(path.clone());
    let response = execution(&dispatch).await;
    let original_request = response.request.clone();
    let original_raw = response.response.raw_text.clone();
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let exercise = std::panic::AssertUnwindSafe(async {
            crate::host::async_runtime::tests::actor_fixture::settle_startup_retention(&handle)
                .await;
            let mut events = RuntimeEventBatch::new();
            events.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap(),
                turn_id: dispatch.turn.turn_id.clone(),
                claim_generation: dispatch.claim_generation,
                execution: Box::new(response),
            }));
            assert_eq!(
                handle.submit_runtime_events(events).await.unwrap().applied,
                1
            );
            let (first, mut retained) = take_phase(&handle, &dispatch.turn.turn_id).await;
            let phase = ProviderPhaseCustody::default();
            let second = if issue_phase {
                assert_eq!(phase.execute(&handle, first).await.unwrap().failed, 0);
                let (second, other) = take_phase(&handle, &dispatch.turn.turn_id).await;
                retained.extend(other);
                second
            } else {
                first
            };
            assert!(!second.is_actor_phase());
            assert_eq!(second.execution.request, original_request);
            assert_eq!(second.execution.response.raw_text, original_raw);
            assert_eq!(
                second.execution.action_results[0].status,
                if issue_phase {
                    mez_agent::ActionStatus::Succeeded
                } else {
                    mez_agent::ActionStatus::Running
                }
            );
            assert_eq!(
                second.execution.action_results[1].status,
                mez_agent::ActionStatus::Running
            );
            if issue_phase {
                assert_eq!(count(&path.join("memory.sqlite"), "memory_records"), 1);
            } else {
                assert!(!path.join("memory.sqlite").exists());
            }
            assert!(!path.join("issues.sqlite").exists());

            limit(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Unlimited,
            )
            .await;
            let RuntimeBudgetNativeClaimPreparation::Work(query) = handle
                .prepare_budget_persistence_work(second.clone())
                .await
                .unwrap()
            else {
                panic!("original issue writer query");
            };
            let mut query = Some(query);
            let mut denied = None;
            if !newer_denial {
                let query = query.take().unwrap();
                denied = Some(
                    tokio::task::spawn_blocking(move || query.execute())
                        .await
                        .unwrap(),
                );
            }
            handle
                .defer_budget_persistence_reoffer_for_tests(&dispatch.turn.turn_id)
                .await
                .unwrap();
            limit(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            let mut notice = crate::runtime::RuntimeBudgetPolicyNotice {
                store: store.clone(),
                root: member.root.clone(),
                revision: crate::runtime::RuntimeBudgetPolicyRevision::RootPolicy(
                    store.budget_account(&member.root).unwrap().policy_revision,
                ),
            };
            handle
                .notice_budget_policy_change(notice.clone())
                .await
                .unwrap();
            handle
                .notice_budget_policy_change(notice.clone())
                .await
                .unwrap();
            let before = handle.drain_persistence_side_effects(128).await.unwrap();
            assert_no_phase(
                &before,
                &dispatch.turn.turn_id,
                "uncollected original owns its claim cell",
            );
            retained.extend(before);
            if newer_denial {
                limit(
                    &store,
                    &member,
                    TokenLimit::Limited(0),
                    TokenLimit::Unlimited,
                )
                .await;
                let query = query.take().unwrap();
                denied = Some(
                    tokio::task::spawn_blocking(move || query.execute())
                        .await
                        .unwrap(),
                );
            }
            let denied = denied.unwrap();
            assert!(!denied.writer_claimed_for_tests());
            assert!(
                handle
                    .finish_budget_persistence_work(denied)
                    .await
                    .unwrap()
                    .is_none()
            );
            if newer_denial {
                let effects = handle.drain_persistence_side_effects(128).await.unwrap();
                assert_no_phase(
                    &effects,
                    &dispatch.turn.turn_id,
                    "newer denial satisfies notice without waking an effect",
                );
                retained.extend(effects);
                handle
                    .notice_budget_policy_change(notice.clone())
                    .await
                    .unwrap();
                let effects = handle.drain_persistence_side_effects(128).await.unwrap();
                assert_no_phase(
                    &effects,
                    &dispatch.turn.turn_id,
                    "satisfied duplicate cannot renew debt",
                );
                retained.extend(effects);
                assert!(!path.join("issues.sqlite").exists());
                if !issue_phase {
                    assert!(!path.join("memory.sqlite").exists());
                }
                assert_eq!(
                    handle.lifecycle_state().await.unwrap(),
                    RuntimeLifecycleState::Running
                );
                limit(
                    &store,
                    &member,
                    TokenLimit::Unlimited,
                    TokenLimit::Unlimited,
                )
                .await;
                notice.revision = crate::runtime::RuntimeBudgetPolicyRevision::RootPolicy(
                    store.budget_account(&member.root).unwrap().policy_revision,
                );
                handle
                    .notice_budget_policy_change(notice.clone())
                    .await
                    .unwrap();
            }
            let (resumed, other) = take_phase(&handle, &dispatch.turn.turn_id).await;
            retained.extend(other);
            assert_eq!(
                resumed, second,
                "wake must move the same descriptor, not rebuild its source"
            );
            handle.notice_budget_policy_change(notice).await.unwrap();
            let duplicate = handle.drain_persistence_side_effects(128).await.unwrap();
            assert_no_phase(
                &duplicate,
                &dispatch.turn.turn_id,
                "duplicate notice cannot renew debt",
            );
            retained.extend(duplicate);
            assert_eq!(phase.execute(&handle, resumed).await.unwrap().failed, 0);
            if !issue_phase {
                let (issue, other) = take_phase(&handle, &dispatch.turn.turn_id).await;
                retained.extend(other);
                assert_eq!(phase.execute(&handle, issue).await.unwrap().failed, 0);
            }
            assert_eq!(count(&path.join("memory.sqlite"), "memory_records"), 1);
            assert_eq!(count(&path.join("issues.sqlite"), "issues"), 1);
            assert_eq!(phase.execute(&handle, second).await.unwrap().failed, 0);
            assert_eq!(count(&path.join("issues.sqlite"), "issues"), 1);
            let completed = handle.drain_persistence_side_effects(128).await.unwrap();
            assert_no_phase(
                &completed,
                &dispatch.turn.turn_id,
                "settled descriptor cannot issue again",
            );
            retained.extend(completed);
            assert!(
                handle
                    .agent_turn_is_running(&dispatch.turn.turn_id)
                    .await
                    .unwrap()
            );
            handle.queue_runtime_side_effects(retained).await.unwrap();
        })
        .catch_unwind()
        .await;
        handle.shutdown().await.unwrap();
        exercise
    };
    let (exercise, mut exit) = tokio::join!(control, actor.run());
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    exit.service.terminate_all_pane_processes().unwrap();
    drop((exit, handle, dispatch, store));
    joined.unwrap().unwrap();
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
}

/// An actual writer claim predating a lowering still transfers to its original
/// executor. The notice cannot duplicate it or authorize the next issue phase.
#[tokio::test]
async fn budget_persistence_policy_notice_preserves_prior_claim_and_fences_sibling() {
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let path = root.0.as_ref().unwrap().clone();
    service.set_config_root(path.clone());
    let response = execution(&dispatch).await;
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let exercise = std::panic::AssertUnwindSafe(async {
            crate::host::async_runtime::tests::actor_fixture::settle_startup_retention(&handle)
                .await;
            let turn = &dispatch.turn.turn_id;
            let mut events = RuntimeEventBatch::new();
            events.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap(),
                turn_id: turn.clone(),
                claim_generation: dispatch.claim_generation,
                execution: Box::new(response),
            }));
            assert_eq!(
                handle.submit_runtime_events(events).await.unwrap().applied,
                1
            );
            let (first, mut retained) = take_phase(&handle, turn).await;
            let RuntimeBudgetNativeClaimPreparation::Work(query) = handle
                .prepare_budget_persistence_work(first.clone())
                .await
                .unwrap()
            else {
                panic!("original memory writer query");
            };
            let granted = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(granted.writer_claimed_for_tests());
            limit(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Unlimited,
            )
            .await;
            let notice = crate::runtime::RuntimeBudgetPolicyNotice {
                store: store.clone(),
                root: member.root.clone(),
                revision: crate::runtime::RuntimeBudgetPolicyRevision::RootPolicy(
                    store.budget_account(&member.root).unwrap().policy_revision,
                ),
            };
            handle
                .notice_budget_policy_change(notice.clone())
                .await
                .unwrap();
            let original = handle
                .finish_budget_persistence_work(granted)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(original, first);
            handle.notice_budget_policy_change(notice).await.unwrap();
            let other = handle.drain_persistence_side_effects(128).await.unwrap();
            assert_no_phase(&other, turn, "issued claim cannot be reoffered");
            retained.extend(other);
            // Only the exact actor-transferred work enters the real blocking
            // executor; no budget-less clone or second Prepare is substituted.
            let outcome = tokio::task::spawn_blocking(move || {
                crate::runtime::execute_agent_provider_persistence_work(*original)
            })
            .await
            .unwrap()
            .unwrap();
            let mut events = RuntimeEventBatch::new();
            events.push(RuntimeEvent::AgentProvider(
                AgentProviderEvent::PersistenceSettled {
                    outcome: Box::new(outcome),
                },
            ));
            assert_eq!(
                handle.submit_runtime_events(events).await.unwrap().applied,
                1
            );
            assert_eq!(count(&path.join("memory.sqlite"), "memory_records"), 1);
            let (second, other) = take_phase(&handle, turn).await;
            retained.extend(other);
            let phase = ProviderPhaseCustody::default();
            assert_eq!(
                phase.execute(&handle, second.clone()).await.unwrap().failed,
                0
            );
            handle
                .defer_budget_persistence_reoffer_for_tests(turn)
                .await
                .unwrap();
            assert!(second.issuance.unclaimed());
            assert!(!path.join("issues.sqlite").exists());
            assert_eq!(
                handle.lifecycle_state().await.unwrap(),
                RuntimeLifecycleState::Running
            );
            limit(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            handle
                .notice_budget_policy_change(crate::runtime::RuntimeBudgetPolicyNotice {
                    store: store.clone(),
                    root: member.root.clone(),
                    revision: crate::runtime::RuntimeBudgetPolicyRevision::RootPolicy(
                        store.budget_account(&member.root).unwrap().policy_revision,
                    ),
                })
                .await
                .unwrap();
            let (resumed, other) = take_phase(&handle, turn).await;
            retained.extend(other);
            assert_eq!(resumed, second);
            assert_eq!(phase.execute(&handle, resumed).await.unwrap().failed, 0);
            assert_eq!(phase.execute(&handle, first).await.unwrap().failed, 0);
            assert_eq!(count(&path.join("memory.sqlite"), "memory_records"), 1);
            assert_eq!(count(&path.join("issues.sqlite"), "issues"), 1);
            let completed = handle.drain_persistence_side_effects(128).await.unwrap();
            assert_no_phase(&completed, turn, "settled originals cannot be reissued");
            retained.extend(completed);
            handle.queue_runtime_side_effects(retained).await.unwrap();
        })
        .catch_unwind()
        .await;
        handle.shutdown().await.unwrap();
        exercise
    };
    let (exercise, mut exit) = tokio::join!(control, actor.run());
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    exit.service.terminate_all_pane_processes().unwrap();
    drop((exit, handle, dispatch, store));
    joined.unwrap().unwrap();
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
}

async fn take_phase(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
    turn: &str,
) -> (
    Box<RuntimeAgentProviderPersistenceWork>,
    Vec<RuntimeSideEffect>,
) {
    let mut effects =
        crate::host::async_runtime::tests::actor_fixture::drain_after_metadata(handle).await;
    let index = effects
        .iter()
        .position(|effect| {
            matches!(effect,
        RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == turn)
        })
        .expect("policy notice must offer the original phase before its deferred retry");
    let RuntimeSideEffect::SettleAgentProviderPersistence { work } = effects.remove(index) else {
        unreachable!()
    };
    assert_no_phase(&effects, turn, "at most one original descriptor");
    (work, effects)
}

fn assert_no_phase(effects: &[RuntimeSideEffect], turn: &str, reason: &str) {
    assert!(
        !effects.iter().any(|effect| matches!(effect,
        RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == turn)),
        "{reason}"
    );
}

fn count(path: &std::path::Path, table: &str) -> i64 {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    connection
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}
