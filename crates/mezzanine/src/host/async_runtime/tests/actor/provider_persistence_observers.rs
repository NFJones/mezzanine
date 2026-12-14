//! Cancellation of a service wrapper is not cancellation of its actual ordered
//! writer. Qualify that existing production owner with a genuinely issued memory
//! executor, not a fabricated completed result or an unstarted persistence item.

use super::super::*;
use futures_util::FutureExt;

type Writer = crate::host::async_runtime::persistence_retirement::PersistenceServiceRetirement;
type Report = crate::host::async_runtime::side_effects::AsyncPersistenceSideEffectServiceReport;
type WrapperResult = std::result::Result<
    crate::error::Result<crate::host::async_runtime::AsyncRuntimeServiceExit>,
    tokio::task::JoinError,
>;

struct Observation {
    driver: Option<crate::error::Result<Report>>,
    wrapper: Option<WrapperResult>,
}

/// An expired observation leaves the original driver installed. Only the
/// observer wrapper is aborted; its bounded join is NOT driver-retirement proof.
async fn observe_retirement(
    writer: &Writer,
    wrapper: &mut Option<
        tokio::task::JoinHandle<
            crate::error::Result<crate::host::async_runtime::AsyncRuntimeServiceExit>,
        >,
    >,
    allowance: Duration,
) -> Observation {
    let driver = tokio::time::timeout(allowance, writer.retire()).await.ok();
    if driver.is_none()
        && let Some(task) = wrapper.as_ref()
    {
        task.abort();
    }
    let observed = match wrapper.as_mut() {
        Some(task) => tokio::time::timeout(allowance, task).await.ok(),
        None => None,
    };
    if observed.is_some() {
        wrapper.take();
    }
    Observation {
        driver,
        wrapper: observed,
    }
}

/// A failed/timed-out driver or unobserved wrapper cannot authorize deletion.
/// The caller has separately joined history and terminated the original pane.
fn remove_joined_root(
    root: &std::path::Path,
    driver: Option<&crate::error::Result<Report>>,
    wrapper_joined: bool,
) -> std::io::Result<bool> {
    if !matches!(driver, Some(Ok(_))) || !wrapper_joined {
        return Ok(false);
    }
    std::fs::remove_dir_all(root)?;
    assert!(!root.exists());
    Ok(true)
}

#[tokio::test(flavor = "current_thread")]
async fn async_actor_persistence_observer_cancellation_keeps_original_executor() {
    for cancel in [false, true] {
        qualify(cancel).await;
    }
}

async fn qualify(cancel: bool) {
    let root = std::env::temp_dir().join(format!(
        "mez-persistence-observer-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    std::fs::create_dir(&root).unwrap();
    struct RetainedRoot(Option<std::path::PathBuf>);
    impl Drop for RetainedRoot {
        fn drop(&mut self) {
            if let Some(root) = &self.0 {
                eprintln!("persistence observer fixture retained: {}", root.display());
            }
        }
    }
    let mut retained = RetainedRoot(Some(root.clone()));
    let mut service = test_service();
    service.set_config_root(root.clone());
    service.set_agent_transcript_store(AgentTranscriptStore::new(root.join("transcripts")));
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "observe original writer")
        .unwrap();
    let task = service.pending_agent_provider_tasks()[0].clone();
    let turn = service
        .agent_turn_ledger()
        .turn(&task.turn_id)
        .unwrap()
        .clone();
    let mut execution = super::provider_forks::fork_issue_execution(&task, &turn);
    let action = mez_agent::AgentAction {
        id: "original-memory".into(),
        payload: mez_agent::AgentActionPayload::MemoryStore {
            kind: "fact".into(),
            priority: None,
            scope: Some("global".into()),
            keywords: Vec::new(),
            content: "Generated observer fixture fact".into(),
            expires_in_days: Some(1),
        },
    };
    execution.request.memory_actions_enabled = true;
    execution.action_results = vec![mez_agent::ActionResult::running(
        &turn,
        &action,
        Vec::new(),
        None,
    )];
    execution.response.action_batch.as_mut().unwrap().actions = vec![action];
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let history = actor.retain_history_workers_for_tests();
    let shutdown = handle.clone();
    let owned_root = root.clone();
    let client = tokio::spawn(async move {
        super::super::actor_fixture::settle_startup_retention(&handle).await;
        handle
            .record_claimed_agent_provider_task_for_tests(task.turn_id.clone(), 1)
            .await
            .unwrap();
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
            agent_id: AgentId::opaque(task.agent_id.clone()).unwrap(),
            turn_id: task.turn_id.clone(),
            claim_generation: 1,
            execution: Box::new(execution),
        }));
        assert_eq!(
            handle.submit_runtime_events(batch).await.unwrap().applied,
            1
        );
        let effects = super::super::actor_fixture::drain_after_metadata(&handle).await;
        let original = effects
            .iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work.clone()),
                _ => None,
            })
            .expect("original actor-produced work");
        let path = original.memory_store.as_ref().unwrap().path().to_path_buf();
        // Reoffer only the SAME drained effects. This is test observation of the
        // original issuance, not a new generation or a fresh executor grant.
        handle.queue_runtime_side_effects(effects).await.unwrap();
        let writer =
            crate::host::async_runtime::persistence_retirement::PersistenceServiceRetirement::new(
                handle.clone(),
                Default::default(),
            );
        let dependency = writer.dependency().unwrap();
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;")
            .unwrap();
        let observed = writer.clone();
        let mut wrapper = Some(tokio::spawn(async move { observed.run_wrapper().await }));
        let mut wrapper_result = None;
        let exercise = std::panic::AssertUnwindSafe(async {
            tokio::time::timeout(Duration::from_secs(8), async {
                while original.issuance.unclaimed() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("actual executor must consume original issuance");
            assert!(!original.issuance.withdrawn());
            assert!(
                !wrapper.as_ref().unwrap().is_finished(),
                "SQLite still owns the write lock"
            );
            assert_eq!(
                handle.lifecycle_state().await.unwrap(),
                RuntimeLifecycleState::Running
            );
            if cancel {
                // Exercise the SAME timeout/cleanup path while both SQLite and
                // the publisher dependency still belong to this fixture.
                let timed =
                    observe_retirement(&writer, &mut wrapper, Duration::from_millis(20)).await;
                assert!(timed.driver.is_none());
                wrapper_result = timed.wrapper;
                assert!(
                    wrapper.is_none(),
                    "cancelled wrapper must join within the bound"
                );
                assert!(!remove_joined_root(&owned_root, timed.driver.as_ref(), true).unwrap());
                assert!(
                    owned_root.is_dir() && path.is_file(),
                    "timeout must retain original files"
                );
            }
            // This may await the wrapper's state-mutex borrow, not necessarily
            // poll the child handle. It is only dropped-observer survival.
            assert!(writer.retire().now_or_never().is_none());
        })
        .catch_unwind()
        .await;
        // Always release actual SQLite ownership before joining, including a
        // caught test assertion. Never unlink a database used by the executor.
        lock.execute_batch("ROLLBACK;").unwrap();
        drop(lock);
        drop(dependency);
        let observation = observe_retirement(&writer, &mut wrapper, Duration::from_secs(10)).await;
        let actual = observation.driver;
        wrapper_result = wrapper_result.or(observation.wrapper);
        let driver_proof = actual.clone();
        let checks = std::panic::AssertUnwindSafe(async {
            let report = actual.expect("original driver must join").unwrap();
            assert_eq!(report.failed, 0);
            assert!(report.completed >= 1);
            assert_eq!(writer.retire().await.unwrap(), report, "cached actual join");
            let wrapper_result = wrapper_result.expect("wrapper must be observed within its bound");
            if cancel {
                assert!(wrapper_result.unwrap_err().is_cancelled());
            } else {
                wrapper_result.unwrap().unwrap();
            }
            let db = rusqlite::Connection::open_with_flags(
                &path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let count: i64 = db
                .query_row("SELECT COUNT(*) FROM memory_records", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 1, "one original SQLite mutation");
            assert!(
                crate::host::async_runtime::side_effects::settle_agent_provider_persistence(
                    original
                )
                .await
                .unwrap()
                .is_none()
            );
            assert_eq!(
                handle
                    .drain_agent_provider_dispatch_side_effects(64)
                    .await
                    .unwrap()
                    .len(),
                1,
                "one continuation requires adoption of the original executor result"
            );
        })
        .catch_unwind()
        .await;
        handle.shutdown().await.unwrap();
        (exercise, checks, driver_proof, wrapper.is_none(), writer)
    });
    let (result, mut exit) = tokio::join!(
        async {
            let result = client.await;
            if result.is_err() {
                let _ = shutdown.shutdown().await;
            }
            result
        },
        actor.run()
    );
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    exit.service.terminate_all_pane_processes().unwrap();
    drop(exit);
    joined.expect("original history must join").unwrap();
    let (exercise, checks, mut driver_proof, wrapper_joined, writer) = result.unwrap();
    if driver_proof.is_none() {
        // One bounded observation of the SAME owner after actor shutdown. No
        // driver recreation or uncertain effect retry is allowed here.
        driver_proof = tokio::time::timeout(Duration::from_secs(10), writer.retire())
            .await
            .ok();
    }
    let removed = remove_joined_root(&root, driver_proof.as_ref(), wrapper_joined).unwrap();
    if removed {
        retained.0 = None;
    }
    assert!(
        removed,
        "original driver retirement unproven; retain the exact fixture root"
    );
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
    if let Err(panic) = checks {
        std::panic::resume_unwind(panic);
    }
}
