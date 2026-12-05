//! Runtime tests for events lifecycle behavior.

use super::*;

/// Verifies mixed `say` plus semantic file-mutation batches present the file
/// diff before the assistant summary.
///
/// Providers can emit a convenient final message in the same batch as a file
/// action. Normal mode should not show that prose before the runtime has
/// actually applied the file action and displayed its diff, otherwise users see
/// a completion claim followed by unrelated-looking edit logs.
#[test]
fn runtime_mixed_say_and_file_mutation_defers_say_until_after_diff() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(160, 60).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    wait_until_primary_shell_foreground(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service.permission_policy_mut().set_approval_bypass(true);
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let target_rel = format!(
        "target/mez-semantic-mutation-deferred-say-{}-{unique}/note.txt",
        std::process::id()
    );
    let target = PathBuf::from(&target_rel);
    fs::create_dir_all(target.parent().unwrap()).unwrap();

    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-semantic-deferred-say","input":"create a note"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "maap semantic response".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![
                    mez_agent::AgentAction {
                        id: "say-1".to_string(),

                        payload: mez_agent::AgentActionPayload::Say {
                            status: mez_agent::SayStatus::Final,
                            text: "Created `note.txt`.".to_string(),
                            content_type: mez_agent::AGENT_OUTPUT_TEXT_MARKDOWN_CONTENT_TYPE
                                .to_string(),
                        },
                    },
                    mez_agent::AgentAction {
                        id: "patch-1".to_string(),

                        payload: mez_agent::AgentActionPayload::ApplyPatch {
                            patch: format!(
                                "*** Begin Patch\n*** Add File: {target_rel}\n+alpha\n+beta\n*** End Patch"
                            ),
                            strip: None,
                        },
                    },
                ],
            }),
            provider_transcript_events: Vec::new(),
        },
    };
    service.remove_pending_agent_provider_task("turn-1");

    let execution = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Running);
    assert_eq!(execution.action_results[1].status, ActionStatus::Running);
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .any(|transaction| matches!(
                transaction.kind,
                RunningShellTransactionKind::AgentAction { ref action_id }
                    if action_id == "patch-1"
            )),
        "file actions should dispatch through pane shell transactions"
    );
    let marker = service
        .running_shell_transactions_for_tests()
        .keys()
        .next()
        .cloned()
        .expect("apply_patch transaction should be running");
    let transaction = service
        .running_shell_transactions_mut_for_tests()
        .get_mut(&marker)
        .unwrap();
    transaction.command = "# __MEZ_APPLY_PATCH_WRITE_PHASE__".to_string();
    transaction.observed_output_preview = format!(
        "diff -- apply patch\n--- /dev/null\n+++ b/{target_rel}\n@@ -0,0 +1,2 @@\n+alpha\n+beta\n"
    );
    transaction.observed_output_bytes = transaction.observed_output_preview.len();
    service
        .observe_agent_shell_transaction_start("%1", &marker, "turn-1", "agent-%1", "%1")
        .unwrap();
    service
        .observe_agent_shell_transaction_end("%1", &marker, "turn-1", "agent-%1", "%1", 0)
        .unwrap();
    poll_until_turn_state(&mut service, "turn-1", AgentTurnState::Running);

    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    let diff_index = pane_text.find("@@ -0,0 +1,2 @@").unwrap_or(usize::MAX);
    let say_index = pane_text.find("Created note.txt.").unwrap_or(usize::MAX);
    assert!(diff_index < say_index, "{pane_text}");
    assert!(!pane_text.contains("Worked for"), "{pane_text}");
    service.terminate_all_pane_processes().unwrap();
    let _ = fs::remove_dir_all(target.parent().unwrap());
}

/// Verifies that invalid runtime-backed slash command arguments are converted
/// into pane-local display responses rather than JSON-RPC errors. This keeps
/// the agent prompt alive for commands whose validation happens in runtime
/// handlers instead of the slash-command registry.
#[test]
fn runtime_control_reports_invalid_runtime_slash_args_as_agent_display() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-command-invalid","method":"agent/shell/command","params":{"idempotency_key":"agent-command-invalid","input":"/model one two three"}}"#,
        &primary,
    );

    assert!(response.contains(r#""kind":"display""#), "{response}");
    assert!(
        response.contains(
            "agent command error: /model accepts at most a model name and optional reasoning level"
        ),
        "{response}"
    );
    assert!(!response.contains(r#""error""#), "{response}");
}

/// Verifies model-authored diff output uses the diff content renderer.
///
/// Diffs are a structured text media type rather than prose. The runtime should
/// parse the unified diff, omit raw diff scaffolding from the visible pane log,
/// and apply file-aware token colors to changed source lines when the file path
/// identifies a supported syntax.
#[test]
fn runtime_agent_diff_say_renders_file_aware_syntax_spans() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-diff","method":"agent/shell/command","params":{"idempotency_key":"agent-diff-say","input":"show diff"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    let diff = "diff -- update file\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,1 +1,1 @@\n-fn old() {}\n+fn new() {}";
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "diff say response".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![mez_agent::AgentAction {
                    id: "say-diff".to_string(),

                    payload: mez_agent::AgentActionPayload::Say {
                        status: mez_agent::SayStatus::Final,
                        text: diff.to_string(),
                        content_type: mez_agent::AGENT_OUTPUT_TEXT_DIFF_CONTENT_TYPE.to_string(),
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        },
    };

    service
        .execute_agent_turn_with_provider(
            "turn-1",
            &provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    let styled_lines = service
        .pane_screen("%1")
        .unwrap()
        .normal_styled_content_lines();
    let pane_text = styled_lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(pane_text.contains("--- src/main.rs"), "{pane_text}");
    assert!(pane_text.contains("+++ src/main.rs"), "{pane_text}");
    assert!(pane_text.contains("@@ -1,1 +1,1 @@"), "{pane_text}");
    assert!(
        pane_text.contains("            1 +fn new() {}"),
        "{pane_text}"
    );
    assert!(!pane_text.contains("diff -- update file"), "{pane_text}");
    let addition_line = styled_lines
        .iter()
        .find(|line| line.text.contains("            1 +fn new() {}"))
        .unwrap();
    let syntax_start = "▐ ".chars().count() + 15;
    assert!(
        addition_line
            .style_spans
            .iter()
            .any(|span| span.start >= syntax_start && span.rendition.foreground.is_some()),
        "{addition_line:?}"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies that a provider response containing only a final completion marker
/// still leaves an explicit pane-buffer status. This prevents the default
/// non-verbose view from looking silent when the model forgets to include a
/// user-facing `say` action.
#[test]
fn runtime_agent_complete_without_say_reports_visible_completion_status() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-visible-complete","input":"finish silently"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "maap complete response".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "the task is complete".to_string(),

                actions: vec![mez_agent::AgentAction {
                    id: "say-1".to_string(),

                    payload: mez_agent::AgentActionPayload::Say {
                        status: mez_agent::SayStatus::Final,
                        text: "Done.".to_string(),
                        content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        },
    };
    let execution = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Completed);
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(pane_text.contains("mez> Done."), "{pane_text}");
    assert!(
        pane_text.contains("thinking: the task is complete"),
        "{pane_text}"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies that a completed but unparseable bootstrap attempt is still
/// one-shot. Retrying the same hidden wrapper on every tick floods the pane
/// with Mezzanine-owned shell boilerplate without improving context.
#[test]
fn runtime_bootstrap_unparsed_output_does_not_retry_forever() {
    let mut service = test_runtime_service();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_pane_readiness("%1", PaneReadinessState::Busy);
    let marker = "bootstrap-unparsed-marker";
    let turn_id = "bootstrap-%1-unparsed";
    service.running_shell_transactions_mut_for_tests().insert(
        marker.to_string(),
        RunningShellTransactionRef {
            turn_id: turn_id.to_string(),
            kind: RunningShellTransactionKind::Bootstrap,
            pane_id: "%1".to_string(),
            command: "bootstrap".to_string(),
            started_at_unix_ms: 0,
            timeout_ms: None,
            pending_input_payload: None,
            observed_output_bytes: 0,
            observed_output_preview: String::new(),
            observed_output_truncated: false,
        },
    );

    let observed = service
        .observe_agent_shell_transaction_end("%1", marker, turn_id, "agent-%1", "%1", 0)
        .unwrap();

    assert_eq!(observed, 1);
    assert!(!service.pane_bootstrap_is_pending_for_tests("%1"));
    assert!(service.pane_environment_signature("%1").is_none());
    assert_eq!(
        service.pane_readiness_state("%1"),
        PaneReadinessState::Degraded
    );
    assert_eq!(
        service.pane_environment_authority("%1"),
        crate::runtime::processes::RuntimePaneEnvironmentAuthority::Unavailable(
            crate::runtime::processes::RuntimePaneEnvironmentAuthorityUnavailableReason::EnvironmentSignatureMissing,
        )
    );
    service.maybe_bootstrap_ready_panes().unwrap();
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .all(|transaction| transaction.kind != RunningShellTransactionKind::Bootstrap)
    );
    let events = service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(
        events
            .iter()
            .any(|event| event.payload.contains(r#""bootstrap":"unparsed""#)),
        "{events:?}"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies that generated runtime model profiles produce distinct identities
/// when latency preference differs so pane-local overrides for the same
/// provider/model/reasoning tuple do not collapse together.
#[test]
fn runtime_generated_profile_identity_differs_by_latency_preference() {
    let mut service = test_runtime_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\ndefault_provider = \"openai\"\ndefault_model_profile = \"default\"\n\n[providers.openai]\nkind = \"openai\"\nmodels = [\"gpt-5.5\"]\ndefault_model = \"gpt-5.5\"\n\n[model_profiles.default]\nprovider = \"openai\"\nmodel = \"gpt-5.5\"\nreasoning_profile = \"high\"\nlatency_preference = \"default\"\n"
                .to_string(),
        }])
        .unwrap();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.cache_provider_model_catalog_for_tests(
        "openai",
        vec![mez_agent::ProviderModelInfo {
            id: "gpt-5.5".to_string(),
            display_name: None,
            reasoning_levels: Some(vec!["high".to_string()]),
            context_window_tokens: Some(1_050_000),
            max_input_tokens: None,
            max_output_tokens: None,
            capabilities: None,
        }],
        vec!["high".to_string()],
    );

    let default_outcome = service
        .execute_agent_shell_latency_command("%1", "/latency default")
        .unwrap();
    let default_text = match default_outcome {
        super::AgentShellCommandOutcome::Mutated { body, .. } => body,
        other => panic!("expected Mutated outcome, got {other:?}"),
    };
    assert!(default_text.contains("latency_preference=default"));

    let slow_outcome = service
        .execute_agent_shell_latency_command("%1", "/latency slow")
        .unwrap();
    let slow_text = match slow_outcome {
        super::AgentShellCommandOutcome::Mutated { body, .. } => body,
        other => panic!("expected Mutated outcome, got {other:?}"),
    };
    assert!(slow_text.contains("latency_preference=slow"));

    let (_name, profile) = service
        .active_model_profile_for_pane("%1", "agent-%1", None)
        .unwrap();
    assert_eq!(
        profile.latency_preference.as_deref(),
        Some("slow"),
        "last applied latency should be slow"
    );
}

/// Verifies active agent shell metadata survives a daemon-style restart for the
/// same Mezzanine session without replaying a prompt or requiring a snapshot.
#[test]
fn runtime_restores_active_agent_session_metadata_for_same_session() {
    let mut service = test_runtime_service();
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-active-restore"));
    let cwd = temp_root("runtime-agent-active-restore-cwd");
    fs::create_dir_all(&cwd).unwrap();
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "saved".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-old".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "saved restart context".to_string(),
        })
        .unwrap();
    transcript_store
        .append_prompt_history("saved", "remember this")
        .unwrap();
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .capture_agent_session_allowed_actions_for_pane("%1")
        .expect("active test session should capture its action catalog");
    service.set_pane_current_working_directory("%1".to_string(), cwd.clone());
    service
        .ensure_runtime_message_identity("agent-%1", None, "agent", &[], 0)
        .expect("initial runtime identity should capture the project membership");

    let resumed = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"restore-resume","method":"agent/shell/command","params":{"idempotency_key":"restore-resume","input":"/resume saved"}}"#,
        &primary,
    );
    assert!(resumed.contains("conversation_id=saved"), "{resumed}");
    let saved_token_usage_key = mez_agent::ModelTokenUsageKey::new("openai", "gpt-6-sol");
    let saved_token_usage = mez_agent::ModelTokenUsage {
        input_tokens: 321,
        output_tokens: 45,
        reasoning_tokens: 12,
        cached_input_tokens: Some(123),
        cache_write_input_tokens: None,
    };
    service.record_agent_provider_token_usage("%1", saved_token_usage);
    let routing = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"restore-routing","method":"agent/shell/command","params":{"idempotency_key":"restore-routing","input":"/routing on"}}"#,
        &primary,
    );
    assert!(routing.contains("enabled=true"), "{routing}");
    let approval = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"restore-approval","method":"agent/shell/command","params":{"idempotency_key":"restore-approval","input":"/approval full-access"}}"#,
        &primary,
    );
    assert!(approval.contains("requested=full-access"), "{approval}");
    service.set_pane_permission_preset_override("%1", Some(mez_agent::PermissionPreset::Auto));
    let personality = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"restore-personality","method":"agent/shell/command","params":{"idempotency_key":"restore-personality","input":"/personality concise"}}"#,
        &primary,
    );
    assert!(personality.contains("style=concise"), "{personality}");
    let log_level = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"restore-log-level","method":"agent/shell/command","params":{"idempotency_key":"restore-log-level","input":"/log-level trace"}}"#,
        &primary,
    );
    assert!(log_level.contains("now trace"), "{log_level}");
    let directive = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"restore-directive","method":"agent/shell/command","params":{"idempotency_key":"restore-directive","input":"/directive Prefer focused tests."}}"#,
        &primary,
    );
    assert!(directive.contains("Prefer focused tests."), "{directive}");
    let later_cwd = temp_root("runtime-agent-active-restore-later-cwd");
    fs::create_dir_all(&later_cwd).unwrap();
    service.set_pane_current_working_directory("%1".to_string(), later_cwd.clone());
    service.checkpoint_agent_session_metadata().unwrap();
    let saved_metadata = transcript_store
        .load_agent_session_metadata(service.session().id.as_str())
        .unwrap();
    assert_eq!(saved_metadata.len(), 1);
    let saved_allowed_actions = saved_metadata[0]
        .allowed_actions
        .clone()
        .expect("active agent checkpoint should retain its captured action catalog");
    assert_eq!(
        saved_metadata[0].working_directory.as_deref(),
        Some(later_cwd.to_string_lossy().as_ref())
    );
    assert_eq!(
        saved_metadata[0].project_root.as_deref(),
        Some(cwd.to_string_lossy().as_ref()),
        "checkpoint must retain the root captured when the conversation identity was established"
    );
    assert_eq!(saved_metadata[0].token_usage, saved_token_usage);
    assert_eq!(
        saved_metadata[0]
            .token_usage_by_model
            .get(&saved_token_usage_key),
        Some(&saved_token_usage)
    );
    assert_eq!(saved_metadata[0].routing_enabled, Some(true));
    assert_eq!(saved_metadata[0].approval_policy, None);
    assert_eq!(
        saved_metadata[0].pane_permission_preset_override.as_deref(),
        Some("auto")
    );
    assert_eq!(
        saved_metadata[0].pane_approval_policy_override.as_deref(),
        Some("full-access")
    );

    let mut restored = test_runtime_service();
    restored.session.id = service.session().id.clone();
    restored.set_agent_enabled_actions(mez_agent::AllowedActionSet::say_only());
    restored.set_agent_transcript_store(transcript_store.clone());
    let restored_count = restored
        .restore_agent_sessions_from_transcript_store()
        .unwrap();

    let restored_session = restored.agent_shell_store().get("%1").unwrap();
    assert_eq!(restored_count, 1);
    assert_eq!(restored_session.session_id, "saved");
    assert_eq!(restored_session.visibility, AgentShellVisibility::Visible);
    assert_eq!(restored_session.transcript_entries, 1);
    assert_eq!(restored_session.log_level, AgentLogLevel::Trace);
    assert_eq!(
        restored_session.allowed_actions.as_ref(),
        Some(&saved_allowed_actions),
        "checkpoint restoration must retain the session catalog despite live configuration changes"
    );
    assert_eq!(
        restored
            .agent_token_usage_for_conversation("saved")
            .get(&saved_token_usage_key)
            .copied(),
        Some(saved_token_usage)
    );
    assert_eq!(restored.agent_routing_override("%1"), Some(true));
    assert_eq!(
        restored.permission_policy().approval_policy,
        ApprovalPolicy::Ask
    );
    assert_eq!(
        restored.permission_policy().preset,
        mez_agent::PermissionPreset::ReadOnly
    );
    assert_eq!(
        restored.permission_policy_for_pane("%1").approval_policy,
        ApprovalPolicy::FullAccess
    );
    assert_eq!(
        restored.permission_policy_for_pane("%1").preset,
        mez_agent::PermissionPreset::Auto
    );
    assert_eq!(
        restored.pane_current_working_directory("%1").as_deref(),
        Some(later_cwd.as_path())
    );
    assert_eq!(restored.agent_response_style("%1"), Some("concise"));
    assert_eq!(
        restored_session.directive.as_deref(),
        Some("Prefer focused tests.")
    );
    assert_eq!(
        restored
            .agent_prompt_inputs_for_tests()
            .get("%1")
            .unwrap()
            .prompt
            .buffer
            .history(),
        &[
            String::from("remember this"),
            String::from("/resume saved"),
            String::from("/routing on"),
            String::from("/approval full-access"),
            String::from("/personality concise"),
            String::from("/log-level trace"),
            String::from("/directive Prefer focused tests."),
        ]
    );
    let first_projection = restored
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        first_projection.contains("saved restart context"),
        "{first_projection}"
    );
    assert_eq!(
        first_projection.matches("saved restart context").count(),
        1,
        "{first_projection}"
    );

    let repeated_count = restored
        .restore_agent_sessions_from_transcript_store()
        .unwrap();
    assert_eq!(repeated_count, 1);
    let repeated_projection = restored
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(
        repeated_projection.matches("saved restart context").count(),
        1,
        "{repeated_projection}"
    );
    let context = restored
        .agent_context_for_pane_prompt("%1", "continue", 0)
        .unwrap();
    assert!(context.blocks().iter().any(|block| {
        block.source == mez_agent::ContextSourceKind::TranscriptUser
            && block.content.contains("saved restart context")
    }));
    let new_primary = restored
        .attach_primary("first-after-restore", true, Size::new(80, 24).unwrap(), 121)
        .unwrap();
    let report = restored
        .apply_attached_terminal_step_plan(
            &new_primary,
            &crate::runtime::AttachedTerminalClientStepPlan {
                actions: vec![crate::runtime::TerminalClientLoopAction::ForwardToPane(
                    b"remember\x12".to_vec(),
                )],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    assert_eq!(report.forwarded_bytes, 0);
    assert_eq!(
        restored.agent_prompt_inputs_for_tests()["%1"]
            .prompt
            .buffer
            .line(),
        "remember this"
    );
    let live = restored.agent_shell_store().get("%1").unwrap();
    assert_eq!(live.session_id, "saved");
    assert_eq!(live.visibility, AgentShellVisibility::Visible);
    let _ = fs::remove_dir_all(cwd);
    let _ = fs::remove_dir_all(later_cwd);
}

/// Verifies daemon restart rejects a malformed root catalog before it can
/// hydrate an active pane session or install an invalid action surface.
///
/// Legacy roots may have no catalog, but persisted catalog data is authority
/// and must satisfy the durable validation contract before restart uses it.
#[test]
fn runtime_restart_rejects_malformed_persisted_root_action_catalog() {
    let transcript_store =
        AgentTranscriptStore::new(temp_root("restart-invalid-root-action-catalog"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .capture_agent_session_allowed_actions_for_pane("%1")
        .unwrap();
    service.checkpoint_agent_session_metadata().unwrap();
    fs::write(
        transcript_store
            .presentation_path(&conversation_id)
            .unwrap()
            .with_file_name("metadata.json"),
        br#"{"version":2,"conversation_kind":"root","allowed_actions":{"actions":[]}}"#,
    )
    .unwrap();

    let mut restored = test_runtime_service();
    restored.session.id = service.session().id.clone();
    restored.set_agent_transcript_store(transcript_store);
    let error = restored
        .restore_agent_sessions_from_transcript_store()
        .unwrap_err();

    assert!(
        error.message().contains("persisted action catalog"),
        "{error}"
    );
    assert!(restored.agent_shell_store().get("%1").is_none());
}

/// Verifies daemon restart rejects a terminal child sidecar whose frozen
/// catalog contradicts the lineage by exposing `spawn_agent`.
#[test]
fn runtime_restart_rejects_terminal_subagent_with_spawn_catalog() {
    let transcript_store = AgentTranscriptStore::new(temp_root("restart-terminal-spawn"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: conversation_id.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-terminal-spawn".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "restart terminal child".to_string(),
        })
        .unwrap();
    service.checkpoint_agent_session_metadata().unwrap();
    fs::write(
        transcript_store
            .presentation_path(&conversation_id)
            .unwrap()
            .with_file_name("metadata.json"),
        br#"{"version":2,"conversation_kind":"subagent","allowed_actions":{"actions":["Say","SpawnAgent"],"spawn_agent_sizing":{"sizes":[]}},"subagent_lineage":{"parent_agent_id":"agent-%1","root_agent_id":"agent-%1","depth":1,"display_name":"terminal child","terminal":true}}"#,
    )
    .unwrap();

    let mut restored = test_runtime_service();
    restored.session.id = service.session().id.clone();
    restored.set_agent_transcript_store(transcript_store);
    let error = restored
        .restore_agent_sessions_from_transcript_store()
        .unwrap_err();

    assert!(
        error
            .message()
            .contains("terminal subagent conversation metadata cannot contain spawn_agent"),
        "{error}"
    );
    assert!(restored.agent_shell_store().get("%1").is_none());
}

/// Verifies active agent metadata from a different Mezzanine session id does
/// not auto-bind a fresh runtime pane to a stale conversation.
#[test]
fn runtime_does_not_restore_agent_metadata_for_other_sessions() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-other-session"));
    transcript_store
        .save_agent_session_metadata(
            "$foreign",
            &[mez_agent::transcript::AgentSessionMetadata {
                mezzanine_session_id: "$foreign".to_string(),
                pane_id: "%1".to_string(),
                conversation_id: "foreign".to_string(),
                budget_reference: None,
                native_message_incarnation: None,
                persistent_subagent_owned: false,
                primary_display_name: None,
                steering_recovery: Vec::new(),
                prompt_cache_lineage_id: "lineage-foreign".to_string(),
                visibility: "visible".to_string(),
                running_turn_id: None,
                running_turn_kind: None,
                transcript_entries: 1,
                log_level: "normal".to_string(),
                pane_model_profile: None,
                pane_model_profile_selection: None,
                planning_enabled: false,
                response_style: None,
                directive: None,
                routing_enabled: None,
                root_routing_policy: None,
                approval_policy: None,
                pane_permission_preset_override: None,
                pane_approval_policy_override: None,
                working_directory: None,
                project_root: None,
                context_usage: None,
                context_usage_snapshot: None,
                latest_request_usage: None,
                token_usage: Default::default(),
                token_usage_by_model: Default::default(),
                project_token_usage: Vec::new(),
                allowed_actions: None,
            }],
        )
        .unwrap();
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store);

    let restored = service
        .restore_agent_sessions_from_transcript_store()
        .unwrap();

    assert_eq!(restored, 0);
    assert!(service.agent_shell_store().get("%1").is_none());
}

/// Verifies restart hydration creates an independent blank agent surface for
/// a hidden zero-entry conversation instead of leaving the pane without a
/// conversation-bound log until the user reenters agent mode.
#[test]
fn runtime_restart_hydration_creates_blank_surface_for_hidden_empty_session() {
    let mut service = test_runtime_service();
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-empty-restore"));
    let mezzanine_session_id = service.session().id.as_str().to_string();
    transcript_store
        .save_agent_session_metadata(
            &mezzanine_session_id,
            &[mez_agent::transcript::AgentSessionMetadata {
                mezzanine_session_id: mezzanine_session_id.clone(),
                pane_id: "%1".to_string(),
                conversation_id: "empty-restored".to_string(),
                budget_reference: None,
                native_message_incarnation: None,
                persistent_subagent_owned: false,
                primary_display_name: None,
                steering_recovery: Vec::new(),
                prompt_cache_lineage_id: "lineage-empty-restored".to_string(),
                visibility: "hidden".to_string(),
                running_turn_id: None,
                running_turn_kind: None,
                transcript_entries: 0,
                log_level: "normal".to_string(),
                pane_model_profile: None,
                pane_model_profile_selection: None,
                planning_enabled: false,
                response_style: None,
                directive: None,
                routing_enabled: None,
                root_routing_policy: None,
                approval_policy: None,
                pane_permission_preset_override: None,
                pane_approval_policy_override: None,
                working_directory: None,
                project_root: None,
                token_usage: Default::default(),
                token_usage_by_model: Default::default(),
                project_token_usage: Vec::new(),
                context_usage: None,
                context_usage_snapshot: None,
                latest_request_usage: None,
                allowed_actions: None,
            }],
        )
        .unwrap();
    service.set_agent_transcript_store(transcript_store);
    let mut process_screen = TerminalScreen::new(Size::new(80, 24).unwrap(), 120).unwrap();
    process_screen.feed(b"process surface remains visible");
    service.set_process_pane_screen("%1", process_screen);

    let restored = service
        .restore_agent_sessions_from_transcript_store()
        .unwrap();

    assert_eq!(restored, 1);
    let session = service.agent_shell_store().get("%1").unwrap();
    assert_eq!(session.session_id, "empty-restored");
    assert_eq!(session.visibility, AgentShellVisibility::Hidden);
    let agent_state = service.agent_pane_screen_state("%1").unwrap();
    assert_eq!(agent_state.conversation_id(), "empty-restored");
    assert!(
        agent_state
            .screen()
            .normal_content_lines()
            .iter()
            .all(|line| line.trim().is_empty())
    );
    let process_text = service
        .presented_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(process_text.contains("process surface remains visible"));
}

/// Verifies a malformed durable presentation cannot leave a partially rebound
/// restart session, replacement screen, transcript reference, or working
/// directory and published identity when corrupt target objective metadata
/// rejects hydration.
#[test]
fn runtime_restart_objective_metadata_failure_restores_prior_pane_state() {
    let mut service = test_runtime_service();
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-restore-rollback"));
    let mezzanine_session_id = service.session().id.as_str().to_string();
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "restore-target".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-restore-target".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "target restart context".to_string(),
        })
        .unwrap();
    transcript_store
        .append_presentation(&crate::storage::transcript::AgentPresentationEntry {
            presentation: None,
            conversation_id: "restore-target".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            pane_id: "%1".to_string(),
            turn_id: None,
            terminal_width: 80,
            style_names: vec!["assistant".to_string()],
            display_lines: vec!["target restart projection".to_string()],
            copy_lines: vec!["target restart projection".to_string()],
            ansi_text: None,
            source_text: None,
            source_content_type: None,
        })
        .unwrap();
    transcript_store
        .save_agent_session_metadata(
            &mezzanine_session_id,
            &[mez_agent::transcript::AgentSessionMetadata {
                mezzanine_session_id: mezzanine_session_id.clone(),
                pane_id: "%1".to_string(),
                conversation_id: "restore-target".to_string(),
                budget_reference: None,
                native_message_incarnation: None,
                persistent_subagent_owned: false,
                primary_display_name: None,
                steering_recovery: Vec::new(),
                prompt_cache_lineage_id: "lineage-restore-target".to_string(),
                visibility: "visible".to_string(),
                running_turn_id: Some("turn-restore-target".to_string()),
                running_turn_kind: Some("routed-workflow".to_string()),
                transcript_entries: 1,
                log_level: "normal".to_string(),
                pane_model_profile: Some("target-profile".to_string()),
                pane_model_profile_selection: None,
                planning_enabled: true,
                response_style: Some("concise".to_string()),
                directive: Some("target directive".to_string()),
                routing_enabled: Some(true),
                root_routing_policy: Some("in-place".to_string()),
                approval_policy: None,
                pane_permission_preset_override: Some("auto".to_string()),
                pane_approval_policy_override: Some("full-access".to_string()),
                working_directory: Some("/target/restore/directory".to_string()),
                project_root: None,
                token_usage: Default::default(),
                token_usage_by_model: Default::default(),
                project_token_usage: Vec::new(),
                context_usage: None,
                context_usage_snapshot: None,
                latest_request_usage: None,
                allowed_actions: None,
            }],
        )
        .unwrap();
    let metadata_path = transcript_store
        .presentation_path("restore-target")
        .unwrap()
        .with_file_name("metadata.json");
    fs::write(metadata_path, b"not valid metadata\n").unwrap();
    service.set_agent_transcript_store(transcript_store.clone());
    let prior_session = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .clone();
    transcript_store
        .save_user_objective(&prior_session.session_id, Some("Keep prior MMP binding"))
        .unwrap();
    service
        .sync_runtime_agent_objective_for_conversation("%1", &prior_session.session_id)
        .unwrap();
    let agent_id = mez_core::ids::AgentId::opaque("agent-%1".to_string()).unwrap();
    let mut prior_screen = TerminalScreen::new(Size::new(80, 24).unwrap(), 120).unwrap();
    prior_screen.feed(b"prior restart projection");
    service.set_agent_pane_screen("%1", &prior_session.session_id, prior_screen);
    service
        .record_pane_transcript_ref("%1", "transcript:%1:prior")
        .unwrap();
    let prior_directory = temp_root("runtime-agent-restore-prior-directory");
    service.set_pane_current_working_directory("%1", prior_directory.clone());
    let screen_before = service.agent_pane_screen("%1").unwrap().clone();
    let refs_before = service.persistence.pane_transcript_refs("%1");

    let error = service
        .restore_agent_sessions_from_transcript_store()
        .unwrap_err();

    assert!(
        error
            .message()
            .contains("conversation metadata decode failed"),
        "{error}"
    );
    assert_eq!(service.agent_shell_store().get("%1"), Some(&prior_session));
    assert_eq!(
        service
            .message_service()
            .registered_identity(&agent_id)
            .and_then(|identity| identity.objective.as_deref()),
        Some("Keep prior MMP binding"),
        "failed hydration must retain the MMP identity for the restored prior binding"
    );
    assert_eq!(service.agent_pane_screen("%1"), Some(&screen_before));
    assert_eq!(service.persistence.pane_transcript_refs("%1"), refs_before);
    assert_eq!(
        service.pane_current_working_directory("%1").as_deref(),
        Some(prior_directory.as_path())
    );
    assert!(
        !service
            .integration
            .model_profile_overrides()
            .pane_profiles
            .contains_key("%1")
    );
    assert!(!service.agent_planning_enabled("%1"));
    assert_eq!(service.agent_response_style("%1"), None);
    assert_eq!(service.agent_routing_override("%1"), None);
    assert_eq!(service.agent_root_routing_policy_override("%1"), None);
    assert_eq!(service.integration.pane_permission_override("%1"), None);
    assert!(
        transcript_store
            .inspect("restore-target")
            .unwrap()
            .iter()
            .all(|entry| !entry
                .content
                .contains("routed workflow was interrupted by runtime restart")),
        "objective metadata must be validated before restore appends interruption diagnostics"
    );
}

/// Verifies crash-recovered active metadata never resumes a previously running
/// turn automatically; it restores the conversation and records the turn as
/// interrupted so retry requires a fresh user action. An independent native
/// writer descriptor must remain excluded until the coherent replay pair is
/// adopted; diagnostic appends must subsequently acquire the lane without a
/// recursive-lock hang. Repeated restore preserves the frontier and records
/// exactly one interruption diagnostic. A real intervening writer after lease
/// release also prevents predicted append cardinality from faking a frontier.
#[test]
fn runtime_restored_agent_metadata_marks_running_turn_interrupted() {
    check_restored_running_turn_interruption(false);
}

/// A complete row larger than the bounded context preview must survive actual
/// startup restoration and the subsequent routed interruption diagnostic append.
/// The restored frontier, immutable prefix, lease release, and repeated restore
/// are checked through the same runtime path as the ordinary-record control.
#[test]
fn runtime_restored_large_transcript_appends_interruption_without_replay() {
    check_restored_running_turn_interruption(true);
}

/// Exercises restart adoption and diagnostic publication with an optional large
/// durable prefix. Generated stores contain no provider or native action work.
fn check_restored_running_turn_interruption(large_record: bool) {
    let mut service = test_runtime_service();
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-active-interrupted"));
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let original = large_record.then(|| TranscriptEntry {
        conversation_id: conversation_id.clone(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::Assistant,
        turn_id: "completed-before-restart".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "large complete durable source\n".repeat(120_000),
    });
    if let Some(row) = &original {
        transcript_store.append(row).unwrap();
        service
            .agent_shell_store_mut()
            .record_transcript_append("%1", std::slice::from_ref(row))
            .unwrap();
    }
    service
        .start_agent_turn(mez_agent::AgentTurnRecord {
            turn_id: "turn-running-restore".to_string(),
            conversation_id: "conversation-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            trigger: mez_agent::AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 200,
            deadline_at_unix_millis: 0,
            policy_profile: "runtime".to_string(),
            model_profile: "default".to_string(),
            parent_turn_id: None,
            cooperation_mode: None,
            state: AgentTurnState::Queued,

            initial_capability: None,
        })
        .unwrap();
    assert_eq!(
        transcript_store
            .load_agent_session_metadata(service.session().id.as_str())
            .unwrap()[0]
            .running_turn_id
            .as_deref(),
        Some("turn-running-restore")
    );
    let mut routed_metadata = transcript_store
        .load_agent_session_metadata(service.session().id.as_str())
        .unwrap();
    routed_metadata[0].running_turn_kind = Some("routed-workflow".to_string());
    transcript_store
        .save_agent_session_metadata(service.session().id.as_str(), &routed_metadata)
        .unwrap();
    transcript_store
        .append_presentation(&crate::storage::transcript::AgentPresentationEntry {
            presentation: None,
            conversation_id: conversation_id.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            pane_id: "%1".to_string(),
            turn_id: Some("turn-running-restore".to_string()),
            terminal_width: 80,
            style_names: vec!["assistant".to_string()],
            display_lines: vec!["durable restart projection".to_string()],
            copy_lines: vec!["durable restart projection".to_string()],
            ansi_text: None,
            source_text: Some("durable restart projection".to_string()),
            source_content_type: Some(mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string()),
        })
        .unwrap();

    // Probe the real mutation lane immediately before runtime adoption. The
    // routed diagnostic then exercises release before a fresh durable append.
    transcript_store.require_restart_replay_lease_for_tests();
    transcript_store.set_restart_intervening_append_for_tests(TranscriptEntry {
        conversation_id: conversation_id.clone(),
        sequence: if large_record { 2 } else { 1 },
        created_at_unix_seconds: 1,
        role: TranscriptRole::Assistant,
        turn_id: "intervening-restart-writer".into(),
        agent_id: "agent-%other".into(),
        pane_id: "%other".into(),
        content: if large_record {
            "large complete row immediately before diagnostic allocation\n".repeat(60_000)
        } else {
            "actual row between replay adoption and diagnostic allocation".into()
        },
    });
    let mut restored = test_runtime_service();
    restored.session.id = service.session().id.clone();
    restored.set_agent_transcript_store(transcript_store.clone());
    let mut process_screen = TerminalScreen::new(Size::new(80, 24).unwrap(), 120).unwrap();
    process_screen.feed(b"process restore seed");
    restored.set_process_pane_screen("%1", process_screen);
    let restored_count = restored
        .restore_agent_sessions_from_transcript_store()
        .unwrap();

    let restored_session = restored.agent_shell_store().get("%1").unwrap();
    let restored_turn = restored
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-running-restore")
        .unwrap();
    assert_eq!(restored_count, 1);
    assert_eq!(restored_session.session_id, conversation_id);
    assert_eq!(restored_session.running_turn_id, None);
    assert_eq!(restored_turn.state, AgentTurnState::Interrupted);
    assert!(restored.pending_agent_provider_tasks().is_empty());
    assert!(!restored.has_active_routed_workflow("turn-running-restore"));
    assert_eq!(
        restored
            .agent_pane_screen_state("%1")
            .unwrap()
            .conversation_id(),
        conversation_id
    );
    let restored_agent_text = restored
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        restored_agent_text.contains("durable restart projection"),
        "{restored_agent_text}"
    );
    assert!(
        restored_agent_text.contains("routed workflow was interrupted"),
        "{restored_agent_text}"
    );
    let restored_process_text = restored
        .process_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(restored_process_text.contains("process restore seed"));
    assert!(!restored_process_text.contains("durable restart projection"));
    assert!(!restored_process_text.contains("routed workflow was interrupted"));
    let restored_metadata = transcript_store
        .load_agent_session_metadata(restored.session().id.as_str())
        .unwrap();
    assert_eq!(restored_metadata[0].running_turn_id, None);
    assert_eq!(restored_metadata[0].running_turn_kind, None);
    let durable = transcript_store.inspect(&conversation_id).unwrap();
    assert_eq!(durable.len(), if large_record { 3 } else { 2 });
    assert_eq!(
        durable.iter().map(|row| row.sequence).collect::<Vec<_>>(),
        if large_record {
            vec![1, 2, 3]
        } else {
            vec![1, 2]
        }
    );
    if let Some(original) = &original {
        assert_eq!(
            &durable[0], original,
            "startup must preserve the large source"
        );
    }
    if large_record {
        assert!(durable[1].content.len() > 3 * 1024 * 1024);
        assert_eq!(durable[1].turn_id, "intervening-restart-writer");
        assert_eq!(durable[2].role, TranscriptRole::System);
    }
    let restart_diagnostics = transcript_store
        .inspect(&conversation_id)
        .unwrap()
        .into_iter()
        .filter(|entry| {
            entry.role == mez_agent::transcript::TranscriptRole::System
                && entry
                    .content
                    .contains("routed workflow was interrupted by runtime restart")
        })
        .count();
    assert_eq!(restart_diagnostics, 1);
    let initial_position = restored.agent_shell_store().get("%1").unwrap().clone();
    assert_eq!(
        initial_position.transcript_high_water,
        transcript_store
            .validate_restored_transcript(&conversation_id)
            .unwrap()
    );

    let repeated_count = restored
        .restore_agent_sessions_from_transcript_store()
        .unwrap();
    assert_eq!(repeated_count, 1);
    let repeated_agent_text = restored
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(
        repeated_agent_text
            .matches("routed workflow was interrupted")
            .count(),
        1,
        "{repeated_agent_text}"
    );
    let repeated_diagnostics = transcript_store
        .inspect(&conversation_id)
        .unwrap()
        .into_iter()
        .filter(|entry| {
            entry.role == mez_agent::transcript::TranscriptRole::System
                && entry
                    .content
                    .contains("routed workflow was interrupted by runtime restart")
        })
        .count();
    assert_eq!(repeated_diagnostics, 1);
    let repeated_position = restored.agent_shell_store().get("%1").unwrap();
    assert_eq!(
        repeated_position.transcript_high_water,
        initial_position.transcript_high_water
    );
    assert_eq!(
        repeated_position.transcript_entries,
        initial_position.transcript_entries
    );
}

/// Verifies runtime event fanout batches all ready event notifications for one
/// connection into a single sink write while still advancing the per-connection
/// delivery cursor for each visible event.
///
/// High-volume event streams can otherwise perform one write per event per
/// connection, so this regression protects the fanout path from regressing to
/// O(events × clients) write calls when a bounded replay batch is ready.
#[test]
fn runtime_event_fanout_batches_frames_per_connection() {
    struct RecordingEventSink {
        frames: Vec<(String, Vec<u8>)>,
    }

    impl crate::runtime::RuntimeEventFanoutSink for RecordingEventSink {
        fn send_frame(&mut self, connection_id: &str, frame: &[u8]) -> crate::Result<()> {
            self.frames
                .push((connection_id.to_string(), frame.to_vec()));
            Ok(())
        }
    }

    let mut event_log = crate::protocol::event::EventLog::new(8, 1024).unwrap();
    event_log
        .append(
            crate::protocol::event::EventKind::Diagnostic,
            Some("session".to_string()),
            crate::protocol::event::EventVisibility::SessionView,
            r#"{"message":"first"}"#,
        )
        .unwrap();
    event_log
        .append(
            crate::protocol::event::EventKind::Diagnostic,
            Some("session".to_string()),
            crate::protocol::event::EventVisibility::SessionView,
            r#"{"message":"second"}"#,
        )
        .unwrap();

    let mut connections = crate::runtime::RuntimeEventConnectionTable::default();
    connections
        .attach(
            "event-connection",
            crate::protocol::event::EventAudience::AllPrimaries,
            true,
            0,
        )
        .unwrap();
    let wakeups = connections.wakeups(Some(&event_log), 10);

    let mut sink = RecordingEventSink { frames: Vec::new() };
    let delivered =
        crate::runtime::flush_runtime_event_wakeups(&mut connections, &wakeups, &mut sink).unwrap();

    assert_eq!(delivered, 2);
    assert_eq!(sink.frames.len(), 1);
    assert_eq!(sink.frames[0].0, "event-connection");
    let batched = String::from_utf8(sink.frames[0].1.clone()).unwrap();
    assert!(batched.contains(r#""message":"first""#), "{batched}");
    assert!(batched.contains(r#""message":"second""#), "{batched}");
    assert!(connections.wakeups(Some(&event_log), 10).is_empty());
}

/// Pane settlement that an already-claimed pane worker owns stays admissible
/// after the lifecycle stops accepting new work.
///
/// The acknowledgement refreshes its owning shell transaction, a write failure
/// still fails that transaction through the existing diagnostic path, and new
/// pane input keeps the lifecycle refusal. This is settlement of owned work,
/// never a relaxation of new-work admission.
#[test]
fn stopping_lifecycle_admits_owned_pane_settlement_without_dropping_accounting() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    service.running_shell_transactions_mut_for_tests().insert(
        "marker-settlement".to_string(),
        RunningShellTransactionRef {
            turn_id: "turn-settlement".to_string(),
            kind: RunningShellTransactionKind::Bootstrap,
            pane_id: "%1".to_string(),
            command: "printf settled\n".to_string(),
            started_at_unix_ms: 0,
            timeout_ms: None,
            pending_input_payload: None,
            observed_output_bytes: 0,
            observed_output_preview: String::new(),
            observed_output_truncated: false,
        },
    );
    let transition = service
        .apply_shutdown_transition(crate::runtime::ShutdownEvent {
            reason: "owned settlement admission".to_string(),
            force: false,
            failed: false,
        })
        .unwrap();
    assert!(transition.applied);
    assert_eq!(service.lifecycle_state(), RuntimeLifecycleState::Stopping);

    // The acknowledgement settles into the still-owned transaction instead of
    // being refused or replayed.
    assert!(
        service.apply_pane_input_written_event("%1", 12).unwrap(),
        "an owned acknowledgement must settle while stopping"
    );
    assert_eq!(service.running_shell_transactions_for_tests().len(), 1);

    // A write failure keeps its diagnostic and transaction-settlement path.
    assert!(
        service
            .apply_pane_write_failure_event("%1", "injected write failure")
            .unwrap()
    );
    assert!(
        service.running_shell_transactions_for_tests().is_empty(),
        "a settled write failure must fail its owning transaction"
    );

    // New work keeps the lifecycle refusal: only settlement is admitted.
    let refused = service
        .write_input_to_pane(&primary, Some("%1"), b"new work")
        .unwrap_err();
    assert!(
        refused.message().contains("runtime service is stopping"),
        "new pane input must stay refused while stopping: {refused}"
    );
}

/// An unexpected process exit that arrives while the lifecycle is stopping must
/// still fail the already-owned active shell-backed turn for its exact pane
/// generation instead of stopping on the turn finalizer's live admission gate.
///
/// Nonforced shutdown does not pre-settle active turns, so this exit is their
/// only settlement. The turn is selected from the ledger for a pane the service
/// still owns: it must become failed, its running shell transaction must be
/// cancelled, and the pane must retire without any resurrection.
#[test]
fn stopping_lifecycle_settles_process_exit_for_active_shell_turn() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    let start = service.start_initial_pane_process(None).unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .start_agent_turn(mez_agent::AgentTurnRecord {
            turn_id: "turn-active-exit".to_string(),
            conversation_id: "conversation-active-exit".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            trigger: mez_agent::AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 200,
            deadline_at_unix_millis: 0,
            policy_profile: "default".to_string(),
            model_profile: "default".to_string(),
            parent_turn_id: None,
            cooperation_mode: None,
            state: mez_agent::AgentTurnState::Queued,
            initial_capability: None,
        })
        .unwrap();
    service.running_shell_transactions_mut_for_tests().insert(
        "marker-active-exit".to_string(),
        RunningShellTransactionRef {
            turn_id: "turn-active-exit".to_string(),
            kind: RunningShellTransactionKind::AgentAction {
                action_id: "active-exit-action".to_string(),
            },
            pane_id: "%1".to_string(),
            command: "printf active\n".to_string(),
            started_at_unix_ms: 0,
            timeout_ms: None,
            pending_input_payload: None,
            observed_output_bytes: 0,
            observed_output_preview: String::new(),
            observed_output_truncated: false,
        },
    );

    let transition = service
        .apply_shutdown_transition(crate::runtime::ShutdownEvent {
            reason: "active-turn exit settlement".to_string(),
            force: false,
            failed: false,
        })
        .unwrap();
    assert!(transition.applied);
    assert_eq!(service.lifecycle_state(), RuntimeLifecycleState::Stopping);

    // The backend-failure diagnostic that retire_failed_pane_process queues
    // immediately before its exit also settles while stopping.
    assert!(
        service
            .apply_pane_process_failure_event("%1", "injected backend read failure")
            .unwrap()
    );

    let update = service
        .apply_pane_process_exit_event(
            "%1",
            start.primary_pid,
            mez_mux::process::PaneExitStatus {
                code: Some(0),
                signal: None,
                success: true,
            },
        )
        .unwrap()
        .expect("the current-generation exit must settle while stopping");
    assert_eq!(update.pane_id, "%1");

    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-active-exit")
        .expect("the active turn must remain in the ledger");
    assert_eq!(
        turn.state,
        AgentTurnState::Failed,
        "an unexpected exit must fail the owned turn, not leave it running"
    );
    assert!(
        service.running_shell_transactions_for_tests().is_empty(),
        "the failed turn's running shell transaction must be cancelled"
    );
    assert!(
        service.find_pane_descriptor("%1").is_none(),
        "the exited pane must retire"
    );
}

/// Starts one active shell-backed turn for a pane and returns its identifier.
///
/// The shell session owns this running turn, which is exactly the ownership the
/// pane-exit settlement path must finish.
fn start_active_parent_turn(
    service: &mut RuntimeSessionService,
    pane_id: &str,
    turn_id: &str,
) -> String {
    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume(pane_id)
        .unwrap()
        .session_id
        .clone();
    service
        .start_agent_turn(mez_agent::AgentTurnRecord {
            turn_id: turn_id.to_string(),
            conversation_id,
            agent_id: format!("agent-{pane_id}"),
            pane_id: pane_id.to_string(),
            trigger: mez_agent::AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 200,
            deadline_at_unix_millis: 0,
            policy_profile: "default".to_string(),
            model_profile: "default".to_string(),
            parent_turn_id: None,
            cooperation_mode: None,
            state: mez_agent::AgentTurnState::Queued,
            initial_capability: None,
        })
        .unwrap();
    mark_test_pane_ready(service, pane_id);
    turn_id.to_string()
}

/// Queues one genuinely startable sibling turn through real scheduler admission.
///
/// The pane has a shell session but owns no running turn: only the ledger entry
/// and the scheduler work make it startable, so a green result cannot come from
/// an already-bound shell session.
fn queue_ready_scheduled_turn(
    service: &mut RuntimeSessionService,
    pane_id: &str,
    turn_id: &str,
) -> String {
    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume(pane_id)
        .unwrap()
        .session_id
        .clone();
    service
        .agent_turn_ledger_mut()
        .queue_turn(mez_agent::AgentTurnRecord {
            turn_id: turn_id.to_string(),
            conversation_id: conversation_id.clone(),
            agent_id: format!("agent-{pane_id}"),
            pane_id: pane_id.to_string(),
            trigger: mez_agent::AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 200,
            deadline_at_unix_millis: 0,
            policy_profile: "default".to_string(),
            model_profile: "default".to_string(),
            parent_turn_id: None,
            cooperation_mode: None,
            state: mez_agent::AgentTurnState::Queued,
            initial_capability: None,
        })
        .unwrap();
    service
        .agent_scheduler_mut()
        .enqueue(ScheduledWork {
            turn_id: turn_id.to_string(),
            conversation_id,
            agent_id: format!("agent-{pane_id}"),
            pane_id: Some(pane_id.to_string()),
            kind: ScheduledWorkKind::ShellCapable,
        })
        .unwrap();
    mark_test_pane_ready(service, pane_id);
    turn_id.to_string()
}

/// Reports whether the scheduler still owns one queued turn.
fn scheduler_owns_queued_turn(service: &RuntimeSessionService, turn_id: &str) -> bool {
    service
        .agent_scheduler()
        .queued_turns()
        .any(|work| work.turn_id == turn_id)
}

/// Returns the retained ledger state for one turn.
fn ledger_turn_state(service: &RuntimeSessionService, turn_id: &str) -> AgentTurnState {
    service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .map(|turn| turn.state)
        .expect("queued turn must remain in the ledger")
}

/// Control: a ready queued sibling turn is genuinely startable while running.
/// Without this, the stopping case below could pass vacuously.
#[test]
fn running_lifecycle_starts_ready_queued_sibling_turn() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(Some("cat")).unwrap();
    service
        .split_pane_with_process(&primary, SplitDirection::Vertical, Some("cat"))
        .unwrap();
    queue_ready_scheduled_turn(&mut service, "%2", "turn-sibling");
    assert!(
        scheduler_owns_queued_turn(&service, "turn-sibling"),
        "the scheduler must own the queued sibling before the control runs"
    );
    assert_eq!(
        ledger_turn_state(&service, "turn-sibling"),
        AgentTurnState::Queued
    );
    assert!(
        service
            .agent_shell_store()
            .get("%2")
            .and_then(|session| session.running_turn_id.as_deref())
            .is_none(),
        "the sibling shell session must not own a running turn yet"
    );

    let started = service.start_ready_agent_turns().unwrap();
    assert_eq!(
        started, 1,
        "the ready sibling must be startable while running"
    );
    assert_eq!(
        ledger_turn_state(&service, "turn-sibling"),
        AgentTurnState::Running
    );
}

/// Scheduler admission is new work: settling a parent exit during stopping must
/// fail the owned parent turn without starting a ready queued sibling turn.
#[test]
fn stopping_exit_settlement_does_not_start_ready_queued_sibling_turn() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 24).unwrap(), 120)
        .unwrap();
    let start = service.start_initial_pane_process(Some("cat")).unwrap();
    service
        .split_pane_with_process(&primary, SplitDirection::Vertical, Some("cat"))
        .unwrap();
    start_active_parent_turn(&mut service, "%1", "turn-parent");
    queue_ready_scheduled_turn(&mut service, "%2", "turn-sibling");
    assert!(
        scheduler_owns_queued_turn(&service, "turn-sibling"),
        "the scheduler must own the ready sibling before shutdown"
    );
    assert_eq!(
        ledger_turn_state(&service, "turn-sibling"),
        AgentTurnState::Queued
    );
    assert!(
        service
            .agent_shell_store()
            .get("%2")
            .and_then(|session| session.running_turn_id.as_deref())
            .is_none(),
        "the sibling shell session must not own a running turn before shutdown"
    );

    let transition = service
        .apply_shutdown_transition(crate::runtime::ShutdownEvent {
            reason: "stopping scheduler admission".to_string(),
            force: false,
            failed: false,
        })
        .unwrap();
    assert!(transition.applied);
    assert_eq!(service.lifecycle_state(), RuntimeLifecycleState::Stopping);

    let update = service
        .apply_pane_process_exit_event(
            "%1",
            start.primary_pid,
            mez_mux::process::PaneExitStatus {
                code: Some(0),
                signal: None,
                success: true,
            },
        )
        .unwrap()
        .expect("the owned parent exit must settle while stopping");
    assert_eq!(update.pane_id, "%1");
    assert_eq!(
        ledger_turn_state(&service, "turn-parent"),
        AgentTurnState::Failed
    );
    assert_eq!(
        ledger_turn_state(&service, "turn-sibling"),
        AgentTurnState::Queued,
        "stopping settlement must not start a ready sibling turn"
    );
    assert!(
        scheduler_owns_queued_turn(&service, "turn-sibling"),
        "settlement must preserve sibling scheduler custody instead of cancelling it"
    );
    assert!(
        service
            .agent_shell_store()
            .get("%2")
            .and_then(|session| session.running_turn_id.as_deref())
            .is_none(),
        "the sibling pane must not acquire a running turn"
    );
}
