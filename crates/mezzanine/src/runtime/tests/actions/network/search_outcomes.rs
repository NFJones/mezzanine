//! DDG final classification through real deferred-action settlement.
//!
//! The adapter uses an offline response fixture. The runtime supplies actual
//! action/attempt ownership, provisional rendering, sibling settlement, and
//! model correction; response HTML supplies no authority or runtime identity.
//! The original service remains outside the caught scenario, so assertion
//! panics cannot bypass independent native/selector cleanup and owner checks.

use super::*;
use crate::integrations::http::AsyncProviderHttpTransport;
use futures_util::FutureExt;
use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Supplies one pending response with a complete-looking provisional anchor.
#[derive(Default)]
struct PendingSearchResponse(AtomicUsize);

impl AsyncProviderHttpTransport for PendingSearchResponse {
    fn send_async<'a>(
        &'a self,
        _request: &'a mez_agent::ProviderHttpRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = mez_agent::ProviderHttpResult<mez_agent::ProviderHttpResponse>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(mez_agent::ProviderHttpResponse {
                status_code: 202,
                headers: Default::default(),
                body: "<a class=\"result__a\" href=\"https://example.test/provisional\">PROVISIONAL_DDG_HIT</a>".into(),
            })
        })
    }
}

/// A complete-looking streamed hit cannot promote a pending search to success.
/// Its final failure removes provisional rows, retires the exact attempt and
/// revision, preserves the successful fetch sibling, and queues one correction
/// containing both results without retrying either external action.
#[tokio::test]
async fn runtime_unusable_ddg_result_retires_progress_and_preserves_sibling_correction() {
    Box::pin(run_ddg_settlement_scenario(None)).await;
}

/// The completed search owns its actual result even when audit denies append.
#[tokio::test]
async fn issued_search_required_disabled_audit_refusal_stays_local() {
    Box::pin(run_ddg_settlement_scenario(Some(AuditFault::Disabled))).await;
}

/// Unlike pre-append policy refusal, an entered append may compromise the
/// shared writer. An explicit sibling claim must return that retained error.
#[tokio::test]
async fn issued_search_append_io_failure_remains_a_claim_error() {
    Box::pin(run_ddg_settlement_scenario(Some(AuditFault::AppendIo))).await;
}

/// The real provider driver must reap the issued search and keep the same
/// initialized control connection live when the completion audit is refused.
#[test]
fn supervised_issued_search_audit_refusal_stays_local() {
    let mut exercise = heap_pinned_supervised_search_refusal();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(exercise.as_mut());
}

#[inline(never)]
fn heap_pinned_supervised_search_refusal()
-> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
    Box::pin(supervised_search_refusal())
}

async fn supervised_search_refusal() {
    use crate::host::async_runtime::{
        AsyncRuntimeSessionActor, reap_ordinary_external_worker_for_tests,
    };
    use crate::security::audit::{AuditConfig, AuditLog};
    use std::{sync::Arc, time::Duration};

    let mut service = test_runtime_service();
    // This fixture exercises HTTP and the actor, not a pane process. Keep the
    // actor timeout free of native children that would require a separate join.
    let setup = AssertUnwindSafe(Box::pin(claim_ddg_search(&mut service, false)))
        .catch_unwind()
        .await;
    let (turn, search, fetch, mut dispatch) = match setup {
        Ok(setup) => setup,
        Err(error) => finish_fixture(Err(error), cleanup_ddg_service(&mut service)),
    };
    let root = AuditRoot(temp_root("supervised-search-audit"));
    let path = root.0.join("audit.jsonl");
    let writer = AuditLog::new(AuditConfig {
        enabled: false,
        required: true,
        path: path.clone(),
        hash_chain: true,
    });
    let expected = writer.required_disabled_refusal().unwrap();
    service.set_audit_log(writer);
    let transport = Arc::new(PendingSearchResponse::default());
    dispatch.http_transport_for_tests = Some(transport.clone());

    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let client = async {
        let reaped = AssertUnwindSafe(reap_ordinary_external_worker_for_tests(
            &handle, dispatch, None,
        ))
        .catch_unwind()
        .await;
        let shutdown = handle.shutdown().await;
        (reaped, shutdown)
    };
    let ((reaped, shutdown), mut exit) = tokio::time::timeout(Duration::from_secs(18), async {
        tokio::join!(Box::pin(client), Box::pin(actor.run()))
    })
    .await
    .expect("supervised search and actor shutdown must finish");

    let checked = catch_unwind(AssertUnwindSafe(|| {
        match reaped {
            Ok(result) => result.expect("the provider driver must survive search refusal"),
            Err(payload) => resume_unwind(payload),
        }
        shutdown.unwrap();
        let service = &exit.service;
        let failures = service.completion_required_failures_for_tests(&turn.turn_id);
        let (stage, error) = failures.first().unwrap();
        assert_eq!(*stage, "external_audit_policy_refused");
        assert_eq!(
            (error.kind(), error.message()),
            (expected.kind(), expected.message())
        );
        let result = service.agent_turn_executions()[&turn.turn_id]
            .action_results
            .iter()
            .find(|result| result.action_id == search.id)
            .unwrap();
        assert_eq!(result.status, ActionStatus::Failed);
        assert_eq!(
            result.error.as_ref().unwrap().code,
            "network_search_unusable_response"
        );
        let label = format!("action result {}", search.id);
        let blocks: Vec<_> = service.agent_turn_contexts()[&turn.turn_id]
            .blocks()
            .iter()
            .filter(|block| block.source == ContextSourceKind::ActionResult && block.label == label)
            .collect();
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0].content,
            mez_agent::action_result_context_content(result)
        );
        assert!(service.approved_external_action_is_unclaimed(&turn.turn_id, &fetch.id));
        assert_eq!(
            service.provider_ownership_for_tests(&turn.turn_id),
            (false, false)
        );
        assert!(!path.exists());
        assert_eq!(transport.0.load(Ordering::SeqCst), 1);
    }));
    finish_fixture(checked, cleanup_ddg_service(&mut exit.service));
}

struct AuditRoot(std::path::PathBuf);

impl Drop for AuditRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuditFault {
    Disabled,
    AppendIo,
}

struct SiblingClaimProbe {
    turn: String,
    action: String,
    expected_error: Option<crate::MezError>,
}

async fn run_ddg_settlement_scenario(audit_fault: Option<AuditFault>) {
    let mut service = test_runtime_service();
    let primary = AssertUnwindSafe(Box::pin(ddg_settlement_scenario(&mut service, audit_fault)))
        .catch_unwind()
        .await;
    let (mut service, primary) = match primary {
        Ok(Some(probe)) => Box::pin(probe_budget_sibling_claim(service, probe)).await,
        Ok(None) => (service, Ok(())),
        Err(error) => (service, Err(error)),
    };
    finish_fixture(primary, cleanup_ddg_service(&mut service));
}

fn cleanup_ddg_service(service: &mut RuntimeSessionService) -> Vec<FixtureCleanupFailure> {
    settle_fixture(
        service,
        |service| service.terminate_all_pane_processes().map(|_| ()),
        |service| service.clear_agent_prompt_inputs(),
        |service| {
            let owner = service.pane_processes().retirement_owner();
            (owner.outstanding(), owner.has_cleanup_failure())
        },
    )
}

/// Exercise the worker-facing request with budget assembly enabled. This
/// claims only the still-unissued sibling; the completed search is not replayed.
async fn probe_budget_sibling_claim(
    mut service: RuntimeSessionService,
    probe: SiblingClaimProbe,
) -> (RuntimeSessionService, std::thread::Result<()>) {
    use crate::host::async_runtime::AsyncRuntimeSessionActor;
    use std::time::Duration;

    service.enable_runtime_budget_membership_for_tests();
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let client = async {
        let claim = handle
            .claim_approved_external_action(probe.turn.clone(), probe.action.clone())
            .await;
        let shutdown = handle.shutdown().await;
        (claim, shutdown)
    };
    let ((claim, shutdown), exit) = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(client, actor.run())
    })
    .await
    .expect("budget sibling claim and actor shutdown must finish");
    let checked = catch_unwind(AssertUnwindSafe(|| {
        shutdown.unwrap();
        match (claim, probe.expected_error) {
            (Ok(None), None) => {}
            (Err(error), Some(expected)) => assert_eq!(
                (error.kind(), error.message()),
                (expected.kind(), expected.message())
            ),
            _ => panic!("budget claim changed the retained audit disposition"),
        }
    }));
    (exit.service, checked)
}

/// Seeds an actual execution containing search and an independent fetch.
async fn queue_search_and_fetch(
    service: &mut RuntimeSessionService,
    start_pane_process: bool,
    block_search: bool,
) -> (
    mez_agent::AgentTurnRecord,
    mez_agent::AgentAction,
    mez_agent::AgentAction,
) {
    service
        .attach_primary("primary", true, Size::new(100, 24).unwrap(), 120)
        .unwrap();
    if start_pane_process {
        service.start_initial_pane_process(Some("cat")).unwrap();
    }
    mark_test_pane_ready(service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .set_log_level("%1", AgentLogLevel::Debug)
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "research offline sources")
        .unwrap();
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|row| row.turn_id == started.turn_id)
        .unwrap()
        .clone();
    service.remove_pending_agent_provider_task(&turn.turn_id);
    let search = mez_agent::AgentAction {
        id: "ddg-pending".into(),
        payload: mez_agent::AgentActionPayload::WebSearch {
            query: "offline fixture".into(),
            domains: vec![],
            recency_days: None,
            max_results: None,
        },
    };
    let fetch = mez_agent::AgentAction {
        id: "ddg-sibling".into(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/good".into(),
            format: None,
            max_bytes: None,
        },
    };
    // The sibling is independently runnable, not a synthetic Running slot.
    service.permission_policy_mut().add_rule(
        mez_agent::permissions::CommandRule::new(
            ["curl", "https://example.test/good"],
            RuleDecision::Allow,
            RuleMatch::Exact,
        )
        .unwrap(),
    );
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".into(),
            model: "test".into(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "inspect sources".into(),
                actions: vec![search.clone(), fetch.clone()],
            }),
            provider_transcript_events: vec![],
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: [&search, &fetch]
            .into_iter()
            .map(|action| {
                mez_agent::ActionResult::running(&turn, action, vec!["queued".into()], None)
            })
            .collect(),
        final_turn: true,
        terminal_state: if block_search {
            AgentTurnState::Blocked
        } else {
            AgentTurnState::Running
        },
    };
    let mut execution = execution;
    {
        let provider = RuntimeBatchProvider {
            response: execution.response.clone(),
        };
        let mut policy = service.permission_policy_for_turn(&turn);
        if block_search {
            policy.approval_policy = mez_agent::ApprovalPolicy::Ask;
            policy.set_approval_bypass(false);
        }
        let permissions = crate::security::permissions::ProductPermissionPlanning::new(
            &policy,
            service.session_approvals(),
            None,
        )
        .with_builtin_search_revision(service.integration.builtin_search_revision());
        let runner = crate::integrations::agent::actions::AgentTurnRunner {
            provider: &provider,
            model_profile: runtime_model_profile("runtime-batch", "test"),
            permissions: &permissions,
            subagent_scope: None,
            subagent_scope_enforcement: &mez_agent::DEFAULT_SUBAGENT_SCOPE_ENFORCEMENT,
            available_mcp_servers: vec![],
            available_mcp_tools: &[],
            memory_actions_enabled: false,
            issue_actions_enabled: false,
        };
        execution.action_results[0] = runner.plan_action_result(&turn, &search).unwrap();
        execution.action_results[1] = runner.plan_action_result(&turn, &fetch).unwrap();
        assert_eq!(execution.action_results[1].status, ActionStatus::Running);
        assert_eq!(
            execution.action_results[0].status,
            if block_search {
                ActionStatus::Blocked
            } else {
                ActionStatus::Running
            }
        );
    }
    service
        .apply_agent_provider_completed_event(
            &AgentId::opaque(turn.agent_id.clone()).unwrap(),
            &turn.turn_id,
            execution,
        )
        .await
        .unwrap();
    (turn, search, fetch)
}

/// An accepted session-scope decision permits the original fetch under Ask
/// without installing permission for future actions.
#[tokio::test]
async fn scoped_fetch_approval_authorizes_only_its_original_offer() {
    scoped_fetch_approval_with_sibling(true, false, None, None).await;
}

/// The new search-batch release path does not change a fetch-only batch.
#[tokio::test]
async fn fetch_only_approval_does_not_release_another_fetch() {
    scoped_fetch_approval_with_sibling(false, false, None, None).await;
}

/// Redirect retires only the fetch; the named search still owns its refusal.
#[tokio::test]
async fn redirected_fetch_releases_unavailable_search_for_local_settlement() {
    scoped_fetch_approval_with_sibling(true, true, None, None).await;
}

/// A search approval releases the original MCP allocation, but it cannot
/// authorize that sibling under a newly restrictive MCP policy.
#[tokio::test]
async fn mixed_search_keeps_original_mcp_offer_through_approval() {
    Box::pin(mixed_search_with_mcp(false, false, None, false)).await;
}

/// A guard denying the only prompt cannot strand independently allowed work.
#[tokio::test]
async fn mixed_search_hook_denial_releases_other_external_slots() {
    Box::pin(mixed_search_with_mcp(true, false, None, false)).await;
}

/// An approved search can finish even when an earlier denial skipped persistence.
#[tokio::test]
async fn mixed_search_approval_after_fetch_denial_settles_skipped_issue() {
    Box::pin(mixed_search_with_mcp(false, true, None, false)).await;
}

/// One original issue query is released after both external actions settle,
/// regardless of which external claim runs first.
#[tokio::test]
async fn mixed_search_success_resumes_original_issue_query() {
    for search_first in [true, false] {
        for issue_first in [false, true] {
            Box::pin(mixed_search_with_mcp(
                false,
                false,
                Some((search_first, issue_first)),
                false,
            ))
            .await;
        }
    }
}

/// Changing the pane's workspace cannot redirect a previously parked query.
#[tokio::test]
async fn mixed_search_refuses_parked_issue_query_after_workspace_change() {
    Box::pin(mixed_search_with_mcp(
        false,
        false,
        Some((true, false)),
        true,
    ))
    .await;
}

async fn mixed_search_with_mcp(
    deny_search: bool,
    deny_fetch: bool,
    success_order: Option<(bool, bool)>,
    change_workspace: bool,
) {
    use mez_agent::mcp::{McpApprovalSetting, McpServerConfig, McpToolEffects, McpToolState};

    let mut service = test_runtime_service();
    let root = success_order.map(|_| AuditRoot(temp_root("mixed-search-issue-query")));
    if let Some(root) = &root {
        service.set_config_root(root.0.clone());
        service.replace_config_layers_async(vec![ConfigLayer {
            name: "primary fixture".into(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: format!("[mcp_servers.fixture]\ncommand = '/bin/sh'\nargs = ['-c', {}]\napproval = 'allow'\n", toml_string(&runtime_mcp_fixture_script(false))),
        }]).await.unwrap();
    }
    if deny_search {
        service.use_hook_effect_adapter();
        service.replace_config_layers(vec![ConfigLayer {
            name: "primary fixture".into(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[hooks.guard]\nevent = 'permission_request'\nprogram = '/missing/fixture-guard'\nrequired = true\non_failure = 'block'\n".into(),
        }]).unwrap();
        service
            .set_agent_shell_mode_override("%1", Some(crate::runtime::config::ShellMode::Native));
        service.permission_policy_mut().add_rule(
            mez_agent::permissions::CommandRule::new(
                ["curl", "https://example.test/good"],
                RuleDecision::Allow,
                RuleMatch::Exact,
            )
            .unwrap(),
        );
    }
    service.permission_policy_mut().approval_policy = mez_agent::ApprovalPolicy::Ask;
    service.permission_policy_mut().set_approval_bypass(false);
    if deny_fetch {
        service.permission_policy_mut().add_rule(
            mez_agent::permissions::CommandRule::new(
                ["curl", "https://example.test/good"],
                RuleDecision::Forbid,
                RuleMatch::Exact,
            )
            .unwrap(),
        );
    }
    // Register metadata only. A mistaken attempt to dispatch cannot start a process.
    let register = |service: &mut RuntimeSessionService, approval| {
        let mut config = McpServerConfig::stdio("fixture", "Fixture", "unused", vec![]);
        config.approval = approval;
        service.mcp_registry_mut().add_server(config).unwrap();
        service
            .mcp_registry_mut()
            .mark_available(
                "fixture",
                vec![McpToolState {
                    server_id: "fixture".into(),
                    name: "echo".into(),
                    available: true,
                    blacklisted: false,
                    permission_required: false,
                    effects: McpToolEffects::none(),
                    approval: McpApprovalSetting::Inherit,
                    description: "Echo a message".into(),
                    input_schema_json: r#"{"type":"object"}"#.into(),
                }],
                1,
            )
            .unwrap();
    };
    if success_order.is_none() {
        register(&mut service, McpApprovalSetting::Allow);
    }
    let primary = service
        .attach_primary("primary", true, Size::new(100, 24).unwrap(), 120)
        .unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "search and call fixture echo")
        .unwrap();
    let turn = service
        .agent_turn_ledger()
        .turn(&started.turn_id)
        .unwrap()
        .clone();
    service.remove_pending_agent_provider_task(&turn.turn_id);
    let search = mez_agent::AgentAction {
        id: "mixed-search".into(),
        payload: mez_agent::AgentActionPayload::WebSearch {
            query: "offline fixture".into(),
            domains: vec![],
            recency_days: None,
            max_results: None,
        },
    };
    let mcp = mez_agent::AgentAction {
        id: "mixed-echo".into(),
        payload: mez_agent::AgentActionPayload::McpCall {
            server: "fixture".into(),
            tool: "echo".into(),
            arguments_json: "{}".into(),
        },
    };
    let discovery = mez_agent::AgentAction {
        id: "mixed-discovery".into(),
        payload: mez_agent::AgentActionPayload::McpServerGet {
            server: "fixture".into(),
        },
    };
    let fetch = mez_agent::AgentAction {
        id: "mixed-fetch".into(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/good".into(),
            format: None,
            max_bytes: None,
        },
    };
    let sibling = if deny_search || deny_fetch {
        &fetch
    } else {
        &discovery
    };
    let mut actions = vec![search.clone(), mcp.clone(), sibling.clone()];
    if deny_search || deny_fetch || success_order.is_some() {
        actions.push(mez_agent::AgentAction {
            id: "mixed-issue-query".into(),
            payload: mez_agent::AgentActionPayload::IssueQuery {
                kind: None,
                state: None,
                text: None,
                limit: Some(1),
                refresh: false,
            },
        });
    }
    if deny_search || deny_fetch {
        actions.push(mez_agent::AgentAction {
            id: "mixed-close".into(),
            payload: mez_agent::AgentActionPayload::CloseAgent {
                agent_id: "agent-%2".into(),
            },
        });
    }
    if success_order.is_some_and(|(_, issue_first)| issue_first) {
        actions.rotate_right(1);
    }
    let result_offset = usize::from(success_order.is_some_and(|(_, issue_first)| issue_first));
    let response = mez_agent::ModelResponse {
        provider: "runtime-batch".into(),
        model: "test".into(),
        raw_text: String::new(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: Some(mez_agent::MaapBatch {
            rationale: "exercise search and MCP together".into(),
            actions: actions.clone(),
        }),
        provider_transcript_events: vec![],
    };
    let provider = RuntimeBatchProvider {
        response: response.clone(),
    };
    let policy = service.permission_policy_for_turn(&turn);
    let classification = service.shell_classification_for_pane(&turn.pane_id);
    let permissions = crate::security::permissions::ProductPermissionPlanning::new(
        &policy,
        service.session_approvals(),
        None,
    )
    .with_shell_classification(classification.as_str())
    .with_builtin_search_revision(service.integration.builtin_search_revision());
    let summary = service.mcp_registry().prompt_summary();
    let runner = crate::integrations::agent::actions::AgentTurnRunner {
        provider: &provider,
        model_profile: runtime_model_profile("runtime-batch", "test"),
        permissions: &permissions,
        subagent_scope: None,
        subagent_scope_enforcement: &mez_agent::DEFAULT_SUBAGENT_SCOPE_ENFORCEMENT,
        available_mcp_servers: vec!["fixture".into()],
        available_mcp_tools: &summary.available_tools,
        memory_actions_enabled: false,
        issue_actions_enabled: deny_search || deny_fetch || success_order.is_some(),
    };
    let results: Vec<_> = actions
        .iter()
        .map(|action| runner.plan_action_result(&turn, action).unwrap())
        .collect();
    assert_eq!(results[result_offset].status, ActionStatus::Blocked);
    assert_eq!(results[1 + result_offset].status, ActionStatus::Running);
    assert_eq!(
        results[2 + result_offset].status,
        if deny_fetch {
            ActionStatus::Denied
        } else {
            ActionStatus::Running
        }
    );
    if deny_search || deny_fetch {
        assert_eq!(results[3].status, ActionStatus::Running);
        assert_eq!(results[4].status, ActionStatus::Running);
    }
    service
        .apply_agent_provider_completed_event(
            &AgentId::opaque(turn.agent_id.clone()).unwrap(),
            &turn.turn_id,
            mez_agent::AgentTurnExecution {
                request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
                response,
                latest_response_usage: Default::default(),
                routing_token_usage_by_model: Default::default(),
                action_results: results,
                final_turn: false,
                terminal_state: AgentTurnState::Blocked,
            },
        )
        .await
        .unwrap();
    let execution = &service.agent_turn_executions()[&turn.turn_id];
    if deny_search {
        assert_eq!(
            execution.action_results[0].error.as_ref().unwrap().code,
            "hook_blocked"
        );
        let query = &execution.action_results[3];
        assert_eq!(query.status, ActionStatus::Cancelled);
        assert_eq!(
            query.error.as_ref().unwrap().code,
            "action_abandoned_not_started"
        );
        let close = &execution.action_results[4];
        assert_eq!(close.status, ActionStatus::Cancelled);
        assert_eq!(
            close.error.as_ref().unwrap().code,
            "action_abandoned_not_started"
        );
        assert!(service.blocked_approvals().pending().is_empty());
        let ids = execution
            .action_results
            .iter()
            .map(|result| result.action_id.clone())
            .collect::<Vec<_>>();
        assert!(
            service
                .claim_approved_external_action(&turn.turn_id, &ids[0])
                .unwrap()
                .is_none()
        );
        // The fixture has no transport. Revoke MCP before claim to settle it
        // locally, then deliver the fetch result through its original receipt.
        register(&mut service, McpApprovalSetting::Prompt);
        assert!(
            service
                .claim_approved_external_action(&turn.turn_id, &ids[1])
                .unwrap()
                .is_none()
        );
        assert_eq!(
            service.agent_turn_executions()[&turn.turn_id].action_results[1]
                .error
                .as_ref()
                .unwrap()
                .code,
            "mcp_approval_required"
        );
        let dispatch = service
            .claim_approved_external_action(&turn.turn_id, &ids[2])
            .unwrap()
            .expect("hook denial must release the already-authorized fetch");
        assert!(
            service
                .complete_approved_external_action(
                    crate::runtime::RuntimeApprovedExternalActionOutcome {
                        turn_id: turn.turn_id.clone(),
                        action_id: ids[2].clone(),
                        attempt: dispatch.attempt,
                        result: Ok(mez_agent::ActionResult::succeeded(
                            &turn,
                            &dispatch.action,
                            vec!["offline fetch completion".into()],
                            None
                        )),
                        mcp_transport: None,
                    }
                )
                .unwrap()
        );
        service.retry_completion_publications();
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .unwrap()
                .state,
            AgentTurnState::Failed
        );
        assert!(service.pending_agent_provider_tasks().is_empty());
        return;
    }
    if deny_fetch {
        assert_eq!(execution.action_results[2].status, ActionStatus::Denied);
        assert_eq!(execution.action_results[3].status, ActionStatus::Running);
    } else {
        assert_eq!(
            execution.action_results[2 + result_offset].status,
            ActionStatus::Succeeded
        );
    }
    let search_id = execution.action_results[result_offset].action_id.clone();
    let mcp_id = execution.action_results[1 + result_offset]
        .action_id
        .clone();
    let (generation, offer) = service
        .queued_mcp_offer_witness_for_tests(&turn.turn_id, &mcp_id)
        .unwrap();
    assert!(service.pending_approved_external_actions().is_empty());
    assert!(
        service
            .claim_approved_external_action(&turn.turn_id, &mcp_id)
            .unwrap()
            .is_none()
    );
    if success_order.is_none() {
        register(&mut service, McpApprovalSetting::Prompt);
    }
    let pending = service.blocked_approvals().pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].action_kind, "web_search");
    let body = serde_json::json!({"jsonrpc":"2.0","id":"approve-mixed-search",
        "method":"approval/decide","params":{"approval_id":pending[0].id,
        "decision":"approve","idempotency_key":"approve-mixed-search"}});
    let reply = service.dispatch_runtime_control_body(&body.to_string(), &primary);
    assert!(
        serde_json::from_str::<serde_json::Value>(&reply)
            .unwrap()
            .get("error")
            .is_none(),
        "{reply}"
    );
    if deny_fetch {
        let execution = &service.agent_turn_executions()[&turn.turn_id];
        for slot in &execution.action_results[3..] {
            assert_eq!(slot.status, ActionStatus::Cancelled);
            assert_eq!(
                slot.error.as_ref().unwrap().code,
                "action_abandoned_not_started"
            );
        }
    }
    let (current_generation, current_offer) = service
        .queued_mcp_offer_witness_for_tests(&turn.turn_id, &mcp_id)
        .unwrap();
    assert_eq!(current_generation, generation);
    assert!(std::sync::Weak::ptr_eq(&offer, &current_offer));
    if let Some((search_first, issue_first)) = success_order {
        let query_index = if issue_first { 0 } else { 3 };
        let query_id = service.agent_turn_executions()[&turn.turn_id].action_results[query_index]
            .action_id
            .clone();
        let ids = if search_first {
            [&search_id, &mcp_id]
        } else {
            [&mcp_id, &search_id]
        };
        for (index, id) in ids.into_iter().enumerate() {
            let mut dispatch = service
                .claim_approved_external_action(&turn.turn_id, id)
                .unwrap()
                .expect("original external offer must dispatch");
            let mcp_transport = dispatch.mcp.as_mut().and_then(|mcp| {
                mcp.transport
                    .take()
                    .map(|transport| (mcp.plan.server_id.clone(), transport))
            });
            let result = mez_agent::ActionResult::succeeded(
                &turn,
                &dispatch.action,
                vec![format!("offline {} result", dispatch.action.action_type())],
                None,
            );
            assert!(
                service
                    .complete_approved_external_action(
                        crate::runtime::RuntimeApprovedExternalActionOutcome {
                            turn_id: turn.turn_id.clone(),
                            action_id: id.clone(),
                            attempt: dispatch.attempt.clone(),
                            result: Ok(result.clone()),
                            mcp_transport,
                        }
                    )
                    .unwrap()
            );
            let _ = service
                .complete_approved_external_action(
                    crate::runtime::RuntimeApprovedExternalActionOutcome {
                        turn_id: turn.turn_id.clone(),
                        action_id: id.clone(),
                        attempt: dispatch.attempt,
                        result: Ok(result),
                        mcp_transport: None,
                    },
                )
                .unwrap();
            service.retry_completion_publications();
            if index == 0 {
                assert_eq!(
                    service
                        .resume_retained_config_continuations()
                        .await
                        .unwrap(),
                    0
                );
                assert!(!service.agent_provider_task_is_pending(&turn.turn_id));
            }
        }
        let replacement =
            change_workspace.then(|| AuditRoot(temp_root("mixed-search-workspace-drift")));
        if let Some(replacement) = &replacement {
            service.set_pane_current_working_directory(&turn.pane_id, replacement.0.clone());
        }
        assert_eq!(
            service
                .resume_retained_config_continuations()
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            service
                .resume_retained_config_continuations()
                .await
                .unwrap(),
            0
        );
        if change_workspace {
            assert!(!service.agent_provider_task_is_pending(&turn.turn_id));
            assert!(
                service
                    .agent_provider_persistence_generation(&turn.turn_id)
                    .is_none()
            );
            if let Some(execution) = service.agent_turn_executions().get(&turn.turn_id) {
                assert_ne!(
                    execution.action_results[query_index].status,
                    ActionStatus::Succeeded
                );
            }
            return;
        }
        let execution = service
            .agent_turn_executions()
            .get(&turn.turn_id)
            .unwrap_or_else(|| {
                panic!(
                    "resumed execution retired: {:?}; required failures: {:?}",
                    service.agent_turn_ledger().turn(&turn.turn_id),
                    service.completion_required_failures_for_tests(&turn.turn_id)
                )
            });
        assert_eq!(execution.action_results[query_index].action_id, query_id);
        assert!(
            execution
                .action_results
                .iter()
                .all(|slot| slot.status == ActionStatus::Succeeded),
            "{:?}",
            execution.action_results
        );
        // An issue-first batch publishes its external results only after the
        // resumed issue has installed the predecessor's presentation.
        service.retry_completion_publications();
        assert_eq!(service.pending_agent_provider_tasks().len(), 1);
        let context = &service.agent_turn_contexts()[&turn.turn_id];
        for id in [&search_id, &mcp_id, &query_id] {
            let label = format!("action result {id}");
            assert_eq!(
                context
                    .blocks()
                    .iter()
                    .filter(|block| block.source == ContextSourceKind::ActionResult
                        && block.label == label)
                    .count(),
                1,
                "{id}"
            );
        }
        return;
    }
    assert!(
        service
            .claim_approved_external_action(&turn.turn_id, &mcp_id)
            .unwrap()
            .is_none()
    );
    let execution = &service.agent_turn_executions()[&turn.turn_id];
    assert_eq!(
        execution.action_results[1].error.as_ref().unwrap().code,
        "mcp_approval_required"
    );
    assert_eq!(execution.action_results[0].status, ActionStatus::Running);
    assert!(!service.agent_provider_task_is_pending(&turn.turn_id));

    let search_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &search_id)
        .unwrap()
        .expect("the approved search must still be claimable");
    let result = mez_agent::ActionResult::succeeded(
        &turn,
        &search_dispatch.action,
        vec!["offline search completion".into()],
        None,
    );
    let settle = |service: &mut RuntimeSessionService| {
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: search_id.clone(),
                    attempt: search_dispatch.attempt.clone(),
                    result: Ok(result.clone()),
                    mcp_transport: None,
                },
            )
            .unwrap()
    };
    assert!(settle(&mut service));
    // Terminal cleanup retires the live context. Check its canonical results
    // before driving the publication pump normally run by the actor.
    let context = &service.agent_turn_contexts()[&turn.turn_id];
    for marker in ["offline search completion", "mcp_approval_required"] {
        assert_eq!(
            context
                .blocks()
                .iter()
                .filter(|block| {
                    block.source == ContextSourceKind::ActionResult
                        && block.content.contains(marker)
                })
                .count(),
            1,
            "{marker}"
        );
    }
    service.retry_completion_publications();
    // Live policy denial is terminal, not model-correctable or replayable.
    let _ = settle(&mut service);
    assert!(service.pending_agent_provider_tasks().is_empty());
    assert_eq!(
        service
            .agent_turn_ledger()
            .turn(&turn.turn_id)
            .unwrap()
            .state,
        AgentTurnState::Failed,
    );
}

/// Both decision orders preserve the redirect and prevent claiming a stale
/// search while the second action still requires a human decision.
#[tokio::test]
async fn mixed_search_claim_waits_for_both_approval_decisions() {
    for approve_search_first in [true, false] {
        scoped_fetch_approval_with_sibling(true, true, Some(approve_search_first), None).await;
    }
}

/// Policy retries are scoped to the pending occurrence and recheck live policy.
#[tokio::test]
async fn mixed_search_retries_deferred_policy_after_reacquisition() {
    for pane_policy in [false, true] {
        for revoke_before_resume in [false, true] {
            scoped_fetch_approval_with_sibling(
                true,
                true,
                Some(false),
                Some((pane_policy, revoke_before_resume)),
            )
            .await;
        }
        scoped_fetch_approval_with_sibling(true, true, Some(true), Some((pane_policy, true))).await;
    }
}

async fn scoped_fetch_approval_with_sibling(
    mixed_search_batch: bool,
    redirect: bool,
    two_prompts: Option<bool>,
    policy_retry: Option<(bool, bool)>,
) {
    Box::pin(async {
        let mut service = test_runtime_service();
        let checked = AssertUnwindSafe(async {
            if redirect && two_prompts.is_none() {
                service
                    .replace_config_layers(vec![crate::config::ConfigLayer {
                        name: "primary fixture".into(),
                        path: None,
                        format: crate::config::ConfigFormat::Toml,
                        scope: crate::config::ConfigScope::Primary,
                        trusted: true,
                        text: NAMED_SEARCH.into(),
                    }])
                    .unwrap();
                assert!(service.integration.builtin_search_revision().is_none());
            }
            service.permission_policy_mut().approval_policy = mez_agent::ApprovalPolicy::Ask;
            service.permission_policy_mut().set_approval_bypass(false);
            let primary = service
                .attach_primary("primary", true, Size::new(100, 24).unwrap(), 120)
                .unwrap();
            if redirect {
                service.start_initial_pane_process(Some("cat")).unwrap();
            }
            mark_test_pane_ready(&mut service, "%1");
            service
                .agent_shell_store_mut()
                .enter_or_resume("%1")
                .unwrap();
            let started = service
                .start_agent_prompt_turn("%1", "fetch offline fixture")
                .unwrap();
            let turn = service
                .agent_turn_ledger()
                .turn(&started.turn_id)
                .unwrap()
                .clone();
            service.remove_pending_agent_provider_task(&turn.turn_id);
            let fetch = mez_agent::AgentAction {
                id: "scoped-fetch".into(),
                payload: mez_agent::AgentActionPayload::FetchUrl {
                    url: "https://example.test/approval-fixture".into(),
                    format: None,
                    max_bytes: None,
                },
            };
            let sibling = mez_agent::AgentAction {
                id: "scoped-fetch-sibling".into(),
                payload: if mixed_search_batch {
                    mez_agent::AgentActionPayload::WebSearch {
                        query: "offline mixed batch".into(),
                        domains: vec![],
                        recency_days: None,
                        max_results: None,
                    }
                } else {
                    mez_agent::AgentActionPayload::FetchUrl {
                        url: "https://example.test/other-fixture".into(),
                        format: None,
                        max_bytes: None,
                    }
                },
            };
            let sibling_plan = mez_agent::network_action_plan(&sibling).unwrap();
            let classification = service.shell_classification_for_pane(&turn.pane_id);
            if two_prompts.is_none() {
                service.permission_policy_mut().add_rule(
                    mez_agent::permissions::CommandRule::new_exact_sha256(
                        &mez_agent::permissions::normalize_exact_command_text(
                            &sibling_plan.policy_command,
                            false,
                        ),
                        classification.as_str(),
                        RuleDecision::Allow,
                    )
                    .unwrap(),
                );
            }
            let response = mez_agent::ModelResponse {
                provider: "runtime-batch".into(),
                model: "test".into(),
                raw_text: String::new(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "retrieve public documentation".into(),
                    actions: vec![fetch.clone(), sibling.clone()],
                }),
                provider_transcript_events: vec![],
            };
            let provider = RuntimeBatchProvider {
                response: response.clone(),
            };
            let policy = service.permission_policy_for_turn(&turn);
            let permissions = crate::security::permissions::ProductPermissionPlanning::new(
                &policy,
                service.session_approvals(),
                None,
            )
            .with_shell_classification(classification.as_str())
            .with_builtin_search_revision(service.integration.builtin_search_revision());
            let runner = crate::integrations::agent::actions::AgentTurnRunner {
                provider: &provider,
                model_profile: runtime_model_profile("runtime-batch", "test"),
                permissions: &permissions,
                subagent_scope: None,
                subagent_scope_enforcement: &mez_agent::DEFAULT_SUBAGENT_SCOPE_ENFORCEMENT,
                available_mcp_servers: vec![],
                available_mcp_tools: &[],
                memory_actions_enabled: false,
                issue_actions_enabled: false,
            };
            let blocked = runner.plan_action_result(&turn, &fetch).unwrap();
            assert_eq!(blocked.status, ActionStatus::Blocked);
            let runnable_sibling = runner.plan_action_result(&turn, &sibling).unwrap();
            assert_eq!(runnable_sibling.status, if two_prompts.is_some() {
                ActionStatus::Blocked
            } else {
                ActionStatus::Running
            });
            service
                .apply_agent_provider_completed_event(
                    &AgentId::opaque(turn.agent_id.clone()).unwrap(),
                    &turn.turn_id,
                    mez_agent::AgentTurnExecution {
                        request: runtime_model_request_fixture_for_agent(
                            &turn.turn_id,
                            &turn.agent_id,
                        ),
                        response,
                        latest_response_usage: Default::default(),
                        routing_token_usage_by_model: Default::default(),
                        action_results: vec![blocked, runnable_sibling],
                        final_turn: true,
                        terminal_state: AgentTurnState::Blocked,
                    },
                )
                .await
                .unwrap();
            let approval_for = |service: &RuntimeSessionService, kind| {
                service.blocked_approvals().pending().iter()
                    .find(|request| request.action_kind == kind).unwrap().id.clone()
            };
            let approval = approval_for(&service, "fetch_url");
            let rule_count = service.permission_policy().rules().len();
            if redirect {
                assert!(!service.approved_external_action_is_unclaimed(&turn.turn_id, &sibling.id));
                let search_body = two_prompts.map(|_| {
                    serde_json::json!({"jsonrpc":"2.0","id":"approve-search",
                        "method":"approval/decide","params":{"approval_id":approval_for(&service, "web_search"),
                        "decision":"approve","idempotency_key":"approve-search"}}).to_string()
                });
                let redirect_body = serde_json::json!({"jsonrpc":"2.0","id":"redirect-fetch",
                    "method":"approval/decide","params":{"approval_id":approval,
                    "decision":"redirect","instruction":"Use the offline alternative",
                    "idempotency_key":"redirect-fetch"}}).to_string();
                let decide = |service: &mut RuntimeSessionService, body: &str| {
                    let reply = service.dispatch_runtime_control_body(body, &primary);
                    serde_json::from_str::<serde_json::Value>(&reply).unwrap()
                };
                let supersede_plan = |service: &mut RuntimeSessionService| {
                    for text in [NAMED_SEARCH, "[search]\ndefault_profile='duckduckgo'\n"] {
                        service.replace_config_layers(vec![crate::config::ConfigLayer {
                            name: "primary fixture".into(),
                            path: None,
                            format: crate::config::ConfigFormat::Toml,
                            scope: crate::config::ConfigScope::Primary,
                            trusted: true,
                            text: text.into(),
                        }]).unwrap();
                    }
                };
                if let Some(search_first) = two_prompts {
                    let search_body = search_body.as_deref().unwrap();
                    let (first, second, pending_kind) = if search_first {
                        (search_body, redirect_body.as_str(), "fetch_url")
                    } else {
                        (redirect_body.as_str(), search_body, "web_search")
                    };
                    let pending_id = approval_for(&service, pending_kind);
                    assert!(service.agent_scheduler_mut().set_budget_exhausted(&turn.turn_id, true));
                    let reply = decide(&mut service, first);
                    assert!(reply.get("error").is_none(), "{reply}");
                    assert!(service.agent_scheduler().reacquiring_turns().any(|work| work.turn_id == turn.turn_id));
                    if let Some((pane_policy, revoke)) = policy_retry {
                        let previous = service.permission_policy().clone();
                        let change = |service: &mut RuntimeSessionService, policy| {
                            if pane_policy {
                                service.set_pane_approval_policy_override("%1", Some(policy));
                            } else {
                                service.permission_policy_mut().approval_policy = policy;
                            }
                        };
                        change(&mut service, mez_agent::ApprovalPolicy::AutoAllow);
                        let resumed = if pane_policy {
                            service.reconcile_pending_agent_approvals_after_pane_permission_change("%1", "offline pane policy")
                        } else {
                            service.reconcile_pending_agent_approvals_after_permission_change(Some(&primary), &previous, "offline global policy")
                        }.unwrap();
                        assert_eq!(resumed, 0);
                        assert_eq!(approval_for(&service, pending_kind), pending_id);
                        if search_first {
                            service.permission_policy_mut().add_rule(
                                mez_agent::permissions::CommandRule::new(
                                    ["curl"], RuleDecision::Forbid, RuleMatch::Prefix,
                                ).unwrap(),
                            );
                        } else if revoke {
                            change(&mut service, mez_agent::ApprovalPolicy::Ask);
                        }
                        assert!(service.agent_scheduler_mut().set_budget_exhausted(&turn.turn_id, false));
                        service.start_ready_agent_turns().unwrap();
                        if revoke {
                            assert_eq!(approval_for(&service, pending_kind), pending_id);
                            assert!(service.claim_approved_external_action(&turn.turn_id, &sibling.id).unwrap().is_none());
                            if search_first {
                                let approve_fetch = serde_json::json!({"jsonrpc":"2.0","id":"approve-denied-fetch",
                                    "method":"approval/decide","params":{"approval_id":pending_id,
                                    "decision":"approve","idempotency_key":"approve-denied-fetch"}}).to_string();
                                let reply = decide(&mut service, &approve_fetch);
                                assert!(reply.to_string().contains("fetch is forbidden"), "{reply}");
                                assert_eq!(approval_for(&service, "fetch_url"), pending_id);
                                assert!(!service.approved_external_action_is_unclaimed(&turn.turn_id, &fetch.id));
                                assert!(service.approved_external_action_is_unclaimed(&turn.turn_id, &sibling.id));
                                assert!(!service.agent_provider_task_is_pending(&turn.turn_id));
                            }
                        } else {
                            assert!(service.blocked_approvals().pending().is_empty());
                            assert!(service.approved_external_action_is_unclaimed(&turn.turn_id, &sibling.id));
                            // Automatic release must not become a manual grant at claim.
                            change(&mut service, mez_agent::ApprovalPolicy::Ask);
                            assert!(service.claim_approved_external_action(&turn.turn_id, &sibling.id).unwrap().is_none());
                            assert!(service.agent_turn_contexts()[&turn.turn_id].blocks().iter().any(|block| {
                                block.source == ContextSourceKind::ActionResult && block.content.contains("search_approval_required")
                            }));
                        }
                        return;
                    }
                    let reply = decide(&mut service, second);
                    assert!(reply.to_string().contains("waiting for turn capacity"), "{reply}");
                    assert_eq!(approval_for(&service, pending_kind), pending_id);
                    assert!(service.agent_scheduler_mut().set_budget_exhausted(&turn.turn_id, false));
                    service.start_ready_agent_turns().unwrap();
                    if search_first {
                        assert!(service.approved_external_action_is_unclaimed(&turn.turn_id, &sibling.id));
                        assert!(!service.pending_approved_external_actions().contains(&(turn.turn_id.clone(), sibling.id.clone())));
                        assert!(service.claim_approved_external_action(&turn.turn_id, &sibling.id).unwrap().is_none());
                        assert!(service.approved_external_action_is_unclaimed(&turn.turn_id, &sibling.id));
                    } else {
                        assert!(service.agent_turn_contexts()[&turn.turn_id].blocks().iter().any(|block| {
                            block.source == ContextSourceKind::ActionResult && block.content.contains("Use the offline alternative")
                        }));
                    }
                    let reply = decide(&mut service, second);
                    assert!(reply.get("error").is_none(), "{reply}");
                    supersede_plan(&mut service);
                } else {
                    let reply = decide(&mut service, &redirect_body);
                    assert!(reply.get("error").is_none(), "{reply}");
                }
                assert!(service.approved_external_action_is_unclaimed(&turn.turn_id, &sibling.id));
                for action in [&fetch, &sibling, &sibling] {
                    assert!(
                        service
                            .claim_approved_external_action(&turn.turn_id, &action.id)
                            .unwrap()
                            .is_none()
                    );
                }
                assert!(!service.approved_external_action_is_unclaimed(&turn.turn_id, &sibling.id));
                assert!(service.agent_provider_task_is_pending(&turn.turn_id));
                let context = &service.agent_turn_contexts()[&turn.turn_id];
                let refusal = if two_prompts.is_some() { "search_plan_stale" } else { "search_profile_unavailable" };
                for marker in ["Use the offline alternative", refusal] {
                    assert_eq!(
                        context
                            .blocks()
                            .iter()
                            .filter(|block| {
                                block.source == ContextSourceKind::ActionResult
                                    && block.content.contains(marker)
                            })
                            .count(),
                        1,
                        "{marker}"
                    );
                }
                return;
            }
            let body = serde_json::json!({"jsonrpc":"2.0","id":"scope-fetch",
                "method":"approval/decide","params":{"approval_id":approval,
                "decision":"approve","scope":{"persistence":"session"},
                "idempotency_key":"scope-fetch"}})
            .to_string();
            let response = service.dispatch_runtime_control_body(&body, &primary);
            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert!(response.get("error").is_none(), "{response}");
            assert_eq!(
                service.permission_policy_for_turn(&turn).approval_policy,
                mez_agent::ApprovalPolicy::Ask
            );
            assert_eq!(service.permission_policy().rules().len(), rule_count);
            assert_eq!(
                service.approved_external_action_is_unclaimed(&turn.turn_id, &sibling.id),
                mixed_search_batch,
            );
            let dispatch = service
                .claim_approved_external_action(&turn.turn_id, &fetch.id)
                .unwrap()
                .expect("only the original fetch grant should satisfy Ask");
            assert_eq!(dispatch.action, fetch);
        })
        .catch_unwind()
        .await;
        finish_fixture(checked, cleanup_ddg_service(&mut service));
    })
    .await;
}

/// A fresh explicit deny wins at reconciliation and manual approval, even
/// under policies that otherwise bypass prompts. No search reaches claim.
#[tokio::test]
async fn blocked_search_manual_approval_cannot_override_fresh_explicit_deny() {
    Box::pin(async {
        for mode in [
            mez_agent::ApprovalPolicy::AutoAllow,
            mez_agent::ApprovalPolicy::FullAccess,
        ] {
            let mut service = test_runtime_service();
            let checked = AssertUnwindSafe(async {
                let (turn, search, _) =
                    Box::pin(queue_search_and_fetch(&mut service, false, true)).await;
                let primary = service.session().layout_owner_client_id().unwrap().clone();
                let approval = service.blocked_approvals().pending()[0].id.clone();
                let previous = service.permission_policy().clone();
                let command = mez_agent::network_action_plan(&search)
                    .unwrap()
                    .policy_command;
                let classification = service.shell_classification_for_pane(&turn.pane_id);
                let normalized =
                    mez_agent::permissions::normalize_exact_command_text(&command, false);
                service.permission_policy_mut().approval_policy = mode;
                service.permission_policy_mut().add_rule(
                    mez_agent::permissions::CommandRule::new_exact_sha256(
                        &normalized,
                        classification.as_str(),
                        RuleDecision::Allow,
                    )
                    .unwrap(),
                );
                service.permission_policy_mut().add_rule(
                    mez_agent::permissions::CommandRule::new(
                        ["curl"],
                        RuleDecision::Forbid,
                        RuleMatch::Prefix,
                    )
                    .unwrap(),
                );
                use mez_agent::PermissionPlanning;
                let policy = service.permission_policy_for_turn(&turn);
                let planning = crate::security::permissions::ProductPermissionPlanning::new(
                    &policy,
                    service.session_approvals(),
                    None,
                )
                .with_shell_classification(classification.as_str());
                assert_eq!(
                    planning.evaluate_search_command(&command).decision,
                    RuleDecision::Forbid
                );
                assert_eq!(
                    service
                        .reconcile_pending_agent_approvals_after_permission_change(
                            None, &previous, "test"
                        )
                        .unwrap(),
                    0
                );
                let body = serde_json::json!({"jsonrpc":"2.0","id":"search-denied",
                    "method":"approval/decide", "params":{"approval_id":approval,
                    "decision":"approve", "idempotency_key":"search-denied"}})
                .to_string();
                let response = service.dispatch_runtime_control_body(&body, &primary);
                let response: serde_json::Value = serde_json::from_str(&response).unwrap();
                assert!(response.get("error").is_some(), "{response}");
                assert_eq!(service.blocked_approvals().pending()[0].id, approval);
                assert!(!service.approved_external_action_is_unclaimed(&turn.turn_id, &search.id));
                assert!(
                    service
                        .claim_approved_external_action(&turn.turn_id, &search.id)
                        .unwrap()
                        .is_none()
                );
                let result = &service.agent_turn_executions()[&turn.turn_id].action_results[0];
                assert_eq!(result.status, ActionStatus::Blocked);
            })
            .catch_unwind()
            .await;
            finish_fixture(checked, cleanup_ddg_service(&mut service));
        }
    })
    .await;
}

/// Claims only the first external action of the shared fixture.
async fn claim_ddg_search(
    service: &mut RuntimeSessionService,
    start_pane_process: bool,
) -> (
    mez_agent::AgentTurnRecord,
    mez_agent::AgentAction,
    mez_agent::AgentAction,
    crate::runtime::RuntimeApprovedExternalActionDispatch,
) {
    service.permission_policy_mut().add_rule(
        mez_agent::permissions::CommandRule::new(["curl"], RuleDecision::Allow, RuleMatch::Prefix)
            .unwrap(),
    );
    let (turn, search, fetch) =
        Box::pin(queue_search_and_fetch(service, start_pane_process, false)).await;
    let search_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &search.id)
        .unwrap()
        .unwrap();
    // One external action is issued at a time. The sibling remains queued,
    // not independently claimable until the search's terminal result settles.
    assert!(
        service
            .claim_approved_external_action(&turn.turn_id, &fetch.id)
            .unwrap()
            .is_none()
    );
    (turn, search, fetch, search_dispatch)
}

const NAMED_SEARCH: &str = "[search]\ndefault_profile='work'\n[search.profiles.work]\nbackend='brave'\ncredential_ref='env:SYNTHETIC_BRAVE'\n";

/// Captures the exact request handed to the offline transport, without DNS or
/// credential lookup, then returns a complete search response.
#[derive(Default)]
struct RecordingSearchResponse(std::sync::Mutex<Vec<mez_agent::ProviderHttpRequest>>);

impl AsyncProviderHttpTransport for RecordingSearchResponse {
    fn send_async<'a>(
        &'a self,
        request: &'a mez_agent::ProviderHttpRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = mez_agent::ProviderHttpResult<mez_agent::ProviderHttpResponse>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            self.0.lock().unwrap().push(request.clone());
            Ok(mez_agent::ProviderHttpResponse {
                status_code: 200,
                headers: Default::default(),
                body: "<a class=\"result__a\" href=\"https://example.test/result\">OFFLINE_DDG_HIT</a>".into(),
            })
        })
    }
}

/// A live profile change cannot retarget a claimed search or transfer its
/// one-shot permission to a separately planned fetch sibling.
#[tokio::test]
async fn approved_search_claim_keeps_one_plan_across_reload_and_audit() {
    use crate::security::audit::{AuditConfig, AuditLog};

    Box::pin(async {
        let mut service = test_runtime_service();
        let root = AuditRoot(temp_root("search-plan-reload-audit"));
        let path = root.0.join("audit.jsonl");
        let checked = AssertUnwindSafe(async {
            let (turn, search, fetch) =
                Box::pin(queue_search_and_fetch(&mut service, false, true)).await;
            let pending = &service.blocked_approvals().pending()[0];
            let approval = pending.id.clone();
            let summary = pending.action_summary.clone();
            let primary = service.session().layout_owner_client_id().unwrap().clone();
            let body = serde_json::json!({"jsonrpc":"2.0","id":"search-reload",
                "method":"approval/decide", "params":{"approval_id":approval,
                "decision":"approve", "idempotency_key":"search-reload"}})
            .to_string();
            let response = service.dispatch_runtime_control_body(&body, &primary);
            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert!(response.get("error").is_none(), "{response}");
            let running = &service.agent_turn_executions()[&turn.turn_id].action_results[0];
            let structured: serde_json::Value =
                serde_json::from_str(running.structured_content_json.as_deref().unwrap()).unwrap();
            assert!(structured.get("approval").is_none());
            let dispatch = service
                .claim_approved_external_action(&turn.turn_id, &search.id)
                .unwrap()
                .unwrap();
            let plan = dispatch.search_plan.as_ref().unwrap();
            let evidence = plan.public_evidence().unwrap();
            let digest = evidence["plan_digest"].as_str().unwrap();
            let endpoint = evidence["endpoint"].as_str().unwrap();
            assert_eq!(structured["search_plan"], evidence);
            assert!(
                summary.contains(digest) && summary.contains(endpoint),
                "{summary}"
            );
            assert!(!summary.contains("offline fixture"));
            let request = mez_agent::search::SearchRequest::from_action(&search).unwrap();
            let original_url = plan.ddg_url(&request).unwrap();

            service
                .replace_config_layers(vec![crate::config::ConfigLayer {
                    name: "primary fixture".into(),
                    path: None,
                    format: crate::config::ConfigFormat::Toml,
                    scope: crate::config::ConfigScope::Primary,
                    trusted: true,
                    text: NAMED_SEARCH.into(),
                }])
                .unwrap();
            assert!(service.integration.builtin_search_revision().is_none());
            service.set_audit_log(AuditLog::new(AuditConfig {
                enabled: true,
                required: true,
                path: path.clone(),
                hash_chain: true,
            }));
            let transport = RecordingSearchResponse::default();
            let result = crate::integrations::agent::network::execute_planned_network_action(
                &dispatch.turn,
                &dispatch.action,
                Some(plan),
                &transport,
                &mut |_| {},
                dispatch.search_exchange.as_deref(),
            )
            .await
            .unwrap();
            assert_eq!(result.status, ActionStatus::Succeeded);
            {
                let requests = transport.0.lock().unwrap();
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].method, "GET");
                assert_eq!(requests[0].url, original_url);
                assert!(
                    !requests[0]
                        .headers
                        .keys()
                        .any(|name| name.eq_ignore_ascii_case("authorization"))
                );
            }
            let structured: serde_json::Value =
                serde_json::from_str(result.structured_content_json.as_deref().unwrap()).unwrap();
            assert_eq!(structured["search_plan"], evidence);
            assert!(
                service
                    .complete_approved_external_action(
                        crate::runtime::RuntimeApprovedExternalActionOutcome {
                            turn_id: turn.turn_id.clone(),
                            action_id: search.id.clone(),
                            attempt: dispatch.attempt.clone(),
                            result: Ok(result),
                            mcp_transport: None,
                        }
                    )
                    .unwrap()
            );
            let audit = std::fs::read_to_string(&path).unwrap();
            let record = audit
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .find(|record| record["metadata"]["search_plan_digest"] == digest)
                .unwrap();
            assert_eq!(record["metadata"]["search_endpoint"], endpoint);
            assert_eq!(record["metadata"]["search_observed_attempts"], "1");
            assert_eq!(record["metadata"]["search_status_code"], "200");
            for private in [
                &original_url,
                "offline fixture",
                "OFFLINE_DDG_HIT",
                "SYNTHETIC_BRAVE",
            ] {
                assert!(!audit.contains(private));
            }

            service.permission_policy_mut().add_rule(
                mez_agent::permissions::CommandRule::new(
                    ["curl"],
                    RuleDecision::Forbid,
                    RuleMatch::Prefix,
                )
                .unwrap(),
            );
            assert!(
                service
                    .claim_approved_external_action(&turn.turn_id, &fetch.id)
                    .unwrap()
                    .is_none()
            );
            assert!(!service.approved_external_action_is_unclaimed(&turn.turn_id, &fetch.id));
            let audit = std::fs::read_to_string(&path).unwrap();
            let fetch_outcomes = audit
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .filter(|record| {
                    record["action"] == "runtime_network_action"
                        && record["metadata"]["action_id"] == fetch.id
                })
                .map(|record| record["outcome"].clone())
                .collect::<Vec<_>>();
            assert_eq!(fetch_outcomes, [serde_json::json!("failed")]);
        })
        .catch_unwind()
        .await;
        finish_fixture(checked, cleanup_ddg_service(&mut service));
    })
    .await;
}

/// A full ready queue must leave the original decision retryable, without
/// dispatching either action or losing the independently allowed fetch.
#[tokio::test]
async fn search_decision_remains_pending_when_ready_queue_is_full() {
    for (decision, count_limited) in [("approve", true), ("redirect", false)] {
        Box::pin(async move {
            let mut service = test_runtime_service();
            let checked = AssertUnwindSafe(async {
                let (turn, search, fetch) =
                    Box::pin(queue_search_and_fetch(&mut service, false, true)).await;
                let primary = service.session().layout_owner_client_id().unwrap().clone();
                let approval = service.blocked_approvals().pending()[0].id.clone();
                let filler = mez_agent::ScheduledWork {
                    turn_id: "queue-filler".into(),
                    conversation_id: "queue-filler".into(),
                    agent_id: "queue-filler".into(),
                    pane_id: Some("%2".into()),
                    kind: mez_agent::ScheduledWorkKind::ShellCapable,
                };
                let scheduler = service.agent_scheduler_mut();
                scheduler.enqueue(filler).unwrap();
                let bytes = scheduler.snapshot().queued_bytes;
                scheduler
                    .set_queue_limits(
                        if count_limited { 1 } else { 2 },
                        if count_limited { usize::MAX } else { bytes },
                    )
                    .unwrap();
                let body = serde_json::json!({"jsonrpc":"2.0","id":"search-under-pressure",
                    "method":"approval/decide", "params":{"approval_id":approval,
                    "decision":decision, "instruction":"Use the offline alternative",
                    "idempotency_key":"search-under-pressure"}})
                .to_string();
                let response = service.dispatch_runtime_control_body(&body, &primary);
                assert!(
                    response.contains("scheduler queue admission limit exceeded"),
                    "{response}"
                );
                assert_eq!(service.blocked_approvals().pending()[0].id, approval);
                assert_eq!(service.agent_scheduler().snapshot().reacquiring, 0);
                assert!(
                    service
                        .agent_scheduler()
                        .blocked_turns()
                        .any(|work| work.turn_id == turn.turn_id)
                );
                for action in [&search, &fetch] {
                    assert!(
                        service
                            .claim_approved_external_action(&turn.turn_id, &action.id)
                            .unwrap()
                            .is_none()
                    );
                }

                let scheduler = service.agent_scheduler_mut();
                scheduler.cancel("queue-filler").unwrap();
                scheduler.set_queue_limits(2, usize::MAX).unwrap();
                let response = service.dispatch_runtime_control_body(&body, &primary);
                assert!(
                    serde_json::from_str::<serde_json::Value>(&response)
                        .unwrap()
                        .get("error")
                        .is_none(),
                    "{response}"
                );
                assert!(service.blocked_approvals().pending().is_empty());
                for action in [&search, &fetch] {
                    let dispatch = service
                        .claim_approved_external_action(&turn.turn_id, &action.id)
                        .unwrap();
                    if decision == "redirect" && action.id == search.id {
                        assert!(dispatch.is_none());
                        continue;
                    }
                    let dispatch = dispatch.expect("original action must be claimable after retry");
                    assert!(
                        service
                            .complete_approved_external_action(
                                crate::runtime::RuntimeApprovedExternalActionOutcome {
                                    turn_id: turn.turn_id.clone(),
                                    action_id: action.id.clone(),
                                    attempt: dispatch.attempt,
                                    result: Ok(mez_agent::ActionResult::succeeded(
                                        &turn,
                                        action,
                                        vec!["offline fixture result".into()],
                                        None
                                    )),
                                    mcp_transport: None,
                                }
                            )
                            .unwrap()
                    );
                    assert!(
                        service
                            .claim_approved_external_action(&turn.turn_id, &action.id)
                            .unwrap()
                            .is_none()
                    );
                }
                assert_eq!(
                    service
                        .agent_turn_ledger()
                        .turn(&turn.turn_id)
                        .unwrap()
                        .state,
                    AgentTurnState::Completed,
                );
                assert!(!service.agent_provider_task_is_pending(&turn.turn_id));
            })
            .catch_unwind()
            .await;
            finish_fixture(checked, cleanup_ddg_service(&mut service));
        })
        .await;
    }
}

/// A real one-shot approval can wait for scheduler capacity, but switching
/// away from the approved registry and back must not revive its dispatch.
#[tokio::test]
async fn approved_search_reacquisition_refuses_a_superseded_registry() {
    Box::pin(async {
        let mut service = test_runtime_service();
        let checked = AssertUnwindSafe(async {
            let (turn, search, fetch) =
                Box::pin(queue_search_and_fetch(&mut service, false, true)).await;
            let primary = service.session().layout_owner_client_id().unwrap().clone();
            let approval = service.blocked_approvals().pending()[0].id.clone();
            assert!(
                service
                    .agent_scheduler_mut()
                    .set_budget_exhausted(&turn.turn_id, true)
            );
            let body = serde_json::json!({"jsonrpc":"2.0","id":"search-once",
                "method":"approval/decide", "params":{"approval_id":approval,
                "decision":"approve", "idempotency_key":"search-once"}})
            .to_string();
            let response = service.dispatch_runtime_control_body(&body, &primary);
            assert!(
                serde_json::from_str::<serde_json::Value>(&response)
                    .unwrap()
                    .get("error")
                    .is_none(),
                "{response}"
            );
            assert!(
                service
                    .agent_scheduler()
                    .reacquiring_turns()
                    .any(|work| work.turn_id == turn.turn_id)
            );
            assert!(!service.approved_external_action_is_unclaimed(&turn.turn_id, &search.id));

            let original_revision = service.integration.builtin_search_revision().unwrap();
            for text in [NAMED_SEARCH, "[search]\ndefault_profile='duckduckgo'\n"] {
                service
                    .replace_config_layers(vec![crate::config::ConfigLayer {
                        name: "primary fixture".into(),
                        path: None,
                        format: crate::config::ConfigFormat::Toml,
                        scope: crate::config::ConfigScope::Primary,
                        trusted: true,
                        text: text.into(),
                    }])
                    .unwrap();
            }
            assert!(service.integration.builtin_search_revision().unwrap() > original_revision);
            assert!(
                service
                    .agent_scheduler_mut()
                    .set_budget_exhausted(&turn.turn_id, false)
            );
            service.start_ready_agent_turns().unwrap();
            assert!(service.approved_external_action_is_unclaimed(&turn.turn_id, &search.id));
            assert!(
                service
                    .claim_approved_external_action(&turn.turn_id, &search.id)
                    .unwrap()
                    .is_none()
            );
            assert!(!service.approved_external_action_is_unclaimed(&turn.turn_id, &search.id));
            let result = &service.agent_turn_executions()[&turn.turn_id].action_results[0];
            assert_eq!(result.status, ActionStatus::Failed);
            assert_eq!(result.error.as_ref().unwrap().code, "search_plan_stale");
            let sibling = service
                .claim_approved_external_action(&turn.turn_id, &fetch.id)
                .unwrap()
                .expect("original fetch sibling remains claimable after search refusal");
            assert_eq!(sibling.action.id, fetch.id);
        })
        .catch_unwind()
        .await;
        finish_fixture(checked, cleanup_ddg_service(&mut service));
    })
    .await;
}

/// Local refusal must not hold the external-action slot needed by the fetch.
#[tokio::test]
async fn unavailable_search_profile_settles_before_dispatch_and_leaves_fetch_claimable() {
    Box::pin(async {
        let mut service = test_runtime_service();
        service
            .replace_config_layers(vec![crate::config::ConfigLayer {
                name: "primary fixture".into(),
                path: None,
                format: crate::config::ConfigFormat::Toml,
                scope: crate::config::ConfigScope::Primary,
                trusted: true,
                text: NAMED_SEARCH.into(),
            }])
            .unwrap();
        assert_named_search_refused(&mut service).await;
    })
    .await;
}

/// A blank YAML live layer is inert, both when sourced and when reread from disk.
#[tokio::test]
async fn unavailable_search_profile_survives_blank_live_yaml() {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};

    Box::pin(async {
        for blank_on_reload in [false, true] {
            let root = AuditRoot(temp_root("search-blank-layer"));
            let live = root.0.join("live.yaml");
            let initial = if blank_on_reload { "{}\n" } else { " \n" };
            std::fs::write(&live, initial).unwrap();
            let mut service = test_runtime_service();
            service
                .replace_config_layers(vec![ConfigLayer {
                    name: "primary fixture".into(),
                    path: None,
                    format: ConfigFormat::Toml,
                    scope: ConfigScope::Primary,
                    trusted: true,
                    text: NAMED_SEARCH.into(),
                }])
                .unwrap();
            let commands = mez_mux::command::parse_command_sequence(&format!(
                "source-file '{}'",
                live.display()
            ))
            .unwrap();
            crate::runtime::commands_support::runtime_source_file_command(
                &mut service,
                &commands[0],
            )
            .unwrap();
            if blank_on_reload {
                std::fs::write(&live, " \n").unwrap();
                service.reload_config_layers_from_disk().unwrap();
            }
            assert_named_search_refused(&mut service).await;
        }
    })
    .await;
}

/// A failed read of a later layer cannot publish the new primary text ahead of
/// the registry, or the successful retry would see no search change to apply.
#[tokio::test]
async fn unavailable_search_profile_applies_after_failed_reload_retry() {
    use crate::config::{ConfigFormat, ConfigLayer, ConfigScope};

    Box::pin(async {
        let root = AuditRoot(temp_root("search-reload-retry"));
        let primary = root.0.join("config.toml");
        let live = root.0.join("live.toml");
        std::fs::write(&primary, "").unwrap();
        std::fs::write(&live, "").unwrap();
        let mut service = test_runtime_service();
        service
            .replace_config_layers(vec![
                ConfigLayer {
                    name: "primary fixture".into(),
                    path: Some(primary.clone()),
                    format: ConfigFormat::Toml,
                    scope: ConfigScope::Primary,
                    trusted: true,
                    text: String::new(),
                },
                ConfigLayer {
                    name: "live fixture".into(),
                    path: Some(live.clone()),
                    format: ConfigFormat::Toml,
                    scope: ConfigScope::LiveOverride,
                    trusted: true,
                    text: String::new(),
                },
            ])
            .unwrap();
        std::fs::write(&primary, NAMED_SEARCH).unwrap();
        std::fs::remove_file(&live).unwrap();
        assert!(service.reload_config_layers_from_disk().is_err());
        std::fs::write(&live, "").unwrap();
        service.reload_config_layers_from_disk().unwrap();
        assert_named_search_refused(&mut service).await;
    })
    .await;
}

async fn assert_named_search_refused(service: &mut RuntimeSessionService) {
    let (turn, search, fetch) = Box::pin(queue_search_and_fetch(service, false, false)).await;
    assert!(
        service
            .claim_approved_external_action(&turn.turn_id, &search.id)
            .unwrap()
            .is_none()
    );
    let result = &service.agent_turn_executions()[&turn.turn_id].action_results[0];
    assert_eq!(result.status, ActionStatus::Failed);
    assert_eq!(
        result.error.as_ref().unwrap().code,
        "search_profile_unavailable"
    );
    assert!(!service.approved_external_action_is_unclaimed(&turn.turn_id, &search.id));
    assert!(
        service
            .claim_approved_external_action(&turn.turn_id, &search.id)
            .unwrap()
            .is_none()
    );
    let sibling = service
        .claim_approved_external_action(&turn.turn_id, &fetch.id)
        .unwrap()
        .expect("fetch must remain claimable");
    assert_eq!(sibling.action.id, fetch.id);
}

/// Exercises only real producer/claim/progress/completion interfaces.
async fn ddg_settlement_scenario(
    service: &mut RuntimeSessionService,
    audit_fault: Option<AuditFault>,
) -> Option<SiblingClaimProbe> {
    let (turn, search, fetch, search_dispatch) = Box::pin(claim_ddg_search(service, true)).await;
    let mut sources = vec![];
    let transport = PendingSearchResponse::default();
    let failed = crate::integrations::agent::network::execute_network_action_with_transport_async_with_progress(
        &turn, &search, &transport, &mut |source| sources.push(source),
    ).await.unwrap();
    assert_eq!(failed.status, ActionStatus::Failed);
    assert_eq!(
        failed.error.as_ref().unwrap().code,
        "network_search_unusable_response"
    );
    assert_eq!(sources.len(), 1);
    assert_eq!(transport.0.load(Ordering::SeqCst), 1);
    if let Some(audit_fault) = audit_fault {
        use crate::security::audit::{AuditConfig, AuditLog};

        let root = AuditRoot(temp_root("search-completion-audit"));
        let path = root.0.join("search-completion-audit.jsonl");
        let append_io = audit_fault == AuditFault::AppendIo;
        if append_io {
            // The synchronous append actually attempts to open this directory.
            std::fs::create_dir(&path).unwrap();
        }
        let writer = AuditLog::new(AuditConfig {
            enabled: append_io,
            required: true,
            path: path.clone(),
            hash_chain: true,
        });
        let policy_refusal = writer.required_disabled_refusal();
        service.set_audit_log(writer);
        let outcome = || crate::runtime::RuntimeApprovedExternalActionOutcome {
            turn_id: turn.turn_id.clone(),
            action_id: search.id.clone(),
            attempt: search_dispatch.attempt.clone(),
            result: Ok(failed.clone()),
            mcp_transport: None,
        };
        let result = service.complete_external_action_with_retained_refusal(outcome());
        let (expected_stage, expected) = if let Some(expected) = policy_refusal {
            let (applied, refusal) = result.unwrap();
            assert!(!applied);
            let refusal = refusal.expect("the original issued search must own the refusal");
            assert_eq!(
                (refusal.kind(), refusal.message()),
                (expected.kind(), expected.message())
            );
            ("external_audit_policy_refused", expected)
        } else {
            let error = result.expect_err("an entered append failure must not become local");
            assert_eq!(error.kind(), crate::MezErrorKind::Io);
            ("external_audit_entered", error)
        };
        let failures = service.completion_required_failures_for_tests(&turn.turn_id);
        let (stage, cause) = failures.first().unwrap();
        assert_eq!(*stage, expected_stage);
        assert_eq!(
            (cause.kind(), cause.message()),
            (expected.kind(), expected.message())
        );
        assert!(
            service.agent_turn_executions()[&turn.turn_id]
                .action_results
                .contains(&failed)
        );
        let label = format!("action result {}", search.id);
        let count_result = |service: &RuntimeSessionService| {
            service.agent_turn_contexts()[&turn.turn_id]
                .blocks()
                .iter()
                .filter(|block| {
                    block.source == ContextSourceKind::ActionResult
                        && block.label == label
                        && block.content == mez_agent::action_result_context_content(&failed)
                })
                .count()
        };
        assert_eq!(count_result(service), 1);
        match service.complete_external_action_with_retained_refusal(outcome()) {
            Ok((false, None)) => {}
            Err(error) => assert_eq!(
                (error.kind(), error.message()),
                (expected.kind(), expected.message())
            ),
            other => panic!("duplicate search acquired fresh authority: {other:?}"),
        }
        assert_eq!(count_result(service), 1);
        assert_eq!(
            service.provider_ownership_for_tests(&turn.turn_id),
            (false, false)
        );
        assert!(service.approved_external_action_is_unclaimed(&turn.turn_id, &fetch.id));
        assert!(
            !service
                .pending_approved_external_actions()
                .contains(&(turn.turn_id.clone(), fetch.id.clone()))
        );
        let claim = service.claim_approved_external_action(&turn.turn_id, &fetch.id);
        if append_io {
            let Err(error) = claim else {
                panic!("sibling claim masked the original append error");
            };
            assert_eq!(
                (error.kind(), error.message()),
                (expected.kind(), expected.message())
            );
        } else {
            assert!(claim.unwrap().is_none());
        }
        assert!(service.approved_external_action_is_unclaimed(&turn.turn_id, &fetch.id));
        let retained = service.completion_required_failures_for_tests(&turn.turn_id);
        let signature = |errors: &[(&'static str, crate::MezError)]| -> Vec<_> {
            errors
                .iter()
                .map(|(stage, cause)| (*stage, cause.kind(), cause.message().to_owned()))
                .collect()
        };
        assert_eq!(signature(&failures), signature(&retained));
        if append_io {
            assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
        } else {
            assert!(!path.exists());
        }
        assert_eq!(transport.0.load(Ordering::SeqCst), 1);
        return Some(SiblingClaimProbe {
            turn: turn.turn_id,
            action: fetch.id,
            expected_error: append_io.then_some(expected),
        });
    }
    let mut progress = crate::runtime::RuntimeApprovedExternalActionProgress {
        presentation: mez_agent::ActionPresentationProgress::new(
            turn.turn_id.clone(),
            search.id.clone(),
            mez_agent::ActionPresentationExecutionIdentity::Attempt(
                search_dispatch.attempt.clone(),
            ),
            1,
            mez_agent::ActionPresentationComponentIdentity::ProvisionalReadBody,
            sources.remove(0),
        ),
    };
    let mut wrong_attempt = progress.clone();
    wrong_attempt.presentation.execution = mez_agent::ActionPresentationExecutionIdentity::Attempt(
        format!("{}-stale", search_dispatch.attempt),
    );
    assert!(
        !service
            .apply_approved_external_action_progress(wrong_attempt)
            .unwrap()
    );
    assert!(
        service
            .apply_approved_external_action_progress(progress.clone())
            .unwrap()
    );
    assert!(
        !service
            .apply_approved_external_action_progress(progress.clone())
            .unwrap()
    );
    let before = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(before.contains("PROVISIONAL_DDG_HIT"), "{before}");
    let replay = failed.clone();
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: search.id.clone(),
                    attempt: search_dispatch.attempt.clone(),
                    result: Ok(failed),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    let after = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(!after.contains("PROVISIONAL_DDG_HIT"), "{after}");
    assert!(!service.agent_provider_task_is_pending(&turn.turn_id));
    progress.presentation.revision = 2;
    assert!(
        !service
            .apply_approved_external_action_progress(progress)
            .unwrap()
    );
    let fetch_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &fetch.id)
        .unwrap()
        .expect("queued sibling remains owned after search failure");
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: fetch.id.clone(),
                    attempt: fetch_dispatch.attempt,
                    result: Ok(mez_agent::ActionResult::succeeded(
                        &turn,
                        &fetch,
                        vec!["USABLE_SIBLING_BODY".into()],
                        None
                    )),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    assert!(service.agent_provider_task_is_pending(&turn.turn_id));
    let context = service.agent_turn_contexts().get(&turn.turn_id).unwrap();
    for marker in ["network_search_unusable_response", "USABLE_SIBLING_BODY"] {
        assert_eq!(
            context
                .blocks()
                .iter()
                .filter(|block| block.source == ContextSourceKind::ActionResult
                    && block.content.contains(marker))
                .count(),
            1,
            "{marker}"
        );
    }
    assert!(
        context
            .blocks()
            .iter()
            .all(|block| !block.content.contains("PROVISIONAL_DDG_HIT")
                && !block.content.contains("No web results were found."))
    );
    assert!(
        !service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: search.id,
                    attempt: search_dispatch.attempt,
                    result: Ok(replay),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    let context = service.agent_turn_contexts().get(&turn.turn_id).unwrap();
    for marker in ["network_search_unusable_response", "USABLE_SIBLING_BODY"] {
        assert_eq!(
            context
                .blocks()
                .iter()
                .filter(|block| block.source == ContextSourceKind::ActionResult
                    && block.content.contains(marker))
                .count(),
            1
        );
    }
    None
}

/// Retains actual secondary evidence without exposing arbitrary error/panic
/// text. No reported PID, fresh lease, or replacement cleanup owner is created.
enum FixtureCleanupFailure {
    Native(crate::MezError),
    Panic(&'static str, Box<dyn Any + Send>),
    UnprovenNative { outstanding: usize, failed: bool },
}

impl std::fmt::Debug for FixtureCleanupFailure {
    /// Prints closed stage/count facts only, never retained payload contents.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Native(_) => formatter.write_str("NativeError"),
            Self::Panic(stage, _) => formatter.debug_tuple("Panic").field(stage).finish(),
            Self::UnprovenNative {
                outstanding,
                failed,
            } => formatter
                .debug_struct("UnprovenNative")
                .field("outstanding", outstanding)
                .field("failed", failed)
                .finish(),
        }
    }
}

/// Owns the unchanged primary panic together with every secondary cleanup
/// failure; a later failure cannot overwrite an earlier native outcome.
struct FixtureFailure {
    primary: Option<Box<dyn Any + Send>>,
    cleanup: Vec<FixtureCleanupFailure>,
}

/// Attempts both existing cleanup owners exactly once, independently of panic
/// or error, then checks the original retirement owner without native probing.
fn settle_fixture<S>(
    state: &mut S,
    native: impl FnOnce(&mut S) -> crate::Result<()>,
    selectors: impl FnOnce(&mut S),
    owner: impl FnOnce(&S) -> (usize, bool),
) -> Vec<FixtureCleanupFailure> {
    let mut failures = Vec::new();
    match catch_unwind(AssertUnwindSafe(|| native(state))) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => failures.push(FixtureCleanupFailure::Native(error)),
        Err(payload) => failures.push(FixtureCleanupFailure::Panic("native", payload)),
    }
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| selectors(state))) {
        failures.push(FixtureCleanupFailure::Panic("selectors", payload));
    }
    match catch_unwind(AssertUnwindSafe(|| owner(state))) {
        Ok((0, false)) => {}
        Ok((outstanding, failed)) => {
            failures.push(FixtureCleanupFailure::UnprovenNative {
                outstanding,
                failed,
            });
        }
        Err(payload) => failures.push(FixtureCleanupFailure::Panic("owner", payload)),
    }
    failures
}

/// Resumes the identical primary on successful cleanup. Compound failure owns
/// both primary and secondary payloads instead of fabricating a healthy exit.
fn finish_fixture<T>(primary: std::thread::Result<T>, cleanup: Vec<FixtureCleanupFailure>) -> T {
    if cleanup.is_empty() {
        return primary.unwrap_or_else(|payload| resume_unwind(payload));
    }
    eprintln!(
        "DDG fixture cleanup: primary_failed={} secondary={cleanup:?}",
        primary.is_err()
    );
    resume_unwind(Box::new(FixtureFailure {
        primary: primary.err(),
        cleanup,
    }));
}

/// Process-free success and primary-panic controls protect cleanup ordering and
/// identical primary payload custody without spawning a shell or provider.
#[test]
fn ddg_fixture_cleanup_success_preserves_primary_and_runs_both_owners() {
    let mut stages = Vec::new();
    let cleanup = settle_fixture(
        &mut stages,
        |stages| {
            stages.push("native");
            Ok(())
        },
        |stages| stages.push("selectors"),
        |stages| {
            assert_eq!(stages, &["native", "selectors"]);
            (0, false)
        },
    );
    assert!(cleanup.is_empty());
    assert_eq!(finish_fixture(Ok(7), cleanup), 7);
    let original = Box::new(42_u32) as Box<dyn Any + Send>;
    let primary = catch_unwind(AssertUnwindSafe(|| {
        finish_fixture::<()>(Err(original), vec![])
    }))
    .unwrap_err();
    assert_eq!(*primary.downcast::<u32>().unwrap(), 42);
}

/// Process-free injected panics prove selector cleanup and owner inspection
/// still run after native failure, with every primary/secondary payload held.
#[test]
fn ddg_fixture_cleanup_compound_failure_retains_original_evidence() {
    let mut stages = Vec::new();
    let cleanup = settle_fixture(
        &mut stages,
        |stages| {
            stages.push("native");
            std::panic::panic_any(11_u32)
        },
        |stages| {
            stages.push("selectors");
            std::panic::panic_any(12_u32)
        },
        |stages| {
            assert_eq!(stages, &["native", "selectors"]);
            (1, true)
        },
    );
    let failure = catch_unwind(AssertUnwindSafe(|| {
        finish_fixture::<()>(Err(Box::new(10_u32)), cleanup);
    }))
    .unwrap_err()
    .downcast::<FixtureFailure>()
    .unwrap();
    assert_eq!(*failure.primary.unwrap().downcast::<u32>().unwrap(), 10);
    let mut cleanup = failure.cleanup.into_iter();
    let Some(FixtureCleanupFailure::Panic("native", native)) = cleanup.next() else {
        panic!("native evidence missing")
    };
    assert_eq!(*native.downcast::<u32>().unwrap(), 11);
    let Some(FixtureCleanupFailure::Panic("selectors", selectors)) = cleanup.next() else {
        panic!("selector evidence missing")
    };
    assert_eq!(*selectors.downcast::<u32>().unwrap(), 12);
    assert!(matches!(
        cleanup.next(),
        Some(FixtureCleanupFailure::UnprovenNative {
            outstanding: 1,
            failed: true
        })
    ));
    assert!(cleanup.next().is_none());
}

/// A returned native error remains a failure even when the original owner's
/// counts are zero. Selector cleanup still runs, and safe diagnostics cannot
/// leak the retained error's synthetic private-message canary.
#[test]
fn ddg_fixture_cleanup_native_error_is_not_erased_by_zero_owner_counts() {
    let mut selectors_ran = false;
    let cleanup = settle_fixture(
        &mut selectors_ran,
        |_| Err(crate::MezError::invalid_state("PRIVATE_CLEANUP_CANARY")),
        |ran| *ran = true,
        |_| (0, false),
    );
    assert!(selectors_ran);
    assert_eq!(format!("{cleanup:?}"), "[NativeError]");
    let failure = catch_unwind(AssertUnwindSafe(|| finish_fixture(Ok(()), cleanup)))
        .unwrap_err()
        .downcast::<FixtureFailure>()
        .unwrap();
    assert!(failure.primary.is_none());
    let mut cleanup = failure.cleanup.into_iter();
    let Some(FixtureCleanupFailure::Native(error)) = cleanup.next() else {
        panic!("native error evidence missing")
    };
    assert_eq!(error.to_string(), "InvalidState: PRIVATE_CLEANUP_CANARY");
    assert!(cleanup.next().is_none());
}
