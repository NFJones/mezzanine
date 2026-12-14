//! A settled auxiliary response is not a permit to start another macro step.

use super::*;
use crate::host::async_runtime::AsyncRuntimeSessionActor;
use crate::runtime::{RuntimeBudgetNativeClaimPreparation, RuntimeSideEffect};
use futures_util::FutureExt;
use mez_agent::token_budget::TokenLimit;
use std::os::unix::fs::PermissionsExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn budget_macro_judge_receipt_does_not_grant_the_followup() {
    Box::pin(qualify(JudgeCase::Lift)).await;
}

#[tokio::test]
async fn budget_macro_judge_terminal_receipt_can_retire_at_equality() {
    for success in [false, true] {
        Box::pin(qualify(JudgeCase::Terminal { success })).await;
    }
}

#[tokio::test]
async fn budget_macro_judge_denial_retains_original_child_result() {
    Box::pin(qualify(JudgeCase::Hold)).await;
}

#[derive(Clone, Copy)]
enum JudgeCase {
    Lift,
    Terminal { success: bool },
    Hold,
}

async fn qualify(case: JudgeCase) {
    use super::remember_retirement::publish_policy;
    let terminal = matches!(case, JudgeCase::Terminal { .. });
    let (mut service, primary) = super::super::incomplete::offline_service_fixture();
    let path = service
        .agent_transcript_store()
        .unwrap()
        .root()
        .parent()
        .unwrap()
        .to_owned();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut root = super::super::budget_custody::FixtureRoot(Some(path.clone()));
    let store = TokenUsageStore::new(path.join("usage.sqlite"));
    let macro_dir = path.join("macros/release-check");
    std::fs::create_dir_all(&macro_dir).unwrap();
    let mut macro_source = String::from(
        "---\nname: release-check\ndescription: Release readiness workflow\n---\n\n## Steps\n\n1. Inspect release notes.\n",
    );
    if !matches!(case, JudgeCase::Terminal { success: true }) {
        macro_source.push_str("2. Summarize release blockers.\n");
    }
    std::fs::write(macro_dir.join("MACRO.md"), macro_source).unwrap();
    service.set_config_root(path);
    service
        .execute_agent_shell_command(&primary, "#release-check")
        .unwrap();
    let first = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.cooperation_mode.as_deref() == Some("macro-step"))
        .unwrap()
        .clone();
    let turn = first.parent_turn_id.clone().unwrap();
    service
        .agent_turn_ledger_mut()
        .finish_turn(&first.turn_id, AgentTurnState::Completed)
        .unwrap();
    service
        .emit_subagent_task_result_for_state(&first, AgentTurnState::Completed)
        .unwrap();
    assert_eq!(service.macro_judge_step_index_for_turn(&turn), Some(0));
    let agent = AgentId::opaque("agent-%1").unwrap();
    service.enable_runtime_budget_membership_for_tests();
    let preparation = service.prepare_agent_provider_work(&turn).unwrap();
    let prepared = RuntimeSessionService::execute_agent_provider_preparation(preparation).await;
    service.apply_agent_provider_preparation(prepared).unwrap();
    let mut dispatch = service
        .claim_configured_agent_provider_task(&agent, &turn)
        .unwrap()
        .unwrap();
    service
        .record_claimed_agent_provider_task(&dispatch, 7, 30_000)
        .unwrap();
    dispatch.claim_generation = 7;
    assert!(dispatch.macro_judge_request.is_some());
    let publication = BudgetPolicyPublication {
        namespace: dispatch
            .budget_owner
            .as_ref()
            .unwrap()
            .member
            .namespace
            .clone(),
        id: BudgetReceiptId::new("macro-original").unwrap(),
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
    tokio::task::spawn_blocking(move || {
        writer
            .begin_budget_policy_publication(&publication)
            .unwrap();
        writer
            .reconcile_budget_policy_publication(&publication, &publication.proposed.digest)
            .unwrap();
    })
    .await
    .unwrap();
    service.use_provider_settlement_effect_adapter();
    if terminal {
        let mut layers = service.config_layers().to_vec();
        layers[0]
            .text
            .push_str("\n[hooks.macro_close]\nevent=\"pane_close\"\nprogram=\"/bin/true\"\n");
        service.replace_config_layers_async(layers).await.unwrap();
        service.use_hook_effect_adapter();
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        OpenAiCompatibleChatCompletionsProvider::without_auth(ReqwestProviderHttpTransport)
            .unwrap()
            .with_provider_id("local-chat")
            .unwrap()
            .with_streaming_options_for_test(false)
            .unwrap()
            .with_endpoint(format!("http://{}/v1", listener.local_addr().unwrap()));
    dispatch.provider =
        crate::runtime::RuntimeAgentProviderDispatchProvider::OpenAiCompatible(provider);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        let body = loop {
            let mut chunk = [0; 2048];
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            bytes.extend_from_slice(&chunk[..n]);
            assert!(bytes.len() < 1024 * 1024);
            if let Some(end) = bytes.windows(4).position(|s| s == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                if bytes.len() >= end + 4 + length {
                    break &bytes[end + 4..end + 4 + length];
                }
            }
        };
        assert!(
            std::str::from_utf8(body)
                .unwrap()
                .contains("Inspect release notes.")
        );
        let content = match case {
            JudgeCase::Terminal { success: false } => serde_json::json!({"outcome":"stop_failure","step_success":false,"rationale":"review failed","adapted_prompt":null,"user_message":"Need revised release notes"}),
            JudgeCase::Terminal { success: true } => serde_json::json!({"outcome":"finish_success","step_success":true,"rationale":"review complete","adapted_prompt":null,"user_message":null}),
            _ => serde_json::json!({"outcome":"continue_with_adapted_prompt","step_success":true,"rationale":"review passed","adapted_prompt":"Summarize the verified blockers.","user_message":null}),
        }.to_string();
        let body = serde_json::json!({"id":"macro-judge","model":"test-model","choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":3,"total_tokens":14}}).to_string();
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    });

    // An optional trace must not own the already-accounted judgment, whether
    // it requests a new step or retires the original run.
    service.fail_next_macro_judge_completion_trace_for_tests();
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let exercise = std::panic::AssertUnwindSafe(async {
            use crate::host::async_runtime::tests::actor_fixture::{
                drain_after_metadata, settle_startup_retention,
            };
            settle_startup_retention(&handle).await;
            let (event, _) = tokio::time::timeout(Duration::from_secs(8),
                monitor_runtime_agent_provider_dispatch(handle.clone(), agent, turn.clone(), dispatch, Default::default())
            ).await.unwrap().unwrap().unwrap();
            let RuntimeEvent::AgentProvider(AgentProviderEvent::BudgetSettled { completion, settlement }) = &event else {
                panic!("macro worker must deliver a sealed settled response: {event:?}");
            };
            let (_, released) = settlement.observations();
            assert_eq!(released.state(), crate::storage::token_usage::budget::receipts::BudgetSettlementState::WithinKnownLimits);
            assert_eq!(released.known, UsageTotals { input: 11, output: 3 });
            assert!(matches!(completion.as_ref(), AgentProviderEvent::Completed { execution, .. }
                if execution.request.interaction_kind == mez_agent::ModelInteractionKind::MacroJudge
                    && !execution.final_turn && execution.terminal_state == AgentTurnState::Running));
            // The worker has already released the receipt. The next writer
            // must nevertheless consult the newly exhausted durable policy.
            publish_policy(&store, "macro-recross", 'c', BudgetLimits { input: TokenLimit::Limited(11), output: TokenLimit::Unlimited }).await;
            let mut batch = RuntimeEventBatch::new();
            batch.push(event);
            assert_eq!(handle.submit_runtime_events(batch).await.unwrap().applied, 1);
            let phases = drain_after_metadata(&handle).await.into_iter()
                .filter_map(|effect| match effect {
                    RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == turn && work.is_metadata_phase() => Some(work),
                    _ => None,
                }).collect::<Vec<_>>();
            if terminal {
                assert!(phases.is_empty());
                let hooks = Box::pin(handle.drain_hook_side_effects(64)).await.unwrap();
                assert!(hooks.is_empty(),
                    "terminal macro cleanup offered an unclaimed program observer: {hooks:?}");
                return;
            }
            let [work] = phases.as_slice() else { panic!("expected the original macro judge phase"); };
            let RuntimeBudgetNativeClaimPreparation::Work(query) = handle.prepare_budget_persistence_work(work.clone()).await.unwrap() else { panic!("missing original writer query"); };
            let denied = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
            assert!(denied.writer_numerically_denied_for_tests());
            assert!(handle.finish_budget_persistence_work(denied).await.unwrap().is_none());
            assert!(handle.agent_turn_is_running(&turn).await.unwrap());
            if matches!(case, JudgeCase::Hold) {
                return;
            }
            publish_policy(&store, "macro-lift", 'd', BudgetLimits::default()).await;
            // No timer service runs in this fixture. Deliver the actor's own
            // idle-cleanup token after the persistence writer's retry delay.
            let idle_key = handle.drain_timer_side_effects(128).await.unwrap().into_iter()
                .filter_map(|effect| match effect {
                    RuntimeSideEffect::ScheduleTimer { key, .. }
                        if key.kind == crate::runtime::RuntimeTimerKind::IdleCleanup => Some(key),
                    _ => None,
                }).last().expect("the original hold requires idle maintenance");
            tokio::time::sleep(Duration::from_millis(1100)).await;
            let mut timer = RuntimeEventBatch::new();
            timer.push(RuntimeEvent::Timer(crate::runtime::TimerEvent { key: idle_key, now_ms: 0 }));
            assert_eq!(handle.submit_runtime_events(timer).await.unwrap().applied, 1);
            let reoffered = drain_after_metadata(&handle).await.into_iter()
                .filter_map(|effect| match effect {
                    RuntimeSideEffect::SettleAgentProviderPersistence { work } if work.turn.turn_id == turn && work.is_metadata_phase() => Some(work),
                    _ => None,
                }).collect::<Vec<_>>();
            assert_eq!(reoffered.as_slice(), std::slice::from_ref(work));
            let RuntimeBudgetNativeClaimPreparation::Work(query) = handle.prepare_budget_persistence_work(reoffered.into_iter().next().unwrap()).await.unwrap() else { panic!("missing fresh writer query after lift"); };
            let grant = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
            assert!(grant.writer_claimed_for_tests());
            assert!(handle.finish_budget_persistence_work(grant).await.unwrap().is_none());
            assert!(matches!(handle.prepare_budget_persistence_work(work.clone()).await.unwrap(), RuntimeBudgetNativeClaimPreparation::Refused));
        }).catch_unwind().await;
        handle.shutdown().await.unwrap();
        exercise
    };
    let (exercise, mut exit) = tokio::join!(Box::pin(control), Box::pin(actor.run()));
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    let server_result = if server.is_finished() {
        server.await
    } else {
        server.abort();
        server.await
    };
    let children = exit
        .service
        .agent_turn_ledger()
        .turns()
        .iter()
        .filter(|entry| entry.parent_turn_id.as_deref() == Some(&turn))
        .cloned()
        .collect::<Vec<_>>();
    let run = exit.service.macro_run_for_tests(&turn).cloned();
    let state = exit.service.agent_turn_ledger().turn(&turn).unwrap().state;
    let joins = exit.service.joined_subagent_dependency_count();
    let child_closed = !exit
        .service
        .session()
        .windows()
        .iter()
        .flat_map(|window| window.panes())
        .any(|pane| pane.id.as_str() == first.pane_id);
    exit.service.terminate_all_pane_processes().unwrap();
    drop((exit, handle, store));
    joined.unwrap().unwrap();
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
    server_result.unwrap();
    if let JudgeCase::Terminal { success } = case {
        assert!(run.is_none());
        assert!(child_closed, "terminal macro did not close its owned pane");
        assert_eq!(
            state,
            if success {
                AgentTurnState::Completed
            } else {
                AgentTurnState::Failed
            }
        );
        assert_eq!(children.len(), 1);
    } else if matches!(case, JudgeCase::Hold) {
        assert_eq!(children.len(), 1);
        assert_eq!(joins, 0);
        let run = run.unwrap();
        assert_eq!(run.current_step, 0);
        assert!(run.steps[0].task_result.as_ref().unwrap().success);
        assert!(run.steps[0].judgment.is_none());
        assert!(run.steps[1].submitted_prompt.is_none());
    } else {
        assert_eq!(children.len(), 2);
        let run = run.unwrap();
        assert!(run.steps[0].task_result.as_ref().unwrap().success);
        assert_eq!(
            run.steps[1].submitted_prompt.as_deref(),
            Some("Summarize the verified blockers.")
        );
    }
}
