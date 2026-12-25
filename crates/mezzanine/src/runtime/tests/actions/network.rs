//! Runtime tests for actions network behavior.

use super::*;

mod search_outcomes;

// Synthetic provider completions still need the runtime's installed plan;
// a Running result on its own must not authorize HTTP.
fn fixture_search_permission(
    service: &RuntimeSessionService,
    turn: &mez_agent::AgentTurnRecord,
    action: &mez_agent::AgentAction,
    decision: RuleDecision,
) -> Option<mez_agent::PermissionEvaluation> {
    use mez_agent::PermissionPlanning;

    let request = mez_agent::search::SearchRequest::from_action(action)?;
    let revision = service.integration.builtin_search_revision()?;
    let plan = mez_agent::search::SearchExecutionPlan::installed_ddg(&request, revision).unwrap();
    let command = format!(
        "curl {}",
        mez_agent::shell_quote(&plan.ddg_url(&request).unwrap())
    );
    let policy = service.permission_policy_for_turn(turn);
    let mut evaluation = crate::security::permissions::ProductPermissionPlanning::new(
        &policy,
        service.session_approvals(),
        None,
    )
    .evaluate_search_command(&command);
    evaluation.decision = decision;
    evaluation.search_plan = Some(Box::new(plan));
    Some(evaluation)
}

/// Verifies runtime-owned URL actions render a human-readable execution line
/// with themed gutter colors in normal mode.
///
/// URL actions do not pass through the pane shell, so they need their own
/// concise action line. Their result payload should remain out of normal mode
/// and be left to elevated logging and provider context.
#[test]
fn runtime_url_action_logs_single_action_line_in_normal_mode() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let action = mez_agent::AgentAction {
        id: "fetch-1".to_string(),

        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/file.txt".to_string(),
            format: None,
            max_bytes: None,
        },
    };

    let emitted = service
        .append_agent_action_execution_text_to_terminal_buffer("%1", &action)
        .unwrap();
    assert!(emitted);

    let styled_lines = service
        .pane_screen("%1")
        .unwrap()
        .normal_styled_content_lines();
    let pane_text = styled_lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(pane_text.contains("agent: fetch url: https://example.test/file.txt"));
    assert!(!pane_text.contains("line one"));
    assert!(!pane_text.contains("line two"));
    let action_line = styled_lines
        .iter()
        .find(|line| line.text.contains("agent: fetch url:"))
        .unwrap();
    let theme = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap()
        .ui_theme;
    let prefix_column = display_column_for_fragment(&action_line.text, "agent:");
    let action_column = display_column_for_fragment(&action_line.text, "fetch url");
    let argument_column = display_column_for_fragment(&action_line.text, "https://");
    let prefix_rendition = styled_line_rendition_at(action_line, prefix_column);
    let action_rendition = styled_line_rendition_at(action_line, action_column);
    let argument_rendition = styled_line_rendition_at(action_line, argument_column);
    assert_eq!(
        prefix_rendition.foreground,
        Some(theme.colors.agent_transcript_status.foreground)
    );
    assert!(prefix_rendition.dim);
    assert_eq!(
        action_rendition.foreground,
        Some(theme.colors.agent_transcript_command.foreground)
    );
    assert!(action_rendition.bold);
    assert_ne!(
        argument_rendition.foreground,
        Some(theme.colors.agent_transcript_command.foreground),
        "{action_line:?}"
    );
}

/// Verifies network research failure feedback is scoped per action batch and
/// that mixed successful results are sent back with the failures.
///
/// Broken documentation links and 404s are normal web-research evidence. A
/// previous single turn-wide failure-feedback budget let an earlier bad URL
/// consume budget for a later batch of different URLs. The network budget should
/// instead be per batch and controlled by the configured action-failure limit.
#[test]
fn runtime_network_action_failures_get_additional_model_feedback_budget() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-network-failure-feedback","input":"research docs"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .cloned()
        .unwrap();
    let success_action = mez_agent::AgentAction {
        id: "fetch-good".to_string(),

        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/ok".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let failed_action = mez_agent::AgentAction {
        id: "fetch-missing".to_string(),

        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/missing".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let mut failed_result = mez_agent::ActionResult::failed(
        &turn,
        &failed_action,
        ActionStatus::Failed,
        "network_http_error",
        "network request returned HTTP 404",
    )
    .unwrap();
    failed_result.structured_content_json = Some(
        serde_json::json!({
            "kind": "fetch_url",
            "response": {
                "url": "https://example.test/missing",
                "status_code": 404
            }
        })
        .to_string(),
    );
    let mut execution = mez_agent::AgentTurnExecution {
        request: mez_agent::ModelRequest {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            model_capabilities: Default::default(),
            max_input_tokens: None,
            reasoning_effort: None,
            thinking_enabled: None,
            latency_preference: None,
            prompt_cache_retention: None,
            max_output_tokens: None,
            temperature: None,
            stop: None,
            prompt_cache_session_id: None,
            prompt_cache_lineage_id: None,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            available_mcp_tools: Vec::new(),
            memory_actions_enabled: false,
            issue_actions_enabled: true,
            interaction_kind: mez_agent::ModelInteractionKind::ActionExecution,
            allowed_actions: mez_agent::AllowedActionSet::for_capability(
                mez_agent::AgentCapability::NetworkFetch,
            ),
            messages: vec![mez_agent::ModelMessage {
                role: mez_agent::ModelMessageRole::User,
                source: ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                content: "research docs".to_string(),
            }]
            .into(),
        },
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "mixed network fetches".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![success_action.clone(), failed_action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![
            mez_agent::ActionResult::succeeded(
                &turn,
                &success_action,
                vec!["usable source body".to_string()],
                None,
            ),
            failed_result,
        ],
        final_turn: false,
        terminal_state: AgentTurnState::Failed,
    };
    let previous_key = "turn-1:previous-network-batch".to_string();
    service
        .agent_failure_feedback_attempts_mut_for_tests()
        .insert(previous_key.clone(), 3);
    service
        .present_agent_action_outcomes_to_terminal_buffer(&turn.pane_id, &execution)
        .unwrap();
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        pane_text.contains("agent warning: URL fetch failed (HTTP 404)"),
        "{pane_text}"
    );
    assert!(
        normalized_pane_log_text(&pane_text)
            .contains("response details are available for correction"),
        "{pane_text}"
    );
    assert!(
        !pane_text.contains("https://example.test/missing"),
        "{pane_text}"
    );

    append_test_execution_assistant_context(&mut service, &turn, &execution);
    let queued = service
        .queue_agent_failure_feedback_for_correction(
            &turn,
            &mut execution,
            "network_research_failed_action",
        )
        .unwrap();

    assert!(queued);
    assert_eq!(execution.terminal_state, AgentTurnState::Running);
    assert_eq!(
        service
            .agent_failure_feedback_attempts_for_tests()
            .get(&previous_key)
            .copied(),
        Some(3)
    );
    let mut attempt_values = service
        .agent_failure_feedback_attempts_for_tests()
        .values()
        .copied()
        .collect::<Vec<_>>();
    attempt_values.sort_unstable();
    assert_eq!(attempt_values, vec![1, 3]);
    assert!(service.agent_provider_task_is_pending("turn-1"));
    let durable = service.agent_turn_contexts().get("turn-1").unwrap();
    assert!(durable.blocks().iter().any(|block| {
        block.source == ContextSourceKind::ActionResult
            && block
                .content
                .contains("[action_result fetch-good fetch_url succeeded]")
            && !block.content.contains("historical_output: omitted")
            && block.content.contains("usable source body")
    }));
    let context = runtime_prepared_context_for_turn(&service, "turn-1");
    assert!(context.blocks().iter().any(|block| {
        block.source == ContextSourceKind::ActionResult
            && block
                .content
                .contains("[action_result fetch-good fetch_url succeeded]")
            && block.content.contains("usable source body")
    }));
    assert!(context.blocks().iter().any(|block| {
        block.source == ContextSourceKind::ActionResult
            && block
                .content
                .contains("[action_result fetch-missing fetch_url failed]")
            && block.content.contains("network request returned HTTP 404")
    }));
    assert!(
        durable
            .blocks()
            .iter()
            .all(|block| block.source != ContextSourceKind::RuntimeHint)
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies ordinary research remains available while a fourth equivalent
/// search is converted into bounded model-correctable no-progress evidence.
#[test]
fn runtime_equivalent_web_searches_receive_guidance_then_fail_closed() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-network-no-progress","input":"research AWS Bedrock docs"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .cloned()
        .unwrap();
    let queries = [
        "AWS Bedrock model access official documentation",
        "Amazon Bedrock model access docs",
        "Bedrock model access documentation",
    ];
    let mut third_action = None;
    for (index, query) in queries.iter().enumerate() {
        let action = mez_agent::AgentAction {
            id: format!("search-{}", index + 1),
            payload: mez_agent::AgentActionPayload::WebSearch {
                query: (*query).to_string(),
                domains: Vec::new(),
                recency_days: None,
                max_results: None,
            },
        };
        assert!(
            service
                .evaluate_and_record_network_action_for_tests(&turn, &action, query)
                .unwrap()
                .is_none()
        );
        third_action = Some(action);
    }
    let third_action = third_action.unwrap();
    let mut third_result = mez_agent::ActionResult::succeeded(
        &turn,
        &third_action,
        vec!["three useful search results".to_string()],
        None,
    );
    service.append_network_action_progress_guidance_for_tests(
        &turn.turn_id,
        &third_action,
        &mut third_result,
    );
    assert!(
        third_result
            .content_text()
            .contains("Do not issue another paraphrased search")
    );

    let fourth = mez_agent::AgentAction {
        id: "search-4".to_string(),
        payload: mez_agent::AgentActionPayload::WebSearch {
            query: "official docs for Amazon Bedrock model access".to_string(),
            domains: Vec::new(),
            recency_days: None,
            max_results: None,
        },
    };
    let guarded = service
        .evaluate_and_record_network_action_for_tests(&turn, &fourth, "request-4")
        .unwrap()
        .expect("fourth equivalent search should be rejected");
    assert_eq!(guarded.status, ActionStatus::Failed);
    assert_eq!(
        guarded.error.as_ref().map(|error| error.code.as_str()),
        Some("network_action_no_progress")
    );
    assert!(mez_agent::outcome::runtime_action_result_is_feedback_candidate(&guarded));

    let fetch = mez_agent::AgentAction {
        id: "fetch-1".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://docs.aws.amazon.com/bedrock/latest/userguide/model-access.html"
                .to_string(),
            format: None,
            max_bytes: None,
        },
    };
    assert!(
        service
            .evaluate_and_record_network_action_for_tests(&turn, &fetch, "fetch-request")
            .unwrap()
            .is_none()
    );
    assert!(
        service
            .evaluate_and_record_network_action_for_tests(&turn, &fourth, "request-after-fetch")
            .unwrap()
            .is_none()
    );
    service.terminate_all_pane_processes().unwrap();
}
/// Verifies a repeatedly fetched identical URL fails closed with guard
/// diagnostics instead of spinning until the turn budget is exhausted.
#[test]
fn runtime_repeated_identical_fetches_fail_closed() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-network-fetch-guard","input":"fetch the guide"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .cloned()
        .unwrap();
    let url = "https://docs.example.test/guide";
    let fetch = |id: &str, url: &str| mez_agent::AgentAction {
        id: id.to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: url.to_string(),
            format: None,
            max_bytes: None,
        },
    };
    for index in 0..2 {
        assert!(
            service
                .evaluate_and_record_network_action_for_tests(
                    &turn,
                    &fetch(&format!("fetch-{index}"), url),
                    url,
                )
                .unwrap()
                .is_none(),
            "fetch {index} stays within the allowed identical-fetch streak"
        );
    }
    let guarded = service
        .evaluate_and_record_network_action_for_tests(&turn, &fetch("fetch-3", url), url)
        .unwrap()
        .expect("a third identical fetch should be rejected");
    assert_eq!(guarded.status, ActionStatus::Failed);
    assert_eq!(
        guarded.error.as_ref().map(|error| error.code.as_str()),
        Some("network_action_no_progress")
    );
    let diagnostics = guarded.structured_content_json.clone().unwrap_or_default();
    assert!(
        diagnostics.contains(r#""reason":"identical_fetch_no_progress""#)
            && diagnostics.contains(r#""repeated_fetches":2"#),
        "{diagnostics}"
    );
    assert!(mez_agent::outcome::runtime_action_result_is_feedback_candidate(&guarded));
    assert!(
        service
            .evaluate_and_record_network_action_for_tests(
                &turn,
                &fetch("fetch-4", "https://docs.example.test/other"),
                "https://docs.example.test/other",
            )
            .unwrap()
            .is_none(),
        "a different URL starts a fresh fetch streak"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a deferred `fetch_url` settlement commits its result to model
/// context through the worker lane.
///
/// The deferred lane settles network actions after the actor request that
/// queued them, so the settlement itself must append the `ActionResult` block.
/// Without it the provider tool-result projection is suppressed for the whole
/// execution group and the model repeats a call whose answer it never received.
#[tokio::test]
async fn runtime_deferred_fetch_url_result_reaches_model_context() {
    run_deferred_fetch_result_context(false, None).await;
}

/// Interrupting an issued external attempt retires its transport fence and
/// retains unknown-effect evidence alongside confirmed results. A late remote
/// response must not requeue the interrupted task or replay the issued call.
#[tokio::test]
async fn runtime_deferred_external_interruption_retains_unknown_effects() {
    run_deferred_fetch_result_context(true, None).await;
}

/// Shell view hides provisional read progress but still permits terminal RESULT.
#[tokio::test]
async fn runtime_deferred_fetch_hidden_progress_does_not_acknowledge_result() {
    for level in [
        AgentLogLevel::Verbose,
        AgentLogLevel::Trace,
        AgentLogLevel::Normal,
    ] {
        run_deferred_fetch_result_context(false, Some(level)).await;
    }
}

/// Exercises shared deferred-result setup with success or interrupted ownership.
async fn run_deferred_fetch_result_context(interrupt: bool, progress_level: Option<AgentLogLevel>) {
    let mut service = test_runtime_service();
    service.permission_policy_mut().approval_policy = mez_agent::ApprovalPolicy::AutoAllow;
    let root = progress_level.map(|_| temp_root("external-read-publication"));
    let store = root.as_ref().map(AgentTranscriptStore::new);
    if let Some(store) = &store {
        service.set_agent_transcript_store(store.clone());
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
        .agent_shell_store_mut()
        .set_log_level("%1", progress_level.unwrap_or(AgentLogLevel::Verbose))
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-network-deferred","input":"fetch the docs"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .cloned()
        .unwrap();
    let action = mez_agent::AgentAction {
        id: "fetch-deferred".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/deferred".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    // A still-running sibling keeps the turn's live context available while the
    // first result settles, matching the deferred lane's real chronology.
    let sibling = mez_agent::AgentAction {
        id: "fetch-deferred-sibling".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/deferred-sibling".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "fetching the requested page".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "retrieve the documented behavior".to_string(),
                actions: vec![action.clone(), sibling.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![
            mez_agent::ActionResult::running(
                &turn,
                &action,
                vec!["network action queued for worker execution".to_string()],
                None,
            ),
            mez_agent::ActionResult::running(
                &turn,
                &sibling,
                vec!["network action queued for worker execution".to_string()],
                None,
            ),
        ],
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };
    service
        .apply_agent_provider_completed_event(
            &AgentId::opaque(turn.agent_id.clone()).unwrap(),
            &turn.turn_id,
            execution,
        )
        .await
        .unwrap();

    let dispatch = service
        .claim_approved_external_action(&turn.turn_id, &action.id)
        .unwrap()
        .expect("a deferred network action should be claimable by the worker");
    let progress_entry = if let Some(level) = progress_level {
        assert!(
            service
                .apply_approved_external_action_progress(
                    crate::runtime::RuntimeApprovedExternalActionProgress {
                        presentation: mez_agent::ActionPresentationProgress::new(
                            turn.turn_id.clone(),
                            action.id.clone(),
                            mez_agent::ActionPresentationExecutionIdentity::Attempt(
                                dispatch.attempt.clone(),
                            ),
                            1,
                            mez_agent::ActionPresentationComponentIdentity::ProvisionalReadBody,
                            "deferred fetch body",
                        ),
                    },
                )
                .unwrap()
        );
        assert!(
            !service
                .agent_pane_screen("%1")
                .unwrap()
                .normal_content_lines()
                .join("\n")
                .contains("deferred fetch body"),
            "provisional body must be hidden in {level:?}"
        );
        let entries = service.action_presentation_progress_entries_for_tests("%1");
        assert_eq!(entries.len(), 1);
        if level == AgentLogLevel::Normal {
            service
                .agent_shell_store_mut()
                .set_log_level("%1", AgentLogLevel::Verbose)
                .unwrap();
        }
        entries.into_iter().next()
    } else {
        None
    };
    let succeeded = mez_agent::ActionResult::succeeded(
        &turn,
        &action,
        vec!["deferred fetch body".to_string()],
        None,
    );
    let replay_result = succeeded.clone();
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: action.id.clone(),
                    attempt: dispatch.attempt,
                    result: Ok(succeeded),
                    mcp_transport: None,
                },
            )
            .unwrap()
    );
    let pane_text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        pane_text
            .find("agent: fetch url: https://example.test/deferred")
            .unwrap()
            < pane_text.find("deferred fetch body").unwrap_or_else(|| {
                panic!("missing terminal RESULT at {progress_level:?}: {pane_text}")
            }),
        "{pane_text}"
    );
    let replay_execution = service
        .agent_turn_executions()
        .get(&turn.turn_id)
        .unwrap()
        .clone();
    service
        .queue_ordered_provider_result("%1", &replay_execution, &action, &replay_result)
        .unwrap();
    let replayed = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(
        replayed.matches("deferred fetch body").count(),
        1,
        "{replayed}"
    );
    if let (Some(store), Some(entry)) = (store.as_ref(), progress_entry) {
        let bodies = store
            .inspect_presentation(&turn.conversation_id)
            .unwrap()
            .into_iter()
            .filter(|row| {
                row.display_lines
                    .iter()
                    .any(|line| line.contains("deferred fetch body"))
            })
            .collect::<Vec<_>>();
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        assert_eq!(bodies[0].presentation.as_ref(), Some(&entry));
    }
    let durable = service.agent_turn_contexts().get(&turn.turn_id).unwrap();
    assert!(
        durable.blocks().iter().any(|block| {
            block.source == ContextSourceKind::ActionResult
                && block
                    .content
                    .contains("[action_result fetch-deferred fetch_url succeeded]")
                && block.content.contains("deferred fetch body")
        }),
        "a deferred fetch result must commit to model context: {:?}",
        durable
            .blocks()
            .iter()
            .map(|block| block.content.as_str())
            .collect::<Vec<_>>()
    );
    if interrupt {
        let issued = service
            .claim_approved_external_action(&turn.turn_id, &sibling.id)
            .unwrap()
            .unwrap();
        service.stop_agent_turn_for_pane("%1").unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            issued.cancellation.cancelled(),
        )
        .await
        .unwrap();
        assert!(
            !service
                .complete_approved_external_action(
                    crate::runtime::RuntimeApprovedExternalActionOutcome {
                        turn_id: turn.turn_id.clone(),
                        action_id: sibling.id.clone(),
                        attempt: issued.attempt,
                        result: Ok(mez_agent::ActionResult::succeeded(
                            &turn,
                            &sibling,
                            vec!["late remote effect".to_string()],
                            None
                        )),
                        mcp_transport: None,
                    }
                )
                .unwrap()
        );
        assert!(!service.agent_provider_task_is_pending(&turn.turn_id));
        service
            .execute_agent_shell_command(&primary, "continue without replay")
            .unwrap();
        let resumed = runtime_prepared_context_for_turn(&service, "turn-2");
        assert!(resumed.blocks().iter().any(|block| {
            block.content.contains("action_interrupted_unknown_effects")
                && block.content.contains("automatic_replay_allowed")
        }));
        assert!(
            resumed
                .blocks()
                .iter()
                .any(|block| block.content.contains("deferred fetch body"))
        );
    }
    service.terminate_all_pane_processes().unwrap();
    if let Some(root) = root {
        drop(service);
        fs::remove_dir_all(root).unwrap();
    }
}

/// A deferred HTTP 404 is model-correctable and must enter the provider
/// continuation with its settled result, not terminate the research turn.
#[tokio::test]
async fn runtime_deferred_fetch_http_404_queues_model_correction() {
    let mut service = test_runtime_service();
    service.permission_policy_mut().approval_policy = mez_agent::ApprovalPolicy::AutoAllow;
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"deferred-404","method":"agent/shell/command","params":{"idempotency_key":"deferred-404","input":"research the docs"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .unwrap()
        .clone();
    let action = mez_agent::AgentAction {
        id: "fetch-missing".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/missing".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "read the source".to_string(),
                actions: vec![action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: vec![mez_agent::ActionResult::running(
            &turn,
            &action,
            vec!["queued".to_string()],
            None,
        )],
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };
    service
        .apply_agent_provider_completed_event(
            &AgentId::opaque(turn.agent_id.clone()).unwrap(),
            &turn.turn_id,
            execution,
        )
        .await
        .unwrap();
    let dispatch = service
        .claim_approved_external_action(&turn.turn_id, &action.id)
        .unwrap()
        .unwrap();
    let failed = mez_agent::ActionResult::failed(
        &turn,
        &action,
        ActionStatus::Failed,
        "network_http_error",
        "network request returned HTTP 404",
    )
    .unwrap();
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: action.id.clone(),
                    attempt: dispatch.attempt,
                    result: Ok(failed),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    assert!(service.agent_provider_task_is_pending(&turn.turn_id));
    assert!(service.agent_turn_ledger().turns().iter().any(|record| record.turn_id == turn.turn_id && record.state == AgentTurnState::Running));
    let context = service.agent_turn_contexts().get(&turn.turn_id).unwrap();
    assert_eq!(
        context
            .blocks()
            .iter()
            .filter(|block| block.source == ContextSourceKind::ActionResult
                && block.content.contains("network request returned HTTP 404"))
            .count(),
        1
    );
    service.terminate_all_pane_processes().unwrap();
}

/// An execution-wide loop-guard summary must not be re-presented when a second
/// deferred external sibling settles later.
///
/// Both siblings belong to one response. The first settles through the loop
/// guard while the second is still running, so per-sibling presentation must
/// withhold the aggregate summary; the terminal settlement then prints it
/// exactly once alongside the ordinary failure outcome.
#[tokio::test]
async fn runtime_deferred_external_aggregate_summary_presents_once() {
    let mut service = test_runtime_service();
    service.permission_policy_mut().approval_policy = mez_agent::ApprovalPolicy::AutoAllow;
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"deferred-aggregate","method":"agent/shell/command","params":{"idempotency_key":"deferred-aggregate","input":"research the docs"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .unwrap()
        .clone();
    let first = mez_agent::AgentAction {
        id: "fetch-aggregate".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/first".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let second = mez_agent::AgentAction {
        id: "fetch-sibling".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/second".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "read two sources".to_string(),
                actions: vec![first.clone(), second.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: vec![
            mez_agent::ActionResult::running(&turn, &first, vec!["queued".to_string()], None),
            mez_agent::ActionResult::running(&turn, &second, vec!["queued".to_string()], None),
        ],
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };
    service
        .apply_agent_provider_completed_event(
            &AgentId::opaque(turn.agent_id.clone()).unwrap(),
            &turn.turn_id,
            execution,
        )
        .await
        .unwrap();
    let aggregate_marker = "fixture-no-progress-marker";
    let first_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &first.id)
        .unwrap()
        .unwrap();
    let no_progress = mez_agent::ActionResult::failed(
        &turn,
        &first,
        ActionStatus::Failed,
        "network_action_no_progress",
        aggregate_marker,
    )
    .unwrap();
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: first.id.clone(),
                    attempt: first_dispatch.attempt,
                    result: Ok(no_progress),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    let after_first = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(
        after_first.matches(aggregate_marker).count(),
        1,
        "the first settlement publishes the execution-wide summary once: {after_first}"
    );
    let retained_execution = service
        .agent_turn_executions()
        .get(&turn.turn_id)
        .cloned()
        .expect("a pending external sibling retains the execution");
    let second_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &second.id)
        .unwrap()
        .unwrap();
    let failed = mez_agent::ActionResult::failed(
        &turn,
        &second,
        ActionStatus::Failed,
        "network_http_error",
        "network request returned HTTP 404",
    )
    .unwrap();
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: second.id.clone(),
                    attempt: second_dispatch.attempt,
                    result: Ok(failed),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    let after_second = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(
        after_second.matches(aggregate_marker).count(),
        1,
        "the loop-guard summary must appear exactly once: {after_second}"
    );
    // A native shell or other family can present the same execution again; the
    // shared presenter must keep the aggregate summary at exactly one row.
    service
        .present_agent_action_outcomes_to_terminal_buffer("%1", &retained_execution)
        .unwrap();
    let after_replay = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(
        after_replay.matches(aggregate_marker).count(),
        1,
        "re-presenting the execution must not repeat the aggregate summary: {after_replay}"
    );
    // The second sibling never published an execution header, so its ordinary
    // outcome stays queued behind that header rather than appending here; the
    // owner that drains accepted entries across handoffs is tracked separately.
    // This regression only requires that nothing is duplicated.
    assert!(
        after_second
            .matches("agent warning: URL fetch failed")
            .count()
            <= 1,
        "an ordinary sibling failure must never duplicate: {after_second}"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// A pre-install presentation failure must not consume the aggregate summary.
///
/// The shared presenter acknowledges an execution-wide summary only after the
/// row installs. If the first attempt fails before installation, a later
/// settlement or recovery presentation must publish it instead of silently
/// suppressing a warning that was never shown.
#[tokio::test]
async fn runtime_deferred_external_aggregate_summary_retries_after_install_failure() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"aggregate-retry","method":"agent/shell/command","params":{"idempotency_key":"aggregate-retry","input":"research the docs"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .unwrap()
        .clone();
    let action = mez_agent::AgentAction {
        id: "fetch-retry".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/retry".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let marker = "install-retry-marker";
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "read one source".to_string(),
                actions: vec![action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: vec![
            mez_agent::ActionResult::failed(
                &turn,
                &action,
                ActionStatus::Failed,
                "network_action_limit_exceeded",
                marker,
            )
            .unwrap(),
        ],
        final_turn: true,
        terminal_state: AgentTurnState::Failed,
    };
    service.fail_agent_presentation_install_for_tests(0);
    assert!(
        service
            .present_agent_action_outcomes_to_terminal_buffer("%1", &execution)
            .is_err(),
        "the injected pre-install failure must surface"
    );
    let after_failure = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        !after_failure.contains(marker),
        "a failed install must not leave a visible row: {after_failure}"
    );
    service.fail_agent_presentation_install_for_tests(usize::MAX);
    service
        .present_agent_action_outcomes_to_terminal_buffer("%1", &execution)
        .unwrap();
    service
        .present_agent_action_outcomes_to_terminal_buffer("%1", &execution)
        .unwrap();
    let after_recovery = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(
        after_recovery.matches(marker).count(),
        1,
        "recovery publishes the withheld summary exactly once: {after_recovery}"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// A lone deferred fetch failure must install its ordinary pane warning before
/// the settled result is handed to bounded model correction.
///
/// The completion owner previously flushed only headers and outcomes queued by
/// earlier work, so a deferred failure whose header was already published could
/// reach correction and terminal cleanup without ever deriving an outcome for
/// the newly settled result. This drives the production claim/complete path and
/// requires exactly one eligible warning while correction is still queued.
#[tokio::test]
async fn runtime_deferred_fetch_failure_presents_outcome_before_correction() {
    let mut service = test_runtime_service();
    service.permission_policy_mut().approval_policy = mez_agent::ApprovalPolicy::AutoAllow;
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"deferred-outcome","method":"agent/shell/command","params":{"idempotency_key":"deferred-outcome","input":"research the docs"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .unwrap()
        .clone();
    let action = mez_agent::AgentAction {
        id: "fetch-outcome".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/missing".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "read the source".to_string(),
                actions: vec![action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: vec![mez_agent::ActionResult::running(
            &turn,
            &action,
            vec!["queued".to_string()],
            None,
        )],
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };
    service
        .apply_agent_provider_completed_event(
            &AgentId::opaque(turn.agent_id.clone()).unwrap(),
            &turn.turn_id,
            execution,
        )
        .await
        .unwrap();
    let dispatch = service
        .claim_approved_external_action(&turn.turn_id, &action.id)
        .unwrap()
        .unwrap();
    let failed = mez_agent::ActionResult::failed(
        &turn,
        &action,
        ActionStatus::Failed,
        "network_http_error",
        "network request returned HTTP 404",
    )
    .unwrap();
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: action.id.clone(),
                    attempt: dispatch.attempt,
                    result: Ok(failed),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    assert!(
        service.agent_provider_task_is_pending(&turn.turn_id),
        "a correctable deferred failure must still queue one continuation"
    );
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(
        pane_text.matches("agent warning: URL fetch failed").count(),
        1,
        "the settled deferred failure must install exactly one ordinary outcome: {pane_text}"
    );
    assert!(
        pane_text.contains("network request returned HTTP 404"),
        "the outcome must carry the canonical failure detail: {pane_text}"
    );
    assert!(
        pane_text.contains("response")
            && pane_text.contains("details are available for correction"),
        "the correction hint belongs to the same outcome line: {pane_text}"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// A failed deferred search waits for its successful fetch sibling, then feeds
/// both settled results to the model exactly once without replaying either.
#[tokio::test]
async fn runtime_deferred_search_failure_waits_for_network_sibling() {
    let mut service = test_runtime_service();
    service.permission_policy_mut().add_rule(
        mez_agent::permissions::CommandRule::new(["curl"], RuleDecision::Allow, RuleMatch::Prefix)
            .unwrap(),
    );
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"mixed-network","method":"agent/shell/command","params":{"idempotency_key":"mixed-network","input":"research sources"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .unwrap()
        .clone();
    let search = mez_agent::AgentAction {
        id: "search-failed".to_string(),
        payload: mez_agent::AgentActionPayload::WebSearch {
            query: "missing source".to_string(),
            domains: Vec::new(),
            recency_days: None,
            max_results: None,
        },
    };
    let fetch = mez_agent::AgentAction {
        id: "fetch-good".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/good".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "find sources".to_string(),
                actions: vec![search.clone(), fetch.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: [&search, &fetch]
            .into_iter()
            .map(|action| {
                mez_agent::ActionResult::running(&turn, action, vec!["queued".to_string()], None)
                    .with_permission_evaluation(fixture_search_permission(
                        &service,
                        &turn,
                        action,
                        RuleDecision::Allow,
                    ))
            })
            .collect(),
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };
    service
        .apply_agent_provider_completed_event(
            &AgentId::opaque(turn.agent_id.clone()).unwrap(),
            &turn.turn_id,
            execution,
        )
        .await
        .unwrap();
    let search_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &search.id)
        .unwrap()
        .unwrap();
    let failed = mez_agent::ActionResult::failed(
        &turn,
        &search,
        ActionStatus::Failed,
        "network_http_error",
        "network request returned HTTP 503",
    )
    .unwrap();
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
    assert!(!service.agent_provider_task_is_pending(&turn.turn_id));
    assert!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .any(|row| row.turn_id == turn.turn_id && row.state == AgentTurnState::Running)
    );
    let fetch_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &fetch.id)
        .unwrap()
        .expect("sibling remains claimable");
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: fetch.id.clone(),
                    attempt: fetch_dispatch.attempt.clone(),
                    result: Ok(mez_agent::ActionResult::succeeded(
                        &turn,
                        &fetch,
                        vec!["usable source".to_string()],
                        None
                    )),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    assert!(service.agent_provider_task_is_pending(&turn.turn_id));
    let context = service.agent_turn_contexts().get(&turn.turn_id).unwrap();
    for marker in ["network request returned HTTP 503", "usable source"] {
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
    assert!(
        !service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: search.id,
                    attempt: search_dispatch.attempt,
                    result: Err(MezError::invalid_state("stale result")),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    service.terminate_all_pane_processes().unwrap();
}

/// An exhausted deferred HTTP failure does not queue another provider request
/// or silently discard the error when the shared correction budget is spent.
#[tokio::test]
async fn runtime_deferred_fetch_http_failure_exhausts_correction_budget() {
    let mut service = test_runtime_service();
    service.permission_policy_mut().approval_policy = mez_agent::ApprovalPolicy::AutoAllow;
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"deferred-exhausted","method":"agent/shell/command","params":{"idempotency_key":"deferred-exhausted","input":"research docs"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|row| row.turn_id == "turn-1")
        .unwrap()
        .clone();
    let action = mez_agent::AgentAction {
        id: "fetch-exhausted".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/missing".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "inspect source".to_string(),
                actions: vec![action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: vec![mez_agent::ActionResult::running(
            &turn,
            &action,
            vec!["queued".to_string()],
            None,
        )],
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };
    service
        .apply_agent_provider_completed_event(
            &AgentId::opaque(turn.agent_id.clone()).unwrap(),
            &turn.turn_id,
            execution,
        )
        .await
        .unwrap();
    let dispatch = service
        .claim_approved_external_action(&turn.turn_id, &action.id)
        .unwrap()
        .unwrap();
    let failed = mez_agent::ActionResult::failed(
        &turn,
        &action,
        ActionStatus::Failed,
        "network_http_error",
        "network request returned HTTP 404",
    )
    .unwrap();
    // A queued ingress request can outlive its worker future. Exact live
    // progress is provisional; authoritative failure must retire its claim.
    let mut delayed = crate::runtime::RuntimeApprovedExternalActionProgress {
        presentation: mez_agent::ActionPresentationProgress::new(
            turn.turn_id.clone(),
            action.id.clone(),
            mez_agent::ActionPresentationExecutionIdentity::Attempt(dispatch.attempt.clone()),
            1,
            mez_agent::ActionPresentationComponentIdentity::ProvisionalReadBody,
            "provisional-network-source",
        ),
    };
    assert!(
        service
            .apply_approved_external_action_progress(delayed.clone())
            .unwrap()
    );
    let key =
        mez_agent::outcome::runtime_failure_feedback_attempt_key_for_result(&turn.turn_id, &failed);
    service.set_agent_action_failure_retry_limit(1);
    service
        .agent_failure_feedback_attempts_mut_for_tests()
        .insert(key, 1);
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: action.id.clone(),
                    attempt: dispatch.attempt,
                    result: Ok(failed),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    assert!(!service.agent_provider_task_is_pending(&turn.turn_id));
    assert!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .any(|row| row.turn_id == turn.turn_id && row.state == AgentTurnState::Failed)
    );
    delayed.presentation.revision = 2;
    assert!(
        !service
            .apply_approved_external_action_progress(delayed)
            .unwrap()
    );
    service.terminate_all_pane_processes().unwrap();
}

/// A deferred policy denial remains terminal and never enters model correction.
#[tokio::test]
async fn runtime_deferred_fetch_denial_does_not_queue_correction() {
    let mut service = test_runtime_service();
    service.permission_policy_mut().approval_policy = mez_agent::ApprovalPolicy::AutoAllow;
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"deferred-denial","method":"agent/shell/command","params":{"idempotency_key":"deferred-denial","input":"research docs"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|row| row.turn_id == "turn-1")
        .unwrap()
        .clone();
    let action = mez_agent::AgentAction {
        id: "fetch-denied".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/denied".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "inspect source".to_string(),
                actions: vec![action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: vec![mez_agent::ActionResult::running(
            &turn,
            &action,
            vec!["queued".to_string()],
            None,
        )],
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };
    service
        .apply_agent_provider_completed_event(
            &AgentId::opaque(turn.agent_id.clone()).unwrap(),
            &turn.turn_id,
            execution,
        )
        .await
        .unwrap();
    let dispatch = service
        .claim_approved_external_action(&turn.turn_id, &action.id)
        .unwrap()
        .unwrap();
    let denied = mez_agent::ActionResult::failed(
        &turn,
        &action,
        ActionStatus::Denied,
        "policy_forbidden",
        "network target denied",
    )
    .unwrap();
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: action.id.clone(),
                    attempt: dispatch.attempt,
                    result: Ok(denied),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    assert!(!service.agent_provider_task_is_pending(&turn.turn_id));
    assert!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .any(|row| row.turn_id == turn.turn_id && row.state == AgentTurnState::Failed)
    );
    service.terminate_all_pane_processes().unwrap();
}

/// A failed search followed by one successful shell command must keep the
/// remaining fetch owned, while the next sequential shell stays inactive.
#[tokio::test]
async fn runtime_deferred_search_sequential_shell_and_fetch_settle_before_correction() {
    let mut service = test_runtime_service();
    configure_unmanaged_pane_shell_protocol_fixture(&mut service);
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(Some("cat")).unwrap();
    // The sink supplies pane I/O, not the shell identity used for dispatch.
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "research sources")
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
        id: "search-missing".to_string(),
        payload: mez_agent::AgentActionPayload::WebSearch {
            query: "missing source".to_string(),
            domains: Vec::new(),
            recency_days: None,
            max_results: None,
        },
    };
    let shell = mez_agent::AgentAction {
        id: "shell-success".to_string(),
        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Inspect local evidence".to_string(),
            command: "printf evidence".to_string(),
            interactive: false,
            stateful: false,
            timeout_ms: None,
        },
    };
    let inactive_shell = mez_agent::AgentAction {
        id: "shell-inactive".to_string(),
        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Inspect later evidence".to_string(),
            command: "printf later".to_string(),
            interactive: false,
            stateful: false,
            timeout_ms: None,
        },
    };
    let fetch = mez_agent::AgentAction {
        id: "fetch-later".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/good".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "inspect sources".to_string(),
                actions: vec![
                    search.clone(),
                    shell.clone(),
                    inactive_shell.clone(),
                    fetch.clone(),
                ],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: [&search, &shell, &inactive_shell, &fetch]
            .into_iter()
            .map(|action| {
                mez_agent::ActionResult::running(&turn, action, vec!["queued".to_string()], None)
                    .with_permission_evaluation(fixture_search_permission(
                        &service,
                        &turn,
                        action,
                        RuleDecision::Allow,
                    ))
            })
            .collect(),
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };
    service
        .apply_agent_provider_completed_event(
            &AgentId::opaque(turn.agent_id.clone()).unwrap(),
            &turn.turn_id,
            execution,
        )
        .await
        .unwrap();
    let search_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &search.id)
        .unwrap()
        .unwrap();
    let failed = mez_agent::ActionResult::failed(
        &turn,
        &search,
        ActionStatus::Failed,
        "network_http_error",
        "network request returned HTTP 503",
    )
    .unwrap();
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: search.id.clone(),
                    attempt: search_dispatch.attempt,
                    result: Ok(failed),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    let marker = service.running_shell_transactions_for_tests().iter().find_map(|(marker, transaction)|
        matches!(&transaction.kind, RunningShellTransactionKind::AgentAction { action_id } if action_id == &shell.id)
            .then(|| marker.clone())
    ).expect("shell sibling remains active");
    let transaction = service
        .running_shell_transactions_mut_for_tests()
        .get_mut(&marker)
        .unwrap();
    transaction.observed_output_preview = "local evidence".to_string();
    transaction.observed_output_bytes = transaction.observed_output_preview.len();
    transaction.pending_input_payload = None;
    service
        .observe_agent_shell_transaction_start("%1", &marker, &turn.turn_id, &turn.agent_id, "%1")
        .unwrap();
    service
        .observe_agent_shell_transaction_end("%1", &marker, &turn.turn_id, &turn.agent_id, "%1", 0)
        .unwrap();
    assert!(!service.agent_provider_task_is_pending(&turn.turn_id));
    assert!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .any(|row| row.turn_id == turn.turn_id && row.state == AgentTurnState::Running)
    );
    let fetch_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &fetch.id)
        .unwrap()
        .expect("fetch sibling retains ownership");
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
                        vec!["usable source".to_string()],
                        None
                    )),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    assert!(service.agent_provider_task_is_pending(&turn.turn_id));
    let context = service.agent_turn_contexts().get(&turn.turn_id).unwrap();
    assert!(
        context
            .blocks()
            .iter()
            .all(|block| !block.content.contains("printf later"))
    );
    for marker in [
        "network request returned HTTP 503",
        "local evidence",
        "usable source",
    ] {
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
    service.terminate_all_pane_processes().unwrap();
}

/// Native redispatch must not terminate a failed search while the next native
/// shell and a fetch still own their results; correction sees all results once.
#[tokio::test]
async fn runtime_deferred_search_native_shell_redispatch_waits_for_fetch() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    wait_until_primary_shell_foreground(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_agent_shell_mode_override("%1", Some(crate::runtime::config::ShellMode::Native));
    service.permission_policy_mut().set_approval_bypass(true);
    let started = service
        .start_agent_prompt_turn("%1", "research sources")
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
        id: "search-missing".to_string(),
        payload: mez_agent::AgentActionPayload::WebSearch {
            query: "missing source".to_string(),
            domains: Vec::new(),
            recency_days: None,
            max_results: None,
        },
    };
    let shell_actions = ["first", "second"].map(|label| mez_agent::AgentAction {
        id: format!("shell-{label}"),
        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: format!("Inspect {label} source"),
            command: format!("printf 'native-{label}\\n'"),
            interactive: false,
            stateful: false,
            timeout_ms: None,
        },
    });
    let fetch = mez_agent::AgentAction {
        id: "fetch-later".to_string(),
        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/good".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let actions = vec![
        search.clone(),
        shell_actions[0].clone(),
        shell_actions[1].clone(),
        fetch.clone(),
    ];
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "inspect sources".to_string(),
                actions: actions.clone(),
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: actions
            .iter()
            .map(|action| {
                mez_agent::ActionResult::running(&turn, action, vec!["queued".to_string()], None)
                    .with_permission_evaluation(fixture_search_permission(
                        &service,
                        &turn,
                        action,
                        RuleDecision::Allow,
                    ))
            })
            .collect(),
        final_turn: true,
        terminal_state: AgentTurnState::Running,
    };
    service
        .apply_agent_provider_completed_event(
            &AgentId::opaque(turn.agent_id.clone()).unwrap(),
            &turn.turn_id,
            execution,
        )
        .await
        .unwrap();
    let search_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &search.id)
        .unwrap()
        .unwrap();
    let failed = mez_agent::ActionResult::failed(
        &turn,
        &search,
        ActionStatus::Failed,
        "network_http_error",
        "network request returned HTTP 503",
    )
    .unwrap();
    assert!(
        service
            .complete_approved_external_action(
                crate::runtime::RuntimeApprovedExternalActionOutcome {
                    turn_id: turn.turn_id.clone(),
                    action_id: search.id.clone(),
                    attempt: search_dispatch.attempt,
                    result: Ok(failed),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    let first = service
        .claim_native_shell_action(&turn.turn_id, &shell_actions[0].id)
        .unwrap()
        .unwrap();
    assert!(
        service
            .complete_native_shell_action(crate::runtime::execute_native_shell_dispatch(first))
            .unwrap()
    );
    assert!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .any(|row| row.turn_id == turn.turn_id && row.state == AgentTurnState::Running)
    );
    let second = service
        .claim_native_shell_action(&turn.turn_id, &shell_actions[1].id)
        .unwrap()
        .expect("second native shell remains owned");
    assert!(
        service
            .complete_native_shell_action(crate::runtime::execute_native_shell_dispatch(second))
            .unwrap()
    );
    let fetch_dispatch = service
        .claim_approved_external_action(&turn.turn_id, &fetch.id)
        .unwrap()
        .expect("fetch remains owned");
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
                        vec!["usable source".to_string()],
                        None
                    )),
                    mcp_transport: None,
                }
            )
            .unwrap()
    );
    assert!(service.agent_provider_task_is_pending(&turn.turn_id));
    let context = service.agent_turn_contexts().get(&turn.turn_id).unwrap();
    for marker in [
        "network request returned HTTP 503",
        "native-first",
        "native-second",
        "usable source",
    ] {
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
    service.terminate_all_pane_processes().unwrap();
}
