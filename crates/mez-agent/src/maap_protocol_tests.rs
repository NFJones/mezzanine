//! Provider-independent MAAP parsing and contract-validation tests.
//!
//! These scenarios exercise the canonical lower-crate protocol directly. The
//! product crate retains only tests for its injected shell-command policy.

use crate::*;
mod request_bound;

/// Minimal active-turn identity used by the moved contract tests.
struct TestTurn;

/// Returns the stable active-turn identity expected by these scenarios.
fn turn() -> TestTurn {
    TestTurn
}

/// Provides the former product validation call shape over the lower contract.
trait MaapBatchProductValidation {
    /// Validates a batch with an accepting shell policy and supplied MCP facts.
    fn validate(
        &self,
        turn: &TestTurn,
        available_mcp_servers: &[String],
        available_mcp_tools: &[McpPromptTool],
    ) -> MaapContractResult<()>;
}

impl MaapBatchProductValidation for MaapBatch {
    fn validate(
        &self,
        _turn: &TestTurn,
        available_mcp_servers: &[String],
        available_mcp_tools: &[McpPromptTool],
    ) -> MaapContractResult<()> {
        self.validate_contract(&MaapValidationContext {
            available_mcp_servers,
            available_mcp_tools,
            validate_shell_command: &|_| Ok(()),
        })
    }
}

/// Builds the canonical shell action fixture used by validation scenarios.
fn shell_action(id: &str) -> AgentAction {
    AgentAction {
        id: id.to_string(),

        payload: AgentActionPayload::ShellCommand {
            summary: "Inspect the current directory".to_string(),
            command: "pwd".to_string(),
            interactive: false,
            stateful: false,
            timeout_ms: Some(1000),
        },
    }
}

/// Invalid patch bytes at a nonzero batch index must retain the exact parser
/// cause while locating the responsible field. Valid siblings do not become
/// executable merely because the diagnostic is qualified by its batch owner.
#[test]
fn malformed_middle_patch_diagnostic_names_exact_batch_field() {
    let patch = "*** Begin Patch\n*** Add File: note.txt\n+content\n";
    let batch = MaapBatch {
        rationale: "validate the entire batch".into(),
        actions: vec![
            shell_action("first"),
            AgentAction {
                id: "invalid-patch".into(),
                payload: AgentActionPayload::ApplyPatch {
                    patch: patch.into(),
                    strip: None,
                },
            },
            shell_action("last"),
        ],
    };
    let error = batch.validate(&turn(), &[], &[]).unwrap_err();
    assert_eq!(
        error.message(),
        "actions[1].patch: apply_patch Mezzanine patch blocks must end with *** End Patch"
    );
    assert!(!error.message().contains("note.txt"));
}

/// Stable correction rules must require a complete replacement and decoded
/// physical lines without promising that earlier completed work was undone or
/// teaching automatic normalization of malformed or truncated provider bytes.
#[test]
fn patch_repair_mode_requires_complete_decoded_lines_without_replay() {
    let instruction = ModelInteractionKind::MaapRepair
        .system_instruction()
        .unwrap();
    for rule in [
        "complete corrected replacement",
        "physical newlines",
        "*** End Patch",
        "literal backslash-n",
        "do not replay",
        "Do not mechanically",
    ] {
        assert!(
            instruction.contains(rule),
            "missing stable correction rule: {rule}"
        );
    }
}

#[test]
/// Verifies that the fallback parser extracts the one required fenced
/// `mezzanine-action-json` block and maps its JSON schema into MAAP structs.
fn fenced_maap_parser_extracts_shell_action_batch() {
    let raw_text = r#"I will inspect the workspace.
```mezzanine-action-json
{
  "rationale": "test action batch rationale",
  "actions": [
    {
      "type": "shell_command",
      "summary": "List files in the current directory",
      "command": "ls",
      "interactive": false,
      "stateful": false,
      "timeout_ms": null
    }
  ]
}
```
"#;

    let batch = parse_fenced_maap_action_batch(raw_text).unwrap().unwrap();

    assert_eq!(batch.actions.len(), 1);
    match &batch.actions[0].payload {
        AgentActionPayload::ShellCommand {
            command,
            timeout_ms,
            ..
        } => {
            assert_eq!(command, "ls");
            assert_eq!(*timeout_ms, None);
        }
        payload => panic!("unexpected payload: {payload:?}"),
    }
}

#[test]
/// Verifies that fallback parsing still rejects action objects missing the
/// compact common MAAP fields instead of inventing action types for the model.
fn fenced_maap_parser_rejects_missing_required_action_fields() {
    let raw_text = r#"```mezzanine-action-json
{
  "rationale": "test action batch rationale",
  "actions": [
    {
      "text": "hello"
    }
  ]
}
```"#;

    let error = parse_fenced_maap_action_batch(raw_text).unwrap_err();
    assert!(error.message().contains("type"), "{}", error.message());
}

#[test]
/// Verifies that fallback model output is rejected when it contains multiple
/// action blocks, since the spec requires exactly one fenced MAAP batch.
fn fenced_maap_parser_rejects_multiple_action_blocks() {
    let raw_text = "```mezzanine-action-json\n{}\n```\n```mezzanine-action-json\n{}\n```";

    let error = parse_fenced_maap_action_batch(raw_text).unwrap_err();
    assert!(
        error.message().contains("exactly one"),
        "{}",
        error.message()
    );
}

#[test]
/// Verifies that `apply_patch` accepts Codex block patches during MAAP
/// validation.
///
/// The semantic patch action has a single model-facing format so provider
/// output is validated before any shell-backed mutation is dispatched.
fn maap_batch_accepts_codex_style_apply_patch_blocks() {
    let raw_text = serde_json::json!({
        "rationale": "test action batch rationale",
        "actions": [
            {
                "type": "apply_patch",
                "patch": "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-old\n+new\n*** End Patch"
            }
        ]
    })
    .to_string();
    let batch = parse_maap_action_batch_json_for_turn(&raw_text, "turn-1", "agent-1").unwrap();

    batch.validate(&turn(), &[], &[]).unwrap();
}

#[test]
/// Verifies MAAP issue update actions preserve mutable progress notes at the
/// parse boundary and validate through the shared issue-update rules.
fn maap_batch_accepts_issue_update_actions() {
    let raw_text = serde_json::json!({
        "rationale": "test issue update action",
        "actions": [
            {
                "type": "issue_update",
                "id": "issue-1",
                "kind": null,
                "state": "in-progress",
                "title": null,
                "body": null,
                "clear_body": false,
                "notes": "documented the next step",
                "clear_notes": false,
                "depends_on": ["issue-0"],
                "clear_depends_on": false
            }
        ]
    })
    .to_string();

    let batch = parse_maap_action_batch_json_for_turn(&raw_text, "turn-1", "agent-1").unwrap();
    batch.validate(&turn(), &[], &[]).unwrap();

    match &batch.actions[0].payload {
        AgentActionPayload::IssueUpdate {
            id,
            state,
            notes,
            clear_notes,
            depends_on,
            clear_depends_on,
            ..
        } => {
            assert_eq!(id, "issue-1");
            assert_eq!(state.as_deref(), Some("in-progress"));
            assert_eq!(notes.as_deref(), Some("documented the next step"));
            assert!(!clear_notes);
            assert_eq!(
                depends_on.as_deref(),
                Some(["issue-0".to_string()].as_slice())
            );
            assert!(!clear_depends_on);
        }
        payload => panic!("expected issue_update payload, got {payload:?}"),
    }
}

#[test]
/// Verifies that a non-final model response may contain only conversational
/// output. The runner completes such batches after displaying the text instead
/// of treating a minor `final` flag mismatch as a protocol error.
fn maap_batch_accepts_nonfinal_say_only_actions() {
    let batch = MaapBatch {
        rationale: "test action batch rationale".to_string(),

        actions: vec![AgentAction {
            id: "say-1".to_string(),

            payload: AgentActionPayload::Say {
                status: crate::SayStatus::Progress,
                text: "I will search now".to_string(),
                content_type: crate::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
            },
        }],
    };

    batch.validate(&turn(), &[], &[]).unwrap();
}

#[test]
/// Verifies skill discovery and invocation actions parse at the MAAP boundary.
///
/// These actions are non-effecting runtime context actions, so the parser must
/// preserve the model's requested skill name and semantic argument for the
/// runtime skill loader rather than routing them through shell execution.
fn maap_batch_accepts_skill_actions() {
    let raw_text = serde_json::json!({
        "rationale": "test skill action batch rationale",
        "actions": [
            { "type": "request_skills" },
            {
                "type": "call_skill",
                "name": "openai-docs",
                "additional_context": "focus on Responses API examples"
            }
        ]
    })
    .to_string();

    let batch = parse_maap_action_batch_json_for_turn(&raw_text, "turn-1", "agent-1").unwrap();

    assert!(matches!(
        batch.actions[0].payload,
        AgentActionPayload::RequestSkills
    ));
    match &batch.actions[1].payload {
        AgentActionPayload::CallSkill {
            name,
            additional_context,
        } => {
            assert_eq!(name, "openai-docs");
            assert_eq!(
                additional_context.as_deref(),
                Some("focus on Responses API examples")
            );
        }
        payload => panic!("expected call_skill payload, got {payload:?}"),
    }
}

#[test]
/// Verifies maap batch rejects duplicate action ids.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
fn maap_batch_rejects_duplicate_action_ids() {
    let batch = MaapBatch {
        rationale: "test action batch rationale".to_string(),

        actions: vec![shell_action("a1"), shell_action("a1")],
    };

    let error = batch.validate(&turn(), &[], &[]).unwrap_err();

    assert!(error.message().contains("duplicate action id"), "{error}");
}

#[test]
/// Verifies that every MAAP batch carries a concise action-batch rationale.
///
/// Normal-mode logging renders this value as the batch-level thinking line, so
/// empty values are rejected before execution can otherwise appear silent.
fn maap_batch_rejects_empty_batch_rationale() {
    let batch = MaapBatch {
        rationale: "   ".to_string(),

        actions: vec![shell_action("a1")],
    };

    let error = batch.validate(&turn(), &[], &[]).unwrap_err();
    assert!(error.message().contains("rationale"), "{}", error.message());
}

#[test]
/// Verifies that MAAP shell actions carry explicit user-facing progress text.
/// The runtime displays this summary in the default pane buffer instead of a
/// generic shell-status line, so empty summaries must be rejected before a turn
/// can dispatch.
fn maap_batch_rejects_empty_shell_command_summary() {
    let mut action = shell_action("a1");
    if let AgentActionPayload::ShellCommand { summary, .. } = &mut action.payload {
        summary.clear();
    }
    let batch = MaapBatch {
        rationale: "test action batch rationale".to_string(),

        actions: vec![action],
    };

    let error = batch.validate(&turn(), &[], &[]).unwrap_err();
    assert!(
        error.message().contains("shell command summary"),
        "{}",
        error.message()
    );
}

#[test]
/// Verifies MAAP validation rejects skill names that cannot map to local skill
/// directories. This protects the runtime loader from path-like names while
/// still keeping skills available as ordinary model-selected context actions.
fn maap_batch_rejects_invalid_skill_names() {
    let raw_text = r#"{"rationale":"test skill validation","actions":[{"type":"call_skill","name":"../bad","additional_context":null}]}"#;

    let batch = parse_maap_action_batch_json_for_turn(raw_text, "turn-1", "agent-1").unwrap();
    let error = batch.validate(&turn(), &[], &[]).unwrap_err();

    assert!(
        error
            .message()
            .contains("call_skill name must contain only lowercase"),
        "{}",
        error.message()
    );
}

#[test]
/// Verifies `fetch_url` remains restricted to HTTP(S) external content for
/// unsupported non-file schemes.
fn maap_batch_rejects_non_http_fetch_url_scheme() {
    let raw_text = serde_json::json!({
        "rationale": "test action batch rationale",
        "actions": [
            {
                "type": "fetch_url",
                "url": "ftp://example.test/data.txt"
            }
        ]
    })
    .to_string();

    let batch = parse_maap_action_batch_json_for_turn(&raw_text, "turn-1", "agent-1").unwrap();
    let error = batch.validate(&turn(), &[], &[]).unwrap_err();

    assert!(error.message().contains("http:// or https://"), "{error}");
    assert!(error.message().contains("shell_command"), "{error}");
}

#[test]
/// Verifies maap batch rejects unavailable mcp server.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
fn maap_batch_rejects_unavailable_mcp_server() {
    let batch = MaapBatch {
        rationale: "test action batch rationale".to_string(),

        actions: vec![AgentAction {
            id: "mcp-1".to_string(),

            payload: AgentActionPayload::McpCall {
                server: "fs".to_string(),
                tool: "read".to_string(),
                arguments_json: "{}".to_string(),
            },
        }],
    };

    let error = batch
        .validate(&turn(), &["git".to_string()], &[])
        .unwrap_err();

    assert!(error.message().contains("unavailable server"), "{error}");
}

#[test]
/// Verifies that MAAP validation rejects MCP actions for tools that were not
/// advertised as currently available, even when the server itself is available.
fn maap_batch_rejects_unavailable_mcp_tool() {
    let batch = MaapBatch {
        rationale: "test action batch rationale".to_string(),

        actions: vec![AgentAction {
            id: "mcp-1".to_string(),

            payload: AgentActionPayload::McpCall {
                server: "fs".to_string(),
                tool: "write_file".to_string(),
                arguments_json: "{}".to_string(),
            },
        }],
    };
    let available_tools = vec![McpPromptTool {
        server_id: "fs".to_string(),
        tool_name: "read_file".to_string(),
        description: "Read file".to_string(),
        approval_required: false,
        input_schema_json: r#"{"type":"object","properties":{"path":{"type":"string"}}}"#
            .to_string(),
    }];

    let error = batch
        .validate(&turn(), &["fs".to_string()], &available_tools)
        .unwrap_err();
    assert!(
        error.message().contains("unavailable or disabled tool"),
        "{}",
        error.message()
    );
}

#[test]
/// Verifies shell command timeout validation rejects zero values.
///
/// A zero timeout would either expire immediately before the pane shell can
/// consume the wrapper or accidentally collapse into an unbounded/default path.
/// The MAAP boundary should require positive timeout values.
fn maap_batch_rejects_zero_shell_command_timeout() {
    let mut action = shell_action("a1");
    if let AgentActionPayload::ShellCommand { timeout_ms, .. } = &mut action.payload {
        *timeout_ms = Some(0);
    }
    let batch = MaapBatch {
        rationale: "test action batch rationale".to_string(),

        actions: vec![action],
    };

    let error = batch.validate(&turn(), &[], &[]).unwrap_err();
    assert!(
        error.message().contains("timeout_ms"),
        "{}",
        error.message()
    );
}

#[test]
/// Verifies MAAP issue query validation matches the provider-advertised result
/// bound instead of accepting schema-invalid limits that the store later clamps.
fn maap_batch_validates_issue_query_limit_bounds() {
    let accepted_text = serde_json::json!({
        "rationale": "test issue query upper limit",
        "actions": [
            {
                "type": "issue_query",
                "kind": null,
                "text": null,
                "limit": 200
            }
        ]
    })
    .to_string();
    let accepted =
        parse_maap_action_batch_json_for_turn(&accepted_text, "turn-1", "agent-1").unwrap();
    accepted.validate(&turn(), &[], &[]).unwrap();

    for limit in [0usize, 201usize] {
        let rejected_text = serde_json::json!({
            "rationale": "test issue query invalid limit",
            "actions": [
                {
                    "type": "issue_query",
                    "kind": null,
                    "text": null,
                    "limit": limit
                }
            ]
        })
        .to_string();
        let rejected =
            parse_maap_action_batch_json_for_turn(&rejected_text, "turn-1", "agent-1").unwrap();
        let error = rejected.validate(&turn(), &[], &[]).unwrap_err();

        assert!(
            error.message().contains("issue query limit"),
            "{}",
            error.message()
        );
    }
}

#[test]
/// Verifies `issue_query` alone accepts the `all` selector while persisted
/// issue mutations continue to reject it as an invalid state.
///
/// The selector is a query-only instruction that removes the store state
/// predicate; it must not become a record state accepted by add or update.
fn maap_batch_accepts_all_issue_query_state_without_broadening_mutations() {
    let query_text = serde_json::json!({
        "rationale": "query every issue state",
        "actions": [{
            "type": "issue_query",
            "kind": null,
            "state": "all",
            "text": null,
            "limit": null,
            "refresh": false
        }]
    })
    .to_string();
    let query = parse_maap_action_batch_json_for_turn(&query_text, "turn-1", "agent-1").unwrap();
    query.validate(&turn(), &[], &[]).unwrap();
    let schema = maap_action_batch_schema(&AllowedActionSet::all_enabled(), &[]).to_string();
    assert!(schema.contains("\"all\""), "{schema}");
    assert!(
        schema.contains(
            "Omit or use null for open issues by default; use all to disable state filtering."
        ),
        "{schema}"
    );

    for action_type in ["issue_add", "issue_update"] {
        let action = if action_type == "issue_add" {
            serde_json::json!({
                "type": action_type,
                "kind": "task",
                "state": "all",
                "priority": null,
                "title": "invalid persisted selector",
                "body": null,
                "notes": null,
                "depends_on": []
            })
        } else {
            serde_json::json!({
                "type": action_type,
                "id": "issue-1",
                "kind": null,
                "state": "all",
                "priority": null,
                "title": null,
                "body": null,
                "clear_body": false,
                "notes": null,
                "clear_notes": false,
                "depends_on": null,
                "clear_depends_on": false
            })
        };
        let text = serde_json::json!({
            "rationale": "reject query-only state on mutation",
            "actions": [action]
        })
        .to_string();
        let batch = parse_maap_action_batch_json_for_turn(&text, "turn-1", "agent-1").unwrap();
        assert!(batch.validate(&turn(), &[], &[]).is_err(), "{action_type}");
    }
}

#[test]
/// Verifies compact provider-native MAAP output rejects the removed batch
/// thought field instead of retaining non-action model notes.
fn maap_parser_rejects_removed_batch_thought() {
    let raw_text = serde_json::json!({
        "rationale": "test action batch rationale",
        "thought": "  The display path is separate from durable context.  \nUse verbose logs only.",
        "actions": [
            {
                "type": "say",
                "status": "final",
                "text": "done"
            }
        ]
    })
    .to_string();

    let error = parse_maap_action_batch_json_for_turn(&raw_text, "turn-1", "agent-1").unwrap_err();

    assert_eq!(
        error.message(),
        "maap action batch contains unsupported field thought"
    );
}

#[test]
/// Verifies provider output cannot supply runtime-owned batch metadata that is
/// absent from the compact MAAP envelope.
fn maap_parser_rejects_removed_batch_metadata() {
    for field in ["protocol", "turn_id", "agent_id", "final"] {
        let mut value = serde_json::json!({
            "rationale": "test action batch rationale",
            "actions": [{"type": "say", "status": "final", "text": "done"}]
        });
        value[field] = match field {
            "final" => serde_json::json!(true),
            _ => serde_json::json!("model-controlled"),
        };

        let error = parse_maap_action_batch_json_for_turn(&value.to_string(), "turn-1", "agent-1")
            .unwrap_err();

        assert_eq!(
            error.message(),
            format!("maap action batch contains unsupported field {field}")
        );
    }
}

#[test]
/// Verifies provider output cannot supply action identity or action-local
/// rationale, both of which are absent from the current action schemas.
fn maap_parser_rejects_removed_action_metadata() {
    for field in ["id", "rationale"] {
        let mut value = serde_json::json!({
            "rationale": "test action batch rationale",
            "actions": [{"type": "say", "status": "final", "text": "done"}]
        });
        value["actions"][0][field] = serde_json::json!("model-controlled");

        let error = parse_maap_action_batch_json_for_turn(&value.to_string(), "turn-1", "agent-1")
            .unwrap_err();

        assert_eq!(
            error.message(),
            format!("actions[0]: maap action contains unsupported field {field}")
        );
    }
}

/// A control action cannot request an executable output filter. Reject the
/// entire batch and point to the actual field, even after an executable sibling.
#[test]
fn maap_parser_rejects_filter_on_final_control_action() {
    let raw = serde_json::json!({
        "rationale": "test action batch rationale",
        "actions": [
            {"type": "shell_command", "summary": "Print a value", "command": "printf test"},
            {"type": "say", "status": "final", "text": "done", "filter_shell_command": "head -1"}
        ]
    });
    let error =
        parse_maap_action_batch_json_for_turn(&raw.to_string(), "turn-1", "agent-1").unwrap_err();
    assert!(
        error
            .message()
            .starts_with("actions[1].filter_shell_command")
    );
}

/// Unsupported filtering must not silently run the base action. Only an
/// omitted or explicitly null modifier may leave the ordinary action intact.
#[test]
fn maap_parser_rejects_non_null_filter_on_executable_action() {
    let mut raw = serde_json::json!({
        "rationale": "test action batch rationale",
        "actions": [{"type": "shell_command", "summary": "Print a value", "command": "printf test"}]
    });
    let parse = |value: &serde_json::Value| {
        parse_maap_action_batch_json_for_turn(&value.to_string(), "turn-1", "agent-1")
    };
    let original = parse(&raw).unwrap();
    raw["actions"][0]["filter_shell_command"] = serde_json::Value::Null;
    assert_eq!(parse(&raw).unwrap(), original);

    for invalid in [serde_json::json!("head -1"), serde_json::json!(true)] {
        raw["actions"][0]["filter_shell_command"] = invalid;
        let error = parse(&raw).unwrap_err();
        assert!(
            error
                .message()
                .starts_with("actions[0].filter_shell_command")
        );
    }
}

#[test]
/// Verifies compact provider-native MAAP output can omit runtime-owned batch
/// fields and default shell fields. Mezzanine stamps identity locally and
/// infers that executable actions require a follow-up provider continuation.
fn maap_parser_fills_compact_provider_defaults() {
    let raw_text = serde_json::json!({
        "rationale": "test action batch rationale",
        "actions": [
            {
                "type": "shell_command",
                "summary": "List files in the current directory",
                "command": "ls"
            }
        ]
    })
    .to_string();

    let batch = parse_maap_action_batch_json_for_turn(&raw_text, "turn-1", "agent-1").unwrap();

    assert_eq!(batch.rationale, "test action batch rationale");
    assert_eq!(batch.actions[0].id, "action-1");
    match &batch.actions[0].payload {
        AgentActionPayload::ShellCommand {
            interactive,
            stateful,
            timeout_ms,
            ..
        } => {
            assert!(!interactive);
            assert!(!stateful);
            assert_eq!(*timeout_ms, None);
        }
        payload => panic!("unexpected payload: {payload:?}"),
    }
    batch.validate(&turn(), &[], &[]).unwrap();
}

#[test]
/// Verifies generic OpenAI MCP actions normalize JSON object text.
///
/// The cache-stable OpenAI schema represents arbitrary MCP arguments as a
/// string so injected tool schemas cannot change provider-visible tool bytes.
/// Canonical parsing must decode that string before runtime MCP validation.
fn maap_parser_normalizes_mcp_argument_object_text() {
    let batch = parse_maap_action_batch_json_for_turn(
        r#"{"rationale":"call the injected tool","actions":[{"type":"mcp_call","server":"fs","tool":"read","arguments":"{\"path\":\"README.md\"}"}]}"#,
        "turn-1",
        "agent-1",
    )
    .unwrap();

    match &batch.actions[0].payload {
        AgentActionPayload::McpCall { arguments_json, .. } => {
            assert_eq!(arguments_json, r#"{"path":"README.md"}"#);
        }
        payload => panic!("unexpected payload: {payload:?}"),
    }
}

#[test]
/// Verifies generic OpenAI MCP arguments still require an object.
///
/// Decoding JSON text must not weaken the canonical MCP contract by accepting
/// scalar or array values that cannot satisfy an MCP tool's object schema.
fn maap_parser_rejects_non_object_mcp_argument_text() {
    let error = parse_maap_action_batch_json_for_turn(
        r#"{"rationale":"call the injected tool","actions":[{"type":"mcp_call","server":"fs","tool":"read","arguments":"[]"}]}"#,
        "turn-1",
        "agent-1",
    )
    .unwrap_err();

    assert!(
        error.message().contains("must contain JSON object text"),
        "{}",
        error.message()
    );
}

#[test]
/// Verifies fixed MCP discovery actions parse and validate without requiring a
/// request-local callable tool manifest.
fn maap_parser_accepts_fixed_mcp_server_discovery_actions() {
    let batch = parse_maap_action_batch_json_for_turn(
        r#"{"rationale":"find a server","actions":[{"type":"mcp_server_search","query":"filesystem","limit":3},{"type":"mcp_server_get","server":"fs"}]}"#,
        "turn-1",
        "agent-1",
    )
    .unwrap();

    assert!(matches!(
        &batch.actions[0].payload,
        AgentActionPayload::McpServerSearch { query, limit }
            if query == "filesystem" && *limit == Some(3)
    ));
    assert!(matches!(
        &batch.actions[1].payload,
        AgentActionPayload::McpServerGet { server } if server == "fs"
    ));
    batch.validate(&turn(), &[], &[]).unwrap();
}

#[test]
/// Verifies fixed MCP discovery rejects out-of-range result limits before the
/// runtime can inspect the registry.
fn maap_discovery_validation_rejects_out_of_range_search_limit() {
    let batch = parse_maap_action_batch_json_for_turn(
        r#"{"rationale":"find a server","actions":[{"type":"mcp_server_search","query":"filesystem","limit":21}]}"#,
        "turn-1",
        "agent-1",
    )
    .unwrap();

    let error = batch.validate(&turn(), &[], &[]).unwrap_err();
    assert_eq!(
        error.message(),
        "mcp server search limit must be between 1 and 20"
    );
}

#[test]
/// Verifies `say` content types are normalized at the MAAP boundary.
///
/// New provider prompts require models to declare the presentation media type,
/// but the parser still accepts older plain-text responses and canonicalizes
/// common markdown aliases so rendering decisions do not depend on exact model
/// spelling.
fn maap_parser_normalizes_say_content_type() {
    let batch = parse_maap_action_batch_json_for_turn(
        r#"{"rationale":"test action batch rationale","actions":[{"type":"say","status":"final","text":"plain"},{"type":"say","status":"final","content_type":"text/markdown","text":"**rich**"},{"type":"say","status":"final","content_type":"text/diff","text":"--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new"}]}"#,
        "turn-1",
        "agent-1",
    )
    .unwrap();

    match &batch.actions[0].payload {
        AgentActionPayload::Say { content_type, .. } => {
            assert_eq!(content_type, crate::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE);
        }
        payload => panic!("expected say payload, got {payload:?}"),
    }
    match &batch.actions[1].payload {
        AgentActionPayload::Say { content_type, .. } => {
            assert_eq!(content_type, crate::AGENT_OUTPUT_TEXT_MARKDOWN_CONTENT_TYPE);
        }
        payload => panic!("expected say payload, got {payload:?}"),
    }
    match &batch.actions[2].payload {
        AgentActionPayload::Say { content_type, .. } => {
            assert_eq!(content_type, crate::AGENT_OUTPUT_TEXT_DIFF_CONTENT_TYPE);
        }
        payload => panic!("expected say payload, got {payload:?}"),
    }
}

#[test]
/// Verifies that empty provider-native `say` actions are rejected before batch
/// validation.
///
/// Blank visible text previously disappeared before validation, allowing the
/// runtime to execute the remaining batch without telling the provider which
/// visible action was malformed.
fn maap_parser_rejects_empty_say_actions_before_validation() {
    let raw_text = serde_json::json!({
        "rationale": "test action batch rationale",
        "actions": [
            {
                "type": "say",
                "status": "progress",
                "text": ""
            },
            {
                "type": "shell_command",
                "summary": "List files in the current directory",
                "command": "ls",
                "interactive": false,
                "stateful": false,
                "timeout_ms": null
            }
        ]
    })
    .to_string();

    let error = parse_maap_action_batch_json(&raw_text).unwrap_err();

    assert!(
        error
            .message()
            .contains("maap action action-1 say text must not be empty"),
        "{}",
        error.message()
    );
}

#[test]
/// Verifies empty `say` text is rejected even when other actions are present.
///
/// Mixed batches used to silently drop malformed visible actions and continue
/// executing the remaining batch. The parser should instead surface a direct
/// diagnostic so the provider can repair the invalid `say` action.
fn maap_parser_rejects_empty_say_text_in_mixed_batch() {
    let error = parse_maap_action_batch_json_for_turn(
        r#"{"rationale":"test action batch rationale","actions":[{"type":"say","status":"progress","text":"   "},{"type":"say","status":"final","text":"done"}]}"#,
        "turn-1",
        "agent-1",
    )
    .unwrap_err();

    assert!(
        error
            .message()
            .contains("maap action action-1 say text must not be empty"),
        "{}",
        error.message()
    );
}

#[test]
/// Verifies compact provider-native MAAP output must include the batch
/// rationale field.
///
/// The provider schema requires this value so normal-mode logging can present a
/// bounded `thinking:` line for the complete action strategy.
fn maap_parser_rejects_missing_batch_rationale() {
    let raw_text = serde_json::json!({
        "actions": [
            {
                "type": "say",
                "status": "final",
                "content_type": crate::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE,
                "text": "hello"
            }
        ]
    })
    .to_string();

    let error = parse_maap_action_batch_json_for_turn(&raw_text, "turn-1", "agent-1").unwrap_err();
    assert!(error.message().contains("rationale"), "{}", error.message());
}

#[test]
/// Verifies `say.status` is required and restricted to the three terminal
/// intent values the runtime understands.
fn maap_parser_requires_valid_say_status() {
    let missing = parse_maap_action_batch_json_for_turn(
        r#"{"rationale":"test action batch rationale","actions":[{"type":"say","text":"hello"}]}"#,
        "turn-1",
        "agent-1",
    )
    .unwrap_err();
    assert!(missing.message().contains("status"), "{missing}");

    let invalid = parse_maap_action_batch_json_for_turn(
        r#"{"rationale":"test action batch rationale","actions":[{"type":"say","status":"done","text":"hello"}]}"#,
        "turn-1",
        "agent-1",
    )
    .unwrap_err();
    assert!(invalid.message().contains("progress"), "{invalid}");

    let progress = parse_maap_action_batch_json_for_turn(
        r#"{"rationale":"test action batch rationale","actions":[{"type":"say","status":"progress","text":"I will inspect now."}]}"#,
        "turn-1",
        "agent-1",
    )
    .unwrap();
    assert!(!crate::maap::batch_requests_terminal_completion(
        &progress.actions
    ));

    let blocked = parse_maap_action_batch_json_for_turn(
        r#"{"rationale":"test action batch rationale","actions":[{"type":"say","status":"blocked","text":"I need the missing path."}]}"#,
        "turn-1",
        "agent-1",
    )
    .unwrap();
    assert!(crate::maap::batch_requests_terminal_completion(
        &blocked.actions
    ));
}

#[test]
/// Verifies shell actions must carry their visible summary directly instead of
/// relying on removed action-local rationale compatibility metadata.
fn maap_parser_rejects_shell_command_without_summary() {
    let raw_text = serde_json::json!({
        "rationale": "test action batch rationale",
        "actions": [
            {
                "type": "shell_command",
                "command": "ls",
                "interactive": false,
                "stateful": false,
                "timeout_ms": null
            }
        ]
    })
    .to_string();

    let error = parse_maap_action_batch_json_for_turn(&raw_text, "turn-1", "agent-1").unwrap_err();
    assert!(error.message().contains("summary"), "{error}");
}

#[test]
/// Verifies Mezzanine assigns stable local action ids by provider order without
/// requiring or accepting provider-generated identifiers.
fn parser_synthesizes_runtime_action_ids() {
    let batch = parse_maap_action_batch_json_for_turn(
        r#"{
          "rationale": "test action batch rationale",
          "actions": [
            {"type":"say","status":"final","text":"hello"},
            {"type":"say","status":"final","text":"again"}
          ]
        }"#,
        "turn-1",
        "agent-1",
    )
    .unwrap();

    assert_eq!(batch.actions[0].id, "action-1");
    assert_eq!(batch.actions[1].id, "action-2");
}

#[test]
/// Verifies the optional objective carried in the turn response envelope is
/// normalized through the shared bounds, remains additive to the canonical
/// batch parse, and is dropped rather than failing a turn when it cannot be
/// bounded.
fn parser_extracts_optional_bounded_turn_objective() {
    let fenced = r#"```mezzanine-action-json
{
  "rationale": "inspect the discovery contract",
  "objective": "  Inspect   the   discovery  contract ",
  "actions": [{"type":"say","status":"final","text":"hello"}]
}
```"#;
    assert_eq!(
        parse_maap_batch_objective(fenced).as_deref(),
        Some("Inspect the discovery contract")
    );
    let batch = parse_fenced_maap_action_batch(fenced).unwrap().unwrap();
    assert_eq!(batch.rationale, "inspect the discovery contract");

    let bare = r#"{"rationale":"inspect","objective":"Review the backlog","actions":[{"type":"say","status":"final","text":"hello"}]}"#;
    assert_eq!(
        parse_maap_batch_objective(bare).as_deref(),
        Some("Review the backlog")
    );

    let absent = r#"```mezzanine-action-json
{"rationale":"inspect","actions":[{"type":"say","status":"final","text":"hello"}]}
```"#;
    assert!(parse_maap_batch_objective(absent).is_none());

    let unbounded = format!(
        "{{\"rationale\":\"inspect\",\"objective\":\"{}\",\"actions\":[{{\"type\":\"say\",\"status\":\"final\",\"text\":\"hello\"}}]}}",
        "a".repeat(crate::messaging::MMP_OBJECTIVE_MAX_BYTES + 1)
    );
    assert!(parse_maap_batch_objective(&unbounded).is_none());
    assert!(parse_maap_batch_objective("not json").is_none());
}

#[test]
/// Verifies the read-only `list_agents` action round-trips through the canonical
/// parser with its optional agent-type filter and the static action surface.
fn list_agents_round_trips_with_agent_type_filter() {
    assert_eq!(
        AllowedAction::from_action_type("list_agents"),
        Some(AllowedAction::ListAgents)
    );
    assert!(AllowedActionSet::all_enabled().contains(AllowedAction::ListAgents));

    let explicit = parse_maap_action_json(r#"{"type":"list_agents","agent_type":"all"}"#)
        .expect("explicit list_agents action");
    assert_eq!(explicit.action_type(), "list_agents");
    assert!(matches!(
        explicit.payload,
        AgentActionPayload::ListAgents { ref agent_type, scope: None } if agent_type.as_deref() == Some("all")
    ));

    let defaulted =
        parse_maap_action_json(r#"{"type":"list_agents"}"#).expect("default list_agents action");
    assert!(matches!(
        defaulted.payload,
        AgentActionPayload::ListAgents {
            agent_type: None,
            scope: None
        }
    ));

    let session = parse_maap_action_json(r#"{"type":"list_agents","scope":"session"}"#)
        .expect("session-scoped list_agents action");
    assert!(matches!(
        session.payload,
        AgentActionPayload::ListAgents { agent_type: None, ref scope } if scope.as_deref() == Some("session")
    ));

    for agent_type in ["primary", "subagent", "internal", "all"] {
        assert_eq!(
            AgentListFilter::parse(agent_type).map(AgentListFilter::as_str),
            Some(agent_type)
        );
    }
}

#[test]
/// Verifies `list_agents` rejects unsupported filters and scopes and exposes
/// the documented values plus result bounds in the provider schema.
fn list_agents_validation_and_schema_cover_agent_types() {
    let action = parse_maap_action_json(r#"{"type":"list_agents","agent_type":"peers"}"#)
        .expect("parsed list_agents action");
    let batch = MaapBatch {
        rationale: "discover peers".to_string(),
        actions: vec![action],
    };
    assert!(batch.validate(&turn(), &[], &[]).is_err());

    let action = parse_maap_action_json(r#"{"type":"list_agents","scope":"workspace"}"#)
        .expect("parsed list_agents action");
    let batch = MaapBatch {
        rationale: "discover peers".to_string(),
        actions: vec![action],
    };
    assert!(batch.validate(&turn(), &[], &[]).is_err());

    let schema = maap_action_batch_schema(&AllowedActionSet::all_enabled(), &[]).to_string();
    assert!(schema.contains("\"list_agents\""));
    assert!(schema.contains("\"agent_type\""));
    for agent_type in ["primary", "subagent", "internal", "all"] {
        assert!(schema.contains(&format!("\"{agent_type}\"")));
    }
    assert!(schema.contains("\"scope\""));
    for scope in ["project", "session"] {
        assert!(schema.contains(&format!("\"{scope}\"")));
    }
    assert!(schema.contains(&AGENT_LIST_MAX_ROWS.to_string()));
    assert!(schema.contains(&AGENT_LIST_MAX_STRING_BYTES.to_string()));
    assert!(schema.contains(&AGENT_LIST_MAX_CAPABILITIES.to_string()));
}

#[test]
/// Verifies `close_agent` requires a structurally valid target identity while
/// remaining present in the configurable action catalog and provider schema.
fn close_agent_round_trips_and_rejects_malformed_agent_ids() {
    assert_eq!(
        AllowedAction::from_action_type("close_agent"),
        Some(AllowedAction::CloseAgent)
    );
    assert!(AllowedActionSet::all_enabled().contains(AllowedAction::CloseAgent));

    let action = parse_maap_action_json(r#"{"type":"close_agent","agent_id":"agent-%2"}"#)
        .expect("close_agent action");
    assert_eq!(action.action_type(), "close_agent");
    assert!(matches!(
        action.payload,
        AgentActionPayload::CloseAgent { ref agent_id } if agent_id == "agent-%2"
    ));

    for malformed_id in ["not valid", "worker-%2", "agent-", "agent-%worker"] {
        let mut malformed = parse_maap_action_json(&format!(
            r#"{{"type":"close_agent","agent_id":"{malformed_id}"}}"#
        ))
        .expect("malformed close_agent action still parses");
        malformed.id = "close-1".to_string();
        let error = MaapBatch {
            rationale: "retire worker".to_string(),
            actions: vec![malformed],
        }
        .validate(&turn(), &[], &[])
        .expect_err("malformed close target must fail validation");
        assert!(
            error
                .message()
                .contains("close agent id must be a valid runtime agent identifier"),
            "{error:?}"
        );
    }

    let schema = maap_action_batch_schema(&AllowedActionSet::all_enabled(), &[]).to_string();
    assert!(schema.contains("\"close_agent\""));
    assert!(schema.contains("\"agent_id\""));
}

#[test]
/// Protects the close action's own recovery contract, rather than matching words
/// elsewhere in the action catalog. Discovery must include children and cannot
/// confer ownership; unavailable feedback must offer one verified retry or a
/// useful changed course without weakening opaque denial or no-op provenance.
fn close_agent_schema_explains_verified_recovery_and_cleanup() {
    let schema = maap_action_batch_schema(&AllowedActionSet::all_enabled(), &[]);
    let close = schema["properties"]["actions"]["items"]["anyOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["properties"]["type"]["enum"][0] == "close_agent")
        .unwrap();
    let guidance = close["properties"]["agent_id"]["description"]
        .as_str()
        .unwrap();
    for meaning in [
        "agent_type=subagent or all",
        "current parent conversation",
        "retry once with a verified target",
        "continue useful work or report a concrete cleanup limitation",
        "Do not repeat an unchanged unavailable close, guess identifiers, widen scope",
        "bypass ownership, or claim closure",
        "revalidates live ownership",
        "authoritative same-owner record with an absent pane",
        "runtime-session-local",
        "same opaque unavailable result",
    ] {
        assert!(
            guidance.contains(meaning),
            "missing close contract: {meaning}"
        );
    }
}

#[test]
/// Verifies `wait` is an argument-free MMP-only action whose schema and batch
/// validation prevent it from becoming a generic delay or mixed-action barrier.
fn wait_round_trips_with_strict_mmp_only_batch_contract() {
    assert_eq!(
        AllowedAction::from_action_type("wait"),
        Some(AllowedAction::Wait)
    );
    assert!(AllowedActionSet::all_enabled().contains(AllowedAction::Wait));

    let mut wait = parse_maap_action_json(r#"{"type":"wait"}"#).expect("wait action");
    wait.id = "wait-1".to_string();
    assert_eq!(wait.action_type(), "wait");
    assert!(matches!(wait.payload, AgentActionPayload::Wait { .. }));
    assert!(parse_maap_action_json(r#"{"type":"wait","timeout_ms":1}"#).is_err());

    let valid = MaapBatch {
        rationale: "await the MMP reply already requested".to_string(),
        actions: vec![wait.clone()],
    };
    valid.validate(&turn(), &[], &[]).expect("valid wait batch");
    assert!(crate::maap::batch_requests_terminal_completion(
        &valid.actions
    ));

    let mut progress = parse_maap_action_json(
        r#"{"type":"say","status":"progress","text":"Waiting for the peer reply"}"#,
    )
    .expect("progress say");
    progress.id = "say-1".to_string();
    let progress_and_wait = MaapBatch {
        rationale: "make the MMP wait visible".to_string(),
        actions: vec![progress.clone(), wait.clone()],
    };
    progress_and_wait
        .validate(&turn(), &[], &[])
        .expect("progress plus wait");
    assert!(crate::maap::batch_requests_terminal_completion(
        &progress_and_wait.actions
    ));

    let mut shell =
        parse_maap_action_json(r#"{"type":"shell_command","summary":"inspect","command":"pwd"}"#)
            .expect("shell action");
    shell.id = "shell-1".to_string();
    assert!(
        MaapBatch {
            rationale: "invalid mixed wait".to_string(),
            actions: vec![shell, wait.clone()],
        }
        .validate(&turn(), &[], &[])
        .is_err()
    );
    assert!(
        MaapBatch {
            rationale: "invalid duplicate progress".to_string(),
            actions: vec![progress.clone(), progress, wait],
        }
        .validate(&turn(), &[], &[])
        .is_err()
    );

    let schema = maap_action_batch_schema(&AllowedActionSet::all_enabled(), &[]).to_string();
    assert!(schema.contains("\"wait\""));
    assert!(schema.contains("Wait only for a response from another agent"));
    assert!(schema.contains("Never use this action for delays"));
    assert!(schema.contains("parks the current turn as idle"));
    assert!(schema.contains("resumes the same turn"));
}

#[test]
/// Protects the distinction between arranged peer replies and runtime-delivered
/// task results in the actual provider-facing action descriptions.
fn wait_guidance_requires_explicit_mmp_and_excludes_ephemeral_results() {
    let schema = maap_action_batch_schema(&AllowedActionSet::all_enabled(), &[]);
    let actions = schema["properties"]["actions"]["items"]["anyOf"]
        .as_array()
        .expect("action variants");
    let wait = actions
        .iter()
        .find(|action| action["properties"]["type"]["enum"] == serde_json::json!(["wait"]))
        .expect("wait schema");
    let guidance = wait["description"].as_str().expect("wait guidance");
    for anchor in [
        "explicitly instructed to communicate or reply over MMP",
        "Never use wait to collect ordinary joined subagent results",
        "delivered by the spawn/join lifecycle, not by MMP peer mail",
        "Spawning a subagent alone does not establish an MMP exchange",
        "Native completion of a directly owned persistent or detached task",
        "bridge traffic alone cannot",
        "not satisfied by unrelated completion",
        "without bypassing other joins",
    ] {
        assert!(guidance.contains(anchor), "missing wait guidance: {anchor}");
    }
    let spawn = actions
        .iter()
        .find(|action| action["properties"]["type"]["enum"] == serde_json::json!(["spawn_agent"]))
        .expect("spawn schema");
    assert!(
        spawn["properties"]["task_prompt"]["description"]
            .as_str()
            .expect("spawn guidance")
            .contains("Do not use wait to collect ordinary task-lifetime results")
    );
}

#[test]
/// Verifies the turn envelope can carry a bounded objective: the provider schema
/// exposes the optional field, the parse path reads it from a parsed batch, and a
/// malformed objective never fails the turn.
fn batch_schema_exposes_optional_objective_and_parse_stays_tolerant() {
    let schema = maap_action_batch_schema(&AllowedActionSet::all_enabled(), &[]);
    assert_eq!(
        schema["properties"]["objective"]["type"],
        serde_json::json!(["string", "null"])
    );
    assert_eq!(
        schema["required"],
        serde_json::json!(["rationale", "objective", "actions"])
    );
    assert!(
        schema["properties"]["objective"]["description"]
            .as_str()
            .expect("objective description")
            .contains("never a copy of the user prompt")
    );
    assert!(
        schema["properties"]["objective"]["description"]
            .as_str()
            .expect("objective description")
            .contains(&crate::messaging::MMP_OBJECTIVE_MAX_BYTES.to_string())
    );
    assert_eq!(schema["additionalProperties"], false);

    let with_objective = r#"{"rationale":"inspect","objective":"Review the discovery contract","actions":[{"type":"say","status":"final","text":"hello"}]}"#;
    let batch = parse_maap_action_batch_json(with_objective).expect("objective-carrying batch");
    assert_eq!(batch.actions.len(), 1);
    assert_eq!(
        parse_maap_batch_objective(with_objective).as_deref(),
        Some("Review the discovery contract")
    );

    let malformed = r#"{"rationale":"inspect","objective":42,"actions":[{"type":"say","status":"final","text":"hello"}]}"#;
    assert!(parse_maap_action_batch_json(malformed).is_ok());
    assert!(parse_maap_batch_objective(malformed).is_none());

    let explicit_null = r#"{"rationale":"inspect","objective":null,"actions":[{"type":"say","status":"final","text":"hello"}]}"#;
    assert!(parse_maap_action_batch_json(explicit_null).is_ok());
    assert!(parse_maap_batch_objective(explicit_null).is_none());
}
