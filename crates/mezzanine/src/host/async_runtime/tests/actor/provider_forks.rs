//! Provider fork-history worker ownership and phase-ordering regressions.
//!
//! A held archive lock must delay only the captured read. Spawn application
//! and later issue writes remain actor-owned and fenced by separate leases.

use super::super::*;
use crate::host::async_runtime::AsyncRuntimeSessionHandle;

/// Generation fencing must not renew the original persistence time allowance.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_fork_persistence_deadline_survives_phase_change() {
    persistence_deadline_after_fork(false, DeadlineFixtureFault::None).await;
}

/// A timer retained in the actor lane must already be due when finally offered.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_fork_persistence_deadline_survives_delayed_timer_offer() {
    persistence_deadline_after_fork(true, DeadlineFixtureFault::None).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeadlineFixtureFault {
    None,
    ForkObserverPanic,
    TimerObserverPanic,
    ElapsedBeforeContinuation,
}

/// Late read completion cannot offer a new writer ahead of an overdue timer.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_fork_persistence_deadline_refuses_already_expired_continuation() {
    persistence_deadline_after_fork(false, DeadlineFixtureFault::ElapsedBeforeContinuation).await;
}

/// The cleanup observer must own and join the original tasks after client unwind.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_fork_persistence_deadline_fixture_joins_after_client_panic() {
    for fault in [
        DeadlineFixtureFault::ForkObserverPanic,
        DeadlineFixtureFault::TimerObserverPanic,
    ] {
        persistence_deadline_after_fork(false, fault).await;
    }
}

async fn persistence_deadline_after_fork(delay_offer: bool, fault: DeadlineFixtureFault) {
    let root = std::env::temp_dir().join(format!(
        "mez-fork-deadline-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    std::fs::create_dir(&root).unwrap();
    struct RetainedRoot(Option<std::path::PathBuf>);
    impl Drop for RetainedRoot {
        fn drop(&mut self) {
            if let Some(root) = &self.0 {
                eprintln!("fork deadline fixture retained: {}", root.display());
            }
        }
    }
    let mut retained = RetainedRoot(Some(root.clone()));
    let store = AgentTranscriptStore::new(root.join("transcripts"));
    let mut service = test_service();
    service.set_config_root(root.clone());
    service.set_agent_transcript_store(store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    store
        .append(&mez_agent::TranscriptEntry {
            conversation_id: conversation,
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::TranscriptRole::User,
            turn_id: "prior-turn".into(),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: "original parent history".into(),
        })
        .unwrap();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "fork and record an issue")
        .unwrap();
    let task = service.pending_agent_provider_tasks()[0].clone();
    let turn = service
        .agent_turn_ledger()
        .turn(&task.turn_id)
        .unwrap()
        .clone();
    let execution = fork_issue_execution(&task, &turn);
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let history = actor.retain_history_workers_for_tests();
    let client_handle = handle.clone();
    let paused = StdArc::new(std::sync::atomic::AtomicBool::new(false));
    let client_paused = paused.clone();
    // Keep the actual handles outside the client panic boundary. Borrowing a
    // join never removes its handle until the result has been observed.
    let fork_worker = StdArc::new(tokio::sync::Mutex::new(None));
    let client_fork_worker = fork_worker.clone();
    let timer_worker = StdArc::new(tokio::sync::Mutex::new(None));
    let client_timer_worker = timer_worker.clone();
    let fork_entered = StdArc::new(tokio::sync::Notify::new());
    let (release_fork, fork_release) = std::sync::mpsc::sync_channel(1);
    // This original handle stays outside the client panic boundary.
    let clock = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let client = tokio::spawn(async move {
        super::super::actor_fixture::settle_startup_retention(&client_handle).await;
        client_handle
            .record_claimed_agent_provider_task_for_tests(task.turn_id.clone(), 1)
            .await
            .unwrap();
        tokio::time::pause();
        client_paused.store(true, std::sync::atomic::Ordering::SeqCst);
        // Keep automatic clock advancement out of physical blocking I/O. Only
        // the two explicit advances below spend the captured timer allowance.
        let start = tokio::time::Instant::now();
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
            agent_id: AgentId::opaque(task.agent_id).unwrap(),
            turn_id: task.turn_id,
            claim_generation: 1,
            execution: Box::new(execution),
        }));
        assert_eq!(
            client_handle
                .submit_runtime_events(batch)
                .await
                .unwrap()
                .applied,
            1
        );
        let (first_key, original_deadline) = client_handle
            .drain_timer_side_effects(64)
            .await
            .unwrap()
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimerAt { key, deadline }
                    if key.kind == RuntimeTimerKind::ProviderPersistence =>
                {
                    Some((key, deadline))
                }
                _ => None,
            })
            .expect("first persistence deadline");
        let delay_ms = u64::try_from(
            original_deadline
                .saturating_duration_since(start)
                .as_millis(),
        )
        .unwrap();
        let work = super::super::actor_fixture::drain_after_metadata(&client_handle)
            .await
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                _ => None,
            })
            .unwrap();
        assert!(work.fork_read.is_some());
        let outcome = {
            let mut owner = client_fork_worker.lock().await;
            let entered = fork_entered.clone();
            *owner = Some(tokio::task::spawn_blocking(move || {
                if fault == DeadlineFixtureFault::ForkObserverPanic {
                    entered.notify_one();
                    fork_release.recv().unwrap();
                }
                crate::runtime::execute_agent_provider_persistence_work(*work)
            }));
            if fault == DeadlineFixtureFault::ForkObserverPanic {
                fork_entered.notified().await;
                panic!("injected fork observer panic");
            }
            let joined = owner.as_mut().unwrap().await;
            owner.take();
            joined
        }
        .unwrap()
        .unwrap();
        tokio::time::advance(Duration::from_millis(delay_ms / 4)).await;
        if fault == DeadlineFixtureFault::ElapsedBeforeContinuation {
            tokio::time::advance(
                original_deadline.saturating_duration_since(tokio::time::Instant::now())
                    + Duration::from_millis(1),
            )
            .await;
        }
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(
            AgentProviderEvent::PersistenceSettled {
                outcome: Box::new(outcome.clone()),
            },
        ));
        assert_eq!(
            client_handle
                .submit_runtime_events(batch)
                .await
                .unwrap()
                .applied,
            1
        );
        // Stale original outcomes cannot consume the new generation or time.
        let mut late = RuntimeEventBatch::new();
        late.push(RuntimeEvent::AgentProvider(
            AgentProviderEvent::PersistenceSettled {
                outcome: Box::new(outcome),
            },
        ));
        assert_eq!(
            client_handle
                .submit_runtime_events(late)
                .await
                .unwrap()
                .applied,
            0
        );
        if fault == DeadlineFixtureFault::ElapsedBeforeContinuation {
            let offered = client_handle
                .drain_persistence_side_effects(64)
                .await
                .unwrap();
            assert!(
                !offered.iter().any(|effect| matches!(
                    effect,
                    RuntimeSideEffect::SettleAgentProviderPersistence { .. }
                )),
                "already-expired continuation offered a new persistence worker"
            );
            return None;
        }
        let timers = client_handle.drain_timer_side_effects(64).await.unwrap();
        let persistence_timers = timers
            .into_iter()
            .filter(|effect| match effect {
                RuntimeSideEffect::ScheduleTimerAt { key, .. }
                | RuntimeSideEffect::CancelTimer { key } => {
                    key.kind == RuntimeTimerKind::ProviderPersistence
                }
                _ => false,
            })
            .collect::<Vec<_>>();
        assert!(persistence_timers.iter().any(|effect| matches!(effect,
            RuntimeSideEffect::CancelTimer { key } if key == &first_key)));
        assert!(persistence_timers.iter().any(|effect| matches!(effect,
            RuntimeSideEffect::ScheduleTimerAt { key, deadline } if key.generation != first_key.generation && *deadline == original_deadline)));
        // Reoffer the genuine effects unchanged; unrelated child-shell timers
        // are not an expiry oracle for this persistence-only service fixture.
        client_handle
            .queue_runtime_side_effects(persistence_timers)
            .await
            .unwrap();
        let offered = StdArc::new(tokio::sync::Notify::new());
        let timer_handle = client_handle.clone();
        let offered_notice = offered.clone();
        if delay_offer {
            tokio::time::advance(
                original_deadline.saturating_duration_since(tokio::time::Instant::now())
                    + Duration::from_secs(1),
            )
            .await;
        }
        let mut timer_owner = client_timer_worker.lock().await;
        *timer_owner = Some(tokio::spawn(async move {
            run_async_runtime_timer_side_effect_service(
                &timer_handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: if delay_offer { 1 } else { 3 },
                    drain_limit: 64,
                    ..Default::default()
                },
                0,
                move |polls, _| {
                    if polls == 1 {
                        offered_notice.notify_one();
                    }
                    false
                },
            )
            .await
        }));
        if fault == DeadlineFixtureFault::TimerObserverPanic {
            offered.notified().await;
            panic!("injected timer observer panic");
        }
        if !delay_offer {
            offered.notified().await;
            tokio::time::advance(
                original_deadline.saturating_duration_since(tokio::time::Instant::now())
                    + Duration::from_millis(1),
            )
            .await;
        }
        // Poll the genuine service at this exact clock boundary; never wait
        // until an erroneously renewed deadline could fire and hide the bug.
        let mut report = None;
        for _ in 0..128 {
            if timer_owner.as_ref().unwrap().is_finished() {
                report = Some(timer_owner.as_mut().unwrap().await);
                timer_owner.take();
                break;
            }
            tokio::task::yield_now().await;
        }
        if report.is_none() {
            timer_owner.as_ref().unwrap().abort();
            let _ = timer_owner.as_mut().unwrap().await;
            timer_owner.take();
        }
        report
    });
    let observation = async {
        let result = client.await;
        let timer_join = {
            let mut owner = timer_worker.lock().await;
            if let Some(timer) = owner.as_mut() {
                timer.abort();
                let joined = timer.await;
                owner.take();
                Some(joined)
            } else {
                None
            }
        };
        clock.abort();
        let _ = clock.await;
        if paused.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::resume();
        }
        if fault == DeadlineFixtureFault::ForkObserverPanic {
            release_fork.send(()).unwrap();
        }
        let fork_join = {
            let mut owner = fork_worker.lock().await;
            if let Some(worker) = owner.as_mut() {
                let joined = worker.await;
                owner.take();
                Some(joined)
            } else {
                None
            }
        };
        handle.shutdown().await.unwrap();
        (result, fork_join, timer_join)
    };
    let (result, mut exit) = tokio::join!(observation, actor.run());
    tokio::time::timeout(Duration::from_secs(30), history.join())
        .await
        .unwrap()
        .unwrap();
    let issue_count: i64 = if root.join("issues.sqlite").exists() {
        let connection = rusqlite::Connection::open_with_flags(
            root.join("issues.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        connection
            .query_row("SELECT COUNT(*) FROM issues", [], |row| row.get(0))
            .unwrap()
    } else {
        0
    };
    let pending = exit
        .service
        .agent_provider_persistence_progress_turn_ids()
        .next()
        .is_some();
    exit.service.terminate_all_pane_processes().unwrap();
    drop(exit);
    drop(store);
    std::fs::remove_dir_all(&root).unwrap();
    assert!(!root.exists());
    retained.0 = None;
    let (result, fork_join, timer_join) = result;
    assert_eq!(
        issue_count, 0,
        "unissued issue work cannot run during deadline expiry"
    );
    if fault == DeadlineFixtureFault::ElapsedBeforeContinuation {
        assert!(fork_join.is_none() && timer_join.is_none());
        assert!(result.unwrap().is_none());
        assert!(!pending, "expired continuation retained its generation");
        return;
    }
    if fault != DeadlineFixtureFault::None {
        assert!(result.is_err_and(|error| error.is_panic()));
        if fault == DeadlineFixtureFault::ForkObserverPanic {
            fork_join.unwrap().unwrap().unwrap();
            assert!(timer_join.is_none());
        } else {
            assert!(fork_join.is_none());
            assert!(timer_join.unwrap().is_err_and(|error| error.is_cancelled()));
        }
        return;
    }
    assert!(fork_join.is_none() && timer_join.is_none());
    let report = result.unwrap().map(|joined| joined.unwrap().unwrap());
    assert!(
        report.is_some_and(|report| report.fired == 1 && report.applied_events == 1),
        "original deadline was renewed across continuation or timer delivery"
    );
    assert!(
        !pending,
        "the expired queued continuation must lose only its generation"
    );
}

/// A MAAP fork completion must leave the actor responsive while its archive
/// read waits, then allocate a child before admitting the later issue phase.
/// Replaying the old worker outcome must not allocate another child or issue.
/// An earlier discovery result travels with the owned post-ingestion
/// continuation, even though its MAAP position is after the deferred actions.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_maap_fork_history_lock_preserves_phase_order() {
    let root = std::env::temp_dir().join(format!(
        "mez-maap-fork-lock-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.join("transcripts"));
    let mut service = test_service();
    service.set_config_root(root.clone());
    service.set_agent_transcript_store(store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    store
        .append(&mez_agent::TranscriptEntry {
            conversation_id: conversation.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::TranscriptRole::User,
            turn_id: "prior-turn".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "prior parent row".to_string(),
        })
        .unwrap();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "fork and record an issue")
        .unwrap();
    let task = service.pending_agent_provider_tasks()[0].clone();
    let turn = service
        .agent_turn_ledger()
        .turn(&task.turn_id)
        .unwrap()
        .clone();
    let mut execution = fork_issue_execution(&task, &turn);
    let discovery = mez_agent::AgentAction {
        id: "before-fork-discovery".into(),
        payload: mez_agent::AgentActionPayload::ListAgents {
            agent_type: None,
            scope: None,
        },
    };
    execution
        .action_results
        .push(mez_agent::ActionResult::running(
            &turn,
            &discovery,
            Vec::new(),
            None,
        ));
    execution
        .response
        .action_batch
        .as_mut()
        .unwrap()
        .actions
        .push(discovery);
    let started = StdArc::new(tokio::sync::Notify::new());
    service.set_fork_history_started_for_tests(started.clone());
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(
            store
                .root()
                .join(".conversation-locks")
                .join(format!("{conversation}.lock")),
        )
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        super::super::actor_fixture::settle_startup_retention(&handle).await;
        super::super::actor_fixture::drain_after_metadata(&handle).await;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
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
        let report =
            tokio::time::timeout(Duration::from_secs(2), handle.submit_runtime_events(batch))
                .await
                .expect("MAAP completion must not read the locked archive on actor")
                .unwrap();
        assert_eq!(report.applied, 1);
        let first_lease = handle
            .drain_timer_side_effects(64)
            .await
            .unwrap()
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimerAt { key, .. }
                    if key.kind == RuntimeTimerKind::ProviderPersistence =>
                {
                    Some(key)
                }
                _ => None,
            })
            .expect("fork read needs its own lease");
        // Completion may queue presentation writes ahead of the read. Settle
        // them before holding the lock for the reader's contention check.
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::Unlock).unwrap();
        let work = super::super::actor_fixture::drain_after_metadata(&handle)
            .await
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                _ => None,
            })
            .expect("completion must queue a fork-only phase");
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
        assert!(work.fork_read.is_some());
        let original_request = work.execution.request.clone();
        let original_response = work.execution.response.clone();
        let original_profile = work.model_profile.clone();
        let original_provider = work.provider_id.clone();
        let original_observations = work.settled_action_results_before_persistence.clone();
        assert_eq!(original_observations.len(), 1);
        assert_eq!(original_observations[0], work.execution.action_results[2]);
        assert_eq!(
            original_observations[0].status,
            mez_agent::ActionStatus::Succeeded
        );
        let worker = tokio::task::spawn_blocking(move || {
            crate::runtime::execute_agent_provider_persistence_work(*work)
        });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), handle.lifecycle_state())
                .await
                .unwrap()
                .unwrap(),
            RuntimeLifecycleState::Running
        );
        assert!(
            !worker.is_finished(),
            "fork reader must wait for the held archive lock"
        );
        assert!(
            !root.join("issues.sqlite").exists(),
            "issue writes cannot precede spawn settlement"
        );
        drop(lock);
        let outcome = tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(outcome.memory_results.is_empty());
        assert!(outcome.issue_results.is_empty());
        assert!(
            outcome
                .fork_snapshot
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .entries
                .iter()
                .any(|row| row.content == "prior parent row")
        );
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(
            AgentProviderEvent::PersistenceSettled {
                outcome: Box::new(outcome.clone()),
            },
        ));
        assert_eq!(
            handle.submit_runtime_events(batch).await.unwrap().applied,
            1
        );
        let timers = handle.drain_timer_side_effects(64).await.unwrap();
        assert!(timers.iter().any(
            |effect| matches!(effect, RuntimeSideEffect::CancelTimer { key } if key == &first_lease)
        ));
        let second_lease = timers
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimerAt { key, .. }
                    if key.kind == RuntimeTimerKind::ProviderPersistence =>
                {
                    Some(key)
                }
                _ => None,
            })
            .expect("later issue phase needs a fresh generation on the original deadline");
        assert_ne!(second_lease.generation, first_lease.generation);
        let mut late = RuntimeEventBatch::new();
        late.push(RuntimeEvent::AgentProvider(
            AgentProviderEvent::PersistenceSettled {
                outcome: Box::new(outcome),
            },
        ));
        assert_eq!(handle.submit_runtime_events(late).await.unwrap().applied, 0);
        assert!(
            handle
                .drain_timer_side_effects(64)
                .await
                .unwrap()
                .is_empty(),
            "stale outcomes must not renew or cancel any settlement lease"
        );
        let work = super::super::actor_fixture::drain_after_metadata(&handle)
            .await
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                _ => None,
            })
            .expect("spawn must resume into the issue phase");
        assert!(work.fork_read.is_none());
        assert_eq!(work.execution.request, original_request);
        assert_eq!(work.execution.response, original_response);
        assert_eq!(work.model_profile, original_profile);
        assert_eq!(work.provider_id, original_provider);
        assert_eq!(
            work.settled_action_results_before_persistence,
            original_observations
        );
        assert_eq!(work.execution.action_results[2], original_observations[0]);
        assert_eq!(
            work.execution.action_results[0].status,
            mez_agent::ActionStatus::Running
        );
        let spawn: serde_json::Value = serde_json::from_str(
            work.execution.action_results[0]
                .structured_content_json
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(spawn["delivery_status"], "accepted");
        assert!(spawn["child_agent_id"].as_str().is_some());
        let outcome = tokio::task::spawn_blocking(move || {
            crate::runtime::execute_agent_provider_persistence_work(*work)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(outcome.issue_results.len(), 1);
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(
            AgentProviderEvent::PersistenceSettled {
                outcome: Box::new(outcome),
            },
        ));
        assert_eq!(
            handle.submit_runtime_events(batch).await.unwrap().applied,
            1
        );
        handle.shutdown().await.unwrap();
    };
    let ((), mut exit) = tokio::join!(client, actor.run());
    assert!(
        exit.service
            .agent_provider_persistence_progress_turn_ids()
            .next()
            .is_none()
    );
    let connection = rusqlite::Connection::open(root.join("issues.sqlite")).unwrap();
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM issues", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    exit.service.terminate_all_pane_processes().unwrap();
    drop(connection);
    let _ = std::fs::remove_dir_all(root);
}

/// Terminal provider bookkeeping must wait on the worker, not the actor. The
/// turn remains owned until checked history returns; only then may transcript
/// rows be admitted and terminal state settled. Duplicate outcomes are inert.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_terminal_bookkeeping_lock_preserves_ownership() {
    run_terminal_bookkeeping_lock(false, None, false, None).await;
}

/// A direct append need not change the live shell's transcript count. Its
/// route admission alone must invalidate an already returned lateral read.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_terminal_bookkeeping_rejects_late_mutation() {
    run_terminal_bookkeeping_lock(false, None, true, None).await;
}

/// Expiring a bookkeeping lease while its archive stays locked must not send
/// failure containment back through an actor-owned read of the same archive.
/// The failed turn's chronology remains queued and late old outcomes are inert.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_terminal_bookkeeping_timeout_does_not_read_archive() {
    run_terminal_bookkeeping_lock(true, None, false, None).await;
}

/// Stop must wake the ordered fallback even without a running timer service.
#[tokio::test(flavor = "current_thread")]
async fn supervised_terminal_bookkeeping_ordered_stop_interrupts_lock_wait() {
    run_terminal_bookkeeping_lock(false, Some(false), false, None).await;
}

/// Stop cancels the independent reader's lock wait even while a publisher
/// still keeps admission and the ordered writer alive.
#[tokio::test(flavor = "current_thread")]
async fn supervised_terminal_bookkeeping_reader_stop_interrupts_lock_wait() {
    run_terminal_bookkeeping_lock(false, Some(true), false, None).await;
}

/// The standalone ordered writer must not wait for admission of an append
/// behind a retention pass that only this writer can execute.
#[tokio::test(flavor = "current_thread")]
async fn ordered_terminal_bookkeeping_drains_conflicting_retention() {
    run_terminal_bookkeeping_lock(false, None, false, Some(false)).await;
}

/// The supervised ordered fallback has the same adoption boundary.
#[tokio::test(flavor = "current_thread")]
async fn supervised_ordered_terminal_bookkeeping_drains_conflicting_retention() {
    run_terminal_bookkeeping_lock(false, None, false, Some(true)).await;
}

/// The production reader bypasses a foreign write, but not the turn's own
/// transcript dependency. Both cases hold a real writer after receipt admission.
#[tokio::test(flavor = "current_thread")]
async fn supervised_terminal_bookkeeping_isolates_unrelated_transcript_write() {
    for dependent in [false, true] {
        supervised_terminal_bookkeeping_with_held_write(dependent, false).await;
    }
}

/// Losing the lateral publication must not replay its retained outcome or
/// disable the ordered writer for work the reader has never taken.
#[tokio::test(flavor = "current_thread")]
async fn terminal_bookkeeping_publication_failure_preserves_ordered_writer() {
    supervised_terminal_bookkeeping_with_held_write(false, true).await;
}

async fn supervised_terminal_bookkeeping_with_held_write(dependent: bool, fail_publication: bool) {
    use crate::host::async_runtime::build_async_persistence_side_effect_service;
    use crate::storage::transcript::TranscriptAppendBatch;

    let root = std::env::temp_dir().join(format!(
        "mez-bookkeeping-isolation-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    let store = AgentTranscriptStore::new(&root);
    let mut service = test_service();
    service.set_agent_transcript_store(store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .execute_agent_shell_command(&primary, "finish with an answer")
        .unwrap();
    if !dependent {
        let sibling = service
            .split_pane_with_process(&primary, SplitDirection::Vertical, Some("cat >/dev/null"))
            .unwrap()
            .pane_id;
        service
            .agent_shell_store_mut()
            .enter_or_resume(&sibling)
            .unwrap();
        service
            .execute_agent_shell_command(&primary, "finish the sibling turn")
            .unwrap();
    }
    let tasks = service.pending_agent_provider_tasks();
    assert_eq!(tasks.len(), if dependent { 1 } else { 2 });
    let turns = tasks
        .iter()
        .map(|task| {
            service
                .agent_turn_ledger()
                .turn(&task.turn_id)
                .unwrap()
                .clone()
        })
        .collect::<Vec<_>>();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        super::super::actor_fixture::settle_startup_retention(&handle).await;
        let cid = if dependent {
            &conversation
        } else {
            "unrelated-writer"
        };
        let row = mez_agent::TranscriptEntry {
            conversation_id: cid.to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::TranscriptRole::User,
            turn_id: "prior-turn".into(),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: "held transcript write".into(),
        };
        // The fence is per conversation on disk, but the test gate is per
        // store instance. Settlement's own receipts must not consume it.
        let writer_store = AgentTranscriptStore::new(&root);
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                store: writer_store.clone(),
                path: writer_store.transcript_path(cid).unwrap(),
                batch: TranscriptAppendBatch::owned_rows(vec![row]).unwrap(),
            }])
            .await
            .unwrap();
        if !dependent {
            // The writer takes at most 64 effects before entering the held
            // append. Leave more than one reader scan window ahead of the
            // completions even after that first writer drain.
            handle
                .queue_runtime_side_effects(
                    (0..128)
                        .map(|_| RuntimeSideEffect::Persist {
                            target: crate::runtime::PersistenceTarget::AuditLog,
                            path: root.join("unrelated-audit"),
                            bytes: vec![b'\n'],
                            mode: crate::runtime::PersistenceWriteMode::Append,
                        })
                        .collect(),
                )
                .await
                .unwrap();
        }
        let mut batch = RuntimeEventBatch::new();
        for (task, turn) in tasks.iter().zip(&turns) {
            handle
                .record_claimed_agent_provider_task_for_tests(task.turn_id.clone(), 1)
                .await
                .unwrap();
            batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: AgentId::opaque(task.agent_id.clone()).unwrap(),
                turn_id: task.turn_id.clone(),
                claim_generation: 1,
                execution: Box::new(terminal_bookkeeping_execution(task, turn)),
            }));
        }
        let applied = handle.submit_runtime_events(batch).await.unwrap().applied;
        // Both completions are already queued when the writer takes its batch.
        let (observed, entered) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel();
        writer_store.gate_next_receipt_enumeration_for_tests(observed, held);
        let writer = build_async_persistence_side_effect_service(
            "bookkeeping-test",
            handle.clone(),
            Default::default(),
        )
        .unwrap();
        let owner = writer.persistence_retirement.as_ref().unwrap();
        let publisher = owner.dependency().unwrap();
        let start_reader = owner.hold_bookkeeping_start_for_tests();
        if fail_publication {
            owner.fail_next_bookkeeping_publication_for_tests();
        }
        owner.start().unwrap();
        let writer_entered =
            tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(5)))
                .await
                .unwrap();
        // The writer already owns the held append before the reader starts.
        // Exercise normal lease acquisition here; the explicit Stop fixtures
        // separately require contended bookkeeping reads to cancel.
        start_reader.send(()).unwrap();
        writer_entered.unwrap();
        if fail_publication {
            let failed = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(turn) = owner.failed_bookkeeping_turn_for_tests() {
                        break turn;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            release.send(()).unwrap();
            let healthy = tokio::time::timeout(Duration::from_secs(5), async {
                let failed = failed
                    .as_ref()
                    .expect("reader failure must be visible while writer is held");
                let sibling = tasks.iter().find(|task| &task.turn_id != failed).unwrap();
                while handle
                    .agent_turn_is_running(&sibling.turn_id)
                    .await
                    .unwrap()
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                handle.agent_turn_is_running(failed).await.unwrap()
            })
            .await;
            drop(publisher);
            let retired = tokio::time::timeout(Duration::from_secs(5), owner.retire()).await;
            handle.shutdown().await.unwrap();
            assert_eq!(applied, tasks.len());
            assert!(healthy.unwrap(), "the original result must not be replayed");
            assert!(
                retired
                    .unwrap()
                    .unwrap_err()
                    .message()
                    .contains("injected bookkeeping publication failure")
            );
            assert_eq!(owner.independent_bookkeeping_count_for_tests(), 0);
            return;
        }
        let wait_for_turn = || async {
            for task in &tasks {
                while handle.agent_turn_is_running(&task.turn_id).await.unwrap() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        };
        let settled_while_held = tokio::time::timeout(Duration::from_secs(2), wait_for_turn())
            .await
            .is_ok();
        if !dependent && !settled_while_held {
            let mut running = Vec::new();
            for task in &tasks {
                running.push(handle.agent_turn_is_running(&task.turn_id).await.unwrap());
            }
            let queued = handle
                .inspect_queued_persistence_for_tests(256)
                .await
                .unwrap();
            let families: Vec<_> = queued
                .iter()
                .filter_map(|effect| match effect {
                    RuntimeSideEffect::PersistPresentationEntries { .. } => Some("presentation"),
                    RuntimeSideEffect::PersistAgentSessionMetadata { .. } => Some("metadata"),
                    RuntimeSideEffect::PersistTranscriptEntries { .. } => Some("transcript"),
                    RuntimeSideEffect::SettleAgentProviderPersistence { .. } => Some("bookkeeping"),
                    _ => None,
                })
                .collect();
            eprintln!(
                "held writer: running={running:?}, reader completions={}, queued families={families:?}",
                owner.independent_bookkeeping_count_for_tests()
            );
        }
        release.send(()).unwrap();
        let settled_after_release =
            tokio::time::timeout(Duration::from_secs(5), wait_for_turn()).await;
        drop(publisher);
        let report = tokio::time::timeout(Duration::from_secs(5), owner.retire()).await;
        handle.shutdown().await.unwrap();
        assert_eq!(applied, tasks.len());
        assert_eq!(settled_while_held, !dependent);
        settled_after_release.unwrap();
        let report = report.unwrap().unwrap();
        assert_eq!(report.failed, 0);
        if !dependent {
            assert_eq!(owner.independent_bookkeeping_count_for_tests(), 2);
            // Two reads, their two physical appends, and the foreign append.
            assert!(
                report.completed >= 5,
                "retirement must include reader work: {report:?}"
            );
        }
        for turn in &turns {
            assert!(
                store
                    .inspect(&turn.conversation_id)
                    .unwrap()
                    .iter()
                    .any(|row| {
                        row.role == mez_agent::TranscriptRole::Assistant
                            && row.content.contains("Checked terminal answer.")
                    })
            );
        }
    };
    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// Queues a history fence behind the checked read and drives the same writer
/// through adoption, retirement of that fence, and physical append settlement.
async fn exercise_ordered_bookkeeping_retention(
    handle: &AsyncRuntimeSessionHandle,
    store: &AgentTranscriptStore,
    conversation: &str,
    work: RuntimeSideEffect,
    supervised: bool,
) {
    assert_eq!(
        handle
            .queue_runtime_side_effects(vec![
                work,
                RuntimeSideEffect::PersistSavedSessionRetention {
                    store: store.clone(),
                    now_unix_seconds: 2,
                    protected_conversation_ids: Default::default(),
                    schedule_next: false,
                },
            ])
            .await
            .unwrap(),
        2
    );
    let report = tokio::time::timeout(Duration::from_secs(5), async {
        if supervised {
            let writer = crate::host::async_runtime::build_async_persistence_side_effect_service(
                "ordered-bookkeeping-retention",
                handle.clone(),
                Default::default(),
            )
            .unwrap();
            let owner = writer.persistence_retirement.as_ref().unwrap();
            owner.start_ordered_only_for_tests().unwrap();
            owner.retire().await
        } else {
            run_async_persistence_side_effect_service(handle, Default::default(), |_, _| true).await
        }
    })
    .await
    .expect("ordered writer must not wait on its own retention fence")
    .unwrap();
    assert_eq!(report.failed, 0);
    let rows = store.inspect(conversation).unwrap();
    assert_eq!(rows[0].content, "prior history");
    assert_eq!(
        rows.iter()
            .filter(|row| row.role == mez_agent::TranscriptRole::Assistant
                && row
                    .content
                    .lines()
                    .any(|line| line == "Checked terminal answer."))
            .count(),
        1
    );
    assert!(store.pending_append_receipts().unwrap().is_empty());
}

/// Exercises normal acceptance and deadline containment against one held lock.
async fn run_terminal_bookkeeping_lock(
    expire: bool,
    stop_reader: Option<bool>,
    late_mutation: bool,
    retention_barrier: Option<bool>,
) {
    let root = std::env::temp_dir().join(format!(
        "mez-bookkeeping-lock-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_service();
    service.set_agent_transcript_store(store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    store
        .append(&mez_agent::TranscriptEntry {
            conversation_id: conversation.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::TranscriptRole::User,
            turn_id: "prior-turn".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "prior history".to_string(),
        })
        .unwrap();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "finish with an answer")
        .unwrap();
    let task = service.pending_agent_provider_tasks()[0].clone();
    let turn = service
        .agent_turn_ledger()
        .turn(&task.turn_id)
        .unwrap()
        .clone();
    let execution = terminal_bookkeeping_execution(&task, &turn);
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(
            store
                .root()
                .join(".conversation-locks")
                .join(format!("{conversation}.lock")),
        )
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        super::super::actor_fixture::settle_startup_retention(&handle).await;
        super::super::actor_fixture::drain_after_metadata(&handle).await;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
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
            tokio::time::timeout(Duration::from_secs(2), handle.submit_runtime_events(batch))
                .await
                .expect("terminal completion must not read the locked archive on actor")
                .unwrap()
                .applied,
            1
        );
        assert!(handle.agent_turn_is_running(&task.turn_id).await.unwrap());
        // Preserve the ingress check above and the actual lock-wait check
        // below, but do not block the intervening presentation writes.
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::Unlock).unwrap();
        let effects = super::super::actor_fixture::drain_after_metadata(&handle).await;
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, RuntimeSideEffect::PersistTranscriptEntries { .. }))
        );
        let work = effects
            .into_iter()
            .find(|effect| matches!(effect, RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.bookkeeping_read.is_some()))
            .expect("terminal completion must queue checked bookkeeping");
        if let Some(supervised) = retention_barrier {
            exercise_ordered_bookkeeping_retention(
                &handle,
                &store,
                &conversation,
                work,
                supervised,
            )
            .await;
            assert!(!handle.agent_turn_is_running(&task.turn_id).await.unwrap());
            handle.shutdown().await.unwrap();
            return;
        }
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
        if let Some(independent) = stop_reader {
            handle.queue_runtime_side_effects(vec![work]).await.unwrap();
            let contention = store.observe_fork_lock_contention_for_tests(&conversation);
            let writer = crate::host::async_runtime::build_async_persistence_side_effect_service(
                "ordered-bookkeeping-stop",
                handle.clone(),
                Default::default(),
            )
            .unwrap();
            let owner = writer.persistence_retirement.as_ref().unwrap();
            let publisher = independent.then(|| owner.dependency().unwrap());
            if independent {
                owner.start().unwrap();
            } else {
                owner.start_ordered_only_for_tests().unwrap();
            }
            let observed = tokio::task::spawn_blocking(move || {
                contention.recv_timeout(Duration::from_secs(5))
            })
            .await
            .unwrap();
            owner.request_stop();
            // The phase must report cancellation with the lock still held.
            // The final drain can legitimately need this lock to persist the
            // failure and its updated active-session metadata.
            let settled = tokio::time::timeout(Duration::from_secs(3), async {
                while handle.agent_turn_is_running(&task.turn_id).await.unwrap() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            drop(lock);
            drop(publisher);
            let joined = tokio::time::timeout(Duration::from_secs(5), owner.retire()).await;
            handle.shutdown().await.unwrap();
            observed.expect("the worker must actually contend for the lock");
            settled.expect("the read must report cancellation while the lock is held");
            let report = joined
                .expect("the writer must finish draining after the lock is released")
                .unwrap();
            assert!(
                report.failed >= 1,
                "the cancelled read must not be applied as success"
            );
            return;
        }
        let RuntimeSideEffect::SettleAgentProviderPersistence { work } = work else {
            unreachable!("selected checked bookkeeping")
        };
        let work = if late_mutation {
            handle
                .queue_runtime_side_effects(vec![
                    RuntimeSideEffect::SettleAgentProviderPersistence { work },
                ])
                .await
                .unwrap();
            handle.take_provider_bookkeeping().await.unwrap()
        } else {
            Some(work)
        }
        .expect("terminal completion must queue checked bookkeeping");
        assert!(work.bookkeeping_read.is_some());
        let generation = work.generation;
        let issuance = work.issuance.clone();
        assert!(
            issuance
                .timeout_progress()
                .starts_with("stage=awaiting_worker ")
        );
        let duplicate = (*work).clone();
        let contention = store.observe_fork_lock_contention_for_tests(&conversation);
        let worker = tokio::task::spawn_blocking(move || {
            crate::runtime::execute_agent_provider_persistence_work(*work)
        });
        tokio::task::spawn_blocking(move || contention.recv_timeout(Duration::from_secs(5)))
            .await
            .unwrap()
            .expect("the executor must have claimed the work and reached the lock wait");
        let duplicate = crate::runtime::execute_agent_provider_persistence_work(duplicate).unwrap();
        assert!(duplicate.duplicate_delivery);
        assert!(
            issuance
                .timeout_progress()
                .starts_with("stage=worker_running ")
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), handle.lifecycle_state())
                .await
                .unwrap()
                .unwrap(),
            RuntimeLifecycleState::Running
        );
        assert!(!worker.is_finished());
        if expire {
            let key = handle
                .drain_timer_side_effects(64)
                .await
                .unwrap()
                .into_iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::ScheduleTimerAt { key, .. }
                        if key.kind == RuntimeTimerKind::ProviderPersistence =>
                    {
                        Some(key)
                    }
                    _ => None,
                })
                .expect("bookkeeping must have a lease");
            // Timer delivery is not expiry authority before the captured
            // monotonic deadline. Keep the real blocked worker and lock live.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(121)).await;
            let mut expired = RuntimeEventBatch::new();
            expired.push(RuntimeEvent::Timer(TimerEvent { key, now_ms: 1 }));
            assert_eq!(
                tokio::time::timeout(
                    Duration::from_secs(2),
                    handle.submit_runtime_events(expired)
                )
                .await
                .expect("timeout containment must not read the locked archive")
                .unwrap()
                .applied,
                1
            );
            assert!(!handle.agent_turn_is_running(&task.turn_id).await.unwrap());
            assert_eq!(
                handle.lifecycle_state().await.unwrap(),
                RuntimeLifecycleState::Running
            );
            tokio::time::resume();
        }
        let mut worker = worker;
        if expire {
            let joined = tokio::time::timeout(Duration::from_secs(5), &mut worker).await;
            drop(lock);
            if joined.is_err() {
                let _ = worker.await;
            }
            let error = joined
                .expect("retired bookkeeping must exit with the lock held")
                .unwrap()
                .unwrap_err();
            assert!(
                error
                    .message()
                    .contains("cancelled while waiting for the transcript lock")
            );
            let rows = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let rows = super::super::actor_fixture::drain_after_metadata(&handle)
                        .await
                        .into_iter()
                        .filter_map(|effect| match effect {
                            RuntimeSideEffect::PersistTranscriptEntries {
                                batch: entries, ..
                            } => Some(entries.entries().to_vec()),
                            _ => None,
                        })
                        .flatten()
                        .collect::<Vec<_>>();
                    if !rows.is_empty() {
                        break rows;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("captured failure chronology must be admitted after lock release");
            assert!(rows.iter().any(|row| {
                row.content
                    .contains("persistence worker result was not delivered")
                    && row.content.contains("stage=worker_running")
            }));
            let mut late = RuntimeEventBatch::new();
            late.push(RuntimeEvent::AgentProvider(
                AgentProviderEvent::PersistenceFailed {
                    turn_id: task.turn_id.clone(),
                    generation,
                    provider_id: "fixture".to_string(),
                    kind: "persistence".to_string(),
                    message: error.message().to_string(),
                },
            ));
            assert_eq!(handle.submit_runtime_events(late).await.unwrap().applied, 0);
            handle.shutdown().await.unwrap();
            return;
        }
        drop(lock);
        let outcome = tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            issuance
                .timeout_progress()
                .starts_with("stage=awaiting_actor ")
        );
        if late_mutation {
            let batch = crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                mez_agent::TranscriptEntry {
                    conversation_id: conversation.clone(),
                    sequence: 2,
                    created_at_unix_seconds: 2,
                    role: mez_agent::TranscriptRole::User,
                    turn_id: "competing-turn".into(),
                    agent_id: turn.agent_id.clone(),
                    pane_id: turn.pane_id.clone(),
                    content: "competing append".into(),
                },
            ])
            .unwrap();
            handle
                .queue_runtime_side_effects(vec![RuntimeSideEffect::PersistTranscriptEntries {
                    store: store.clone(),
                    path: store.transcript_path(&conversation).unwrap(),
                    batch,
                }])
                .await
                .unwrap();
        }
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(
            AgentProviderEvent::PersistenceSettled {
                outcome: Box::new(outcome.clone()),
            },
        ));
        assert_eq!(
            handle.submit_runtime_events(batch).await.unwrap().applied,
            1
        );
        assert!(!handle.agent_turn_is_running(&task.turn_id).await.unwrap());
        let rows = handle
            .drain_persistence_side_effects(64)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|effect| match effect {
                RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. } => {
                    Some(entries.entries().to_vec())
                }
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        assert!(!rows.is_empty());
        assert_eq!(rows.first().unwrap().sequence, 2);
        if late_mutation {
            assert_eq!(rows[0].content, "competing append");
        }
        assert_eq!(
            rows.iter()
                .filter(|row| row.role == mez_agent::TranscriptRole::Assistant
                    && row
                        .content
                        .lines()
                        .any(|line| line == "Checked terminal answer."))
                .count(),
            usize::from(!late_mutation)
        );
        let mut late = RuntimeEventBatch::new();
        late.push(RuntimeEvent::AgentProvider(
            AgentProviderEvent::PersistenceSettled {
                outcome: Box::new(outcome),
            },
        ));
        assert_eq!(handle.submit_runtime_events(late).await.unwrap().applied, 0);
        assert!(
            handle
                .drain_persistence_side_effects(64)
                .await
                .unwrap()
                .is_empty()
        );
        handle.shutdown().await.unwrap();
    };
    let ((), mut exit) = tokio::join!(client, actor.run());
    if late_mutation {
        assert_eq!(
            exit.service
                .agent_turn_ledger()
                .turn(&task.turn_id)
                .unwrap()
                .state,
            mez_agent::AgentTurnState::Failed,
        );
    }
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// Interruption chronology remains conversation-owned when `/new` replaces its
/// pane binding during a locked worker read. Neither command may block on the
/// archive, and acceptance must create a receipt for the original conversation.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_interruption_bookkeeping_survives_locked_replacement() {
    let root = std::env::temp_dir().join(format!(
        "mez-interruption-replacement-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_service();
    service.set_agent_transcript_store(store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let original = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    store
        .append(&mez_agent::TranscriptEntry {
            conversation_id: original.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::TranscriptRole::User,
            turn_id: "prior-turn".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "prior history".to_string(),
        })
        .unwrap();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "retain stopped prompt across replacement")
        .unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(
            store
                .root()
                .join(".conversation-locks")
                .join(format!("{original}.lock")),
        )
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        super::super::actor_fixture::settle_startup_retention(&handle).await;
        super::super::actor_fixture::drain_after_metadata(&handle).await;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
        let stopped = tokio::time::timeout(
            Duration::from_secs(2),
            handle.execute_agent_shell_command(primary.clone(), "/stop".to_string()),
        )
        .await
        .expect("interruption must not read the archive on actor")
        .unwrap();
        assert!(stopped.contains("state=cancelled"), "{stopped}");
        let replaced = tokio::time::timeout(
            Duration::from_secs(2),
            handle.execute_agent_shell_command(primary.clone(), "/new".to_string()),
        )
        .await
        .expect("replacement must not wait for old archive checking")
        .unwrap();
        assert!(replaced.contains("new=true"), "{replaced}");
        assert_eq!(
            handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        drop(lock);
        let rows = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let rows = super::super::actor_fixture::drain_after_metadata(&handle)
                    .await
                    .into_iter()
                    .filter_map(|effect| match effect {
                        RuntimeSideEffect::PersistTranscriptEntries { batch: entries, .. } => {
                            Some(entries.entries().to_vec())
                        }
                        _ => None,
                    })
                    .flatten()
                    .collect::<Vec<_>>();
                if !rows.is_empty() {
                    break rows;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("original interruption must enter the append lane after lock release");
        assert!(rows.iter().all(|row| row.conversation_id == original));
        assert!(rows.iter().any(|row| {
            row.content
                .contains("retain stopped prompt across replacement")
        }));
        assert!(!store.pending_append_receipts().unwrap().is_empty());
        store.append_many(&rows).unwrap();
        handle.shutdown().await.unwrap();
    };
    let ((), mut exit) = tokio::join!(client, actor.run());
    let replacement = exit.service.agent_shell_store().get("%1").unwrap();
    assert_ne!(replacement.session_id, original);
    assert_eq!(replacement.transcript_entries, 0);
    assert!(store.inspect(&original).unwrap().iter().any(|row| {
        row.content
            .contains("retain stopped prompt across replacement")
    }));
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// Captured metadata must be qualified before any SQLite action, not after an
/// earlier mutation. Faults are injected into actor-produced Work, not claimed
/// to be accepted wire input. The normal control adopts the real outcome once
/// and rejects its duplicate without replaying either write. A cloned Work must
/// also be inert, including when its result arrives before the original result.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_persistence_validates_complete_action_frame_before_writes() {
    for fault in [
        "none",
        "duplicate_work",
        "concurrent_work",
        "adoption_audit",
        "first_executor_error",
        "later_executor_error",
        "stop_before_worker",
        "missing",
        "payload",
        "duplicate_result",
        "duplicate_action",
        "owner",
        "result_agent",
        "request_owner",
        "missing_result",
        "empty_action",
        "missing_batch",
    ] {
        let root = std::env::temp_dir().join(format!(
            "mez-persistence-frame-{}-{}-{}",
            std::process::id(),
            fault,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        // Retain exact diagnostics if setup or cleanup cannot prove retirement.
        struct RetainedRoot(Option<std::path::PathBuf>);
        impl Drop for RetainedRoot {
            fn drop(&mut self) {
                if let Some(root) = &self.0 {
                    eprintln!("persistence frame fixture retained: {}", root.display());
                }
            }
        }
        let mut retained = RetainedRoot(Some(root.clone()));
        let mut service = test_service();
        service.set_config_root(root.clone());
        service.set_agent_transcript_store(AgentTranscriptStore::new(root.join("transcripts")));
        let primary = service
            .attach_primary("primary", true, Size::new(100, 30).unwrap(), 120)
            .unwrap();
        service
            .start_initial_pane_process(Some("cat >/dev/null"))
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        service
            .execute_agent_shell_command(&primary, "record two issues")
            .unwrap();
        let task = service.pending_agent_provider_tasks()[0].clone();
        let turn = service
            .agent_turn_ledger()
            .turn(&task.turn_id)
            .unwrap()
            .clone();
        let mut execution = fork_issue_execution(&task, &turn);
        let first = execution.response.action_batch.as_ref().unwrap().actions[1].clone();
        let mut second = first.clone();
        second.id = "second-issue".to_string();
        let memory = mez_agent::AgentAction {
            id: "first-memory".to_string(),
            payload: mez_agent::AgentActionPayload::MemoryStore {
                kind: "fact".to_string(),
                priority: Some(50),
                scope: Some("global".to_string()),
                keywords: vec!["fixture".to_string()],
                content: "A generated persistence-frame fixture fact.".to_string(),
                expires_in_days: Some(1),
            },
        };
        execution.request.memory_actions_enabled = true;
        let mut actions = vec![memory, first, second];
        if matches!(fault, "first_executor_error" | "later_executor_error") {
            let mut unissued = actions[2].clone();
            unissued.id = "unissued-third-issue".into();
            actions.push(unissued);
        }
        execution.action_results = actions
            .iter()
            .map(|action| mez_agent::ActionResult::running(&turn, action, Vec::new(), None))
            .collect();
        execution.response.action_batch.as_mut().unwrap().actions = actions;
        let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
            .build()
            .unwrap();
        let history_workers = actor.retain_history_workers_for_tests();
        let shutdown = handle.clone();
        let client_root = root.clone();
        let client = tokio::spawn(async move {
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
            let mut work = super::super::actor_fixture::drain_after_metadata(&handle)
                .await
                .into_iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                    _ => None,
                })
                .expect("actor must capture the ordinary issue phase");
            assert!(work.memory_enabled && work.issues_enabled && work.fork_read.is_none());
            assert_eq!(
                work.memory_store.as_ref().unwrap().path(),
                client_root.join("memory.sqlite")
            );
            if fault == "stop_before_worker" {
                // The actor already offered this exact Work, but its physical
                // worker has not started. Genuine human Stop must withdraw
                // that unissued phase, including deliveries already drained.
                handle
                    .execute_agent_shell_command(primary.clone(), "/stop".into())
                    .await
                    .unwrap();
                assert!(!handle.agent_turn_is_running(&task.turn_id).await.unwrap());
            }
            match fault {
                "first_executor_error" | "later_executor_error" => {
                    // Fault only the actor-captured executor input. Canonical
                    // wire validation already rejects this enum; this tests
                    // partial-result custody, not a wire-validation bypass.
                    let index = if fault == "first_executor_error" {
                        1
                    } else {
                        2
                    };
                    let mez_agent::AgentActionPayload::IssueAdd { kind, .. } = &mut work
                        .execution
                        .response
                        .action_batch
                        .as_mut()
                        .unwrap()
                        .actions[index]
                        .payload
                    else {
                        panic!("original issue action")
                    };
                    *kind = "invalid-internal-kind".into();
                }
                "missing" => work.execution.action_results[2].action_id = "absent".into(),
                "payload" => {
                    work.execution
                        .response
                        .action_batch
                        .as_mut()
                        .unwrap()
                        .actions[2]
                        .payload = mez_agent::AgentActionPayload::ListAgents {
                        agent_type: None,
                        scope: None,
                    }
                }
                "duplicate_result" => {
                    let duplicate = work.execution.action_results[0].clone();
                    work.execution.action_results.push(duplicate);
                }
                "duplicate_action" => {
                    let batch = work.execution.response.action_batch.as_mut().unwrap();
                    batch.actions.push(batch.actions[0].clone());
                }
                "owner" => work.execution.action_results[2].turn_id = "foreign-turn".into(),
                "result_agent" => {
                    work.execution.action_results[2].agent_id = "foreign-agent".into()
                }
                "request_owner" => work.execution.request.turn_id = "foreign-turn".into(),
                "missing_result" => {
                    work.execution.action_results.pop();
                }
                "empty_action" => work
                    .execution
                    .response
                    .action_batch
                    .as_mut()
                    .unwrap()
                    .actions[2]
                    .id
                    .clear(),
                "missing_batch" => work.execution.response.action_batch = None,
                "none" | "duplicate_work" | "concurrent_work" | "adoption_audit"
                | "stop_before_worker" => {}
                _ => unreachable!(),
            }
            let repeated_work = work.clone();
            let transport_duplicate = work.clone();
            let (outcome, duplicate) = if fault == "concurrent_work" {
                // Both original physical workers reach the same issuance cut.
                // Retain and join BOTH handles before inspecting either result.
                let barrier = StdArc::new(std::sync::Barrier::new(2));
                let other_barrier = barrier.clone();
                let first = tokio::task::spawn_blocking(move || {
                    barrier.wait();
                    crate::runtime::execute_agent_provider_persistence_work(*work)
                });
                let second = tokio::task::spawn_blocking(move || {
                    other_barrier.wait();
                    crate::runtime::execute_agent_provider_persistence_work(*repeated_work)
                });
                let (first, second) = tokio::join!(first, second);
                let first = first.unwrap().unwrap();
                let second = second.unwrap().unwrap();
                assert_ne!(first.duplicate_delivery, second.duplicate_delivery);
                if first.duplicate_delivery {
                    (Ok(second), first)
                } else {
                    (Ok(first), second)
                }
            } else {
                let outcome = tokio::task::spawn_blocking(move || {
                    crate::runtime::execute_agent_provider_persistence_work(*work)
                })
                .await
                .unwrap();
                let duplicate = tokio::task::spawn_blocking(move || {
                    crate::runtime::execute_agent_provider_persistence_work(*repeated_work)
                })
                .await
                .unwrap()
                .unwrap();
                (outcome, duplicate)
            };
            assert_eq!(duplicate.withdrawn_delivery, fault == "stop_before_worker");
            assert_eq!(duplicate.duplicate_delivery, fault != "stop_before_worker");
            assert!(duplicate.memory_results.is_empty() && duplicate.issue_results.is_empty());
            assert!(
                crate::host::async_runtime::side_effects::settle_agent_provider_persistence(
                    transport_duplicate,
                )
                .await
                .unwrap()
                .is_none(),
                "duplicate transport must return neither settlement nor failure"
            );
            {
                let mut batch = RuntimeEventBatch::new();
                batch.push(RuntimeEvent::AgentProvider(
                    AgentProviderEvent::PersistenceSettled {
                        outcome: Box::new(duplicate),
                    },
                ));
                assert_eq!(
                    handle.submit_runtime_events(batch).await.unwrap().applied,
                    0,
                    "duplicate Work consumed the original persistence generation"
                );
            }
            let mut outcome = outcome;
            if matches!(
                fault,
                "none"
                    | "duplicate_work"
                    | "concurrent_work"
                    | "first_executor_error"
                    | "later_executor_error"
            ) {
                // One worker no longer claims the whole family. Adopt each
                // real prefix before driving the next original phase; the
                // final/error outcome still owns all prior accepted evidence.
                for _ in 0..3 {
                    let current = outcome.as_ref().unwrap();
                    if current.execution_failure.is_some() {
                        break;
                    }
                    let settled = current
                        .execution
                        .action_results
                        .iter()
                        .filter(|result| result.status == mez_agent::ActionStatus::Succeeded)
                        .count()
                        + current.memory_results.len()
                        + current.issue_results.len();
                    if settled == 3 && !fault.ends_with("executor_error") {
                        break;
                    }
                    let generation = current.generation;
                    for applied in [1, 0] {
                        let mut batch = RuntimeEventBatch::new();
                        batch.push(RuntimeEvent::AgentProvider(
                            AgentProviderEvent::PersistenceSettled {
                                outcome: Box::new(current.clone()),
                            },
                        ));
                        assert_eq!(
                            handle.submit_runtime_events(batch).await.unwrap().applied,
                            applied
                        );
                    }
                    let next = super::super::actor_fixture::drain_after_metadata(&handle)
                        .await
                        .into_iter()
                        .find_map(|effect| match effect {
                            RuntimeSideEffect::SettleAgentProviderPersistence { work } => {
                                Some(work)
                            }
                            _ => None,
                        })
                        .expect("remaining original action phase");
                    assert_ne!(next.generation, generation);
                    outcome = tokio::task::spawn_blocking(move || {
                        crate::runtime::execute_agent_provider_persistence_work(*next)
                    })
                    .await
                    .unwrap();
                }
            }
            let count = if client_root.join("issues.sqlite").exists() {
                let connection =
                    rusqlite::Connection::open(client_root.join("issues.sqlite")).unwrap();
                connection
                    .query_row("SELECT COUNT(*) FROM issues", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .unwrap()
            } else {
                0
            };
            let memory_count = if client_root.join("memory.sqlite").exists() {
                let connection =
                    rusqlite::Connection::open(client_root.join("memory.sqlite")).unwrap();
                connection
                    .query_row("SELECT COUNT(*) FROM memory_records", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .unwrap()
            } else {
                0
            };
            if fault == "stop_before_worker" {
                assert_eq!(memory_count, 0, "stopped unissued phase wrote memory");
                assert_eq!(count, 0, "stopped unissued phase wrote issues");
                let outcome = outcome.unwrap();
                assert!(outcome.withdrawn_delivery && !outcome.duplicate_delivery);
                assert!(outcome.memory_results.is_empty() && outcome.issue_results.is_empty());
                let mut batch = RuntimeEventBatch::new();
                batch.push(RuntimeEvent::AgentProvider(
                    AgentProviderEvent::PersistenceSettled {
                        outcome: Box::new(outcome),
                    },
                ));
                assert_eq!(
                    handle.submit_runtime_events(batch).await.unwrap().applied,
                    0
                );
            } else if matches!(fault, "first_executor_error" | "later_executor_error") {
                let expected_issues = usize::from(fault == "later_executor_error");
                assert_eq!(memory_count, 1);
                assert_eq!(count, expected_issues as i64);
                let outcome = outcome.expect("executor error must retain earlier issued results");
                assert!(outcome.memory_results.is_empty() && outcome.issue_results.is_empty());
                assert_eq!(
                    outcome
                        .execution
                        .action_results
                        .iter()
                        .filter(|result| result.status == mez_agent::ActionStatus::Succeeded)
                        .count(),
                    expected_issues + 1
                );
                let failure = outcome.execution_failure.as_ref().unwrap();
                assert_eq!(failure.result_index, expected_issues + 1);
                assert_eq!(
                    failure.error.kind(),
                    crate::error::MezErrorKind::InvalidArgs
                );
                assert_eq!(failure.error.message(), "issue kind must be defect or task");
                assert!(!outcome.issue_records_changed);
                // No invented result for the failing or skipped candidate.
                assert!(
                    outcome.execution.action_results[expected_issues + 1..]
                        .iter()
                        .all(|result| result.status == mez_agent::ActionStatus::Running)
                );
                for applied in [1, 0] {
                    let mut batch = RuntimeEventBatch::new();
                    batch.push(RuntimeEvent::AgentProvider(
                        AgentProviderEvent::PersistenceSettled {
                            outcome: Box::new(outcome.clone()),
                        },
                    ));
                    assert_eq!(
                        handle.submit_runtime_events(batch).await.unwrap().applied,
                        applied
                    );
                    assert!(
                        handle
                            .provider_persistence_audit_probe_for_tests(outcome.clone(), None)
                            .await
                            .unwrap(),
                        "partial outcome or original cause was lost"
                    );
                }
                assert!(
                    handle
                        .drain_agent_provider_dispatch_side_effects(64)
                        .await
                        .unwrap()
                        .is_empty(),
                    "partial failure admitted another inference"
                );
                assert!(
                    !handle
                        .drain_persistence_side_effects(64)
                        .await
                        .unwrap()
                        .iter()
                        .any(|effect| matches!(
                            effect,
                            RuntimeSideEffect::SettleAgentProviderPersistence { .. }
                        )),
                    "partial failure reissued unexecuted candidates"
                );
                let connection = client_root.join("issues.sqlite").exists().then(|| {
                    rusqlite::Connection::open_with_flags(
                        client_root.join("issues.sqlite"),
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                    )
                    .unwrap()
                });
                let after = connection
                    .as_ref()
                    .map(|connection| {
                        connection
                            .query_row("SELECT COUNT(*) FROM issues", [], |row| {
                                row.get::<_, i64>(0)
                            })
                            .unwrap()
                    })
                    .unwrap_or(0);
                assert_eq!(after, count);
            } else if matches!(
                fault,
                "none" | "duplicate_work" | "concurrent_work" | "adoption_audit"
            ) {
                let outcome = outcome.unwrap();
                let audit_failure = fault == "adoption_audit";
                assert_eq!(outcome.issue_results.len(), usize::from(!audit_failure));
                assert_eq!(outcome.memory_results.len(), usize::from(audit_failure));
                assert_eq!(memory_count, 1);
                assert_eq!(count, if audit_failure { 0 } else { 2 });
                // The real stores have already committed. Only now change the
                // audit writer: its actual policy refusal occurs during actor
                // adoption, before the first memory result is assigned.
                if fault == "adoption_audit" {
                    assert!(
                        !handle
                            .provider_persistence_audit_probe_for_tests(
                                outcome.clone(),
                                Some(client_root.join("audit/events.jsonl")),
                            )
                            .await
                            .unwrap()
                    );
                }
                for (index, applied) in [1, 0].into_iter().enumerate() {
                    let mut batch = RuntimeEventBatch::new();
                    batch.push(RuntimeEvent::AgentProvider(
                        AgentProviderEvent::PersistenceSettled {
                            outcome: Box::new(outcome.clone()),
                        },
                    ));
                    assert_eq!(
                        handle.submit_runtime_events(batch).await.unwrap().applied,
                        applied,
                        "outcome adoption {index} must not repeat physical actions"
                    );
                }
                if fault == "adoption_audit" {
                    assert!(
                        handle
                            .provider_persistence_audit_probe_for_tests(outcome.clone(), None,)
                            .await
                            .unwrap(),
                        "post-write adoption refusal lost original issued results"
                    );
                }
                for (file, sql, expected) in [
                    ("memory.sqlite", "SELECT COUNT(*) FROM memory_records", 1),
                    (
                        "issues.sqlite",
                        "SELECT COUNT(*) FROM issues",
                        if audit_failure { 0 } else { 2 },
                    ),
                ] {
                    if audit_failure && file == "issues.sqlite" {
                        assert!(
                            !client_root.join(file).exists(),
                            "audit refusal issued a later action"
                        );
                        continue;
                    }
                    let connection = rusqlite::Connection::open(client_root.join(file)).unwrap();
                    let count = connection
                        .query_row(sql, [], |row| row.get::<_, i64>(0))
                        .unwrap();
                    assert_eq!(count, expected, "adoption replayed {file} writes");
                }
            } else {
                assert_eq!(
                    count, 0,
                    "{fault}: malformed captured frame committed an earlier action"
                );
                assert_eq!(
                    memory_count, 0,
                    "{fault}: malformed frame committed a memory action"
                );
                assert!(outcome.is_err(), "{fault}: malformed frame was not refused");
            }
            assert_eq!(
                handle.lifecycle_state().await.unwrap(),
                RuntimeLifecycleState::Running
            );
        });
        let (result, mut exit) = tokio::join!(
            async {
                let result = client.await;
                shutdown.shutdown().await.unwrap();
                result
            },
            actor.run()
        );
        // Actor shutdown closes ingress but does not join a receipt writer
        // already running off actor, including a receipt produced by Stop.
        let history_result =
            tokio::time::timeout(Duration::from_secs(10), history_workers.join()).await;
        exit.service.terminate_all_pane_processes().unwrap();
        drop(exit);
        history_result
            .expect("original history workers must retire before removing the fixture root")
            .unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(!root.exists());
        retained.0 = None;
        // Re-raise only after the actor, workers, processes and exact root retire.
        result.unwrap();
    }
}

/// Builds a provider execution with a fork before a durable issue action.
fn terminal_bookkeeping_execution(
    task: &crate::runtime::RuntimeAgentProviderTask,
    turn: &mez_agent::AgentTurnRecord,
) -> mez_agent::AgentTurnExecution {
    let mut execution = fork_issue_execution(task, turn);
    let text = "Checked terminal answer.".to_string();
    let action = mez_agent::AgentAction {
        id: "answer".into(),
        payload: mez_agent::AgentActionPayload::Say {
            status: mez_agent::SayStatus::Final,
            text: text.clone(),
            content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.into(),
        },
    };
    execution.response.action_batch.as_mut().unwrap().actions = vec![action.clone()];
    execution.action_results = vec![mez_agent::ActionResult::succeeded(
        turn,
        &action,
        vec![text],
        None,
    )];
    execution.final_turn = true;
    execution.terminal_state = mez_agent::AgentTurnState::Completed;
    execution
}

pub(super) fn fork_issue_execution(
    task: &crate::runtime::RuntimeAgentProviderTask,
    turn: &mez_agent::AgentTurnRecord,
) -> mez_agent::AgentTurnExecution {
    let actions = vec![
        mez_agent::AgentAction {
            id: "fork".to_string(),
            payload: mez_agent::AgentActionPayload::SpawnAgent {
                role: "explorer".to_string(),
                placement: "new-window".to_string(),
                cooperation_mode: "explore-only".to_string(),
                read_scopes: None,
                write_scopes: None,
                session_mode: Some(mez_agent::SubagentSessionMode::Fork),
                size: None,
                reasoning_effort: None,
                lifetime: mez_agent::SubagentLifetime::Task,
                objective: None,
                task_prompt: "inspect inherited work".to_string(),
            },
        },
        mez_agent::AgentAction {
            id: "issue".to_string(),
            payload: mez_agent::AgentActionPayload::IssueAdd {
                kind: "task".to_string(),
                state: None,
                priority: None,
                title: "after fork".to_string(),
                body: None,
                notes: None,
                depends_on: Vec::new(),
            },
        },
    ];
    mez_agent::AgentTurnExecution {
        request: mez_agent::ModelRequest {
            provider: task.model_profile.provider.clone(),
            model: task.model_profile.model.clone(),
            model_capabilities: Default::default(),
            max_input_tokens: None,
            reasoning_effort: task
                .model_profile
                .provider_options
                .get("reasoning_effort")
                .cloned()
                .or_else(|| task.model_profile.reasoning_profile.clone()),
            thinking_enabled: task.model_profile.thinking_enabled(),
            latency_preference: task.model_profile.latency_preference.clone(),
            prompt_cache_retention: task
                .model_profile
                .provider_options
                .get("prompt_cache_retention")
                .cloned(),
            max_output_tokens: task.model_profile.max_output_tokens(),
            temperature: None,
            stop: None,
            prompt_cache_session_id: None,
            prompt_cache_lineage_id: None,
            turn_id: turn.turn_id.clone(),
            agent_id: turn.agent_id.clone(),
            available_mcp_tools: Vec::new(),
            memory_actions_enabled: false,
            issue_actions_enabled: true,
            interaction_kind: mez_agent::ModelInteractionKind::ActionExecution,
            allowed_actions: mez_agent::AllowedActionSet::all_enabled(),
            messages: vec![mez_agent::ModelMessage {
                role: mez_agent::ModelMessageRole::User,
                source: mez_agent::ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                content: "fork and record an issue".to_string(),
            }]
            .into(),
        },
        response: mez_agent::ModelResponse {
            provider: task.model_profile.provider.clone(),
            model: task.model_profile.model.clone(),
            raw_text: "fork and issue".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "inherit history before recording issue".to_string(),
                actions: actions.clone(),
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: actions
            .iter()
            .map(|action| mez_agent::ActionResult::running(turn, action, Vec::new(), None))
            .collect(),
        final_turn: false,
        terminal_state: mez_agent::AgentTurnState::Running,
    }
}
