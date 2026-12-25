//! Runtime regressions for issue action execution and provider continuation.

use super::*;

/// Builds one non-final issue-query batch for freshness tests.
fn runtime_issue_query_batch(action_id: &str, refresh: bool) -> mez_agent::MaapBatch {
    mez_agent::MaapBatch {
        rationale: "Inspect the current open issue snapshot".to_string(),

        actions: vec![mez_agent::AgentAction {
            id: action_id.to_string(),

            payload: mez_agent::AgentActionPayload::IssueQuery {
                kind: None,
                state: Some("open".to_string()),
                text: None,
                limit: Some(100),
                refresh,
            },
        }],
    }
}

/// Builds one batch that seeds all persisted states before issuing all-state
/// and default-open MAAP queries through the runtime action executor.
fn runtime_issue_query_all_states_batch() -> mez_agent::MaapBatch {
    let issue = |id: &str, state: &str| mez_agent::AgentAction {
        id: id.to_string(),
        payload: mez_agent::AgentActionPayload::IssueAdd {
            kind: "task".to_string(),
            state: Some(state.to_string()),
            priority: None,
            title: format!("{state} issue"),
            body: None,
            notes: None,
            depends_on: Vec::new(),
        },
    };
    mez_agent::MaapBatch {
        rationale: "seed issue states and inspect the complete backlog".to_string(),
        actions: vec![
            issue("seed-open", "open"),
            issue("seed-progress", "in-progress"),
            issue("seed-resolved", "resolved"),
            mez_agent::AgentAction {
                id: "query-all".to_string(),
                payload: mez_agent::AgentActionPayload::IssueQuery {
                    kind: None,
                    state: Some("all".to_string()),
                    text: None,
                    limit: Some(100),
                    refresh: false,
                },
            },
            mez_agent::AgentAction {
                id: "query-default".to_string(),
                payload: mez_agent::AgentActionPayload::IssueQuery {
                    kind: None,
                    state: None,
                    text: None,
                    limit: Some(100),
                    refresh: false,
                },
            },
        ],
    }
}

/// Builds one non-final issue-add batch that invalidates query freshness.
fn runtime_issue_add_batch(action_id: &str) -> mez_agent::MaapBatch {
    runtime_issue_add_batch_with_dependencies(
        action_id,
        "Exercise query freshness invalidation",
        Vec::new(),
    )
}

/// Builds one non-final issue-add batch with caller-supplied dependencies.
fn runtime_issue_add_batch_with_dependencies(
    action_id: &str,
    title: &str,
    depends_on: Vec<String>,
) -> mez_agent::MaapBatch {
    mez_agent::MaapBatch {
        rationale: "Record a newly discovered issue before refreshing the backlog".to_string(),

        actions: vec![mez_agent::AgentAction {
            id: action_id.to_string(),

            payload: mez_agent::AgentActionPayload::IssueAdd {
                kind: "task".to_string(),
                state: None,
                priority: None,
                title: title.to_string(),
                body: None,
                notes: None,
                depends_on,
            },
        }],
    }
}

/// Builds one provider response around a supplied issue-action batch.
fn runtime_issue_response(batch: mez_agent::MaapBatch) -> mez_agent::ModelResponse {
    mez_agent::ModelResponse {
        provider: "runtime-batch".to_string(),
        model: "test".to_string(),
        raw_text: "issue action".to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: Some(batch),
        provider_transcript_events: Vec::new(),
    }
}

/// Verifies the MAAP-only `all` state selector returns every persisted state
/// while omitted query state retains the compatible open-only default.
///
/// Both queries execute in one provider batch after records are created, so
/// this also proves their distinct normalized descriptors prevent the
/// same-turn freshness guard from treating all-state discovery as open-only.
#[test]
fn runtime_issue_query_all_state_selector_preserves_default_open_behavior() {
    let mut service = test_runtime_service();
    service.set_config_root(temp_root("runtime-issue-query-all-states"));
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-issue-all-states","input":"inspect every issue"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");

    let execution = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &RuntimeBatchProvider {
                response: runtime_issue_response(runtime_issue_query_all_states_batch()),
            },
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();
    let all: serde_json::Value = serde_json::from_str(
        execution.action_results[3]
            .structured_content_json
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    let default_open: serde_json::Value = serde_json::from_str(
        execution.action_results[4]
            .structured_content_json
            .as_deref()
            .unwrap(),
    )
    .unwrap();

    assert_eq!(all["count"], 3);
    assert_eq!(all["query"]["state"], serde_json::Value::Null);
    assert_eq!(
        all["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|issue| issue["state"].as_str().unwrap())
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from(["open", "in-progress", "resolved"])
    );
    assert_eq!(default_open["count"], 1);
    assert_eq!(default_open["query"]["state"], "open");
    assert_eq!(default_open["issues"][0]["state"], "open");
}

/// Verifies broad native discovery reports the bound project and distinguishes
/// filtered snapshots from same-turn freshness reuse.
///
/// Mixed active states and kinds exercise the same native query arguments
/// taught by fix-issues. The result descriptor must expose the bound project;
/// a literal descriptive search, defect-only query, and freshness skip must
/// remain observably distinct from the broad project snapshot.
#[test]
fn runtime_issue_query_broad_discovery_reports_project_filters_and_freshness() {
    let mut service = test_runtime_service();
    let config_root = temp_root("runtime-issue-broad-discovery");
    service.set_config_root(config_root.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let project = crate::storage::issues::project_key_for_working_directory(
        service
            .pane_current_working_directory("%1")
            .unwrap_or_else(|| config_root.clone()),
    );
    let store = crate::storage::issues::IssueStore::from_database_path(
        crate::storage::issues::issue_database_location(&config_root, None),
    );
    for target in [project.as_str(), "/other-project"] {
        for state in [
            mez_agent::issues::IssueState::InProgress,
            mez_agent::issues::IssueState::Open,
        ] {
            for kind in [
                mez_agent::issues::IssueKind::Task,
                mez_agent::issues::IssueKind::Defect,
            ] {
                store
                    .add_issue_with_dependencies(
                        mez_agent::issues::NewIssueRecord {
                            project: target.to_string(),
                            kind,
                            state: Some(state),
                            priority: 10,
                            title: format!("{} {} work", state.as_str(), kind.as_str()),
                            body: None,
                            notes: None,
                            depends_on: Vec::new(),
                        },
                        10,
                    )
                    .unwrap();
            }
        }
    }
    let query = |id: &str, state: Option<&str>, kind: Option<&str>, text: Option<&str>| {
        mez_agent::AgentAction {
            id: id.to_string(),
            payload: mez_agent::AgentActionPayload::IssueQuery {
                kind: kind.map(str::to_string),
                state: state.map(str::to_string),
                text: text.map(str::to_string),
                limit: Some(200),
                refresh: false,
            },
        }
    };
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-issue-broad","input":"inspect project issues"}}"#, &primary);
    assert!(start.contains(r#""state":"running""#), "{start}");
    let execution = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &RuntimeBatchProvider {
                response: runtime_issue_response(mez_agent::MaapBatch {
                    rationale: "Inspect broad discovery and distinguish filtered results"
                        .to_string(),
                    actions: vec![
                        query("progress", Some("in-progress"), None, None),
                        query("open", Some("open"), None, None),
                        query(
                            "descriptive",
                            Some("open"),
                            None,
                            Some("open query with project scope"),
                        ),
                        query("defects", Some("open"), Some("defect"), None),
                        query("default", None, None, None),
                    ],
                }),
            },
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();
    let results = execution
        .action_results
        .iter()
        .map(|result| {
            assert_eq!(result.status, ActionStatus::Succeeded);
            serde_json::from_str::<serde_json::Value>(
                result.structured_content_json.as_deref().unwrap(),
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    for (result, state) in results[..2].iter().zip(["in-progress", "open"]) {
        assert_eq!(result["count"], 2);
        assert_eq!(result["query"]["project"], project);
        assert_eq!(result["query"]["state"], state);
        assert!(result["query"]["kind"].is_null());
        assert!(result["query"]["text"].is_null());
        assert_eq!(result["query"]["limit"], 200);
        assert!(result["snapshot_sha256"].is_string());
        let issues = result["issues"].as_array().unwrap();
        assert!(
            issues
                .iter()
                .all(|issue| issue["project"] == project && issue["state"] == state)
        );
        assert_eq!(
            issues
                .iter()
                .map(|issue| issue["kind"].as_str().unwrap())
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from(["task", "defect"])
        );
    }
    assert_eq!(results[2]["count"], 0);
    assert!(results[2]["snapshot_sha256"].is_string());
    assert_eq!(results[2]["query"]["text"], "open query with project scope");
    assert_eq!(results[3]["count"], 1);
    assert_eq!(results[3]["issues"][0]["kind"], "defect");
    assert_eq!(results[4]["code"], "unchanged_issue_query");
    assert_eq!(results[4]["reused_action_id"], "open");
    assert_eq!(results[4]["query"]["state"], "open");
    assert!(results[4].get("count").is_none());
    assert!(results[4].get("issues").is_none());
}

/// Verifies an issue-store I/O failure is not an empty snapshot and does not
/// establish query freshness. Repairing the fixture path must allow the same
/// broad query to execute without refresh, then reuse its successful snapshot.
/// The deliberately invalid database path is confined to a temporary fixture.
#[test]
fn runtime_issue_query_io_failure_is_not_empty_or_fresh() {
    let root = temp_root("runtime-issue-query-io-failure");
    let mut service = test_runtime_service();
    service.set_config_root(root.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let project = crate::storage::issues::project_key_for_working_directory(
        service
            .pane_current_working_directory("%1")
            .unwrap_or_else(|| root.clone()),
    );
    let database = crate::storage::issues::issue_database_location(&root, None).into_path();
    std::fs::create_dir_all(&database).unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-issue-io","input":"inspect project issues"}}"#, &primary);
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .cloned()
        .unwrap();
    let mut run = |id: &str| {
        let batch = runtime_issue_query_batch(id, false);
        let mut execution = mez_agent::AgentTurnExecution {
            request: runtime_model_request_fixture("turn-1"),
            action_results: vec![mez_agent::ActionResult::running(
                &turn,
                &batch.actions[0],
                Vec::new(),
                None,
            )],
            response: runtime_issue_response(batch),
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: std::collections::BTreeMap::new(),
            final_turn: false,
            terminal_state: AgentTurnState::Running,
        };
        service
            .execute_running_issue_actions_for_turn(&turn, &mut execution)
            .unwrap();
        execution.action_results.remove(0)
    };
    let failed = run("query-io-failed");
    assert_eq!(failed.status, ActionStatus::Failed);
    assert!(failed.is_error);
    assert!(failed.error.is_some());
    assert!(failed.structured_content_json.is_none());
    std::fs::remove_dir(&database).unwrap();
    let empty = run("query-io");
    assert_eq!(empty.status, ActionStatus::Succeeded);
    let empty: serde_json::Value =
        serde_json::from_str(empty.structured_content_json.as_deref().unwrap()).unwrap();
    assert_eq!(empty["count"], 0);
    assert_eq!(empty["query"]["project"], project);
    assert!(empty["snapshot_sha256"].is_string());
    let skipped = run("query-io-repeat");
    let skipped: serde_json::Value =
        serde_json::from_str(skipped.structured_content_json.as_deref().unwrap()).unwrap();
    assert_eq!(skipped["code"], "unchanged_issue_query");
    assert_eq!(skipped["reused_action_id"], "query-io");
    std::fs::remove_dir_all(root).unwrap();
}

/// Verifies an issue capability grant and its causal evidence survive the
/// provider-worker boundary after a non-final issue query.
///
/// A provider invocation may negotiate the issues capability and execute one
/// action before returning control to the runtime actor. The following
/// provider invocation belongs to the same logical turn, so it must begin with
/// the accumulated action surface and chronological controller evidence rather
/// than restarting capability negotiation from the user prompt.
#[test]
fn runtime_issue_query_continuation_preserves_capability_state_and_chronology() {
    let mut service = test_runtime_service();
    let config_root = temp_root("runtime-issue-query-continuation");
    service.set_config_root(config_root);
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-issue-continuation","input":"query the open issues and then fix them"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");

    let first_provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "querying open issues".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "inspect the issue backlog before making changes".to_string(),

                actions: vec![mez_agent::AgentAction {
                    id: "issues-1".to_string(),

                    payload: mez_agent::AgentActionPayload::IssueQuery {
                        kind: None,
                        state: Some("open".to_string()),
                        text: None,
                        limit: Some(100),
                        refresh: false,
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        },
    };
    let first_execution = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &first_provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    assert_eq!(first_execution.terminal_state, AgentTurnState::Running);
    let context = &service.agent_turn_contexts()["turn-1"];
    let group = context
        .chronology()
        .iter()
        .find(|event| {
            event.block().source == ContextSourceKind::TranscriptAssistant
                && event.block().content.contains("querying open issues")
        })
        .unwrap()
        .execution_group_id()
        .unwrap();
    assert!(
        first_execution
            .action_results
            .iter()
            .all(|result| { result.status == ActionStatus::Succeeded })
    );
    assert!(
        !context.execution_group_is_pending(group),
        "a fully settled inline issue query must not keep its replay group pending"
    );
    assert_eq!(
        first_execution.request.interaction_kind,
        mez_agent::ModelInteractionKind::ActionExecution
    );
    assert!(
        first_execution
            .request
            .allowed_actions
            .action_type_names()
            .contains(&"issue_query")
    );
    assert_eq!(service.pending_agent_provider_tasks().len(), 1);

    let second_provider = RuntimeRecordingProvider {
        provider: "runtime-batch",
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "selected issue iss-42".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "Continue active issue iss-42 before inspecting its owner".to_string(),

                actions: vec![mez_agent::AgentAction {
                    id: "issues-selected".to_string(),

                    payload: mez_agent::AgentActionPayload::IssueQuery {
                        kind: None,
                        state: Some("open".to_string()),
                        text: Some("iss-42".to_string()),
                        limit: Some(10),
                        refresh: false,
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        },
        last_request: RefCell::new(None),
    };
    let executions = service
        .poll_agent_provider_tasks_with_provider(&second_provider, 1)
        .unwrap();

    assert_eq!(executions.len(), 1);
    let request = second_provider.last_request.borrow().clone().unwrap();
    assert_eq!(
        request.interaction_kind,
        mez_agent::ModelInteractionKind::ActionExecution
    );
    assert!(
        request
            .allowed_actions
            .action_type_names()
            .contains(&"issue_query")
    );
    let user_index = request
        .messages
        .iter()
        .position(|message| {
            message.source == ContextSourceKind::UserInstruction
                && message
                    .content
                    .contains("query the open issues and then fix them")
        })
        .expect("the original user instruction should remain in chronology");
    let assistant_index = request
        .messages
        .iter()
        .position(|message| {
            message.source == ContextSourceKind::TranscriptAssistant
                && message.content.contains("querying open issues")
        })
        .expect("the issue-query response should remain in chronology");
    assert!(
        request.messages[assistant_index]
            .content
            .contains("rationale: inspect the issue backlog before making changes")
    );
    let result_index = request
        .messages
        .iter()
        .position(|message| {
            message.source == ContextSourceKind::ActionResult
                && message
                    .content
                    .contains("[action_result issues-1 issue_query succeeded]")
        })
        .expect("the settled issue-query result should remain in chronology");
    assert!(
        user_index < assistant_index && assistant_index < result_index,
        "provider continuation messages were not causally ordered: {:?}",
        request
            .messages
            .iter()
            .map(|message| (&message.source, &message.content))
            .collect::<Vec<_>>()
    );

    let third_provider = RuntimeRecordingProvider {
        provider: "runtime-batch",
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "done".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(runtime_complete_batch("turn-1")),
            provider_transcript_events: Vec::new(),
        },
        last_request: RefCell::new(None),
    };
    let third_executions = service
        .poll_agent_provider_tasks_with_provider(&third_provider, 1)
        .unwrap();
    assert_eq!(third_executions.len(), 1);
    let selected_request = third_provider.last_request.borrow().clone().unwrap();
    let selected_assistant = selected_request
        .messages
        .iter()
        .find(|message| {
            message.source == ContextSourceKind::TranscriptAssistant
                && message
                    .content
                    .contains("Continue active issue iss-42 before inspecting its owner")
        })
        .expect("the selected issue decision should survive the action boundary");
    assert!(
        selected_assistant
            .content
            .contains("rationale: Continue active issue iss-42 before inspecting its owner")
    );
    assert!(selected_request.messages.iter().any(|message| {
        message.source == ContextSourceKind::ActionResult
            && message
                .content
                .contains("[action_result issues-selected issue_query succeeded]")
    }));
}

/// Verifies unchanged issue discovery is skipped until a successful mutation
/// invalidates freshness, while an explicit refresh remains available.
///
/// `$fix-issues` legitimately queries again after resolving or otherwise
/// mutating an issue. The guard therefore keys freshness to the current
/// mutation state rather than imposing a one-query-per-turn budget.
#[test]
fn runtime_issue_query_freshness_skips_duplicates_and_resets_after_mutation() {
    let mut service = test_runtime_service();
    let config_root = temp_root("runtime-issue-query-freshness");
    service.set_config_root(config_root);
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-issue-freshness","input":"fix every open issue"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");

    let first = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &RuntimeBatchProvider {
                response: runtime_issue_response(runtime_issue_query_batch("query-1", false)),
            },
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();
    assert!(
        first.action_results[0]
            .structured_content_json
            .as_deref()
            .is_some_and(|json| json.contains("snapshot_sha256"))
    );

    let duplicate = service
        .poll_agent_provider_tasks_with_provider(
            &RuntimeBatchProvider {
                response: runtime_issue_response(runtime_issue_query_batch("query-2", false)),
            },
            1,
        )
        .unwrap()
        .remove(0);
    let duplicate_json = duplicate.action_results[0]
        .structured_content_json
        .as_deref()
        .unwrap();
    assert!(
        duplicate_json.contains("skipped_runtime_issue_query_freshness_guard"),
        "{duplicate_json}"
    );
    assert!(duplicate_json.contains(r#""reused_action_id":"query-1""#));

    let mutation = service
        .poll_agent_provider_tasks_with_provider(
            &RuntimeBatchProvider {
                response: runtime_issue_response(runtime_issue_add_batch("issue-add-1")),
            },
            1,
        )
        .unwrap()
        .remove(0);
    assert_eq!(mutation.action_results[0].status, ActionStatus::Succeeded);

    let after_mutation = service
        .poll_agent_provider_tasks_with_provider(
            &RuntimeBatchProvider {
                response: runtime_issue_response(runtime_issue_query_batch("query-3", false)),
            },
            1,
        )
        .unwrap()
        .remove(0);
    let after_mutation_json = after_mutation.action_results[0]
        .structured_content_json
        .as_deref()
        .unwrap();
    assert!(after_mutation_json.contains("snapshot_sha256"));
    assert!(!after_mutation_json.contains("skipped_runtime_issue_query_freshness_guard"));

    let explicit_refresh = service
        .poll_agent_provider_tasks_with_provider(
            &RuntimeBatchProvider {
                response: runtime_issue_response(runtime_issue_query_batch("query-4", true)),
            },
            1,
        )
        .unwrap()
        .remove(0);
    let explicit_refresh_json = explicit_refresh.action_results[0]
        .structured_content_json
        .as_deref()
        .unwrap();
    assert!(explicit_refresh_json.contains("snapshot_sha256"));
    assert!(!explicit_refresh_json.contains("skipped_runtime_issue_query_freshness_guard"));
}

/// Verifies a rejected dependency produces bounded correction feedback and a
/// later corrected `issue_add` creates exactly one issue.
/// The preexisting turn-keyed pending intent must read current feedback without
/// a new insertion ACK. The same mutated Running observation is budget/context
/// inert; this is not stale Failed-copy or whole-provider-application replay.
#[test]
fn runtime_issue_add_dependency_failure_retries_without_duplicates() {
    let mut service = test_runtime_service();
    let config_root = temp_root("runtime-issue-add-dependency-retry");
    service.set_config_root(config_root.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-issue-dependency-retry","input":"record dependent work"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");

    let title = "Retry dependency validation once";
    // Read-only, bounded diagnosis of the actual queue refusal. Keep the
    // original result/unwrap and every canonical/mutation/correction oracle;
    // never clear pending work or invent a claim just to reach those checks.
    let queue_before = service.completion_provider_queue_flags_for_tests("turn-1");
    let budget_before = service.failure_feedback_attempt_total_for_tests();
    // append_agent_trace_turn_event humanizes BEFORE retaining the hidden log.
    // Match that stored boundary, not the producer's raw underscore spelling.
    let queued_marker = "provider_task queued".replace('_', " ");
    let queued_trace_before = service
        .agent_pane_trace_log_text("%1")
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(queued_marker.as_str()))
        .count();
    assert!(
        queued_trace_before > 0,
        "the actual initial scheduler insertion must make this trace matcher observable"
    );
    let failed_result = service.execute_agent_turn_with_provider(
        "turn-1",
        &RuntimeBatchProvider {
            response: runtime_issue_response(runtime_issue_add_batch_with_dependencies(
                "issue-add-missing",
                title,
                vec!["missing-dependency".to_string()],
            )),
        },
        runtime_model_profile("runtime-batch", "test"),
    );
    let queue_after = service.completion_provider_queue_flags_for_tests("turn-1");
    eprintln!("completion_queue_flags: before={queue_before:?} after={queue_after:?}");
    let failed = failed_result.unwrap();
    assert_eq!(
        queue_after, queue_before,
        "coalescence is not new queue ownership"
    );
    assert_eq!(
        service.failure_feedback_attempt_total_for_tests(),
        budget_before + 1
    );
    assert_eq!(
        service
            .agent_pane_trace_log_text("%1")
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains(queued_marker.as_str()))
            .count(),
        queued_trace_before,
        "retained feedback must not fabricate a queued trace"
    );
    assert_eq!(failed.terminal_state, AgentTurnState::Running);
    let failure = &failed.action_results[0];
    assert_eq!(failure.status, ActionStatus::Failed);
    let failure_json = failure.structured_content_json.as_deref().unwrap();
    assert!(failure_json.contains("issue_dependency_validation_failed"));
    assert!(failure_json.contains("missing-dependency"));
    assert!(failure_json.contains(r#""mutation_applied":false"#));
    assert!(
        service
            .pending_agent_provider_tasks()
            .iter()
            .any(|task| task.turn_id == "turn-1")
    );

    let project = crate::storage::issues::project_key_for_working_directory(
        service
            .pane_current_working_directory("%1")
            .unwrap_or_else(|| config_root.clone()),
    );
    let store = crate::storage::issues::IssueStore::from_database_path(
        crate::storage::issues::issue_database_location(&config_root, None),
    );
    let query =
        mez_agent::issues::IssueQuery::new(project, None, Some(title.to_string()), Some(10))
            .unwrap();
    assert!(store.query_issues(&query).unwrap().is_empty());

    let context_before_repeat =
        canonical_event_oracle(&runtime_prepared_context_for_turn(&service, "turn-1"));
    let budget_before_repeat = service.failure_feedback_attempt_total_for_tests();
    let turn = service.agent_turn_ledger().turn("turn-1").unwrap().clone();
    let mut observed_again = failed.clone();
    assert!(
        !service
            .queue_agent_failure_feedback_for_correction(
                &turn,
                &mut observed_again,
                "repeat_same_running_feedback_observation",
            )
            .unwrap(),
        "same Running observation cannot claim another insertion"
    );
    assert_eq!(
        service.failure_feedback_attempt_total_for_tests(),
        budget_before_repeat
    );
    assert_eq!(
        canonical_event_oracle(&runtime_prepared_context_for_turn(&service, "turn-1")),
        context_before_repeat
    );
    assert_eq!(
        service.completion_provider_queue_flags_for_tests("turn-1"),
        queue_after
    );
    assert_eq!(
        service
            .agent_pane_trace_log_text("%1")
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains(queued_marker.as_str()))
            .count(),
        queued_trace_before,
        "the repeated Running observation also cannot claim another queue insertion"
    );
    // Foreign metadata is negative input, not a fabricated admitted callback or
    // conversation restoration. Rejection must precede budget/context changes.
    for wrong_identity in ["agent", "conversation"] {
        let mut foreign_turn = turn.clone();
        if wrong_identity == "agent" {
            foreign_turn.agent_id.push_str("-foreign");
        } else {
            foreign_turn.conversation_id.push_str("-foreign");
        }
        let mut foreign_failed = failed.clone();
        foreign_failed.terminal_state = AgentTurnState::Failed;
        assert!(
            service
                .settle_agent_failure_feedback_for_correction(
                    &foreign_turn,
                    &mut foreign_failed,
                    "foreign_feedback_destination_negative_input",
                )
                .is_err()
        );
        assert_eq!(
            service.failure_feedback_attempt_total_for_tests(),
            budget_before_repeat
        );
        assert_eq!(
            canonical_event_oracle(&runtime_prepared_context_for_turn(&service, "turn-1")),
            context_before_repeat
        );
        assert_eq!(
            service.completion_provider_queue_flags_for_tests("turn-1"),
            queue_after
        );
    }
    let correction_provider = RuntimeRecordingProvider {
        provider: "runtime-batch",
        response: runtime_issue_response(runtime_issue_add_batch_with_dependencies(
            "issue-add-corrected",
            title,
            Vec::new(),
        )),
        last_request: RefCell::new(None),
    };
    let corrected = service
        .poll_agent_provider_tasks_with_provider(&correction_provider, 1)
        .unwrap()
        .remove(0);
    let next_request = correction_provider.last_request.borrow().clone().unwrap();
    assert_eq!(
        next_request
            .messages
            .iter()
            .filter(|message| {
                message.source == ContextSourceKind::ActionResult
                    && message.content.contains("missing-dependency")
            })
            .count(),
        1,
        "the existing scheduling intent must read the committed failure once"
    );
    assert_eq!(corrected.action_results[0].status, ActionStatus::Succeeded);
    let records = store.query_issues(&query).unwrap();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].title, title);
    assert!(records[0].depends_on.is_empty());
}

/// Repeating an unresolved resolution in a fresh provider response spends the
/// ordinary failure budget, even with a new action ID. Neither attempt can
/// persist notes or other fields, and exhaustion must not admit another call.
#[test]
fn runtime_issue_unresolved_prerequisites_exhaust_correction_budget() {
    use mez_agent::issues::{IssueKind, IssueState, NewIssueRecord};

    let mut service = test_runtime_service();
    let root = temp_root("issue-unresolved-budget");
    eprintln!("issue budget fixture: {}", root.display());
    service.set_config_root(root.clone());
    service.set_agent_action_failure_retry_limit(1);
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let project = crate::storage::issues::project_key_for_working_directory(
        service
            .pane_current_working_directory("%1")
            .unwrap_or_else(|| root.clone()),
    );
    let store = crate::storage::issues::IssueStore::under_config_root(&root);
    let blocker = store
        .add_issue(
            project.clone(),
            IssueKind::Task,
            "Prerequisite".into(),
            None,
            None,
            10,
        )
        .unwrap();
    let issue = store
        .add_issue_with_dependencies(
            NewIssueRecord {
                project: project.clone(),
                kind: IssueKind::Defect,
                state: Some(IssueState::InProgress),
                priority: 10,
                title: "Dependent".into(),
                body: Some("original body".into()),
                notes: Some("original notes".into()),
                depends_on: vec![blocker.id.clone()],
            },
            11,
        )
        .unwrap();
    let provider = |id: &str| RuntimeBatchProvider {
        response: runtime_issue_response(mez_agent::MaapBatch {
            rationale: "Try to resolve dependent work".into(),
            actions: vec![mez_agent::AgentAction {
                id: id.into(),
                payload: mez_agent::AgentActionPayload::IssueUpdate {
                    id: issue.id.clone(),
                    kind: None,
                    state: Some("resolved".into()),
                    priority: None,
                    title: None,
                    body: None,
                    clear_body: false,
                    notes: Some("must not persist".into()),
                    clear_notes: false,
                    depends_on: None,
                    clear_depends_on: false,
                },
            }],
        }),
    };
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-issue-unresolved-budget","input":"resolve dependent work"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    let budget_before = service.failure_feedback_attempt_total_for_tests();
    let first = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &provider("first-close"),
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();
    assert_eq!(first.terminal_state, AgentTurnState::Running);
    assert_eq!(
        service.failure_feedback_attempt_total_for_tests(),
        budget_before + 1
    );
    let last = service
        .poll_agent_provider_tasks_with_provider(&provider("new-close"), 1)
        .unwrap()
        .remove(0);
    assert_eq!(last.terminal_state, AgentTurnState::Failed);
    for execution in [first, last] {
        let [failure] = execution.action_results.as_slice() else {
            panic!("each provider batch must return one issue failure");
        };
        assert_eq!(failure.status, ActionStatus::Failed);
        let error = failure.error.as_ref().unwrap();
        assert_eq!(error.code, "invalid_params");
        let data: serde_json::Value =
            serde_json::from_str(error.data_json.as_deref().unwrap()).unwrap();
        assert_eq!(data["reason"], "unresolved_prerequisites");
        assert_eq!(data["blocking_issue_ids"], serde_json::json!([blocker.id]));
        assert_eq!(data["mutation_applied"], false);
        assert_eq!(failure.structured_content_json, error.data_json);
    }
    assert!(service.pending_agent_provider_tasks().is_empty());
    assert!(
        service
            .poll_agent_provider_tasks_with_provider(&provider("unexpected"), 1)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.get_issue(project, issue.id.clone()).unwrap(),
        Some(issue)
    );
    drop(service);
    std::fs::remove_dir_all(root).unwrap();
}

/// Verifies `/loop` does not reset issue-query freshness inside one iteration.
///
/// Loop ownership changes how turns are scheduled after completion, but every
/// provider continuation inside the current iteration still belongs to one
/// logical turn and must reuse its successful issue snapshot.
#[test]
fn runtime_loop_iteration_reuses_issue_query_evidence() {
    let mut service = test_runtime_service();
    service.set_config_root(temp_root("runtime-loop-issue-query-freshness"));
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    mark_test_pane_ready(&mut service, "%1");

    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-loop","method":"agent/shell/command","params":{"idempotency_key":"agent-loop-fix-issues","input":"/loop --limit 1 $fix-issues"}}"#,
        &primary,
    );
    assert!(start.contains(r#""kind":"mutated""#), "{start}");
    assert!(start.contains("state=running"), "{start}");

    let first = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &RuntimeBatchProvider {
                response: runtime_issue_response(runtime_issue_query_batch("loop-query-1", false)),
            },
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();
    assert!(
        first.action_results[0]
            .structured_content_json
            .as_deref()
            .is_some_and(|json| json.contains("snapshot_sha256"))
    );

    let duplicate = service
        .poll_agent_provider_tasks_with_provider(
            &RuntimeBatchProvider {
                response: runtime_issue_response(runtime_issue_query_batch("loop-query-2", false)),
            },
            1,
        )
        .unwrap()
        .remove(0);
    let duplicate_json = duplicate.action_results[0]
        .structured_content_json
        .as_deref()
        .unwrap();
    assert!(
        duplicate_json.contains("skipped_runtime_issue_query_freshness_guard"),
        "{duplicate_json}"
    );
    assert!(duplicate_json.contains(r#""reused_action_id":"loop-query-1""#));
    service.terminate_all_pane_processes().unwrap();
}
