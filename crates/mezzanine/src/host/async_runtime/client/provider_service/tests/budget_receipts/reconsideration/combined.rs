//! Three original held monitors: genuine child inference, root compaction and
//! title generation. Native reconsideration gates precede physical HTTP, so a
//! sequential server cannot accidentally establish the serialization oracle.
//! This is finite-set held-request progress, not fresh-arrival starvation proof.

use super::*;
use futures_util::FutureExt;

#[tokio::test]
async fn budget_reconsideration_combined_descendant_compactor_title_finite_progress() {
    Box::pin(qualify(true, false, false)).await;
}

#[tokio::test]
async fn budget_reconsideration_combined_descendant_compactor_title_unlimited_overlap() {
    Box::pin(qualify(false, false, false)).await;
}

#[tokio::test]
async fn budget_reconsideration_combined_independent_root_progresses_while_root_held() {
    Box::pin(qualify(true, true, false)).await;
}

/// Actor-ready is not native authorization. A real policy change while the
/// first windows are gated must permit the SAME monitors to reconsider again.
#[tokio::test]
async fn budget_reconsideration_combined_recovers_a_refused_first_window() {
    Box::pin(qualify(false, false, true)).await;
}

/// Each endpoint owns exactly one complete HTTP exchange. Distinct servers
/// allow independent roots and unlimited requests to make genuine progress.
pub(super) async fn endpoint(
    title: bool,
    sends: Arc<AtomicUsize>,
) -> (
    crate::runtime::RuntimeAgentProviderDispatchProvider,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        OpenAiCompatibleChatCompletionsProvider::without_auth(ReqwestProviderHttpTransport)
            .unwrap()
            .with_provider_id("local-chat")
            .unwrap()
            .with_streaming_options_for_test(false)
            .unwrap()
            .with_endpoint(format!("http://{}/v1", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        loop {
            let mut chunk = [0; 4096];
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0 && bytes.len() + n <= 1024 * 1024);
            bytes.extend_from_slice(&chunk[..n]);
            if let Some(end) = bytes.windows(4).position(|s| s == b"\r\n\r\n") {
                let length: usize = std::str::from_utf8(&bytes[..end])
                    .unwrap()
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap();
                assert!(end + 4 + length <= 1024 * 1024);
                if bytes.len() >= end + 4 + length {
                    break;
                }
            }
        }
        sends.fetch_add(1, Ordering::SeqCst);
        let content = if title {
            "Combined title".to_owned()
        } else {
            serde_json::json!({"rationale":"fixture","actions":[{"type":"say","status":"final","content_type":"text/plain; charset=utf-8","text":"original combined result"}]}).to_string()
        };
        let body = serde_json::json!({"id":"combined","choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":3,"total_tokens":14}}).to_string();
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    });
    (
        crate::runtime::RuntimeAgentProviderDispatchProvider::OpenAiCompatible(provider),
        server,
    )
}

type Gate = Arc<(tokio::sync::Notify, tokio::sync::Notify)>;

/// Observes original task handles, never replacement tasks or settlement proof.
/// Labels are fixed here; request IDs, payloads and provider errors stay private.
struct MonitorProbe {
    family: &'static str,
    task: tokio::task::AbortHandle,
    observation: ProviderObservationOwner,
}

fn retirement_snapshot(
    probes: &[MonitorProbe],
    drains: &ProviderObservationDrains,
    completed: [bool; 3],
    sends: usize,
) -> String {
    let drains = match drains.try_lock() {
        Ok(drains) => Some(drains),
        Err(std::sync::TryLockError::Poisoned(error)) => Some(error.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    let families: Vec<_> = probes
        .iter()
        .map(|probe| {
            let journal = drains
                .as_ref()
                .and_then(|drains| drains.get(&probe.observation))
                .map(|drain| (drain.abort.is_finished(), drain.pending.try_len()));
            format!(
                "{}:monitor_task_finished={},journal_producer_task_finished_and_pending={journal:?}",
                probe.family,
                probe.task.is_finished(),
            )
        })
        .collect();
    format!(
        "completed={completed:?},physical_submissions={sends},drain_map_available={},families=[{}]",
        drains.is_some(),
        families.join(";")
    )
}

/// Failure-only snapshot of this private fixture, not durable-ACK inference.
/// Existing-only/read-only and zero SQLite busy wait: diagnostics cannot create
/// a missing store, retry a write or extend the original monitor allowance.
fn receipt_snapshot(store: &TokenUsageStore) -> String {
    let Ok(connection) = rusqlite::Connection::open_with_flags(
        store.path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) else {
        return "receipt_snapshot_unavailable=open".into();
    };
    if connection.busy_timeout(Duration::ZERO).is_err() {
        return "receipt_snapshot_unavailable=busy_policy".into();
    }
    let counts = connection.query_row(
        "SELECT (SELECT COUNT(*) FROM budget_attempts), \
         (SELECT COUNT(*) FROM budget_attempts WHERE terminal=0), \
         (SELECT COUNT(*) FROM budget_admissions WHERE retired_receipt IS NULL), \
         (SELECT COUNT(*) FROM budget_receipts)",
        [],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        },
    );
    match counts {
        Ok(counts) => format!("attempts_nonterminal_unretired_receipts={counts:?}"),
        Err(_) => "receipt_snapshot_unavailable=query".into(),
    }
}

/// A finished producer task is deliberately paired with an unfinished monitor:
/// the snapshot must distinguish them without publishing the private owner key.
#[tokio::test]
async fn budget_combined_retirement_snapshot_distinguishes_tasks_without_owner_payloads() {
    let (release, held) = tokio::sync::oneshot::channel::<()>();
    let (entered, observed) = tokio::sync::oneshot::channel();
    let monitor = tokio::spawn(async move {
        entered.send(()).unwrap();
        let _ = held.await;
    });
    observed.await.unwrap();
    let producer = tokio::spawn(async {});
    let abort = producer.abort_handle();
    producer.await.unwrap();
    let (_completion_sender, completion) = tokio::sync::oneshot::channel();
    let key = ProviderObservationOwner::Title("PRIVATE_OWNER_KEY".into());
    let drains: ProviderObservationDrains = Default::default();
    drains.lock().unwrap().insert(
        key.clone(),
        ProviderObservationDrain {
            abort,
            completed: ProviderProducerCompletion::from(completion),
            pending: Default::default(),
            reported: None,
        },
    );
    let probes = [MonitorProbe {
        family: "title",
        task: monitor.abort_handle(),
        observation: key,
    }];
    let pending = retirement_snapshot(&probes, &drains, [true, true, false], 3);
    let busy = {
        let _guard = drains.lock().unwrap();
        retirement_snapshot(&probes, &drains, [true, true, false], 3)
    };
    release.send(()).unwrap();
    monitor.await.unwrap();
    let finished = retirement_snapshot(&probes, &drains, [true; 3], 3);
    assert!(
        pending.contains("title:monitor_task_finished=false"),
        "{pending}"
    );
    assert!(pending.contains("Some((true, Some(0)))"), "{pending}");
    assert!(busy.contains("drain_map_available=false"), "{busy}");
    assert!(
        finished.contains("title:monitor_task_finished=true"),
        "{finished}"
    );
    assert!(!format!("{pending}{busy}{finished}").contains("PRIVATE_OWNER_KEY"));
}

#[test]
fn budget_combined_receipt_snapshot_is_existing_only_and_reports_unavailable_schema() {
    let path = std::env::temp_dir().join(format!(
        "mez-combined-diagnostic-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    std::fs::create_dir(&path).unwrap();
    let mut root = super::super::super::budget_custody::FixtureRoot(Some(path.clone()));
    let store = TokenUsageStore::new(path.join("PRIVATE_STORE.sqlite"));
    let missing = receipt_snapshot(&store);
    let created = store.path().exists();
    store.initialize(1).unwrap();
    let empty = receipt_snapshot(&store);
    let unsupported = TokenUsageStore::new(path.join("PRIVATE_UNSUPPORTED.sqlite"));
    drop(rusqlite::Connection::open(unsupported.path()).unwrap());
    let unavailable = receipt_snapshot(&unsupported);
    drop((store, unsupported));
    root.cleanup();
    assert_eq!(missing, "receipt_snapshot_unavailable=open");
    assert!(!created, "read-only snapshot created a missing store");
    assert_eq!(
        empty,
        "attempts_nonterminal_unretired_receipts=(0, 0, 0, 0)"
    );
    assert_eq!(unavailable, "receipt_snapshot_unavailable=query");
    assert!(!format!("{missing}{empty}{unavailable}").contains("PRIVATE_"));
}

async fn next_gate(gates: &[Gate], seen: &[bool; 3]) -> usize {
    tokio::select! {
        _ = gates[0].0.notified(), if !seen[0] => 0,
        _ = gates[1].0.notified(), if !seen[1] => 1,
        _ = gates[2].0.notified(), if !seen[2] => 2,
    }
}

async fn qualify(finite: bool, independent: bool, refuse_window: bool) {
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
    service.set_config_root(root.0.as_ref().unwrap().clone());
    let mut child = descendants::prepare(&mut service, &dispatch, &member).await;
    drop(dispatch);
    let child_turn = child.turn.turn_id.clone();
    let generation =
        super::super::compaction_wait::queue_original_wave(&mut service, &primary, true);
    // Spawn and source admission may queue their own optional titles. This
    // scenario owns one explicit title, not additional unpolled contenders.
    service.cancel_agent_session_title_task(&child.turn.conversation_id);
    service.cancel_agent_session_title_task(&member.conversation);
    let title_conversation = if independent {
        let pane = service
            .session_mut_for_tests()
            .split_active_pane(&primary, mez_mux::layout::SplitDirection::Vertical)
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume(pane.as_str())
            .unwrap()
            .session_id
            .clone()
    } else {
        member.conversation.clone()
    };
    service.cancel_agent_session_title_task(&title_conversation);
    service
        .schedule_runtime_agent_session_title(&title_conversation, Some("Combined title"))
        .unwrap();
    let id = service
        .pending_agent_session_title_dispatch_id(&title_conversation)
        .unwrap()
        .to_owned();
    let preparation = service
        .prepare_runtime_budget_auxiliary(&crate::runtime::RuntimeBudgetAuxiliarySource::Title {
            conversation: title_conversation.clone(),
            dispatch: id.clone(),
        })
        .unwrap()
        .unwrap();
    let prepared = RuntimeSessionService::execute_agent_provider_preparation(preparation).await;
    service.apply_agent_provider_preparation(prepared).unwrap();
    let mut title = service
        .claim_agent_session_title_dispatch(&title_conversation, &id)
        .unwrap()
        .unwrap();
    let title_attempt = title.task.attempt_id.clone();
    let title_root = title.budget_owner.as_ref().unwrap().member.root.clone();
    assert_eq!(title_root != member.root, independent);
    let gates: Vec<Gate> = (0..3)
        .map(|_| Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new())))
        .collect();
    child
        .budget_owner
        .as_mut()
        .unwrap()
        .gate_title_grant_for_tests(gates[0].clone());
    title
        .budget_owner
        .as_mut()
        .unwrap()
        .gate_title_grant_for_tests(gates[2].clone());
    let sends = Arc::new(AtomicUsize::new(0));
    let (child_provider, child_server) = endpoint(false, sends.clone()).await;
    let (compactor_provider, compactor_server) = endpoint(false, sends.clone()).await;
    let (title_provider, title_server) = endpoint(true, sends.clone()).await;
    child.provider = child_provider;
    title.provider = title_provider;
    let mut servers = vec![child_server, compactor_server, title_server];
    let drains = ProviderObservationDrains::default();
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let control = async {
        let mut workers = JoinSet::new();
        let mut owners = Default::default();
        let mut probes = Vec::with_capacity(3);
        let exercise = std::panic::AssertUnwindSafe(async {
            let mut compactor = handle.claim_agent_compaction_task("%1".into(), generation).await.unwrap().unwrap();
            assert!(handle.drain_timer_side_effects(64).await.unwrap().iter().any(|effect| matches!(effect,
                RuntimeSideEffect::ScheduleTimer { key, .. } if key.kind == crate::runtime::RuntimeTimerKind::CompactionClaim && key.owner_id == "%1" && key.generation == generation
            )), "real compaction lease must be adopted");
            assert_eq!(compactor.budget_owner.as_ref().unwrap().member.root, member.root);
            compactor.budget_owner.as_mut().unwrap().gate_title_grant_for_tests(gates[1].clone());
            compactor.provider = compactor_provider;
            let child_agent = AgentId::opaque(child.turn.agent_id.clone()).unwrap();
            let child_owner = ProviderWorkerOwner::inference(child_agent.clone(), &child);
            let child_generation = child.claim_generation;
            let task = spawn_owned_agent_provider_worker(&mut workers, &mut owners, Some(child_owner),
                monitor_runtime_agent_provider_dispatch(handle.clone(), child_agent, child_turn.clone(), child, drains.clone())
            ).expect("original child producer registration refused");
            probes.push(MonitorProbe { family: "descendant", task, observation: ProviderObservationOwner::Inference(child_turn.clone(), child_generation) });
            let compactor_owner = ProviderWorkerOwner::compaction(&compactor);
            let waiter = handle.clone();
            let task = spawn_owned_agent_provider_worker(&mut workers, &mut owners, Some(compactor_owner),
                monitor_runtime_agent_compaction_dispatch(handle.clone(), "%1".into(), compactor, drains.clone(), move |dispatch, observer| {
                    execute_runtime_agent_compaction_dispatch_with_waiter(dispatch, observer, Some(waiter))
                })
            ).expect("original compaction producer registration refused");
            probes.push(MonitorProbe { family: "compactor", task, observation: ProviderObservationOwner::Compaction("%1".into(), generation) });
            let title_owner = ProviderWorkerOwner::title(&title);
            let waiter = handle.clone();
            let task = spawn_owned_agent_provider_worker(&mut workers, &mut owners, Some(title_owner),
                monitor_runtime_agent_session_title_dispatch(handle.clone(), title, drains.clone(), move |dispatch, observer| {
                    Box::pin(execute_runtime_agent_session_title_dispatch_with_waiter(dispatch, observer, Some(waiter)))
                })
            ).expect("original title producer registration refused");
            probes.push(MonitorProbe { family: "title", task, observation: ProviderObservationOwner::Title(title_attempt) });
            let mut child_parked = false;
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    child_parked |= handle.drain_timer_side_effects(64).await.unwrap().iter().any(|effect| matches!(effect,
                        RuntimeSideEffect::CancelTimer { key } if key.kind == crate::runtime::RuntimeTimerKind::ProviderClaim && key.owner_id == child_turn && key.generation == 7
                    ));
                    if child_parked && handle.budget_compaction_claim_is_quiescent("%1".into(), generation).await.unwrap()
                        && handle.budget_title_claim_is_quiescent(title_conversation.clone()).await.unwrap() { break; }
                    assert_eq!(workers.len(), 3, "an original monitor disappeared before release");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.expect("all three original monitors must park");
            assert_eq!(sends.load(Ordering::SeqCst), 0);
            super::super::remember_retirement::publish_policy(&store, "combined-release", 'c', if finite {
                BudgetLimits { input: TokenLimit::Limited(1000), output: TokenLimit::Unlimited }
            } else { BudgetLimits::default() }).await;
            let mut seen = [false; 3];
            let initial_count = if !finite { 3 } else if independent { 2 } else { 1 };
            for _ in 0..initial_count {
                let next = tokio::time::timeout(Duration::from_secs(8), next_gate(&gates, &seen)).await.expect("eligible root did not reach reconsideration");
                seen[next] = true;
            }
            if finite {
                assert!(!(seen[0] && seen[1]), "child and root compactor overlap before native authorization");
                if independent { assert!(seen[2], "independent root did not progress while original root held"); }
                assert!(tokio::time::timeout(Duration::from_millis(2200), next_gate(&gates, &seen)).await.is_err(), "finite root resumed a second original window");
            }
            if refuse_window {
                // Force a positive nonwriting denial after actor readiness,
                // not a fabricated failed HTTP exchange or expired native lease.
                super::super::remember_retirement::publish_policy(&store, "combined-raced-refusal", 'd',
                    BudgetLimits { input: TokenLimit::Limited(0), output: TokenLimit::Unlimited }).await;
            }
            for (index, entered) in seen.iter().enumerate() { if *entered { gates[index].1.notify_one(); } }
            if refuse_window {
                tokio::time::timeout(Duration::from_secs(8), async {
                    loop {
                        let child_parked = handle.drain_timer_side_effects(64).await.unwrap().iter().any(|effect| matches!(effect,
                            RuntimeSideEffect::CancelTimer { key } if key.kind == crate::runtime::RuntimeTimerKind::ProviderClaim && key.owner_id == child_turn && key.generation == 7
                        ));
                        if child_parked { break; }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    while !handle.budget_compaction_claim_is_quiescent("%1".into(), generation).await.unwrap()
                        || !handle.budget_title_claim_is_quiescent(title_conversation.clone()).await.unwrap() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await.expect("original windows must positively refuse and repark");
                assert_eq!(sends.load(Ordering::SeqCst), 0);
                super::super::remember_retirement::publish_policy(&store, "combined-second-release", 'e', BudgetLimits::default()).await;
            }
            let mut completed = [false; 3];
            let mut repeated_windows = [0usize; 3];
            // A readiness grant is not a native send permit. A positive refusal
            // can lead the SAME producer back through this test gate. Continue
            // releasing its original gates without resetting the completion
            // timeout, creating replacement monitors or inferring retirement.
            while let Some(result) = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    tokio::select! {
                        result = workers.join_next() => break result,
                        next = next_gate(&gates, &[false; 3]) => {
                            assert!(!completed[next], "retired original entered another window");
                            if seen[next] { repeated_windows[next] += 1; }
                            seen[next] = true;
                            gates[next].1.notify_one();
                        }
                    }
                }
            }).await.unwrap_or_else(|_| {
                panic!("original monitor did not retire: {}; {}",
                    retirement_snapshot(&probes, &drains, completed, sends.load(Ordering::SeqCst)),
                    receipt_snapshot(&store));
            }) {
                let (event, _) = result.unwrap().unwrap().expect("original terminal event missing");
                let index = match event {
                    RuntimeEvent::AgentProvider(AgentProviderEvent::BudgetSettled { completion, .. }) if matches!(completion.as_ref(), AgentProviderEvent::Completed { .. }) => 0,
                    RuntimeEvent::AgentCompaction(AgentCompactionEvent::Completed { .. }) => 1,
                    RuntimeEvent::AgentSessionTitle(AgentSessionTitleEvent::WorkerSettled { outcome: AgentSessionTitleOutcome::Generated(title), .. }) if title == "Combined title" => 2,
                    other => panic!("original family failed: {other:?}"),
                };
                assert!(!completed[index], "duplicate original family completion");
                completed[index] = true;
            }
            assert_eq!(completed, [true; 3]);
            assert_eq!(sends.load(Ordering::SeqCst), 3);
            if refuse_window {
                assert!(repeated_windows.iter().all(|count| *count >= 1),
                    "every original must traverse a second real reconsideration window");
            }
        }).catch_unwind().await;
        workers.abort_all();
        while workers.join_next().await.is_some() {}
        drop(owners);
        let mut server_results = Vec::new();
        for server in &mut servers {
            server.abort();
            server_results.push(server.await);
        }
        let pending: Vec<_> = drains.lock().unwrap().values().cloned().collect();
        for drain in &pending {
            drain.abort.abort();
            drain.completed.observe().await;
        }
        // Receipt delivery can fail even after the producer has been joined.
        // Preserve that evidence, but do not strand the actor or the panes.
        let mut cleanup_errors = Vec::new();
        for drain in &pending {
            if let Err(error) = flush_pending_provider_observations(&handle, &drain.pending).await {
                cleanup_errors.push(error.with_context("combined receipt flush"));
            }
        }
        if let Err(error) = handle
            .execute_agent_shell_command(primary, "/stop".into())
            .await
        {
            cleanup_errors.push(error.with_context("combined fixture Stop"));
        }
        if let Err(error) = handle.shutdown().await {
            cleanup_errors.push(error.with_context("combined fixture shutdown"));
        }
        (exercise, server_results, cleanup_errors)
    };
    let ((exercise, server_results, mut cleanup_errors), mut exit) =
        tokio::join!(control, actor.run());
    if let Err(error) = exit.service.terminate_all_pane_processes() {
        cleanup_errors.push(error.with_context("combined fixture pane retirement"));
    }
    if !cleanup_errors.is_empty() {
        eprintln!("combined budget fixture cleanup: {cleanup_errors:?}");
        // Keep the original fixture because retirement or receipt delivery is
        // unproven. Report the initiating failure before cleanup failures.
        if let Err(panic) = exercise {
            std::panic::resume_unwind(panic);
        }
        panic!("combined budget fixture cleanup did not settle");
    }
    let verification = (|| -> Result<_> {
        let known = store.budget_account(&member.root)?.known;
        let title_known = store.budget_account(&title_root)?.known;
        let outstanding: i64 = rusqlite::Connection::open_with_flags(
            store.path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?
        .query_row(
            "SELECT COUNT(*) FROM (SELECT id FROM budget_attempts WHERE terminal=0 UNION SELECT attempt FROM budget_admissions WHERE retired_receipt IS NULL)",
            [],
            |row| row.get(0),
        )?;
        Ok((known, title_known, outstanding))
    })();
    drop((exit, handle, drains));
    if let Err(panic) = exercise {
        if let Err(error) = verification {
            eprintln!("combined budget fixture verification failed after teardown: {error}");
        }
        // Preserve the diagnostic root and the initiating failure.
        std::panic::resume_unwind(panic);
    }
    let (known, title_known, outstanding) = verification.expect("combined fixture verification");
    if outstanding == 0 {
        root.cleanup();
    }
    assert!(
        server_results.iter().all(std::result::Result::is_ok),
        "loopback server did not finish: {server_results:?}"
    );
    assert_eq!(
        known,
        UsageTotals {
            input: if independent { 22 } else { 33 },
            output: if independent { 6 } else { 9 }
        }
    );
    assert_eq!(
        title_known,
        UsageTotals {
            input: if independent { 11 } else { 33 },
            output: if independent { 3 } else { 9 }
        }
    );
    assert_eq!(outstanding, 0);
}
