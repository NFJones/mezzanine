//! A real stdio tools/call may finish before its actor receives the result.
//! Its generated server records one call; refusal must retain the exact result
//! and leased transport, with no duplicate call or canonical adoption.

use super::*;

#[derive(Clone, Copy)]
enum CompletionAuditCase {
    WorkerSurvival,
    DisabledPolicyCustody,
    EnabledAppendFailure,
}

#[test]
fn runtime_mcp_completion_contains_required_audit_refusal() {
    run_completion_audit_refusal_case(CompletionAuditCase::WorkerSurvival);
}

/// The forced retirement path must keep the committed source and first error
/// even when the ordinary worker can finish without accepting the audit gate.
#[test]
fn runtime_mcp_completion_audit_refusal_retains_original_source() {
    run_completion_audit_refusal_case(CompletionAuditCase::DisabledPolicyCustody);
}

/// Stop enters original-owner retirement but cannot discard the required failure
/// or rerun the already completed external call.
#[test]
fn runtime_mcp_completion_audit_refusal_survives_live_stop() {
    let mut body = heap_pinned_live_stop_after_audit_refusal();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(body.as_mut());
}

#[inline(never)]
fn heap_pinned_live_stop_after_audit_refusal()
-> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
    Box::pin(live_stop_after_audit_refusal())
}

async fn live_stop_after_audit_refusal() {
    use crate::security::audit::{AuditConfig, AuditLog};
    use std::time::Duration;

    let (root, mut service, dispatch) = Box::pin(claim_counted_fixture_call()).await;
    let turn = dispatch.turn.clone();
    let action_id = dispatch.action.id.clone();
    let (_, group) = service
        .completion_source_group_for_tests(&turn.turn_id)
        .unwrap();
    let primary = service.session().layout_owner_client_id().unwrap().clone();
    let audit_path = root.join("stop-audit.jsonl");
    let writer = AuditLog::new(AuditConfig {
        enabled: false,
        required: true,
        path: audit_path.clone(),
        hash_chain: true,
    });
    let original_refusal = writer.required_disabled_refusal().unwrap();
    service.set_audit_log(writer);
    let (handle, actor) =
        AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
    let client = async {
        let outcome = execute_approved_external_action(handle.clone(), dispatch).await;
        let stop = handle
            .execute_agent_shell_command(primary, "/stop".into())
            .await;
        let state = handle.lifecycle_state().await;
        handle.shutdown().await.unwrap();
        (outcome, stop, state)
    };
    let ((outcome, stop, state), mut exit) = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(client, actor.run())
    })
    .await
    .expect("external completion, Stop, and actor shutdown must finish");
    let retained = exit
        .service
        .original_completion_source_for_tests(&turn.turn_id, &group);
    let failures = exit
        .service
        .completion_required_failures_for_tests(&turn.turn_id);
    let pending = exit.service.agent_provider_task_is_pending(&turn.turn_id);
    let calls = fs::read_to_string(root.join("calls"));
    let audit_written = audit_path.exists();
    exit.service.terminate_all_pane_processes().unwrap();
    drop(exit);
    fs::remove_dir_all(root).unwrap();

    assert!(outcome.unwrap().is_none());
    assert_eq!(state.unwrap(), RuntimeLifecycleState::Running);
    assert!(!pending);
    assert!(!audit_written);
    assert_eq!(calls.unwrap().lines().count(), 1);
    let (execution, context, cause) = retained.expect("Stop must retain the original group");
    let cause = cause.unwrap();
    assert_eq!(cause.kind(), original_refusal.kind());
    assert_eq!(cause.message(), original_refusal.message());
    let stop: serde_json::Value = serde_json::from_str(&stop.unwrap()).unwrap();
    assert_eq!(stop["pane_id"], turn.pane_id);
    assert_eq!(stop["command"], "stop");
    assert_eq!(stop["kind"], "display");
    assert!(stop["turn"].is_null());
    assert_eq!(
        stop["body"],
        format!(
            "agent command error: {} (forbidden)",
            original_refusal.message()
        )
    );
    assert_eq!(failures.first().unwrap().0, "external_audit_policy_refused");
    let result = execution
        .action_results
        .iter()
        .find(|result| result.action_id == action_id)
        .unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.content_text().contains("hello from mcp"));
    let label = format!("action result {action_id}");
    let results = context
        .chronology()
        .iter()
        .filter(|event| {
            event
                .execution_group_id()
                .is_some_and(|id| id.as_str() == group)
                && event.block().source == mez_agent::context::ContextSourceKind::ActionResult
                && event.block().label == label
        })
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].block().content,
        mez_agent::action_result_context_content(result)
    );
}

/// An enabled writer enters append before its file-open error. That error
/// must not become a pre-append policy refusal or allow provider continuation.
#[test]
fn runtime_mcp_completion_enabled_audit_append_error_remains_unqualified() {
    run_completion_audit_refusal_case(CompletionAuditCase::EnabledAppendFailure);
}

/// Only the first callback for the actual attempt qualifies for local audit
/// refusal. Wrong attempts and duplicate delivery cannot acquire that proof.
#[test]
fn runtime_mcp_completion_audit_refusal_preserves_attempt_identity() {
    let mut body = heap_pinned_audit_refusal_attempt_case();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(body.as_mut());
}

#[inline(never)]
fn heap_pinned_audit_refusal_attempt_case()
-> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
    Box::pin(audit_refusal_attempt_case())
}

async fn audit_refusal_attempt_case() {
    use crate::runtime::RuntimeApprovedExternalActionOutcome;
    use crate::security::audit::{AuditConfig, AuditLog};

    let (root, mut service, dispatch) = Box::pin(claim_counted_fixture_call()).await;
    let original = execute_counted_fixture_call(dispatch).await;
    let turn = original.turn_id.clone();
    let action = original.action_id.clone();
    let attempt = original.attempt.clone();
    let original_result = original.result.as_ref().unwrap().clone();
    let original_context = service.agent_turn_contexts()[&turn].clone();
    let audit_path = root.join("audit.jsonl");
    service.set_audit_log(AuditLog::new(AuditConfig {
        enabled: false,
        required: true,
        path: audit_path.clone(),
        hash_chain: true,
    }));
    let received = |attempt| RuntimeApprovedExternalActionOutcome {
        turn_id: turn.clone(),
        action_id: action.clone(),
        attempt,
        result: Ok(original_result.clone()),
        mcp_transport: None,
    };
    let stale = service
        .complete_external_action_with_retained_refusal(received(format!("{attempt}-stale")));
    let unchanged_before = service.agent_turn_contexts()[&turn] == original_context;
    let first = service.complete_external_action_with_retained_refusal(original);
    let context = service.agent_turn_contexts()[&turn].clone();
    let failures = service.completion_required_failures_for_tests(&turn);
    let replay = service.complete_external_action_with_retained_refusal(received(attempt.clone()));
    let unchanged_after = service.agent_turn_contexts()[&turn] == context;
    let replay_failures = service.completion_required_failures_for_tests(&turn);
    let canonical = service.agent_turn_executions()[&turn]
        .action_results
        .iter()
        .find(|result| result.action_id == action)
        .cloned();
    let pending = service.agent_provider_task_is_pending(&turn);
    let calls = fs::read_to_string(root.join("calls"));
    let audit_written = audit_path.exists();
    service.terminate_all_pane_processes().unwrap();
    drop(service);
    fs::remove_dir_all(root).unwrap();

    assert!(matches!(stale.unwrap(), (false, None)));
    assert!(unchanged_before);
    let (applied, refusal) = first.unwrap();
    assert!(!applied);
    let refusal = refusal.expect("the exact first callback owns the refusal");
    assert_eq!(refusal.kind(), crate::error::MezErrorKind::Forbidden);
    let replay = replay.expect_err("a duplicate is not newly qualified");
    assert_eq!(replay.kind(), refusal.kind());
    assert_eq!(replay.message(), refusal.message());
    assert!(unchanged_after);
    assert_eq!(failures.len(), replay_failures.len());
    assert_eq!(failures.first().unwrap().0, "external_audit_policy_refused");
    assert_eq!(canonical, Some(original_result));
    assert!(!pending);
    assert!(!audit_written);
    assert_eq!(calls.unwrap().lines().count(), 1);
}

fn run_completion_audit_refusal_case(case: CompletionAuditCase) {
    let mut body = heap_pinned_completion_audit_refusal_case(case);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(body.as_mut());
}

#[inline(never)]
fn heap_pinned_completion_audit_refusal_case(
    case: CompletionAuditCase,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
    Box::pin(completion_audit_refusal_case(case))
}

async fn completion_audit_refusal_case(case: CompletionAuditCase) {
    use crate::security::audit::{AuditConfig, AuditLog};

    let (root, mut service, dispatch) = Box::pin(claim_counted_fixture_call()).await;
    let turn = dispatch.turn.clone();
    let turn_id = turn.turn_id.clone();
    let action_id = dispatch.action.id.clone();
    let (_, group) = service.completion_source_group_for_tests(&turn_id).unwrap();
    let enabled = matches!(case, CompletionAuditCase::EnabledAppendFailure);
    #[cfg(target_os = "linux")]
    let sibling = if matches!(case, CompletionAuditCase::WorkerSurvival) {
        let store = AgentTranscriptStore::new(root.join("transcripts"));
        service.set_agent_transcript_store(store.clone());
        service.set_auth_store(AuthStore::new(
            crate::security::auth::AuthPaths::under_config_root(&root.join("auth")),
        ));
        let mut layers = service.config_layers().to_vec();
        layers[0].text.push_str("\n[agents]\nrouting=false\ndefault_provider='local-chat'\ndefault_model_profile='default'\n[providers.local-chat]\nkind='openai-compatible'\nbase_url='http://127.0.0.1:1/v1'\nmodels=['test-model']\ndefault_model='test-model'\n[model_profiles.default]\nprovider='local-chat'\nmodel='test-model'\n");
        service.replace_config_layers(layers).unwrap();
        service.use_transcript_effect_adapter();
        let (sibling, effect) = Box::pin(crate::host::async_runtime::prepare_audited_sibling(
            &mut service,
            &root,
        ))
        .await;
        assert_ne!(sibling, turn_id);
        Some((effect, store))
    } else {
        None
    };
    #[cfg(not(target_os = "linux"))]
    let sibling = None;
    let audit_path = root.join("audit.jsonl");
    if enabled {
        // A directory cannot be opened for append, even under elevated test UIDs.
        fs::create_dir(&audit_path).unwrap();
    }
    service.set_audit_log(AuditLog::new(AuditConfig {
        enabled,
        required: true,
        path: audit_path,
        hash_chain: true,
    }));
    let (worker, mut service) = if enabled {
        // Actor construction enables deferred audit writes. Use the actual
        // synchronous reducer here to observe the file-open error on entry.
        let worker = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let outcome = execute_counted_fixture_call(dispatch).await;
            service
                .complete_approved_external_action(outcome)
                .map(|_| ())
        })
        .await;
        (worker, service)
    } else {
        let (handle, actor) =
            AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
        let client = async {
            let result = if matches!(case, CompletionAuditCase::WorkerSurvival) {
                let reaped = crate::host::async_runtime::reap_ordinary_external_worker_for_tests(
                    &handle, dispatch, sibling,
                )
                .await;
                let state = tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    handle.lifecycle_state(),
                )
                .await;
                state.map(|state| {
                    reaped.and_then(|()| {
                        if state? == RuntimeLifecycleState::Running {
                            Ok(())
                        } else {
                            Err(MezError::invalid_state("actor stopped after external reap"))
                        }
                    })
                })
            } else {
                tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    execute_approved_external_action(handle.clone(), dispatch),
                )
                .await
                .map(|result| {
                    result.and_then(|event| {
                        if event.is_some() {
                            Err(MezError::invalid_state("unexpected external worker event"))
                        } else {
                            Ok(())
                        }
                    })
                })
            };
            handle.shutdown().await.unwrap();
            result
        };
        let (worker, exit) = tokio::join!(client, actor.run());
        (worker, exit.service)
    };
    let retained = service
        .agent_turn_executions()
        .get(&turn_id)
        .and_then(|execution| {
            execution
                .action_results
                .iter()
                .find(|result| result.action_id == action_id)
        })
        .cloned();
    let pending = service.agent_provider_task_is_pending(&turn_id);
    let check_retirement = !matches!(case, CompletionAuditCase::WorkerSurvival);
    let retirement = check_retirement.then(|| {
        let before = service.original_completion_source_for_tests(&turn_id, &group);
        let stop = service.prepare_completion_forced_retirement(&turn);
        let after = service.original_completion_source_for_tests(&turn_id, &group);
        let failures = service.completion_required_failures_for_tests(&turn_id);
        let pending_after = service.agent_provider_task_is_pending(&turn_id);
        (before, stop, after, failures, pending_after)
    });
    let count = fs::read_to_string(root.join("calls")).map(|calls| calls.lines().count());
    service.terminate_all_pane_processes().unwrap();
    drop(service);
    fs::remove_dir_all(root).unwrap();

    assert_eq!(count.unwrap(), 1);
    let retained =
        retained.unwrap_or_else(|| panic!("canonical result missing; worker={worker:?}"));
    assert_eq!(retained.status, ActionStatus::Succeeded);
    assert!(retained.content_text().contains("hello from mcp"));
    assert!(!pending, "the refused turn cannot continue");
    if let Some((before, stop, after, failures, pending_after)) = retirement {
        assert!(!pending_after, "retirement cannot queue a continuation");
        let (before_execution, before_context, before_error) = before.unwrap();
        let error = before_error.unwrap();
        if enabled {
            let append_error = worker.unwrap().unwrap_err();
            assert_eq!(append_error.kind(), error.kind());
            assert_eq!(append_error.message(), error.message());
        } else {
            worker.unwrap().expect("policy refusal escaped the worker");
        }
        let (kind, stage) = if enabled {
            (crate::error::MezErrorKind::Io, "external_audit_entered")
        } else {
            (
                crate::error::MezErrorKind::Forbidden,
                "external_audit_policy_refused",
            )
        };
        assert_eq!(error.kind(), kind);
        let (after_execution, after_context, after_error) = after.unwrap();
        assert_eq!(
            before_execution.action_results,
            after_execution.action_results
        );
        let label = format!("action result {action_id}");
        let mut results = before_context.chronology().iter().filter(|event| {
            event
                .execution_group_id()
                .is_some_and(|id| id.as_str() == group)
                && event.block().source == mez_agent::context::ContextSourceKind::ActionResult
                && event.block().label == label
        });
        let persisted_result = results
            .next()
            .expect("original result must commit to context");
        assert_eq!(
            persisted_result.block().content,
            mez_agent::action_result_context_content(&retained)
        );
        assert!(results.next().is_none(), "context result must commit once");
        assert_eq!(before_context.chronology(), after_context.chronology());
        assert_eq!(before_context.blocks(), after_context.blocks());
        for cause in [stop.unwrap_err(), after_error.unwrap()] {
            assert_eq!(cause.kind(), error.kind());
            assert_eq!(cause.message(), error.message());
        }
        assert_eq!(failures.first().unwrap().0, stage);
        return;
    }
    worker
        .unwrap()
        .expect("completion refusal escaped the worker");
}

#[test]
fn runtime_provider_failure_refusal_retains_issued_mcp_outcome() {
    let mut body = heap_pinned_refusal_case();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(body.as_mut());
}

#[inline(never)]
fn heap_pinned_refusal_case() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
    Box::pin(refusal_case())
}

async fn claim_counted_fixture_call() -> (
    std::path::PathBuf,
    RuntimeSessionService,
    crate::runtime::RuntimeApprovedExternalActionDispatch,
) {
    claim_counted_fixture_call_with_archive(false).await
}

/// Installs the original transcript owner before the prompt captures it.
pub(crate) async fn claim_counted_mcp_archive_fixture() -> (
    std::path::PathBuf,
    RuntimeSessionService,
    crate::runtime::RuntimeApprovedExternalActionDispatch,
) {
    claim_counted_fixture_call_with_archive(true).await
}

async fn claim_counted_fixture_call_with_archive(
    archive: bool,
) -> (
    std::path::PathBuf,
    RuntimeSessionService,
    crate::runtime::RuntimeApprovedExternalActionDispatch,
) {
    let root = temp_root("mcp-provider-failure-refusal");
    fs::create_dir_all(&root).unwrap();
    let calls = root.join("calls");
    let script = runtime_mcp_fixture_script(false).replace(
        "  *'\"method\":\"tools/call\"'*)\n",
        &format!(
            "  *'\"method\":\"tools/call\"'*)\nprintf '%s\\n' \"$line\" >> '{}'\n",
            calls.display()
        ),
    );
    let mut service = test_runtime_service();
    service.replace_config_layers_async(vec![ConfigLayer {
        name: "primary".into(), path: None, format: ConfigFormat::Toml,
        scope: ConfigScope::Primary, trusted: true,
        text: format!("[mcp_servers.fixture]\ncommand=\"/bin/sh\"\nargs=[\"-c\", {}]\napproval=\"allow\"\ntool_timeout_ms=5000\n", toml_string(&script)),
    }]).await.unwrap();
    if archive {
        service.set_agent_transcript_store(AgentTranscriptStore::new(root.join("transcripts")));
    }
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "call @fixture once")
        .unwrap();
    let dispatch = claim_fixture_call(
        &mut service,
        "turn-1",
        "retained-call",
        "original-work",
        archive,
    )
    .await;
    (root, service, dispatch)
}

/// Execute one real call and return its result and original lease for adoption.
pub(crate) async fn execute_counted_fixture_call(
    dispatch: crate::runtime::RuntimeApprovedExternalActionDispatch,
) -> crate::runtime::RuntimeApprovedExternalActionOutcome {
    let turn = dispatch.turn;
    let action = dispatch.action;
    let attempt = dispatch.attempt;
    let mcp = dispatch.mcp.unwrap();
    let mut transports = crate::runtime::RuntimeMcpTransportSet::default();
    transports.insert("fixture".into(), mcp.transport.unwrap());
    let response = transports
        .call_tool_async(&mcp.plan, &mcp.environment, mcp.auth_store.as_ref())
        .await
        .unwrap();
    assert!(!response.is_error);
    let request = mez_agent::McpExecutionRequest::from(&mcp.plan);
    let result =
        mez_agent::mcp_response_to_action_result(&turn, &action, &request, response.into())
            .unwrap();
    let returned_transport = transports.take("fixture").unwrap();
    crate::runtime::RuntimeApprovedExternalActionOutcome {
        turn_id: turn.turn_id,
        action_id: action.id,
        attempt,
        result: Ok(result),
        mcp_transport: Some(("fixture".into(), returned_transport)),
    }
}

async fn refusal_case() {
    let (root, mut service, dispatch) = Box::pin(claim_counted_fixture_call()).await;
    let calls = root.join("calls");
    let original = execute_counted_fixture_call(dispatch).await;
    let turn_id = original.turn_id.clone();
    let action_id = original.action_id.clone();
    let attempt = original.attempt.clone();
    let result = original.result.as_ref().unwrap().clone();
    assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 1);
    let execution = service.agent_turn_executions()[&turn_id].clone();
    let context = service.agent_turn_contexts()[&turn_id].clone();
    service
        .fail_configured_agent_provider_task(
            &turn_id,
            &MezError::from(mez_agent::AgentContextError::new(
                "request context refused after MCP effect",
            )),
        )
        .unwrap();
    let outcome = || crate::runtime::RuntimeApprovedExternalActionOutcome {
        turn_id: turn_id.clone(),
        action_id: action_id.clone(),
        attempt: attempt.clone(),
        result: Ok(result.clone()),
        mcp_transport: None,
    };
    // Return the exact completed lease with the original result. A lost reply
    // carries the same result/attempt, never another transport execution.
    let applied = service.complete_approved_external_action(original);
    let retained = service.retained_external_result_for_tests(&turn_id, &action_id, &attempt);
    let duplicate = service.complete_approved_external_action(outcome());
    let unchanged = service.agent_turn_contexts()[&turn_id] == context
        && service.agent_turn_executions()[&turn_id] == execution;
    let call_count = fs::read_to_string(&calls).unwrap().lines().count();
    let returned_lease = service
        .integration
        .mcp_transports_mut()
        .transports
        .contains_key("fixture");
    service.terminate_all_pane_processes().unwrap();
    drop(service);
    fs::remove_dir_all(root).unwrap();
    assert!(
        applied.unwrap(),
        "issued MCP result must remain under its original receipt"
    );
    assert_eq!(retained, Some(result));
    assert!(!duplicate.unwrap());
    assert!(unchanged);
    assert!(
        returned_lease,
        "completed transport must return only to its original lease"
    );
    assert_eq!(
        call_count, 1,
        "duplicate delivery cannot call the server again"
    );
}
