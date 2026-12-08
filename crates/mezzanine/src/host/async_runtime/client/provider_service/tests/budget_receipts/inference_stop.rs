//! Stop a registered inference on either side of the wire response. Keep the
//! actual monitor join separate from actor ingress and accounting disposition.

use super::*;
use crate::host::async_runtime::AsyncRuntimeSessionActor;
use crate::host::async_runtime::client::provider_service::worker_ownership::record_agent_provider_driver_join;
use crate::integrations::http::ReqwestProviderHttpTransport;
use futures_util::FutureExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponseAtStop {
    Withheld,
    Joined,
}

#[tokio::test]
async fn budget_registered_inference_stop_retires_issued_request() {
    Box::pin(qualify(ResponseAtStop::Withheld)).await;
}

#[tokio::test]
async fn budget_registered_inference_stop_accounts_joined_response_without_adoption() {
    Box::pin(qualify(ResponseAtStop::Joined)).await;
}

async fn qualify(mode: ResponseAtStop) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        OpenAiCompatibleChatCompletionsProvider::without_auth(ReqwestProviderHttpTransport)
            .unwrap()
            .with_provider_id("local-chat")
            .unwrap()
            .with_streaming_options_for_test(false)
            .unwrap()
            .with_endpoint(format!("http://{}/v1", listener.local_addr().unwrap()));
    let (mut service, agent, turn) =
        super::super::incomplete::prepared_fixture("qualify stopped inference").await;
    let path = service
        .agent_transcript_store()
        .unwrap()
        .root()
        .parent()
        .unwrap()
        .to_owned();
    let mut root = super::super::budget_custody::FixtureRoot(Some(path.clone()));
    let store = TokenUsageStore::new(path.join("usage.sqlite"));
    let primary = service
        .session()
        .clients()
        .iter()
        .find(|client| service.session().is_attached_primary(&client.id))
        .unwrap()
        .id
        .clone();
    service.enable_runtime_budget_membership_for_tests();
    service.set_storeless_turn_history_for_tests(turn.clone());
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let mut workers = JoinSet::new();
        let mut owners = AgentProviderWorkerOwners::default();
        let drains = ProviderObservationDrains::default();
        let mut policy_writer = None;
        let mut joined = None;
        let checks =
            std::panic::AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(10), async {
                let mut dispatch = handle
                    .claim_configured_agent_provider_task(agent.clone(), turn.clone())
                    .await
                    .unwrap()
                    .expect("actor must transfer the original claim");
                assert!(dispatch.delivery.is_some());
                let member = dispatch.budget_owner.as_ref().unwrap().member.clone();
                let operation = BudgetPolicyPublication {
                    namespace: member.namespace.clone(),
                    id: BudgetReceiptId::new("registered-stop-policy").unwrap(),
                    expected_revision: 0,
                    previous_digest: "a".repeat(64),
                    proposed: BudgetConfigPolicy {
                        source: "primary".into(),
                        digest: "b".repeat(64),
                        limits: BudgetLimits::default(),
                    },
                    supersedes: None,
                };
                let writer = store.clone();
                policy_writer = Some(tokio::task::spawn_blocking(move || {
                    writer.begin_budget_policy_publication(&operation).unwrap();
                    writer
                        .reconcile_budget_policy_publication(&operation, &operation.proposed.digest)
                        .unwrap();
                }));
                join_policy_writer(&mut policy_writer).await.unwrap();
                let generation = dispatch.claim_generation;
                let owner = ProviderWorkerOwner::inference(agent.clone(), &dispatch);
                dispatch.provider =
                    crate::runtime::RuntimeAgentProviderDispatchProvider::OpenAiCompatible(
                        provider,
                    );
                let monitor = spawn_owned_agent_provider_worker(
                    &mut workers,
                    &mut owners,
                    Some(owner),
                    monitor_runtime_agent_provider_dispatch(
                        handle.clone(),
                        agent.clone(),
                        turn.clone(),
                        dispatch,
                        drains.clone(),
                    ),
                )
                .expect("real delivery must register before the monitor polls");
                let (mut socket, _) =
                    tokio::time::timeout(Duration::from_secs(4), listener.accept())
                        .await
                        .expect("original inference must reach the loopback peer")
                        .unwrap();
                read_request(&mut socket).await;
                assert!(!monitor.is_finished());
                assert_eq!(rows(&store, "budget_admissions"), 1);
                assert_eq!(rows(&store, "budget_receipts"), 0);
                assert_eq!(drains.lock().unwrap().len(), 1);
                let completed_receipt = if mode == ResponseAtStop::Joined {
                    // Let the unlimited request return normally, not via the
                    // completion wait. Hold its authentic result outside the
                    // actor until exhaustion and Stop have revoked adoption.
                    write_response(&mut socket).await;
                    joined = tokio::time::timeout(Duration::from_secs(4), workers.join_next_with_id())
                        .await
                        .expect("original response must join before policy exhaustion");
                    let Some(Ok((id, Ok(Some((RuntimeEvent::AgentProvider(
                        crate::runtime::AgentProviderEvent::BudgetSettled { completion, settlement },
                    ), true)))))) = &joined else {
                        panic!("registered response did not yield a settled execution");
                    };
                    assert_eq!(*id, monitor.id());
                    assert!(settlement.matches_result(completion));
                    let crate::runtime::AgentProviderEvent::Completed { agent_id, turn_id, claim_generation, execution } = completion.as_ref() else {
                        panic!("original inference did not complete");
                    };
                    assert_eq!((agent_id, turn_id, *claim_generation), (&agent, &turn, generation));
                    assert_eq!(execution.response.action_batch.as_ref().unwrap().actions.len(), 1);
                    let (first, released) = settlement.observations();
                    assert_eq!(first.receipt, released.receipt);
                    assert_eq!(first.receipt.root, member.root);
                    assert!(handle.agent_turn_is_running(&turn).await.unwrap());
                    Some(first.receipt.receipt.clone())
                } else {
                    None
                };
                policy_writer = Some(super::remember_retirement::spawn_policy_publication(
                    &store,
                    "registered-stop-exhaustion",
                    'c',
                    BudgetLimits {
                        input: mez_agent::token_budget::TokenLimit::Limited(0),
                        ..BudgetLimits::default()
                    },
                ));
                join_policy_writer(&mut policy_writer).await.unwrap();
                assert!(
                    handle
                        .refresh_completion_budget_activity(&turn)
                        .await
                        .unwrap()
                );
                assert!(
                    handle
                        .budget_activity_has_only_numeric_hold_for_tests(&turn)
                        .await
                        .unwrap()
                );
                if mode == ResponseAtStop::Joined {
                    // The response joined before exhaustion, so an earlier
                    // wire-in-flight notice cannot satisfy this assertion.
                    assert!(
                        handle
                            .refresh_completion_budget_activity(&turn)
                            .await
                            .unwrap()
                    );
                    let rendered: String = super::waiting::budget_notice_text(&handle)
                        .await
                        .chars()
                        .filter(|ch| !ch.is_whitespace() && *ch != '│')
                        .collect();
                    let notice = format!(
                        "sessiontokenbudgetdraining;root{};originalprovideraccountingsettlementpending",
                        member.root.as_str()
                    );
                    assert_eq!(rendered.matches(&notice).count(), 1, "{rendered}");
                }
                if mode == ResponseAtStop::Withheld {
                    assert!(
                        !monitor.is_finished(),
                        "exhaustion must not cancel the issued exchange"
                    );
                }
                handle
                    .execute_agent_shell_command(primary.clone(), "/stop".into())
                    .await
                    .unwrap();
                assert!(!handle.agent_turn_is_running(&turn).await.unwrap());
                handle
                    .execute_terminal_command(primary.clone(), "list-panes".into())
                    .await
                    .unwrap();

                if mode == ResponseAtStop::Withheld {
                    // The monitor must join its producer while the peer is
                    // still open and has sent no bytes.
                    joined = tokio::time::timeout(Duration::from_secs(4), workers.join_next_with_id())
                        .await
                        .expect("Stop must retire the original registered monitor");
                    assert!(matches!(&joined, Some(Ok((id, Ok(None)))) if *id == monitor.id()));
                    assert_eq!(socket.read(&mut [0; 1]).await.unwrap(), 0);
                }
                assert!(monitor.is_finished());
                assert!(drains.lock().unwrap().is_empty());
                assert_eq!(owners.len(), 1);
                assert!(
                    handle
                        .refresh_completion_budget_activity(&turn)
                        .await
                        .unwrap()
                );
                assert!(
                    handle
                        .sweep_parked_provider_budget_activity_for_tests(member.clone())
                        .await
                        .unwrap()
                );

                assert_eq!(rows(&store, "budget_admissions"), 1);
                assert_eq!(rows(&store, "budget_attempts"), 1);
                assert!(rows(&store, "budget_receipts") > 0);
                let db = rusqlite::Connection::open(store.path()).unwrap();
                assert_eq!(
                    db.query_row(
                        "SELECT COUNT(*) FROM budget_admissions WHERE retired_receipt IS NULL",
                        [],
                        |r| r.get::<_, i64>(0)
                    )
                    .unwrap(),
                    0
                );
                let snapshot: String = db
                    .query_row("SELECT snapshot FROM budget_attempts", [], |r| r.get(0))
                    .unwrap();
                let snapshot: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
                assert!(snapshot["terminal"].is_object());
                let known = if let Some(receipt) = completed_receipt {
                    let matched: i64 = db.query_row(
                        "SELECT COUNT(*) FROM budget_admissions a JOIN budget_attempts t ON t.id=a.attempt JOIN budget_receipts r ON r.attempt=t.id WHERE t.terminal=1 AND t.root=?1 AND t.conversation=?2 AND a.retired_receipt=r.id AND r.id=?3",
                        [member.root.as_str(), member.conversation.as_str(), receipt.as_str()],
                        |r| r.get(0),
                    ).unwrap();
                    assert_eq!(matched, 1);
                    assert_eq!(snapshot["terminal"]["input"].as_u64(), Some(11));
                    assert_eq!(snapshot["terminal"]["output"].as_u64(), Some(3));
                    UsageTotals { input: 11, output: 3 }
                } else {
                    assert!(snapshot["terminal"]["input"].is_null());
                    assert!(snapshot["terminal"]["output"].is_null());
                    UsageTotals::default()
                };
                assert_eq!(store.budget_account(&member.root).unwrap().known, known);
                (member, known, rows(&store, "budget_receipts"))
            }))
            .catch_unwind()
            .await;
        // A timeout or assertion can no longer discard an actual blocking
        // writer or a consumed JoinSet result. Reap that result, not a guess
        // based on the remaining owner entry.
        let writer_join = tokio::time::timeout(
            Duration::from_secs(10),
            join_policy_writer(&mut policy_writer),
        )
        .await;
        let mut report = AsyncAgentProviderPollReport {
            polls: 0,
            executions: 0,
            idle_polls: 0,
            terminal_state: RuntimeLifecycleState::Running,
        };
        let reaped = if let Some(joined) = joined {
            Some(
                tokio::time::timeout(
                    Duration::from_secs(10),
                    record_agent_provider_driver_join(
                        joined,
                        &handle,
                        &mut report,
                        &mut owners,
                        &drains,
                        &mut workers,
                    ),
                )
                .await,
            )
        } else {
            None
        };
        let after_reap = if let (Ok(Ok((member, known, receipt_count))), Some(Ok(Ok(())))) =
            (&checks, &reaped)
        {
            Some(
                std::panic::AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(4), async {
                    assert!(workers.is_empty() && owners.is_empty());
                    // This counter describes the joined worker, not adoption.
                    assert_eq!(report.executions, u64::from(mode == ResponseAtStop::Joined));
                    assert_eq!(store.budget_account(&member.root).unwrap().known, *known);
                    assert_eq!(rows(&store, "budget_receipts"), *receipt_count);
                    assert!(
                        !handle
                            .sweep_parked_provider_budget_activity_for_tests(member.clone())
                            .await
                            .unwrap()
                    );
                    assert!(
                        !handle
                            .drain_agent_provider_dispatch_side_effects(64)
                            .await
                            .unwrap()
                            .iter()
                            .any(|effect| matches!(effect,
                                RuntimeSideEffect::DispatchAgentProvider { turn_id, .. }
                                | RuntimeSideEffect::DispatchNativeShellAction { turn_id, .. }
                                    if turn_id == &turn)),
                        "late ingress must not offer a shell action or successor inference"
                    );
                }))
                .catch_unwind()
                .await,
            )
        } else {
            None
        };
        let cleanup = tokio::time::timeout(
            Duration::from_secs(10),
            retire_agent_provider_workers(
                &mut workers,
                &handle,
                &drains,
                &mut owners,
                &mut ProviderCleanupFailures::default(),
            ),
        )
        .await;
        handle.shutdown().await.unwrap();
        (checks, writer_join, reaped, after_reap, cleanup)
    };
    let ((checks, writer_join, reaped, after_reap, cleanup), mut exit) =
        tokio::join!(control, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
    tokio::time::timeout(Duration::from_secs(10), history.join())
        .await
        .unwrap()
        .unwrap();
    cleanup
        .expect("original worker retirement must finish")
        .unwrap();
    writer_join
        .expect("policy writer must join before cleanup")
        .unwrap();
    if let Some(reaped) = reaped {
        reaped.expect("original monitor reaper timed out").unwrap();
    }
    assert!(!exit.service.agent_turn_executions().contains_key(&turn));
    drop((exit, handle, store));
    // A canceled actor-handle call can detach its internal blocking DB read.
    // Joining the explicit writers and monitor does not prove that read ended.
    match checks {
        Ok(result) => {
            result.expect("issued inference did not settle through Stop");
        }
        Err(panic) => std::panic::resume_unwind(panic),
    }
    match after_reap.expect("successful probe must observe reaping") {
        Ok(result) => result.expect("post-reap observations timed out"),
        Err(panic) => std::panic::resume_unwind(panic),
    }
    root.cleanup();
}

async fn join_policy_writer(
    writer: &mut Option<tokio::task::JoinHandle<()>>,
) -> std::result::Result<(), tokio::task::JoinError> {
    let result = match writer {
        Some(handle) => handle.await,
        None => return Ok(()),
    };
    *writer = None;
    result
}

#[tokio::test]
async fn budget_registered_inference_stop_timeout_keeps_policy_writer() {
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let mut writer = Some(tokio::task::spawn_blocking(move || {
        entered.send(()).unwrap();
        gate.recv_timeout(Duration::from_secs(4)).unwrap();
    }));
    started.await.unwrap();
    let expired = tokio::time::timeout(Duration::ZERO, join_policy_writer(&mut writer))
        .await
        .is_err();
    let retained = writer.as_ref().is_some_and(|handle| !handle.is_finished());
    release.send(()).unwrap();
    join_policy_writer(&mut writer).await.unwrap();
    assert!(expired && retained);
    assert!(writer.is_none());
}

async fn write_response(socket: &mut tokio::net::TcpStream) {
    let content = serde_json::json!({"rationale":"registered late response", "actions":[{
        "type":"shell_command", "summary":"Late action must not be adopted", "command":"printf late"
    }]})
    .to_string();
    let body = serde_json::json!({
        "id":"registered-late-response", "model":"test-model",
        "choices":[{"index":0, "finish_reason":"stop", "message":{"role":"assistant", "content":content}}],
        "usage":{"prompt_tokens":11, "completion_tokens":3, "total_tokens":14}
    }).to_string();
    socket.write_all(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    ).as_bytes()).await.unwrap();
}

pub(super) async fn read_request(socket: &mut tokio::net::TcpStream) {
    let mut bytes = Vec::new();
    loop {
        let mut chunk = [0; 4096];
        let n = socket.read(&mut chunk).await.unwrap();
        assert!(n > 0 && bytes.len() + n <= 1024 * 1024);
        bytes.extend_from_slice(&chunk[..n]);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&bytes[..end]).unwrap();
            assert!(headers.starts_with("POST "));
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            if bytes.len() >= end + 4 + length {
                return;
            }
        }
    }
}
