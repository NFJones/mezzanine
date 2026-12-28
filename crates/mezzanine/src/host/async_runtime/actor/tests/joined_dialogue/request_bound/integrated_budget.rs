//! Connected staged budget admission and original targeted-wait settlement.
//! The fixture drives one serialized actor; only the loopback provider and
//! private policy storage replace external infrastructure.

use super::*;
use crate::host::async_runtime::client::{
    join_budget_shell_for_fixture, monitor_budget_dispatch_for_fixture,
};
use crate::integrations::agent::provider::OpenAiCompatibleChatCompletionsProvider;
use crate::integrations::http::ReqwestProviderHttpTransport;
use crate::runtime::RuntimeAgentProviderDispatchProvider;
use crate::storage::token_usage::TokenUsageStore;
use crate::storage::token_usage::budget::{
    membership::BudgetMembership, operations::BudgetPolicyOperation,
};
use futures_util::FutureExt;
use mez_agent::messaging::{Envelope, MessageScope, Recipient};
use mez_agent::token_budget::{BudgetLimits, BudgetOverride, TokenLimit, UsageTotals};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A live descendant crosses both unchanged limits. The actor must retain the
/// original inference while settling a separate correlated reply, and reoffer
/// the original parent only after both durable budget dimensions allow work.
#[tokio::test(flavor = "current_thread")]
async fn request_bound_actor_child_crossing_keeps_original_wait_and_release() {
    Box::pin(qualify()).await;
}

/// Drive the monitor and its ordinary request ingress while exercising the
/// same actor that owns the parent's original dependency and reacquisition.
async fn qualify() {
    let (mut actor, parent, child, mut generations, primary) =
        Box::pin(actor_fixture_with_storage(
            3,
            vec![AgentAction {
                id: "issued-shell-sibling".into(),
                payload: AgentActionPayload::SpawnAgent {
                    role: "default".into(),
                    placement: "new-window".into(),
                    cooperation_mode: "explore-only".into(),
                    read_scopes: None,
                    write_scopes: None,
                    session_mode: None,
                    size: None,
                    reasoning_effort: None,
                    lifetime: mez_agent::SubagentLifetime::Persistent,
                    objective: Some("Run the original shell fixture".into()),
                    task_prompt: "Return native shell evidence".into(),
                },
            }],
            mez_agent::SubagentLifetime::Persistent,
            true,
            false,
        ))
        .await;
    let sibling = actor
        .service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id != parent.turn_id && turn.turn_id != child.turn_id)
        .expect("the second real descendant")
        .clone();
    assert!(
        actor
            .service
            .validate_native_agent_surface_startup(&sibling.pane_id)
            .unwrap()
    );
    actor.service.start_ready_agent_turns().unwrap();
    actor.service.set_pane_approval_policy_override(
        &sibling.pane_id,
        Some(mez_agent::ApprovalPolicy::AutoAllow),
    );
    Box::pin(step(
        &mut actor,
        &sibling,
        vec![
            AgentAction {
                id: "pre-crossing-shell".into(),
                payload: AgentActionPayload::ShellCommand {
                    summary: "Return original native evidence".into(),
                    command: "printf INTEGRATED_NATIVE_RESULT".into(),
                    interactive: false,
                    stateful: false,
                    timeout_ms: Some(2_000),
                },
            },
            AgentAction {
                id: "unissued-shell".into(),
                payload: AgentActionPayload::ShellCommand {
                    summary: "Retain an unissued sibling across the crossing".into(),
                    command: "printf UNISSUED_NATIVE_RESULT".into(),
                    interactive: false,
                    stateful: false,
                    timeout_ms: Some(2_000),
                },
            },
        ],
        &mut generations,
    ))
    .await;
    let shell = actor.service.agent_turn_executions()[&sibling.turn_id].action_results[0].clone();
    assert_eq!(shell.status, mez_agent::ActionStatus::Running);
    let peer = actor
        .service
        .ensure_runtime_message_identity(
            "agent-integrated-budget-answerer",
            None,
            "worker",
            &[],
            async_runtime_current_unix_millis(),
        )
        .unwrap();
    let message = Box::pin(request(
        &mut actor,
        &parent,
        peer.agent_id.as_str(),
        &mut generations,
    ))
    .await;
    let wait = Box::pin(claim(&mut actor, &parent)).await;
    assert!(generations.insert(wait.claim_generation));
    let execution = Box::pin(execute(
        &wait,
        &response(vec![AgentAction {
            id: "action-1".into(),
            payload: AgentActionPayload::Wait {
                for_message: Some(message.clone()),
                from_agent: None,
            },
        }]),
    ))
    .await;
    Box::pin(enroll_original_root(&mut actor, &parent)).await;
    publish_initial_policy(&actor, &parent);
    assert_eq!(Box::pin(complete(&mut actor, &wait, execution)).await, 1);
    drop(wait);
    Box::pin(settle_provider_work(&mut actor)).await;
    let store = TokenUsageStore::new(actor.1.join("usage.sqlite"));
    let member = store
        .budget_membership(&parent.conversation_id)
        .unwrap()
        .unwrap()
        .0;
    let root = (member.namespace.clone(), member.root.as_str().to_owned());
    assert!(actor.service.budget_request_wait_pending_for_tests(&root));
    for turn in [&child, &sibling] {
        actor
            .service
            .capture_runtime_budget_inheritance(&parent.conversation_id, &turn.pane_id)
            .unwrap();
        let work = actor
            .service
            .prepare_runtime_budget_membership(&turn.turn_id)
            .unwrap()
            .unwrap();
        let enrolled = tokio::task::spawn_blocking(move || work.execute())
            .await
            .unwrap();
        actor
            .service
            .apply_runtime_budget_membership(enrolled)
            .unwrap();
    }

    let limit = BudgetLimits {
        input: TokenLimit::Limited(11),
        output: TokenLimit::Limited(3),
    };
    policy(&store, &member, "integrated-initial", limit).await;
    assert_eq!(
        store.budget_account(&member.root).unwrap().known,
        UsageTotals::default()
    );
    for turn in [&parent, &child, &sibling] {
        actor
            .service
            .cancel_agent_session_title_task(&turn.conversation_id);
    }
    // Pane retirement alone does not prove native worker/workload cleanup.
    // Preserve this root on any failure from the first claim through teardown.
    actor.2 = true;
    let handle = actor.3.clone();
    let native = Box::pin(drive(
        &mut actor,
        handle.claim_native_shell_action(sibling.turn_id.clone(), shell.action_id.clone()),
    ))
    .await
    .unwrap()
    .expect("budget writer must qualify the original shell before crossing");
    assert!(!native.capability_probe_only);
    let outcome = Box::pin(join_budget_shell_for_fixture(native))
        .await
        .unwrap();
    assert_eq!(
        outcome.worker_retirement,
        crate::runtime::RuntimeNativeWorkerRetirement::JoinedWithOutcome
    );
    assert!(outcome.result.is_ok() && outcome.direct_workload_cleanup_verified);
    let mut dispatch = Box::pin(claim(&mut actor, &child)).await;
    let owner = &dispatch
        .budget_owner
        .as_ref()
        .expect("child budget owner")
        .member;
    assert_eq!(owner.root, member.root);
    assert_eq!(owner.namespace, member.namespace);
    assert_eq!(owner.conversation, child.conversation_id);
    assert_ne!(owner.conversation, member.conversation);
    let (provider, server) =
        endpoint(&dispatch.model_profile.provider, "original descendant").await;
    dispatch.provider = provider;
    let (cancel, cancellation) = tokio::sync::watch::channel(false);
    let mut monitor = tokio::spawn(monitor_budget_dispatch_for_fixture(
        handle.clone(),
        dispatch,
        cancellation.clone(),
    ));
    let mut monitor_joined = false;
    let mut server = Some(server);
    let exercise = std::panic::AssertUnwindSafe(Box::pin(async {
        let projection = store.budget_policy_projection().unwrap();
        let account = store.budget_account(&member.root).unwrap();
        assert_eq!(account.known, UsageTotals::default());
        tokio::time::timeout(Duration::from_secs(10), async {
            while !actor.service.budget_activity_has_only_numeric_hold_for_tests(&parent.turn_id) {
                tokio::select! {
                    event = &mut monitor => {
                        monitor_joined = true;
                        panic!("original child completion escaped before a lift: {event:?}");
                    }
                    ingress = super::super::super::completion_source_handoff::next_completion(&mut actor) => {
                        assert!(!Box::pin(actor.handle_request(ingress)).await);
                    }
                }
            }
        }).await.expect("child did not publish its unchanged-limit crossing");
        assert_eq!(store.budget_policy_projection().unwrap(), projection);
        // The completion crossing fences immediately; a durable activity read
        // supplies the policy fields for the root report.
        Box::pin(refresh_original_wait_budget(&mut actor, &parent)).await;
        let report = actor.service.runtime_budget_root_report(&root).unwrap();
        assert_eq!(report.known, UsageTotals { input: 11, output: 3 });
        assert_eq!(report.limits, Some(limit));
        assert!(report.exhausted_input && report.exhausted_output);
        assert!(report.pending_components.contains(&"targeted wait"));
        assert!(report.pending_components.contains(&"retained provider result"));
        assert!(report.pending_components.contains(&"native shell"));
        let request = join_endpoint(&mut server).await.unwrap().unwrap();
        assert_eq!(request["model"], "test");

        let title = crate::host::async_runtime::client::queue_independent_title(&mut actor.service, &primary);
        drive(&mut actor, async {
            handle.execute_terminal_command(primary.clone(), "list-panes".into()).await.unwrap();
            crate::host::async_runtime::client::settle_independent_title_in_fixture(&handle, &member, title).await;
        }).await;

        assert_eq!(actor.service.agent_turn_executions()[&sibling.turn_id].action_results[0], shell);
        let mut native = RuntimeEventBatch::new();
        native.push(RuntimeEvent::NativeShell(outcome));
        assert_eq!(actor.apply_runtime_event_batch(native.clone()).await.unwrap().applied, 1);
        assert_eq!(actor.apply_runtime_event_batch(native).await.unwrap().applied, 0);
        let completed = &actor.service.agent_turn_executions()[&sibling.turn_id].action_results[0];
        assert_eq!(completed.action_id, shell.action_id);
        assert_eq!(completed.status, mez_agent::ActionStatus::Succeeded);
        assert!(!actor.service.native_shell_join_pending_for_tests(&root));

        let unissued = actor.service.agent_turn_executions()[&sibling.turn_id].action_results[1].clone();
        assert_eq!(unissued.status, mez_agent::ActionStatus::Running);
        let preparation = drive(&mut actor, handle.prepare_budget_native_shell_claim(
            sibling.turn_id.clone(), unissued.action_id.clone(),
        )).await.unwrap();
        let crate::runtime::RuntimeBudgetNativeClaimPreparation::Work(work) = preparation else {
            panic!("the next unissued shell must reach the numeric writer");
        };
        let denied = tokio::task::spawn_blocking(move || work.execute()).await.unwrap();
        assert!(denied.writer_numerically_denied_for_tests());
        assert!(drive(&mut actor, handle.finish_budget_native_shell_claim(denied)).await.unwrap().is_none());
        assert_eq!(actor.service.agent_turn_executions()[&sibling.turn_id].action_results[1], unissued);

        let now = async_runtime_current_unix_millis();
        actor.service.message_service_mut().accept_at_with_scope(
            &peer.agent_id,
            Envelope {
                protocol: "mmp/1", id: "integrated-original-reply".into(),
                message_type: "send".into(), time: format!("fixture:{now}"), sender: peer.clone(),
                recipient: Recipient::Agent(AgentId::opaque(parent.agent_id.clone()).unwrap()),
                correlation_id: Some(message), ttl_ms: None,
                content_type: "text/plain; charset=utf-8".into(), payload: "INTEGRATED_ORIGINAL_REPLY".into(),
                extension_fields: Vec::new(),
            },
            MessageScope::Session, now,
        ).unwrap();
        for _ in 0..2 { actor.service.deliver_pending_runtime_agent_messages(now).unwrap(); }
        assert_outcome(&actor, &parent, "reply", true);
        assert!(!actor.service.budget_request_wait_pending_for_tests(&root));
        Box::pin(assert_budget_held_reacquisition(&mut actor, &parent)).await;

        let partial = BudgetLimits { input: TokenLimit::Limited(100), ..limit };
        policy(&store, &member, "integrated-partial", partial).await;
        Box::pin(refresh_original_wait_budget(&mut actor, &parent)).await;
        let report = actor.service.runtime_budget_root_report(&root).unwrap();
        assert_eq!(report.limits, Some(partial));
        assert!(!report.exhausted_input && report.exhausted_output);
        assert!(!monitor.is_finished());
        Box::pin(assert_budget_held_reacquisition(&mut actor, &parent)).await;

        policy(&store, &member, "integrated-full", BudgetLimits {
            input: partial.input, output: TokenLimit::Limited(100),
        }).await;
        for _ in 0..2 {
            Box::pin(refresh_original_wait_budget(&mut actor, &parent)).await;
            assert_original_wait_offers(&actor, &parent, 1);
        }
        let event = drive(&mut actor, &mut monitor).await;
        monitor_joined = true;
        let event = event.unwrap().unwrap().expect("original child completion");
        let mut batch = RuntimeEventBatch::new();
        batch.push(event);
        assert_eq!(actor.apply_runtime_event_batch(batch.clone()).await.unwrap().applied, 1);
        assert_eq!(actor.apply_runtime_event_batch(batch).await.unwrap().applied, 0);
        Box::pin(settle_provider_work(&mut actor)).await;

        let mut resumed = Box::pin(claim(&mut actor, &parent)).await;
        assert!(generations.insert(resumed.claim_generation));
        assert_eq!(resumed.turn.conversation_id, parent.conversation_id);
        let blocks = resumed.context.durable().blocks();
        assert_eq!(blocks.iter().filter(|block| block.label.starts_with("request-handoff:")).count(), 1);
        assert_eq!(blocks.iter().filter(|block| block.content.contains("INTEGRATED_ORIGINAL_REPLY")).count(), 1);
        assert_original_wait_offers(&actor, &parent, 0);
        let (provider, parent_server) = endpoint(&resumed.model_profile.provider, "original parent resumed").await;
        resumed.provider = provider;
        server = Some(parent_server);
        monitor = tokio::spawn(monitor_budget_dispatch_for_fixture(handle.clone(), resumed, cancellation));
        monitor_joined = false;
        let event = drive(&mut actor, &mut monitor).await;
        monitor_joined = true;
        let event = event.unwrap().unwrap().expect("original parent completion");
        let request = join_endpoint(&mut server).await.unwrap().unwrap();
        assert_eq!(request["model"], "test");
        assert!(request.to_string().contains("INTEGRATED_ORIGINAL_REPLY"));
        let mut batch = RuntimeEventBatch::new();
        batch.push(event);
        assert_eq!(actor.apply_runtime_event_batch(batch.clone()).await.unwrap().applied, 1);
        assert_eq!(actor.apply_runtime_event_batch(batch).await.unwrap().applied, 0);
        Box::pin(settle_provider_work(&mut actor)).await;
        assert_eq!(actor.service.agent_turn_ledger().turn(&parent.turn_id).unwrap().state, AgentTurnState::Completed);
        assert_eq!(store.budget_account(&member.root).unwrap().known, UsageTotals { input: 22, output: 6 });
    })).catch_unwind().await;
    if let Some(server) = server {
        server.abort();
        let _ = server.await;
    }
    if !monitor_joined {
        // Continue serving the exact monitor's receipt and retirement requests.
        cancel.send_replace(true);
        if tokio::time::timeout(Duration::from_secs(4), drive(&mut actor, &mut monitor))
            .await
            .is_err()
        {
            monitor.abort();
            let _ = monitor.await;
            eprintln!("monitor retirement not verified for {}", actor.1.display());
        }
    }
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
    actor.2 = false;
}

/// Remove a consumed join even when the endpoint panicked. On timeout, the
/// unconsumed handle stays with the caller for explicit abort and join.
async fn join_endpoint<T>(
    server: &mut Option<tokio::task::JoinHandle<T>>,
) -> std::result::Result<std::result::Result<T, tokio::task::JoinError>, tokio::time::error::Elapsed>
{
    let joined = tokio::time::timeout(Duration::from_secs(5), server.as_mut().unwrap()).await?;
    server.take();
    Ok(joined)
}

/// An endpoint panic consumes its join just like success. The caller must be
/// able to continue retiring the provider monitor without polling it twice.
#[tokio::test]
async fn request_bound_actor_failed_budget_endpoint_consumes_its_join() {
    let mut server = Some(tokio::spawn(async { panic!("fixture endpoint failed") }));
    assert!(
        join_endpoint(&mut server)
            .await
            .unwrap()
            .unwrap_err()
            .is_panic()
    );
    assert!(server.is_none());
}

/// Apply an actor-facing future without substituting a synchronous service
/// call for any of its serialized requests.
async fn drive<F: std::future::Future>(actor: &mut DialogueActor, future: F) -> F::Output {
    tokio::pin!(future);
    loop {
        tokio::select! {
            biased;
            result = &mut future => return result,
            ingress = super::super::super::completion_source_handoff::next_completion(actor) => {
                assert!(!Box::pin(actor.handle_request(ingress)).await);
            }
        }
    }
}

/// Change only this exact root's limits through the durable operations port.
async fn policy(
    store: &TokenUsageStore,
    member: &BudgetMembership,
    id: &str,
    limits: BudgetLimits,
) {
    let store = store.clone();
    let operation = BudgetPolicyOperation {
        id: id.into(),
        namespace: member.namespace.clone(),
        root: member.root.clone(),
        input: Some(BudgetOverride::Explicit(limits.input)),
        output: Some(BudgetOverride::Explicit(limits.output)),
    };
    tokio::task::spawn_blocking(move || store.commit_budget_policy(&operation))
        .await
        .unwrap()
        .unwrap();
}

/// Read one bounded real request and return equality-crossing usage in the
/// wire response. The caller owns the endpoint join on both success and failure.
async fn endpoint(
    provider: &str,
    answer: &str,
) -> (
    RuntimeAgentProviderDispatchProvider,
    tokio::task::JoinHandle<serde_json::Value>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        OpenAiCompatibleChatCompletionsProvider::without_auth(ReqwestProviderHttpTransport)
            .unwrap()
            .with_provider_id(provider)
            .unwrap()
            .with_streaming_options_for_test(false)
            .unwrap()
            .with_endpoint(format!("http://{}/v1", listener.local_addr().unwrap()));
    let content = serde_json::json!({"rationale":"integrated fixture","actions":[{"type":"say","status":"final","content_type":"text/plain; charset=utf-8","text":answer}]}).to_string();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        let request: serde_json::Value = loop {
            let mut chunk = [0; 4096];
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0 && bytes.len() + n <= 1024 * 1024);
            bytes.extend_from_slice(&chunk[..n]);
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let length: usize = std::str::from_utf8(&bytes[..end])
                    .unwrap()
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap();
                let start = end + 4;
                assert!(length <= 1024 * 1024 - start);
                if bytes.len() >= start + length {
                    break serde_json::from_slice(&bytes[start..start + length]).unwrap();
                }
            }
        };
        let body = serde_json::json!({"id":"integrated-budget","choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":3,"total_tokens":14}}).to_string();
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        request
    });
    (
        RuntimeAgentProviderDispatchProvider::OpenAiCompatible(provider),
        server,
    )
}
