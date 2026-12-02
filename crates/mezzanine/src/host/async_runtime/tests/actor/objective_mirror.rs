//! Native/provider-free objective publication through the real actor owner.
//!
//! A separate OS-thread watchdog owns the real store lock and always releases
//! it, including on unwind. Tokio timers are not the rescue mechanism: the
//! baseline actor blocks its executor in flock, so only pre-release results
//! qualify as responsiveness evidence.

use super::super::*;
use rustix::fs::{FlockOperation, flock};
use std::time::Instant;

/// Content-free observation from the actual descriptor-owning release thread.
#[derive(Debug, Clone)]
struct MirrorLockObservation {
    /// Actual held interval before descriptor release, not a timing guarantee.
    held_for_ms: u128,
    /// Explicit fixture release, independent watchdog expiry or sender loss.
    trigger: &'static str,
}

/// Owns one actual advisory lock and an independent bounded release watchdog.
struct MirrorLockWatchdog {
    release: Option<std::sync::mpsc::SyncSender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    released: StdArc<AtomicBool>,
    /// Written only by the actual lock owner and read after joining it.
    observation: StdArc<std::sync::Mutex<Option<MirrorLockObservation>>>,
}

impl MirrorLockWatchdog {
    /// Releases on the normal test path; Drop still joins the independent owner.
    fn release_now(&self) {
        if let Some(release) = &self.release {
            let _ = release.try_send(());
        }
    }

    /// Releases and joins the exact owner, retaining only bounded phase facts.
    /// This never extends the watchdog or changes any actor/retry decision.
    fn release_and_observe(mut self) -> Option<MirrorLockObservation> {
        self.release_now();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.observation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Acquires the store's real mirror lock before starting the watchdog.
    fn hold(root: &Path) -> Self {
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(".session-objectives.json.lock"))
            .unwrap();
        flock(&lock, FlockOperation::LockExclusive).unwrap();
        let acquired = Instant::now();
        let (release, receiver) = std::sync::mpsc::sync_channel(1);
        let released = StdArc::new(AtomicBool::new(false));
        let observed = released.clone();
        let observation = StdArc::new(std::sync::Mutex::new(None));
        let recorded = observation.clone();
        let thread = std::thread::spawn(move || {
            let trigger = match receiver.recv_timeout(Duration::from_secs(3)) {
                Ok(()) => "explicit-release",
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => "watchdog-expired",
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => "sender-dropped",
            };
            let held_for_ms = acquired.elapsed().as_millis();
            // Flag before releasing the descriptor: false proves the lock is
            // still held, never a late runtime result after watchdog rescue.
            observed.store(true, Ordering::Release);
            drop(lock);
            *recorded.lock().unwrap_or_else(|error| error.into_inner()) =
                Some(MirrorLockObservation {
                    held_for_ms,
                    trigger,
                });
        });
        Self {
            release: Some(release),
            thread: Some(thread),
            released,
            observation,
        }
    }
}

impl Drop for MirrorLockWatchdog {
    /// Releases and joins without replacing the test's primary panic.
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.try_send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A completed ordinary response must publish its in-memory objective and let
/// an unrelated actor read and cancellation settle BEFORE another descriptor
/// releases the objective cache lock. The fake execution uses the actual claim
/// and result-adoption path, but creates no shell, provider, MCP or sandbox job.
#[tokio::test(flavor = "current_thread")]
async fn async_objective_mirror_lock_does_not_stall_provider_adoption_or_actor() {
    objective_mirror_actor_case(false).await;
}

/// Objective-only traffic must retry a busy real lock and converge after its
/// release through the existing persistence worker's bounded idle polls. No
/// later provider publication, user kick or runtime timer schedules the retry.
/// A physical Busy receipt can precede collection while essential persistence
/// work settles. Require that exact refusal while the lock is held and require
/// its adopted counter as well as cache convergence after explicit release.
#[tokio::test(flavor = "current_thread")]
async fn async_objective_only_cache_converges_after_busy_lock_release() {
    objective_mirror_actor_case(true).await;
}

/// Shares the exact native-free provider adoption with or without the real
/// persistence service; only the latter may execute the optional mirror job.
async fn objective_mirror_actor_case(run_service: bool) {
    let root = std::env::temp_dir().join(format!(
        "mez-objective-lock-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "objective-lock".into(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nsession_title_policy=\"objective\"\n".into(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    // Direct turn setup intentionally avoids the ordinary prompt/native path;
    // register its real pane identity before the same publication owner runs.
    service
        .ensure_runtime_message_identity(
            "agent-%1",
            mez_core::ids::PaneId::opaque("%1"),
            "agent",
            &["agent-harness"],
            1,
        )
        .unwrap();
    let turn = mez_agent::AgentTurnRecord {
        turn_id: "objective-turn".into(),
        conversation_id: conversation.clone(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        trigger: mez_agent::AgentTurnTrigger::UserPrompt,
        started_at_unix_seconds: 1,
        deadline_at_unix_millis: 0,
        policy_profile: "default".into(),
        model_profile: "default".into(),
        parent_turn_id: None,
        state: mez_agent::AgentTurnState::Running,
        cooperation_mode: None,
        initial_capability: None,
    };
    service.start_agent_turn(turn.clone()).unwrap();
    let profile = mez_agent::ModelProfile {
        provider: "openai".into(),
        model: "gpt-fixture".into(),
        model_capabilities: Default::default(),
        reasoning_profile: None,
        latency_preference: None,
        multimodal_required: false,
        provider_options: Default::default(),
        safety_tier: None,
    };
    let context = mez_agent::AgentContext::new(vec![mez_agent::ContextBlock::user_event(
        "user prompt",
        "continue native-free fixture",
    )])
    .unwrap();
    let request = crate::integrations::agent::context::assemble_model_request(
        &profile,
        mez_agent::ProviderApiCompatibility::OpenAiResponses,
        &turn,
        &context,
    )
    .unwrap();
    service
        .agent_turn_contexts_mut()
        .insert(turn.turn_id.clone(), context);
    service.set_agent_turn_model_profile(turn.turn_id.clone(), profile.clone());
    service.queue_agent_provider_task(turn.turn_id.clone());
    service.set_agent_transcript_store(store.clone());
    assert!(service.tracked_runtime_pane_process_ids().is_empty());
    let action = mez_agent::AgentAction {
        id: "say-objective".into(),
        payload: mez_agent::AgentActionPayload::Say {
            status: mez_agent::SayStatus::Progress,
            text: "fixture progress".into(),
            content_type: "text/plain; charset=utf-8".into(),
        },
    };
    let execution = mez_agent::AgentTurnExecution {
        request,
        response: mez_agent::ModelResponse {
            provider: profile.provider,
            model: profile.model,
            raw_text: r#"{"objective":"new durable objective","rationale":"fixture","actions":[]}"#
                .into(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "fixture".into(),
                actions: vec![action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: vec![mez_agent::ActionResult::succeeded(
            &turn,
            &action,
            vec!["fixture progress".into()],
            None,
        )],
        final_turn: false,
        terminal_state: mez_agent::AgentTurnState::Running,
    };
    let watchdog = MirrorLockWatchdog::hold(&root);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let stop = AtomicBool::new(false);
    let stopped = tokio::sync::Notify::new();
    let persistence = async {
        if !run_service {
            return None;
        }
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1_000,
                drain_limit: 16,
                idle_interval: Duration::from_millis(5),
            },
            |_, _| stop.load(Ordering::Acquire),
        )
        .await;
        stopped.notify_one();
        Some(report)
    };
    let client = async {
        handle
            .record_claimed_agent_provider_task_for_tests(turn.turn_id.clone(), 1)
            .await
            .unwrap();
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
            agent_id: AgentId::opaque(turn.agent_id.clone()).unwrap(),
            turn_id: turn.turn_id.clone(),
            claim_generation: 1,
            execution: Box::new(execution),
        }));
        let adoption = handle.submit_runtime_events(batch).await;
        let adopted_before_release = !watchdog.released.load(Ordering::Acquire);
        let read = handle.lifecycle_state().await;
        let read_before_release = !watchdog.released.load(Ordering::Acquire);
        let cancel = handle
            .execute_agent_shell_command(primary, "/stop".into())
            .await;
        let cancel_before_release = !watchdog.released.load(Ordering::Acquire);
        let busy_started = Instant::now();
        let mut busy_snapshot = None;
        let busy_observed = if run_service {
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let status = handle.metrics().await.unwrap().objective_mirror;
                    busy_snapshot = Some(status.clone());
                    if watchdog.released.load(Ordering::Acquire) {
                        break false;
                    }
                    if status.pending_receipt == Some("busy")
                        || (status.busy > 0 && status.pending_keys > 0)
                    {
                        break true;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or(false)
        } else {
            true
        };
        let busy_elapsed = busy_started.elapsed();
        let convergence = if run_service {
            watchdog.release_now();
            let observed = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let status = handle.metrics().await.unwrap().objective_mirror;
                    if status.busy > 0
                        && status.confirmed > 0
                        && status.pending_keys == 0
                        && status.slot_phase == "idle"
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            stop.store(true, Ordering::Release);
            stopped.notified().await;
            observed
        } else {
            Ok(())
        };
        let shutdown = handle.shutdown().await;
        (
            adoption,
            adopted_before_release,
            read,
            read_before_release,
            cancel,
            cancel_before_release,
            (busy_observed, busy_snapshot, busy_elapsed),
            convergence,
            shutdown,
        )
    };
    let (
        (
            adoption,
            adopted,
            read,
            responsive,
            cancel,
            cancelled,
            (busy_observed, busy_snapshot, busy_elapsed),
            convergence,
            shutdown,
        ),
        persistence,
        mut exit,
    ) = tokio::join!(client, persistence, actor.run());
    // Release and join before any assertions or filesystem cleanup, including
    // the baseline failure. Drop is also the unwind fallback for early errors.
    let lock_observation = watchdog
        .release_and_observe()
        .map(|observation| (observation.held_for_ms, observation.trigger));
    exit.service.poll_runtime_objective_mirror(false);
    let idle = !run_service || exit.service.objective_mirrors_are_idle_for_tests();
    let mirrored = if run_service && idle {
        store
            .session_objective_mirror(&conversation)
            .unwrap()
            .map(|record| record.objective)
    } else {
        None
    };
    // Collecting a mirror receipt can refresh prompt selectors. Actor exit
    // returns their pool with the service; mirror idle does not join it.
    exit.service.clear_agent_prompt_inputs();
    if idle {
        std::fs::remove_dir_all(&root).unwrap();
    }
    assert_eq!(adoption.unwrap().applied, 1);
    read.unwrap();
    cancel.unwrap();
    shutdown.unwrap();
    convergence.unwrap();
    assert!(
        busy_observed,
        "retry qualification must observe Busy while the real lock is held; adoption={adopted} read={responsive} cancel={cancelled} busy_wait={busy_elapsed:?} status={busy_snapshot:?} lock(held_ms,trigger)={lock_observation:?}"
    );
    if let Some(report) = persistence {
        assert_eq!(report.unwrap().failed, 0);
    }
    assert!(
        idle,
        "optional mirror worker did not settle; retained fixture root {}",
        root.display()
    );
    if run_service {
        assert_eq!(mirrored.as_deref(), Some("new durable objective"));
    }
    assert!(
        adopted && responsive && cancelled,
        "objective cache lock stalled actor until release: adoption={adopted} read={responsive} cancel={cancelled} lock(held_ms,trigger)={lock_observation:?}"
    );
    assert!(exit.service.tracked_runtime_pane_process_ids().is_empty());
    assert_eq!(
        exit.service
            .message_service_mut()
            .registered_identity(&AgentId::opaque("agent-%1").unwrap())
            .and_then(|identity| identity.objective.as_deref()),
        Some("new durable objective")
    );
}

/// Optional work already admitted past its final revision observation must not
/// delay an essential write/completion batch. Stopping its launching service
/// and replacing the actor/service preserves physical custody, then a newer
/// objective converges without replaying the essential write. The probe has an
/// independent blocking-thread deadline; its release guard also handles unwind.
#[tokio::test(flavor = "current_thread")]
async fn async_objective_write_does_not_starve_essential_persistence_or_replacement() {
    struct Release(std::sync::mpsc::SyncSender<()>);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = self.0.try_send(());
        }
    }
    let root = std::env::temp_dir().join(format!(
        "mez-mirror-essential-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "objective-essential".into(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nsession_title_policy=\"objective\"\n".into(),
        }])
        .unwrap();
    service.set_agent_transcript_store(store.clone());
    let (entered, waiting) = std::sync::mpsc::sync_channel(1);
    let (release, gate) = std::sync::mpsc::sync_channel(1);
    let release = Release(release);
    let released = StdArc::new(AtomicBool::new(false));
    service.gate_objective_mirror_write_for_tests(entered, gate, released.clone());
    assert!(service.mirror_runtime_agent_objective("cache-only", Some("older admitted")));
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let stop = AtomicBool::new(false);
    let stopped = tokio::sync::Notify::new();
    let persistence = async {
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1_000,
                drain_limit: 16,
                idle_interval: Duration::from_millis(5),
            },
            |_, _| stop.load(Ordering::Acquire),
        )
        .await;
        stopped.notify_one();
        report
    };
    let path = root.join("essential-write");
    let client = async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while waiting.try_recv().is_err() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        let entered_held = !released.load(Ordering::Acquire);
        let admitted = handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::Persist {
                target: PersistenceTarget::Config,
                path: path.clone(),
                bytes: b"essential once".to_vec(),
                mode: PersistenceWriteMode::CreateNew,
            }])
            .await;
        let written = tokio::time::timeout(Duration::from_secs(1), async {
            while tokio::fs::read(&path).await.is_err() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        stop.store(true, Ordering::Release);
        stopped.notified().await;
        let essential_before_release = !released.load(Ordering::Acquire);
        let status = handle.metrics().await.unwrap().objective_mirror;
        let shutdown = handle.shutdown().await;
        (
            entered_held,
            admitted,
            written,
            essential_before_release,
            status,
            shutdown,
        )
    };
    let ((entered_held, admitted, written, essential_held, status, shutdown), persisted, mut exit) =
        tokio::join!(client, persistence, actor.run());
    // Keep the original physical job held while replacing its launcher/actor.
    // A newer pending value cannot free the old slot or issue a second job.
    let newest = exit
        .service
        .mirror_runtime_agent_objective("cache-only", Some("replacement newest"));
    let duplicated = exit.service.poll_runtime_objective_mirror(true).is_some();
    drop(release);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(exit.service)
        .build()
        .unwrap();
    let stop = AtomicBool::new(false);
    let stopped = tokio::sync::Notify::new();
    let persistence = async {
        let report = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1_000,
                drain_limit: 16,
                idle_interval: Duration::from_millis(5),
            },
            |_, _| stop.load(Ordering::Acquire),
        )
        .await;
        stopped.notify_one();
        report
    };
    let client = async {
        let converged = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let status = handle.metrics().await.unwrap().objective_mirror;
                if status.confirmed > 0 && status.pending_keys == 0 && status.slot_phase == "idle" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        stop.store(true, Ordering::Release);
        stopped.notified().await;
        let shutdown = handle.shutdown().await;
        (converged, shutdown)
    };
    let ((converged, final_shutdown), replacement, mut exit) =
        tokio::join!(client, persistence, actor.run());
    exit.service.poll_runtime_objective_mirror(false);
    let idle = exit.service.objective_mirrors_are_idle_for_tests();
    let mirror = if idle {
        store
            .session_objective_mirror("cache-only")
            .unwrap()
            .map(|record| record.objective)
    } else {
        None
    };
    let essential = std::fs::read(&path).unwrap();
    exit.service.clear_agent_prompt_inputs();
    if idle {
        std::fs::remove_dir_all(&root).unwrap();
    }
    assert!(
        entered_held && essential_held,
        "essential persistence waited for optional write release"
    );
    assert_eq!(admitted.unwrap(), 1);
    written.unwrap();
    shutdown.unwrap();
    final_shutdown.unwrap();
    converged.unwrap();
    let persisted = persisted.unwrap();
    // Actor construction queues one normal saved-session retention pass. It
    // and the single CreateNew effect must both settle while the mirror is held.
    assert_eq!(persisted.drained, 2);
    assert_eq!(persisted.completed, 2);
    assert_eq!(persisted.submitted_events, 2);
    assert_eq!(persisted.applied_events, 2);
    assert_eq!(persisted.bytes_written, b"essential once".len());
    assert_eq!(persisted.failed, 0);
    assert_eq!(status.slot_phase, "in_flight");
    assert!(newest && !duplicated);
    assert_eq!(replacement.unwrap().failed, 0);
    assert!(
        idle,
        "retained unresolved optional fixture {}",
        root.display()
    );
    assert_eq!(mirror.as_deref(), Some("replacement newest"));
    assert_eq!(essential, b"essential once");
    assert!(exit.service.tracked_runtime_pane_process_ids().is_empty());
}
