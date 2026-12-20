//! Runtime tests for events execution behavior.

use super::*;

/// Verifies action execution rows keep secondary count metadata visually quiet.
///
/// Multi-target action previews need to tell users there are additional
/// targets without letting that bookkeeping compete with the action verb or
/// the primary path argument.
#[test]
fn runtime_multi_target_action_line_mutes_secondary_count() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let action = mez_agent::AgentAction {
        id: "patch-many".to_string(),

        payload: mez_agent::AgentActionPayload::ApplyPatch {
            patch: concat!(
                "*** Begin Patch\n",
                "*** Update File: src/runtime/render.rs\n",
                "@@\n-old\n+new\n",
                "*** Update File: src/agent/maap.rs\n",
                "@@\n-old\n+new\n",
                "*** Update File: src/terminal/screen.rs\n",
                "@@\n-old\n+new\n",
                "*** End Patch"
            )
            .to_string(),
            strip: None,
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
    let action_line = styled_lines
        .iter()
        .find(|line| line.text.contains("agent: apply patch:"))
        .unwrap();
    assert!(
        action_line
            .text
            .contains("agent: apply patch: src/agent/maap.rs (+2 more)"),
        "{action_line:?}"
    );
    let theme = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap()
        .ui_theme;
    let metadata_column = display_column_for_fragment(&action_line.text, "(+2 more)");
    let metadata_rendition = styled_line_rendition_at(action_line, metadata_column);
    assert_eq!(
        metadata_rendition.foreground,
        Some(theme.colors.agent_transcript_status.foreground)
    );
    assert!(metadata_rendition.dim);
}

/// Verifies `/loop --limit` rejects a non-positive per-command loop limit.
///
/// A zero iteration budget would prevent `/loop` from running even the first
/// work turn, so the command must fail validation before mutating pane loop
/// state.
#[test]
fn runtime_agent_loop_limit_option_rejects_zero() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-loop-limit-zero"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store);
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(80, 24).unwrap(), 100).unwrap(),
    );
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let error = service
        .execute_agent_shell_loop_command("%1", "/loop --limit 0 review this document")
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("/loop --limit requires a positive integer"),
        "{error}"
    );
    assert!(!service.agent_loop_is_active("%1"));
}

/// Verifies a goal-mode `/loop` continues after a patch-free iteration whose
/// model assessment says the semantic goal remains unmet.
///
/// Goal mode exists for workflows with non-patch side effects, so the default
/// patch-free stopping heuristic must not terminate this iteration.
#[test]
fn runtime_agent_loop_goal_unmet_continues_without_apply_patch() {
    let mut service = test_runtime_service();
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
        r#"{"jsonrpc":"2.0","id":"agent-loop-goal","method":"agent/shell/command","params":{"idempotency_key":"agent-loop-goal","input":"/loop --limit 3 --goal 'three checks pass' run checks"}}"#,
        &primary,
    );
    assert!(start.contains(r#""kind":"mutated""#), "{start}");

    let execution = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &RuntimeBatchProvider {
                response: runtime_say_response(
                    "turn-1",
                    "Only two checks pass.\n[loop goal: unmet]",
                    true,
                ),
            },
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Completed);
    assert_eq!(service.agent_loop_state("%1").unwrap().iteration, 2);
    assert_eq!(service.agent_loop_turn("turn-2").unwrap().iteration, 2);
    service.terminate_all_pane_processes().unwrap();
}

/// Drive a provider safety stop through the turn runner and the actual loop
/// settlement owner. Even a purported goal marker in the isolated response
/// cannot turn the stopped request into success or start another iteration.
#[test]
fn runtime_agent_loop_safety_checkpoint_does_not_continue() {
    use std::cell::Cell;

    struct SafetyStopProvider(Cell<usize>);

    impl ModelProvider for SafetyStopProvider {
        fn provider_id(&self) -> &str {
            "runtime-batch"
        }

        fn send_request(
            &self,
            request: &mez_agent::ModelRequest,
        ) -> Result<mez_agent::ModelResponse> {
            let call = self.0.get();
            self.0.set(call + 1);
            match call {
                0 => mez_agent::openai_response::parse_openai_responses_http_body(
                    r#"{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output_text":"discard-this-fixture"}"#,
                    &request.model,
                )
                .map(|_| unreachable!("safety stop must not produce a response"))
                .map_err(Into::into),
                1 => {
                    assert_eq!(request.interaction_kind, mez_agent::ModelInteractionKind::SafetyCheckpoint);
                    assert_eq!(request.messages.len(), 1);
                    assert!(!request.messages[0].content.contains("original-fixture-goal"));
                    let mut response = runtime_say_response(&request.turn_id, "[loop goal: met]", true);
                    response.action_batch = None;
                    Ok(response)
                }
                _ => panic!("safety checkpoint must not retry"),
            }
        }
    }

    let mut service = test_runtime_service();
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
        r#"{"jsonrpc":"2.0","id":"agent-loop-safety","method":"agent/shell/command","params":{"idempotency_key":"agent-loop-safety","input":"/loop --limit 3 --goal 'original-fixture-goal' inspect reports"}}"#,
        &primary,
    );
    assert!(start.contains(r#""kind":"mutated""#), "{start}");
    let provider = SafetyStopProvider(Cell::new(0));
    let execution = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();
    assert_eq!(provider.0.get(), 2);
    assert_eq!(execution.terminal_state, AgentTurnState::Failed);
    assert!(execution.request.messages.provider_safety_stop().is_some());
    assert!(!execution.response.raw_text.contains("discard-this-fixture"));
    assert!(!execution.response.raw_text.contains("[loop goal: met]"));
    assert!(
        execution
            .action_results
            .iter()
            .all(|result| result.action_type == "say")
    );
    assert!(!service.agent_loop_is_active("%1"));
    assert!(service.agent_loop_turn("turn-2").is_none());
    assert!(service.pending_agent_provider_tasks().is_empty());
    service.terminate_all_pane_processes().unwrap();
}

/// A local notice or response-only explanation cannot reopen stopped work.
#[test]
fn runtime_agent_loop_provider_stop_does_not_start_successor() {
    use std::cell::Cell;

    struct StoppedProvider {
        calls: Cell<usize>,
        original: MezError,
        summary: Option<Result<mez_agent::ModelResponse>>,
    }

    impl ModelProvider for StoppedProvider {
        fn provider_id(&self) -> &str {
            "runtime-batch"
        }

        fn send_request(
            &self,
            request: &mez_agent::ModelRequest,
        ) -> Result<mez_agent::ModelResponse> {
            let call = self.calls.get();
            self.calls.set(call + 1);
            match call {
                0 => Err(self.original.clone()),
                1 => {
                    assert_eq!(
                        request.interaction_kind,
                        mez_agent::ModelInteractionKind::FailureSummary
                    );
                    self.summary
                        .clone()
                        .expect("no checkpoint or summary for an untyped safety warning")
                }
                _ => panic!("terminal failure must not retry"),
            }
        }
    }

    let legacy = MezError::invalid_state(
        "OpenAI Responses API returned status 503: This content was flagged for possible cybersecurity risk.",
    ).with_provider_failure_json(r#"{"status_code":503}"#);
    let auth = MezError::invalid_state("fixture credential rejected").with_provider_failure_json(
        r#"{"error":{"type":"authentication_error","code":"invalid_api_key"}}"#,
    );
    let forbidden = MezError::forbidden("fixture access denied");
    let http_denial = MezError::invalid_state("fixture HTTP access denied")
        .with_provider_failure_json(r#"{"status_code":403}"#);
    let summary_safety_stop = MezError::invalid_state("fixture summary stopped")
        .with_provider_failure_json(r#"{"type":"provider_safety_stop","reason":"content_filter"}"#);
    let ordinary = MezError::invalid_state("fixture original request failed");
    let spent = mez_agent::ModelTokenUsage {
        input_tokens: 7,
        output_tokens: 2,
        ..Default::default()
    };
    for (original, summary, fallback_usage, expect_raw_summary_stop) in [
        (legacy, None, None, false),
        (
            http_denial,
            Some(Ok(runtime_say_response("turn-1", "[loop goal: met]", true))),
            None,
            false,
        ),
        (
            forbidden,
            Some(Err(MezError::invalid_state("fixture summary unavailable")
                .with_provider_incurred_usage(spent))),
            Some(spent),
            false,
        ),
        (
            auth.clone(),
            Some(Err(MezError::invalid_state("fixture summary unavailable"))),
            None,
            false,
        ),
        (ordinary.clone(), Some(Err(summary_safety_stop)), None, true),
        (
            ordinary,
            Some(Err(auth.with_provider_incurred_usage(spent))),
            Some(spent),
            false,
        ),
    ] {
        let mut service = test_runtime_service();
        let _primary = service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        service.start_initial_pane_process(None).unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        mark_test_pane_ready(&mut service, "%1");
        service
            .execute_agent_shell_loop_command(
                "%1",
                "/loop --limit 3 --goal 'checks pass' run checks",
            )
            .unwrap();
        let expected_calls = 1 + usize::from(summary.is_some());
        let provider = StoppedProvider {
            calls: Cell::new(0),
            original,
            summary,
        };
        let result = service.execute_agent_turn_with_provider(
            "turn-1",
            &provider,
            runtime_model_profile("runtime-batch", "test"),
        );
        if expected_calls == 1
            || fallback_usage.is_some()
            || provider.summary.as_ref().is_some_and(Result::is_ok)
        {
            let execution = result.unwrap();
            assert_eq!(execution.terminal_state, AgentTurnState::Failed);
            assert_eq!(execution.request.messages.provider_safety_stop(), None);
            assert!(
                execution
                    .request
                    .messages
                    .provider_failure_inhibits_new_work()
            );
            if let Some(usage) = fallback_usage {
                assert_eq!(execution.response.usage, usage);
                assert!(
                    execution
                        .response
                        .raw_text
                        .contains(provider.original.message())
                );
                assert!(execution.action_results.is_empty());
            }
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.message(), provider.original.message());
            assert_eq!(
                error.provider_failure_json(),
                provider.original.provider_failure_json()
            );
            assert_eq!(error.provider_summary_stopped(), expect_raw_summary_stop);
        }
        assert_eq!(provider.calls.get(), expected_calls);
        assert_eq!(
            service.agent_turn_ledger().turn("turn-1").unwrap().state,
            AgentTurnState::Failed
        );
        assert!(!service.agent_loop_is_active("%1"));
        assert!(service.agent_turn_ledger().turn("turn-2").is_none());
        assert!(service.pending_agent_provider_tasks().is_empty());
        service.terminate_all_pane_processes().unwrap();
    }
}

/// Verifies a goal-mode `/loop` keeps its current iteration parked when MAAP
/// `wait` is awaiting peer mail instead of settling into a fresh iteration.
#[test]
fn runtime_agent_loop_peer_wait_does_not_continue_fresh_iteration() {
    let mut service = test_runtime_service();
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
        r#"{"jsonrpc":"2.0","id":"agent-loop-peer-wait","method":"agent/shell/command","params":{"idempotency_key":"agent-loop-peer-wait","input":"/loop --limit 3 --goal 'peer review received' await peer review"}}"#,
        &primary,
    );
    assert!(start.contains(r#""kind":"mutated""#), "{start}");

    let execution = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &RuntimeBatchProvider {
                response: mez_agent::ModelResponse {
                    provider: "runtime-batch".to_string(),
                    model: "test".to_string(),
                    raw_text: "waiting for peer review".to_string(),
                    usage: Default::default(),
                    latest_request_usage: None,
                    quota_usage: Default::default(),
                    action_batch: Some(mez_agent::MaapBatch {
                        rationale: "the peer review is still pending".to_string(),
                        actions: vec![mez_agent::AgentAction {
                            id: "wait-for-peer-review".to_string(),
                            payload: mez_agent::AgentActionPayload::Wait {
                                for_message: None,
                                from_agent: None,
                            },
                        }],
                    }),
                    provider_transcript_events: Vec::new(),
                },
            },
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Running);
    assert_eq!(service.agent_loop_state("%1").unwrap().iteration, 1);
    assert_eq!(service.agent_loop_turn("turn-1").unwrap().iteration, 1);
    assert!(service.agent_loop_turn("turn-2").is_none());
    assert!(
        !service
            .pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .iter()
            .any(|line| line.contains("loop: continuing fresh iteration"))
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a goal-mode `/loop` terminates after a patch-free iteration whose
/// model assessment says the semantic goal is met.
///
/// The exact final marker is controller-owned so incidental prose cannot
/// accidentally terminate a goal loop.
#[test]
fn runtime_agent_loop_goal_met_terminates_without_apply_patch() {
    let mut service = test_runtime_service();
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
        r#"{"jsonrpc":"2.0","id":"agent-loop-goal-met","method":"agent/shell/command","params":{"idempotency_key":"agent-loop-goal-met","input":"/loop --goal 'three checks pass' run checks"}}"#,
        &primary,
    );
    assert!(start.contains(r#""kind":"mutated""#), "{start}");

    let execution = service
        .execute_agent_turn_with_provider(
            "turn-1",
            &RuntimeBatchProvider {
                response: runtime_say_response(
                    "turn-1",
                    "All three checks pass.\n[loop goal: met]",
                    true,
                ),
            },
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Completed);
    assert!(!service.agent_loop_is_active("%1"));
    assert!(service.agent_loop_turn("turn-1").is_none());
    service.terminate_all_pane_processes().unwrap();
}

/// A provider failure must release the predecessor before another iteration
/// starts, including modes that must rebind the pane to a fresh conversation.
#[test]
fn runtime_agent_loop_provider_failure_then_goal_met_in_each_mode() {
    for mode in ["", "--fork ", "--new "] {
        let mut service = test_runtime_service();
        let _primary = service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        service.start_initial_pane_process(None).unwrap();
        let parent = service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap()
            .session_id
            .clone();
        mark_test_pane_ready(&mut service, "%1");
        service
            .execute_agent_shell_loop_command(
                "%1",
                &format!("/loop {mode}--limit 3 --goal 'checks pass' run checks"),
            )
            .unwrap();
        let prior = service.agent_turn_ledger().turn("turn-1").unwrap().clone();
        let profile = service.agent_turn_model_profile("turn-1").unwrap().clone();
        service
            .fail_agent_turn_for_provider_error(
                &prior,
                &profile.provider,
                &profile,
                &MezError::invalid_state("fixture provider unavailable"),
            )
            .unwrap();
        assert_eq!(
            service.agent_turn_ledger().turn("turn-1").unwrap().state,
            AgentTurnState::Failed,
        );
        assert_eq!(service.agent_loop_turn("turn-2").unwrap().iteration, 2);
        let next = service.agent_turn_ledger().turn("turn-2").unwrap();
        assert_eq!(
            next.conversation_id == prior.conversation_id,
            mode.is_empty()
        );
        let done = service
            .execute_agent_turn_with_provider(
                "turn-2",
                &RuntimeBatchProvider {
                    response: runtime_say_response("turn-2", "[loop goal: met]", true),
                },
                runtime_model_profile("runtime-batch", "test"),
            )
            .unwrap();
        assert_eq!(done.terminal_state, AgentTurnState::Completed);
        assert!(!service.agent_loop_is_active("%1"));
        assert!(service.agent_turn_ledger().turn("turn-3").is_none());
        assert_eq!(
            service.agent_shell_store().get("%1").unwrap().session_id,
            parent
        );
        service.terminate_all_pane_processes().unwrap();
    }
}

/// A blocking hook settles the loop without offering the denied work again.
#[test]
fn runtime_agent_loop_hook_block_does_not_start_successor() {
    use crate::integrations::hooks::{HookEvent, HookFailureKind};

    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    let parent = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    mark_test_pane_ready(&mut service, "%1");
    service
        .execute_agent_shell_loop_command("%1", "/loop --new --limit 3 run checks")
        .unwrap();
    let turn = service.agent_turn_ledger().turn("turn-1").unwrap().clone();
    let profile = service.agent_turn_model_profile("turn-1").unwrap().clone();
    service
        .fail_agent_turn_for_hook_block(
            &turn,
            &profile,
            &crate::runtime::RuntimeHookPipelineBlock {
                hook_id: "fixture-deny".to_string(),
                event: HookEvent::AgentTurnStart,
                failure_kind: HookFailureKind::PolicyDenied,
                message: "fixture denied turn start".to_string(),
            },
        )
        .unwrap();

    assert_eq!(
        service.agent_turn_ledger().turn("turn-1").unwrap().state,
        AgentTurnState::Failed,
    );
    assert!(!service.agent_loop_is_active("%1"));
    assert!(service.agent_loop_turn("turn-1").is_none());
    assert!(service.agent_turn_ledger().turn("turn-2").is_none());
    assert_eq!(
        service.agent_shell_store().get("%1").unwrap().session_id,
        parent
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies stopping a `/loop`-owned turn clears the pane loop controller
/// state before the turn finishes interrupted.
///
/// Early stop previously bypassed the normal loop follow-up cleanup, leaving
/// stale `agent_loops_by_pane` and `agent_loop_turns` entries that blocked the
/// next `/loop` command in the same pane.
#[test]
fn runtime_agent_loop_stop_clears_interrupted_loop_state() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-loop-stop"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(80, 24).unwrap(), 100).unwrap(),
    );
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let old_session = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    transcript_store
        .append(&TranscriptEntry {
            conversation_id: old_session.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "parent-turn".to_string(),
            agent_id: "agent".to_string(),
            pane_id: "%1".to_string(),
            content: "review this document".to_string(),
        })
        .unwrap();
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();

    let outcome = service
        .execute_agent_shell_loop_command("%1", "/loop --fork review this document")
        .unwrap();

    assert!(matches!(
        outcome,
        crate::runtime::AgentShellCommandOutcome::Mutated { .. }
    ));
    let loop_session = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    assert_ne!(loop_session, old_session);
    assert!(service.agent_loop_is_active("%1"));
    assert!(service.agent_loop_turn("turn-1").is_some());

    let stopped = service.stop_agent_turn_for_pane("%1").unwrap();

    assert_eq!(stopped.turn_id, "turn-1");
    assert!(!service.agent_loop_is_active("%1"));
    assert!(service.agent_loop_turn("turn-1").is_none());
    let session = service.agent_shell_store().get("%1").unwrap();
    assert_eq!(session.session_id, old_session);
    assert!(!session.ephemeral);
    assert!(
        session
            .ephemeral_transcript_source_conversation_id
            .is_none()
    );
    assert_eq!(session.ephemeral_transcript_source_entries, 0);
    assert!(transcript_store.summary(&loop_session).unwrap().is_none());
    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == "turn-1")
            .map(|turn| turn.state),
        Some(AgentTurnState::Interrupted)
    );

    let restarted = service
        .execute_agent_shell_loop_command("%1", "/loop review this document")
        .unwrap();

    assert!(matches!(
        restarted,
        crate::runtime::AgentShellCommandOutcome::Mutated { .. }
    ));
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies corrupt parent objective metadata rejects loop cancellation before
/// it mutates the active loop binding, projection, or MMP identity.
///
/// The interrupted loop remains retryable after a failed restoration preflight:
/// its work turn and controller still exist, the pane stays bound to its
/// ephemeral loop conversation, and peer discovery still identifies that live
/// conversation rather than the un-restored parent.
#[test]
fn runtime_agent_loop_stop_preserves_retryable_state_when_parent_objective_metadata_is_corrupt() {
    let transcript_store =
        AgentTranscriptStore::new(temp_root("runtime-agent-loop-stop-corrupt-objective"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(80, 24).unwrap(), 100).unwrap(),
    );
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let parent_conversation = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    transcript_store
        .save_user_objective(&parent_conversation, Some("Restore this parent objective"))
        .unwrap();

    service
        .execute_agent_shell_loop_command("%1", "/loop --fork review this document")
        .unwrap();
    let loop_conversation = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let agent_id = mez_core::ids::AgentId::opaque("agent-%1".to_string()).unwrap();
    let identity_before = service
        .message_service()
        .registered_identity(&agent_id)
        .cloned()
        .expect("loop work should publish the pane MMP identity");
    assert!(service.agent_loop_is_active("%1"));
    assert!(service.agent_loop_turn("turn-1").is_some());

    fs::write(
        transcript_store
            .root()
            .join(&parent_conversation)
            .join("metadata.json"),
        b"not valid objective metadata\n",
    )
    .unwrap();

    let error = service.stop_agent_turn_for_pane("%1").unwrap_err();

    assert!(
        error
            .to_string()
            .contains("conversation metadata decode failed"),
        "{error}"
    );
    assert!(service.agent_loop_is_active("%1"));
    assert!(service.agent_loop_turn("turn-1").is_some());
    let session = service.agent_shell_store().get("%1").unwrap();
    assert_eq!(session.session_id, loop_conversation);
    assert!(session.ephemeral);
    assert_eq!(
        service.message_service().registered_identity(&agent_id),
        Some(&identity_before),
        "failed restoration must not desynchronize the live pane MMP identity"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies loop-parent restoration consumes the prepared objective instead of
/// reading durable metadata again after it begins to restore the parent binding.
///
/// A second lookup could race a metadata change after preflight and fail after
/// the ephemeral loop state was consumed. This injected second-read failure
/// proves the first prepared value drives restoration, leaving the loop state
/// consumed only after the parent session and its MMP identity are coherent.
#[test]
fn runtime_agent_loop_stop_restores_parent_from_single_prepared_objective_read() {
    let transcript_store =
        AgentTranscriptStore::new(temp_root("runtime-agent-loop-single-objective-read"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(80, 24).unwrap(), 100).unwrap(),
    );
    let parent_conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    transcript_store
        .save_user_objective(
            &parent_conversation,
            Some("Restore prepared objective once"),
        )
        .unwrap();
    service
        .execute_agent_shell_loop_command("%1", "/loop --fork review this document")
        .unwrap();
    transcript_store.fail_second_subsequent_user_objective_read();

    service.stop_agent_turn_for_pane("%1").unwrap();

    assert!(!service.agent_loop_is_active("%1"));
    assert_eq!(
        service.agent_shell_store().get("%1").unwrap().session_id,
        parent_conversation
    );
    let agent_id = mez_core::ids::AgentId::opaque("agent-%1".to_string()).unwrap();
    assert_eq!(
        service
            .message_service()
            .registered_identity(&agent_id)
            .and_then(|identity| identity.objective.as_deref()),
        Some("Restore prepared objective once")
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies that bootstrap parsing uses the hidden transaction capture rather
/// than the visible pane screen. Bootstrap traffic is normally hidden from the
/// terminal buffer, so parsing only screen history leaves the pane marked as
/// bootstrap-pending and causes a tick-time bootstrap loop.
#[test]
fn runtime_bootstrap_completion_uses_hidden_transaction_output_and_clears_pending() {
    let mut service = test_runtime_service();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_pane_readiness("%1", PaneReadinessState::Busy);
    let marker = "bootstrap-marker";
    let turn_id = "bootstrap-%1-test";
    let output = "env\tos\tLinux\n\
env\tarch\tx86_64\n\
env\tkernel_version\t6.8.0-generic\n\
env\thost\tmyhost\n\
env\tuser\tme\n\
env\tshell_path\t/bin/sh\n\
env\tshell_class\tposix-sh\n\
env\tshell_version\t/bin/sh\n\
env\tpath\t/usr/local/bin:/usr/bin:/bin\n\
env\tcwd\t/home/me/project\n\
env\tproject_root\t/home/me/project\n\
env\tgit_repo\t1\n\
bootstrap\tcomplete\t1714500000\n\
tool\tsed\t1\t/usr/bin/sed\tGNU sed 4.9\tcommand -v sed\t0\t/usr/bin/sed --version\t0\t1714500000\n";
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
            observed_output_bytes: output.len(),
            observed_output_preview: output.to_string(),
            observed_output_truncated: false,
        },
    );

    let observed = service
        .observe_agent_shell_transaction_end("%1", marker, turn_id, "agent-%1", "%1", 0)
        .unwrap();

    assert_eq!(observed, 1);
    assert!(
        !service.pane_bootstrap_is_pending_for_tests("%1"),
        "bootstrap pending should be cleared after one completed attempt"
    );
    let signature = service.pane_environment_signature("%1").unwrap();
    assert_eq!(signature.working_directory, "/home/me/project");
    assert_eq!(signature.project_root.as_deref(), Some("/home/me/project"));
    assert!(
        service
            .agent_tool_inventory(signature)
            .is_some_and(|inventory| inventory.sed)
    );
    assert_eq!(
        service.pane_readiness_state("%1"),
        PaneReadinessState::Ready
    );
    service.maybe_bootstrap_ready_panes().unwrap();
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .all(|transaction| transaction.kind != RunningShellTransactionKind::Bootstrap)
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies failure-feedback accounting is per failed action, not per batch.
///
/// A single model response may contain multiple correctable action failures.
/// Each failed action should receive its own bounded retry counter so one bad
/// action does not amortize away another action's correction opportunity.
#[test]
fn runtime_action_failure_retry_budget_is_per_failed_action() {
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
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-per-action-retry","input":"research docs"}}"#,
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
    let first_action = mez_agent::AgentAction {
        id: "fetch-first".to_string(),

        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/first".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let second_action = mez_agent::AgentAction {
        id: "fetch-second".to_string(),

        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/second".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let first_result = mez_agent::ActionResult::failed(
        &turn,
        &first_action,
        ActionStatus::Failed,
        "network_http_error",
        "network request returned HTTP 404 for first source",
    )
    .unwrap();
    let second_result = mez_agent::ActionResult::failed(
        &turn,
        &second_action,
        ActionStatus::Failed,
        "network_http_error",
        "network request returned HTTP 404 for second source",
    )
    .unwrap();
    let mut execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture("turn-1"),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "two failed network fetches".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![first_action, second_action],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![first_result, second_result],
        final_turn: false,
        terminal_state: AgentTurnState::Failed,
    };

    append_test_execution_assistant_context(&mut service, &turn, &execution);
    let queued = service
        .queue_agent_failure_feedback_for_correction(
            &turn,
            &mut execution,
            "network_research_failed_actions",
        )
        .unwrap();

    assert!(queued);
    let mut attempt_values = service
        .agent_failure_feedback_attempts_for_tests()
        .values()
        .copied()
        .collect::<Vec<_>>();
    attempt_values.sort_unstable();
    assert_eq!(attempt_values, vec![1, 1]);
    assert_eq!(execution.terminal_state, AgentTurnState::Running);
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies that intentionally terminal model actions do not use the automatic
/// failure-feedback path. Cancellations and denials represent user or policy
/// boundaries rather than correctable execution evidence, so they must end the
/// turn without queuing another provider request.
#[test]
fn runtime_cancelled_action_does_not_queue_failure_feedback() {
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
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-cancel-no-feedback","input":"stop"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "abort".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![mez_agent::AgentAction {
                    id: "abort-1".to_string(),

                    payload: mez_agent::AgentActionPayload::Abort {
                        reason: "cannot continue".to_string(),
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

    assert_eq!(execution.terminal_state, AgentTurnState::Failed);
    assert!(service.pending_agent_provider_tasks().is_empty());
    assert!(
        service
            .agent_failure_feedback_attempts_for_tests()
            .is_empty()
    );
    assert!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .any(|turn| turn.turn_id == "turn-1" && turn.state == AgentTurnState::Failed)
    );
    service.terminate_all_pane_processes().unwrap();
}
