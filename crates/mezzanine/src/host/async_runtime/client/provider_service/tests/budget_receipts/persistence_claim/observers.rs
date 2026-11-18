//! The protected original driver owns the budget-observation future, not its
//! abortable wrapper. A real accounting writer lock holds the exact reserved
//! query before effect transfer. Reservation observation is deliberately not a
//! claim that the blocking thread has reached SQLite. Actual driver abort,
//! direct-helper cancellation and stale-result adoption are separate tests.

use super::*;
use crate::host::async_runtime::persistence_retirement::PersistenceServiceRetirement;

#[tokio::test]
async fn budget_persistence_observer_loss_preserves_reserved_query_and_execution() {
    for cancel in [false, true] {
        qualify(cancel).await;
    }
}

async fn qualify(cancel: bool) {
    let Prepared {
        mut service,
        dispatch,
        store,
        member: _,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let path = root.0.as_ref().unwrap().clone();
    service.set_config_root(path.clone());
    let response = execution(&dispatch).await;
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
            agent_id: AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap(),
            turn_id: dispatch.turn.turn_id.clone(),
            claim_generation: dispatch.claim_generation,
            execution: Box::new(response),
        }));
        assert_eq!(
            handle.submit_runtime_events(batch).await.unwrap().applied,
            1
        );
        let mut effects = handle.drain_persistence_side_effects(128).await.unwrap();
        let index = effects
            .iter()
            .position(|effect| {
                matches!(
                    effect,
                    RuntimeSideEffect::SettleAgentProviderPersistence { .. }
                )
            })
            .unwrap();
        let original_effect = effects.remove(index);
        let RuntimeSideEffect::SettleAgentProviderPersistence { work: original } =
            original_effect.clone()
        else {
            unreachable!()
        };
        let claim = original
            .budget_claim
            .as_ref()
            .expect("budget-enabled original phase")
            .clone();
        // Retain the other drained descriptors until the lock is released; an
        // essential usage write could otherwise hold the serialized lane ahead
        // of the specific query under test. None are discarded or regenerated.
        let lock = rusqlite::Connection::open(store.path()).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE;").unwrap();
        handle
            .queue_runtime_side_effects(vec![original_effect])
            .await
            .unwrap();
        let writer = PersistenceServiceRetirement::new(handle.clone(), Default::default());
        let dependency = writer.dependency().unwrap();
        let observed = writer.clone();
        let mut wrapper = tokio::spawn(async move { observed.run_wrapper().await });
        let mut wrapper_joined = false;
        let exercise = std::panic::AssertUnwindSafe(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !claim.preparing_for_tests() {
                    assert!(!wrapper.is_finished(), "driver ended before reservation");
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("original query must reserve behind the accounting lock");
            assert!(original.issuance.unclaimed());
            assert!(!path.join("memory.sqlite").exists());
            assert!(!path.join("issues.sqlite").exists());
            assert!(
                handle
                    .agent_turn_is_running(&dispatch.turn.turn_id)
                    .await
                    .unwrap()
            );
            if cancel {
                wrapper.abort();
                let result = tokio::time::timeout(Duration::from_secs(5), &mut wrapper)
                    .await
                    .expect("wrapper cancellation must join");
                wrapper_joined = true;
                assert!(result.unwrap_err().is_cancelled());
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(20), writer.retire())
                    .await
                    .is_err()
            );
            // A cancelled retire observer neither drops the reserved query nor
            // invents its result. No competing claim or executor may replace it.
            assert!(claim.preparing_for_tests());
            assert!(original.issuance.unclaimed());
            assert!(!path.join("memory.sqlite").exists());
            assert_eq!(
                handle.lifecycle_state().await.unwrap(),
                RuntimeLifecycleState::Running
            );
        })
        .catch_unwind()
        .await;
        // Release the original transaction even after a caught assertion. Only
        // then return the other original descriptors and retire the SAME driver.
        lock.execute_batch("ROLLBACK;").unwrap();
        drop(lock);
        handle.queue_runtime_side_effects(effects).await.unwrap();
        drop(dependency);
        let joined = tokio::time::timeout(Duration::from_secs(10), writer.retire())
            .await
            .ok();
        if !wrapper_joined {
            if joined.is_none() {
                wrapper.abort();
            }
            wrapper_joined = tokio::time::timeout(Duration::from_secs(5), &mut wrapper)
                .await
                .is_ok();
        }
        let checks = std::panic::AssertUnwindSafe(async {
            let report = joined
                .as_ref()
                .expect("original driver must join")
                .as_ref()
                .unwrap();
            assert_eq!(report.failed, 0);
            assert_eq!(
                writer.retire().await.unwrap(),
                *report,
                "cached original join"
            );
            assert!(!original.issuance.unclaimed());
            assert!(!original.issuance.withdrawn());
            let db = rusqlite::Connection::open_with_flags(
                path.join("memory.sqlite"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let count: i64 = db
                .query_row("SELECT COUNT(*) FROM memory_records", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 1, "one original memory effect");
            let issues = rusqlite::Connection::open_with_flags(
                path.join("issues.sqlite"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let count: i64 = issues
                .query_row("SELECT COUNT(*) FROM issues", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 1, "one original issue effect");
            assert!(
                crate::host::async_runtime::side_effects::settle_agent_provider_persistence(
                    original
                )
                .await
                .unwrap()
                .is_none(),
                "duplicate original descriptor must be inert"
            );
            assert_eq!(
                handle
                    .drain_agent_provider_dispatch_side_effects(64)
                    .await
                    .unwrap()
                    .iter()
                    .filter(|effect| matches!(
                        effect,
                        RuntimeSideEffect::DispatchAgentProvider { turn_id, .. }
                            if turn_id == &dispatch.turn.turn_id
                    ))
                    .count(),
                1,
                "original result adoption must produce exactly one continuation"
            );
        })
        .catch_unwind()
        .await;
        handle.shutdown().await.unwrap();
        (exercise, checks, joined, wrapper_joined, writer)
    };
    let ((exercise, checks, mut joined, wrapper_joined, writer), mut exit) =
        tokio::join!(control, actor.run());
    let history_joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    exit.service.terminate_all_pane_processes().unwrap();
    drop(exit);
    history_joined.expect("original history must join").unwrap();
    if joined.is_none() {
        joined = tokio::time::timeout(Duration::from_secs(10), writer.retire())
            .await
            .ok();
    }
    // Failed driver retirement is not successful drain proof. FixtureRoot's
    // guard reports the exact retained path; no timeout authorizes unlinking.
    assert!(
        matches!(joined, Some(Ok(_))) && wrapper_joined,
        "original retirement unproven; retain {}",
        path.display()
    );
    drop((writer, handle, dispatch, store));
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
    if let Err(panic) = checks {
        std::panic::resume_unwind(panic);
    }
}
