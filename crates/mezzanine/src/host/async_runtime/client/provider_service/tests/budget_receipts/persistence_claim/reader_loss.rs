//! Phase exit during an actually entered native budget reader cannot stand in
//! for that reader's join. No effect has issued, so late observation is not
//! authority to transfer a grant or replay the retained phase.

use super::*;
use crate::host::async_runtime::persistence_retirement::PersistenceServiceRetirement;

#[cfg(target_os = "linux")]
#[tokio::test]
async fn budget_persistence_phase_loss_must_join_original_reader() {
    // Keep the joined actor and control futures out of the test wrapper's frame.
    Box::pin(qualify(false, false)).await;
    for lose_actor in [false, true] {
        Box::pin(qualify(lose_actor, true)).await;
    }
}

#[cfg(target_os = "linux")]
async fn qualify(lose_actor: bool, abort_driver: bool) {
    let Prepared {
        mut service,
        dispatch,
        store,
        member: _,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let primary = service
        .session()
        .clients()
        .iter()
        .find(|client| service.session().is_attached_primary(&client.id))
        .unwrap()
        .id
        .clone();
    let path = root.0.as_ref().unwrap().clone();
    service.set_config_root(path.clone());
    let response = execution(&dispatch).await;
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        use crate::host::async_runtime::tests::actor_fixture::{
            drain_after_metadata, settle_startup_retention,
        };
        settle_startup_retention(&handle).await;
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
        let mut effects = drain_after_metadata(&handle).await;
        let index = effects
            .iter()
            .position(|effect| {
                matches!(
                    effect,
                    RuntimeSideEffect::SettleAgentProviderPersistence { .. }
                )
            })
            .unwrap();
        let effect = effects.remove(index);
        let RuntimeSideEffect::SettleAgentProviderPersistence { work: original } = effect.clone()
        else {
            unreachable!()
        };
        let claim = original.budget_claim.as_ref().unwrap().clone();
        let lock = rusqlite::Connection::open(store.path()).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE;").unwrap();
        handle
            .queue_runtime_side_effects(vec![effect])
            .await
            .unwrap();
        let writer = PersistenceServiceRetirement::new(handle.clone(), Default::default());
        let dependency = writer.dependency().unwrap();
        let observed = writer.clone();
        let mut wrapper = tokio::spawn(async move { observed.run_wrapper().await });
        let exercise = std::panic::AssertUnwindSafe(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !claim.reader_entered_for_tests() {
                    assert!(!wrapper.is_finished());
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("original blocking reader must actually enter");
            assert!(claim.preparing_for_tests());
            assert!(original.issuance.unclaimed());
            writer.abort_provider_phase_for_tests();
            if abort_driver {
                writer.abort_driver_for_tests();
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(20), writer.retire())
                    .await
                    .is_err(),
                "phase loss must not retire an original reader still behind the accounting lock"
            );
            assert_eq!(
                handle.lifecycle_state().await.unwrap(),
                RuntimeLifecycleState::Running
            );
            assert!(!path.join("memory.sqlite").exists());
            assert!(!path.join("issues.sqlite").exists());
        })
        .catch_unwind()
        .await;
        if lose_actor {
            handle.shutdown().await.unwrap();
        }
        // Always release the original physical lock; never abort its reader.
        lock.execute_batch("ROLLBACK;").unwrap();
        drop(lock);
        if !lose_actor {
            handle.queue_runtime_side_effects(effects).await.unwrap();
        }
        drop(dependency);
        let mut joined = tokio::time::timeout(Duration::from_secs(10), writer.retire())
            .await
            .ok();
        let wrapper_joined = tokio::time::timeout(Duration::from_secs(5), &mut wrapper)
            .await
            .is_ok();
        let checks = std::panic::AssertUnwindSafe(async {
            let error = joined.as_ref().expect("original driver must join").as_ref().unwrap_err();
            assert!(error.message().contains(if abort_driver { "cancelled" } else { "phase task failed" }));
            assert_eq!(writer.retire().await.unwrap_err().message(), error.message());
            assert!(writer.provider_phase_joined_for_tests());
            assert_eq!(writer.provider_reader_subject_for_tests().unwrap().0, original.turn.turn_id);
            assert!(original.issuance.unclaimed(), "retirement must not execute original Work");
            assert!(!path.join("memory.sqlite").exists());
            assert!(!path.join("issues.sqlite").exists());
            assert!(writer.provider_phase_outcome_for_tests().is_none());
            if !lose_actor {
                assert!(handle.agent_turn_is_running(&dispatch.turn.turn_id).await.unwrap());
                assert!(!handle.drain_agent_provider_dispatch_side_effects(64).await.unwrap().iter().any(|effect|
                    matches!(effect, RuntimeSideEffect::DispatchAgentProvider { turn_id, .. }
                        if turn_id == &dispatch.turn.turn_id)));
                assert!(!handle.drain_persistence_side_effects(128).await.unwrap().iter().any(|effect|
                    matches!(effect, RuntimeSideEffect::SettleAgentProviderPersistence { .. })));
                handle.execute_agent_shell_command(primary, "/stop".into()).await.unwrap();
                assert!(original.issuance.withdrawn());
            }
        }).catch_unwind().await;
        if !lose_actor {
            handle.shutdown().await.unwrap();
        }
        if joined.is_none() {
            joined = tokio::time::timeout(Duration::from_secs(10), writer.retire())
                .await
                .ok();
        }
        (exercise, checks, joined, wrapper_joined, writer)
    };
    let ((exercise, checks, joined, wrapper_joined, writer), mut exit) =
        tokio::join!(control, actor.run());
    let history_joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    exit.service.terminate_all_pane_processes().unwrap();
    drop(exit);
    history_joined.expect("original history must join").unwrap();
    // An assertion failure must not authorize deletion on a pre-fix false join.
    let safe = exercise.is_ok()
        && checks.is_ok()
        && joined.is_some()
        && wrapper_joined
        && writer.provider_phase_joined_for_tests();
    drop((writer, handle, dispatch, store));
    if safe {
        root.cleanup();
    }
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
    if let Err(panic) = checks {
        std::panic::resume_unwind(panic);
    }
    assert!(
        safe,
        "reader retirement unproven; retain {}",
        path.display()
    );
}
