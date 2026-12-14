//! The protected original driver owns the budget-observation future, not its
//! abortable wrapper. A real accounting writer lock holds the exact reserved
//! query before effect transfer. Reservation observation is deliberately not a
//! claim that the blocking thread has reached SQLite. Actual driver cancellation
//! also retains the admitted phase, and failed publication retains its outcome.
//! Direct-helper cancellation and stale-result adoption remain separate.

use super::*;
use crate::host::async_runtime::persistence_retirement::PersistenceServiceRetirement;
use crate::runtime::PersistenceEvent;

#[tokio::test]
async fn budget_persistence_observer_loss_preserves_reserved_query_and_execution() {
    for cancel in [false, true] {
        Box::pin(qualify(cancel, false, false, false, false, false)).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn budget_persistence_driver_loss_does_not_abandon_reserved_query() {
    Box::pin(qualify(false, true, false, false, false, false)).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn budget_persistence_driver_and_actor_loss_retain_issued_outcome() {
    Box::pin(qualify(false, true, true, false, false, false)).await;
}

/// The enclosing phase can disappear after issuance, while the original
/// blocking executor still owns the database. Driver exit is not its join.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn budget_persistence_phase_loss_must_join_original_executor() {
    // Keep scenario construction out of this wrapper's poll frame: each
    // scenario already polls the real actor and original worker owners.
    Box::pin(qualify(false, true, true, true, false, false)).await;
    Box::pin(qualify(false, false, false, true, false, false)).await;
}

/// Stop revokes live adoption, not the SQLite action already owned by the writer.
#[tokio::test]
async fn budget_persistence_stop_drains_original_in_flight_executor() {
    Box::pin(qualify(false, false, false, false, true, false)).await;
}

#[tokio::test]
async fn budget_persistence_stop_saved_result_waits_for_actor_append_ack() {
    Box::pin(qualify(false, false, false, false, true, true)).await;
}

async fn qualify(
    cancel: bool,
    abort_driver: bool,
    lose_actor: bool,
    abort_phase: bool,
    stop_issued: bool,
    saved_stop: bool,
) {
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let path = root.0.as_ref().unwrap().clone();
    let transcript = service.agent_transcript_store().unwrap().clone();
    service.set_config_root(path.clone());
    let primary = stop_issued.then(|| {
        // Keep archive retention from masking the issued SQLite pin.
        if !saved_stop {
            service.set_storeless_turn_history_for_tests(dispatch.turn.turn_id.clone());
        }
        service
            .session()
            .clients()
            .iter()
            .find(|client| service.session().is_attached_primary(&client.id))
            .unwrap()
            .id
            .clone()
    });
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
        let memory_contention = saved_stop.then(|| {
            let (contended, observed) = tokio::sync::oneshot::channel();
            let (resume, release) = std::sync::mpsc::channel();
            original.issuance.gate_memory_contention_for_tests(
                crate::storage::memory::MemoryContentionGate { contended, release },
            );
            (observed, resume)
        });
        let (memory_contended, resume_memory) = match memory_contention {
            Some((observed, resume)) => (Some(observed), Some(resume)),
            None => (None, None),
        };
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
        if stop_issued {
            writer.watch_provider_phase_offers_for_tests(original.turn.turn_id.clone());
        }
        let saved_ack = saved_stop
            .then(|| writer.hold_saved_sqlite_ack_for_tests(original.turn.turn_id.clone()));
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
            #[cfg(target_os = "linux")]
            if abort_driver {
                writer.abort_driver_for_tests();
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(20), writer.retire())
                    .await
                    .is_err(),
                "driver retirement must wait for its original reserved query"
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
        let executor_lock = (lose_actor || abort_phase || stop_issued).then(|| {
            let lock = rusqlite::Connection::open(path.join("memory.sqlite")).unwrap();
            lock.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;")
                .unwrap();
            lock
        });
        lock.execute_batch("ROLLBACK;").unwrap();
        drop(lock);
        handle.queue_runtime_side_effects(effects).await.unwrap();
        let publication = std::panic::AssertUnwindSafe(async {
            if let Some(primary) = &primary {
                let turn = &dispatch.turn.turn_id;
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !original.issuance.claimed() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("original executor must issue before Stop");
                if let Some(contended) = memory_contended {
                    tokio::time::timeout(Duration::from_secs(5), contended)
                        .await
                        .expect("original memory connection must reach the held SQLite lock")
                        .expect("original memory connection exited without observing contention");
                }
                limit(&store, &member, TokenLimit::Limited(0), TokenLimit::Unlimited).await;
                handle
                    .execute_agent_shell_command(primary.clone(), "/stop".into())
                    .await
                    .unwrap();
                assert!(!handle.agent_turn_is_running(turn).await.unwrap());
                for _ in 0..2 {
                    assert!(handle.refresh_completion_budget_activity(turn).await.unwrap());
                }
                let notice = format!(
                    "session token budget draining; root {}; original SQLite action settlement pending",
                    member.root.as_str()
                );
                let rendered = super::super::waiting::budget_notice_text(&handle).await;
                let normalized = rendered.split_whitespace().filter(|word| *word != "│")
                    .collect::<Vec<_>>().join(" ");
                assert_eq!(normalized.matches(&notice).count(), 1, "{rendered}");
                assert!(handle.sweep_parked_provider_budget_activity_for_tests(member.clone()).await.unwrap());
                handle.execute_terminal_command(primary.clone(), "list-panes".into()).await.unwrap();
                assert!(!writer.provider_phase_joined_for_tests());
                let lock = executor_lock.as_ref().unwrap();
                // The held writer transaction excludes a committed action.
                let table: i64 = lock.query_row(
                    "SELECT COUNT(*) FROM sqlite_schema WHERE name = 'memory_records'", [], |row| row.get(0),
                ).unwrap();
                assert_eq!(table, 0);
            }
            if lose_actor || abort_phase {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while original.issuance.unclaimed() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("original executor must issue before actor loss");
                assert!(!original.issuance.withdrawn());
                if abort_phase {
                    writer.abort_provider_phase_for_tests();
                }
                assert!(
                    tokio::time::timeout(Duration::from_millis(20), writer.retire())
                        .await
                        .is_err(),
                    "retirement must also wait for the original executor after phase loss"
                );
                assert_eq!(
                    handle.lifecycle_state().await.unwrap(),
                    RuntimeLifecycleState::Running
                );
            }
        })
        .catch_unwind()
        .await;
        if lose_actor {
            handle.shutdown().await.unwrap();
        }
        // Connection drop rolls back the exact fixture transaction even when
        // the preceding assertions failed. No issued writer is cancelled.
        drop(executor_lock);
        if let Some(resume) = resume_memory {
            // A failed worker may already have closed its receiver. Preserve
            // the original assertion or storage outcome in that case.
            let _ = resume.send(());
        }
        let archive = std::panic::AssertUnwindSafe(async {
            if let Some((committed, release)) = saved_ack {
                let event = tokio::time::timeout(Duration::from_secs(10), committed)
                    .await
                    .expect("saved SQLite diagnostic must reach the original writer")
                    .unwrap();
                let PersistenceEvent::TranscriptClaim {
                    claim_id,
                    attempt,
                    outcome,
                } = &event
                else {
                    panic!("expected the writer's exact transcript claim");
                };
                let PersistenceEvent::TranscriptCompleted { batch, path, .. } = outcome.as_ref()
                else {
                    panic!("expected a physically committed diagnostic");
                };
                let cid = &original.turn.conversation_id;
                assert_eq!(*path, transcript.transcript_path(cid).unwrap());
                assert_eq!(batch.entries().len(), 1);
                assert!(
                    transcript
                        .inspect(cid)
                        .unwrap()
                        .contains(&batch.entries()[0])
                );
                assert!(writer.provider_phase_joined_for_tests());
                let retained = writer.saved_sqlite_outcome_for_tests().unwrap();
                assert_eq!(retained.issuance, original.issuance);
                assert_eq!(retained.generation, original.generation);
                assert!(retained.execution_failure.is_none());
                let [(_, memory)] = retained.memory_results.as_slice() else {
                    panic!("original SQLite phase must return exactly one memory result");
                };
                assert_eq!(
                    memory.status,
                    mez_agent::ActionStatus::Succeeded,
                    "original memory write failed: {:?}",
                    memory.error.as_ref().map(|error| &error.code)
                );
                assert!(
                    handle
                        .provider_persistence_audit_probe_for_tests(retained.clone(), None)
                        .await
                        .unwrap()
                );
                let mut foreign = RuntimeEventBatch::new();
                foreign.push(RuntimeEvent::Persistence(
                    PersistenceEvent::TranscriptClaim {
                        claim_id: claim_id.checked_add(1).unwrap(),
                        attempt: attempt.clone(),
                        outcome: outcome.clone(),
                    },
                ));
                assert_eq!(
                    handle.submit_runtime_events(foreign).await.unwrap().applied,
                    0
                );
                assert!(
                    handle
                        .provider_persistence_audit_probe_for_tests(retained.clone(), None)
                        .await
                        .unwrap()
                );
                handle
                    .execute_terminal_command(primary.clone().unwrap(), "list-panes".into())
                    .await
                    .unwrap();
                release.send(()).unwrap();
                Some((event, retained))
            } else {
                None
            }
        })
        .catch_unwind()
        .await;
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
            let actual = joined.as_ref().expect("original driver must join");
            if abort_driver || abort_phase {
                let error = actual.as_ref().unwrap_err();
                assert!(error.message().contains(if abort_driver { "cancelled" } else { "phase task failed" }));
                assert_eq!(
                    writer.retire().await.unwrap_err().message(),
                    error.message()
                );
                assert!(writer.provider_phase_joined_for_tests());
            } else {
                let report = actual.as_ref().unwrap();
                assert_eq!(report.failed, 0);
                assert_eq!(
                    writer.retire().await.unwrap(),
                    *report,
                    "cached original join"
                );
            }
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
            if stop_issued {
                assert!(writer.provider_phase_joined_for_tests());
                assert_eq!(
                    writer.provider_phase_offers_for_tests(),
                    (Some(original.generation), 1),
                    "writer must receive only the original phase, including refused offers"
                );
                assert!(!path.join("issues.sqlite").exists());
                if let Ok(Some((ack, retained))) = &archive {
                    assert!(!handle.provider_persistence_audit_probe_for_tests(retained.clone(), None).await.unwrap());
                    let mut duplicate = RuntimeEventBatch::new();
                    duplicate.push(RuntimeEvent::Persistence(ack.clone()));
                    assert_eq!(handle.submit_runtime_events(duplicate).await.unwrap().applied, 0);
                    let rows = transcript.inspect(&original.turn.conversation_id).unwrap();
                    assert_eq!(rows.iter().filter(|row| row.turn_id == original.turn.turn_id
                        && row.content.starts_with("[late SQLite action result after interruption/v1]")).count(), 1);
                }
                assert!(!handle.drain_persistence_side_effects(128).await.unwrap().iter().any(|effect| matches!(effect,
                    RuntimeSideEffect::SettleAgentProviderPersistence { work }
                        if work.turn.turn_id == dispatch.turn.turn_id)));
            } else if abort_driver || abort_phase {
                // Only the admitted phase finishes. Driver loss cannot start
                // the later unissued issue phase or infer a clean full drain.
                assert!(!path.join("issues.sqlite").exists());
                if lose_actor || abort_phase {
                    let retained = writer
                        .provider_phase_outcome_for_tests()
                        .expect("issued result must survive failed publication");
                    assert_eq!(retained.turn, original.turn);
                    assert_eq!(retained.generation, original.generation);
                    assert_eq!(retained.execution, original.execution);
                    assert_eq!(retained.memory_results.len(), 1);
                    assert_eq!(
                        retained.memory_results[0].1.status,
                        mez_agent::ActionStatus::Succeeded
                    );
                    assert!(retained.issue_results.is_empty());
                    if !lose_actor {
                        assert!(handle.agent_turn_is_running(&dispatch.turn.turn_id).await.unwrap());
                        assert!(!handle.drain_persistence_side_effects(128).await.unwrap().iter().any(|effect| matches!(effect,
                            RuntimeSideEffect::SettleAgentProviderPersistence { work }
                                if work.turn.turn_id == dispatch.turn.turn_id && work.generation != original.generation)));
                    }
                } else {
                    let successor = drain_after_metadata(&handle).await;
                    assert_eq!(
                        successor
                            .iter()
                            .filter(|effect| matches!(effect,
                    RuntimeSideEffect::SettleAgentProviderPersistence { work }
                        if work.turn.turn_id == dispatch.turn.turn_id
                            && work.generation != original.generation
                            && work.issuance.unclaimed()))
                            .count(),
                        1
                    );
                }
            } else {
                let issues = rusqlite::Connection::open_with_flags(
                    path.join("issues.sqlite"),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .unwrap();
                let count: i64 = issues
                    .query_row("SELECT COUNT(*) FROM issues", [], |row| row.get(0))
                    .unwrap();
                assert_eq!(count, 1, "one original issue effect");
            }
            assert!(
                crate::host::async_runtime::side_effects::settle_agent_provider_persistence(
                    original
                )
                .await
                .unwrap()
                .is_none(),
                "duplicate original descriptor must be inert"
            );
            if !lose_actor {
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
                    usize::from(!abort_driver && !abort_phase && !stop_issued),
                    "original result adoption must produce exactly one continuation"
                );
            }
        })
        .catch_unwind()
        .await;
        if !lose_actor {
            handle.shutdown().await.unwrap();
        }
        (
            exercise,
            publication,
            archive,
            checks,
            joined,
            wrapper_joined,
            writer,
        )
    };
    let ((exercise, publication, archive, checks, mut joined, wrapper_joined, writer), mut exit) =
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
    // Driver failure is not a clean drain. Only a separately observed original
    // phase join permits this fixture to remove its now-unused files.
    assert!(
        (matches!(joined, Some(Ok(_)))
            || ((abort_driver || abort_phase)
                && joined.is_some()
                && writer.provider_phase_joined_for_tests()))
            && wrapper_joined,
        "original retirement unproven; retain {}",
        path.display()
    );
    drop((writer, handle, dispatch, store));
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
    if let Err(panic) = publication {
        std::panic::resume_unwind(panic);
    }
    if let Err(panic) = archive {
        std::panic::resume_unwind(panic);
    }
    if let Err(panic) = checks {
        std::panic::resume_unwind(panic);
    }
}
