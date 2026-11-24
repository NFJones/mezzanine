//! Runtime tests for actions patch execution behavior.

use super::*;

/// Verifies mutating semantic actions log a compact execution line and a
/// colored diff in normal agent mode.
///
/// File-change actions run through generated pane shell transactions so they
/// affect the same local, remote, or container shell that the user is operating.
/// Normal mode should still show the resulting change as a readable diff
/// instead of Mezzanine's execution machinery.
#[test]
fn runtime_semantic_mutation_logs_colored_diff_in_normal_mode() {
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
        "target/mez-semantic-mutation-diff-{}-{unique}/note.txt",
        std::process::id()
    );
    let target = PathBuf::from(&target_rel);
    fs::create_dir_all(target.parent().unwrap()).unwrap();

    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-semantic-diff","input":"create a note"}}"#,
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

                actions: vec![mez_agent::AgentAction {
                    id: "patch-1".to_string(),

                    payload: mez_agent::AgentActionPayload::ApplyPatch {
                        patch: format!(
                            "*** Begin Patch\n*** Add File: {target_rel}\n+alpha\n+beta\n*** End Patch"
                        ),
                        strip: None,
                    },
                }],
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
    assert_eq!(execution.action_results[0].status, ActionStatus::Running);
    let action_transaction = service
        .running_shell_transactions_for_tests()
        .values()
        .find(|transaction| {
            matches!(
                transaction.kind,
                RunningShellTransactionKind::AgentAction { ref action_id }
                    if action_id == "patch-1"
            )
        })
        .expect("apply_patch should dispatch through the pane shell");
    let timeout_ms = action_transaction.timeout_ms.unwrap();
    assert_eq!(timeout_ms, 30 * 1000);
    let config = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap();
    let pane_context = config.frame_context.panes.get("%1").unwrap();
    assert_eq!(pane_context.agent_status.as_deref(), Some("executing"));
    assert!(
        pane_context
            .agent_display_lines
            .iter()
            .any(|line| line.starts_with("executing (")),
        "{pane_context:?}"
    );
    let marker = service
        .running_shell_transactions_for_tests()
        .keys()
        .next()
        .cloned()
        .expect("apply_patch transaction should be running");
    let unrelated_owner = crate::runtime::render::RuntimeAgentShellPreviewOwner {
        turn_id: "turn-background".to_string(),
        action_id: "shell-background".to_string(),
        marker: "marker-background".to_string(),
    };
    service
        .update_agent_shell_output_preview(
            "%1",
            unrelated_owner.clone(),
            1,
            &["background output 1".to_string()],
        )
        .unwrap();
    let transaction = service
        .running_shell_transactions_mut_for_tests()
        .get_mut(&marker)
        .unwrap();
    transaction.command = "# __MEZ_APPLY_PATCH_WRITE_PHASE__".to_string();
    let diff = format!(
        "diff -- apply patch\n--- /dev/null\n+++ b/{target_rel}\n@@ -0,0 +1,2 @@\n+alpha\n+beta\n"
    );
    let encoded_path = base64::engine::general_purpose::STANDARD.encode(target_rel.as_bytes());
    let framed_output = format!(
        "{} 0 {encoded_path} {}\n{}{} APPLIED 0 {encoded_path} {}\n",
        mez_agent::semantic_patch_planning::APPLY_PATCH_DIFF_MARKER,
        diff.len(),
        diff,
        mez_agent::semantic_patch_planning::APPLY_PATCH_RESULT_MARKER,
        diff.len(),
    );
    service
        .observe_agent_shell_transaction_start("%1", &marker, "turn-1", "agent-%1", "%1")
        .unwrap();
    service.record_running_shell_transaction_output("%1", framed_output.as_bytes());
    let early_progress = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(early_progress.contains("+alpha"), "{early_progress}");
    assert_eq!(
        service.action_presentation_progress_counts_for_tests("%1"),
        (0, 1),
        "confirmed patch output must promote before transaction completion"
    );
    service
        .observe_agent_shell_transaction_end("%1", &marker, "turn-1", "agent-%1", "%1", 0)
        .unwrap();
    service
        .update_agent_shell_output_preview(
            "%1",
            unrelated_owner,
            2,
            &["background output 2".to_string()],
        )
        .unwrap();

    let context = runtime_prepared_context_for_turn(&service, "turn-1")
        .blocks()
        .iter()
        .find(|block| {
            block.source == ContextSourceKind::ActionResult
                && block.content.contains("diff -- apply patch")
        })
        .map(|block| block.content.clone())
        .expect("apply_patch action result context should be recorded");
    assert!(context.contains("command: apply_patch"), "{context}");
    assert!(!context.contains("command: cat >"), "{context}");
    let styled_lines = service
        .pane_screen("%1")
        .unwrap()
        .normal_styled_content_lines();
    let pane_text = styled_lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let collapsed_agent_wraps = pane_text.replace("\n│ ", "");
    assert!(
        pane_text.contains("agent: apply patch: ") && collapsed_agent_wraps.contains(&target_rel),
        "{pane_text}"
    );
    assert_eq!(
        styled_lines
            .iter()
            .filter(|line| line.text.contains("agent: apply patch"))
            .count(),
        1,
        "{pane_text}"
    );
    assert!(collapsed_agent_wraps.contains("note.txt"), "{pane_text}");
    assert!(pane_text.contains("--- /dev/null"), "{pane_text}");
    assert!(
        pane_text.contains("+++ ") && pane_text.contains("note.txt"),
        "{pane_text}"
    );
    assert!(pane_text.contains("@@ -0,0 +1,2 @@"), "{pane_text}");
    assert!(pane_text.contains("            1 +alpha"), "{pane_text}");
    assert!(pane_text.contains("background output 2"), "{pane_text}");
    assert!(!pane_text.contains("background output 1"), "{pane_text}");
    assert_eq!(pane_text.matches("+++ ").count(), 1, "{pane_text}");
    assert!(!pane_text.contains("$ python3 - <<'MEZ_PY'"), "{pane_text}");
    assert!(!pane_text.contains("MEZ_MARKER_TOKEN"), "{pane_text}");
    assert!(!pane_text.contains("MEZ_COMMAND_"), "{pane_text}");
    assert!(
        !pane_text.contains("MEZ_RESTORE_NOUNSET_NOW"),
        "{pane_text}"
    );
    assert!(!pane_text.contains(""), "{pane_text}");
    assert!(!pane_text.contains("∙"), "{pane_text}");
    let action_line = styled_lines
        .iter()
        .find(|line| line.text.contains("agent: apply patch"))
        .unwrap();
    assert!(!action_line.style_spans.is_empty());
    let addition_line = styled_lines
        .iter()
        .find(|line| line.text.contains("            1 +alpha"))
        .unwrap();
    assert!(
        addition_line
            .style_spans
            .iter()
            .any(|span| span.rendition.bold),
        "{addition_line:?}"
    );
    fs::remove_dir_all(target.parent().unwrap()).unwrap();
    service.terminate_all_pane_processes().unwrap();
    let _ = fs::remove_dir_all(target.parent().unwrap());
}

/// A readiness probe must not consume the first path of a batched patch.
/// Hold the adapter so this exercises dispatch and receipt ordering without
/// running either generated command in the fixture's actual shell.
#[test]
fn runtime_apply_patch_keeps_first_read_across_readiness_probe() {
    qualify_patch_readiness_resume(PatchModeChange::None);
}

/// Switching modes while the first read is deferred must not replan the
/// same patch as a native operation against a different filesystem.
#[test]
fn runtime_apply_patch_deferred_pane_read_refuses_native_mode() {
    qualify_patch_readiness_resume(PatchModeChange::BeforeRead);
}

/// A pending sibling makes stored dispatch eligible even when the first
/// action already owns a pane transaction. Do not offer that first action again.
#[test]
fn runtime_apply_patch_issued_pane_read_keeps_owner_after_mode_change() {
    qualify_patch_readiness_resume(PatchModeChange::AfterReadDispatch);
}

/// Shell commands, like generated patch phases, must keep their original
/// pane transaction until its result arrives, even if a sibling wakes dispatch.
#[test]
fn runtime_issued_pane_shell_command_keeps_owner_after_mode_change() {
    qualify_patch_readiness_resume(PatchModeChange::AfterShellDispatch);
}

/// A pending sibling cannot make the dispatcher revisit readiness or issue
/// input while an earlier pane command still owns its transaction.
#[test]
fn runtime_issued_pane_shell_command_waits_for_receipt_before_redispatch() {
    qualify_patch_readiness_resume(PatchModeChange::RedispatchInPane);
}

#[derive(PartialEq, Eq)]
enum PatchModeChange {
    None,
    BeforeRead,
    AfterReadDispatch,
    AfterShellDispatch,
    RedispatchInPane,
}

fn qualify_patch_readiness_resume(mode_change: PatchModeChange) {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(160, 60).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    wait_until_primary_shell_foreground(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.permission_policy_mut().set_approval_bypass(true);
    let started = service
        .start_agent_prompt_turn("%1", "create two notes")
        .unwrap();
    let turn = service
        .agent_turn_ledger()
        .turn(&started.turn_id)
        .unwrap()
        .clone();
    service.remove_pending_agent_provider_task(&turn.turn_id);
    let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
    service.set_pane_readiness("%1", PaneReadinessState::PromptCandidate);
    let action = mez_agent::AgentAction {
        id: "patch-readiness".into(),
        payload: mez_agent::AgentActionPayload::ApplyPatch {
            patch: "*** Begin Patch\n*** Add File: target/first-note.txt\n+first\n*** Add File: target/second-note.txt\n+second\n*** End Patch".into(),
            strip: None,
        },
    };
    let issued_shell = matches!(
        mode_change,
        PatchModeChange::AfterShellDispatch | PatchModeChange::RedispatchInPane
    );
    let sibling_can_wake_dispatch =
        issued_shell || mode_change == PatchModeChange::AfterReadDispatch;
    let mut sibling = action.clone();
    sibling.id = "pending-patch-sibling".into();
    let action = if issued_shell {
        mez_agent::AgentAction {
            id: "shell-readiness".into(),
            payload: mez_agent::AgentActionPayload::ShellCommand {
                summary: "Inspect the working directory".into(),
                command: "pwd".into(),
                interactive: false,
                stateful: false,
                timeout_ms: None,
            },
        }
    } else {
        action
    };
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".into(),
            model: "test".into(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "Create both notes".into(),
                actions: if sibling_can_wake_dispatch {
                    vec![action.clone(), sibling]
                } else {
                    vec![action.clone()]
                },
            }),
            provider_transcript_events: Vec::new(),
        },
    };
    let execution = service
        .execute_agent_turn_with_provider(
            &turn.turn_id,
            &provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();
    assert_eq!(execution.action_results[0].status, ActionStatus::Running);
    let probe = service
        .running_shell_transactions_for_tests()
        .iter()
        .find(|(_, tx)| tx.kind == RunningShellTransactionKind::ReadinessProbe)
        .map(|(marker, _)| marker.clone())
        .unwrap();
    let path_boundary = service
        .apply_patch_path_boundary_for_action(&turn, &action.id)
        .unwrap();
    let expected =
        mez_agent::semantic_patch_planning::apply_patch_read_plan_for_paths_with_boundary(
            &std::collections::BTreeSet::from(["target/first-note.txt".into()]),
            &path_boundary,
        );
    service
        .observe_agent_shell_transaction_start("%1", &probe, &turn.turn_id, &turn.agent_id, "%1")
        .unwrap();
    if mode_change == PatchModeChange::BeforeRead {
        service
            .set_agent_shell_mode_override("%1", Some(crate::runtime::config::ShellMode::Native));
    }
    service
        .observe_agent_shell_transaction_end("%1", &probe, &turn.turn_id, &turn.agent_id, "%1", 0)
        .unwrap();
    let original_marker = if sibling_can_wake_dispatch {
        let marker = service
            .running_shell_transactions_for_tests()
            .iter()
            .find(|(_, tx)| {
                matches!(&tx.kind,
                RunningShellTransactionKind::AgentAction { action_id } if action_id == &action.id)
            })
            .map(|(marker, _)| marker.clone())
            .expect("the original pane transaction is outstanding");
        if mode_change != PatchModeChange::RedispatchInPane {
            service.set_agent_shell_mode_override(
                "%1",
                Some(crate::runtime::config::ShellMode::Native),
            );
        }
        assert!(
            service
                .dispatch_stored_running_shell_actions(&turn.turn_id)
                .unwrap()
                .is_some(),
            "the pending sibling must make stored dispatch eligible"
        );
        Some(marker)
    } else {
        None
    };
    let reads = service.running_shell_transactions_for_tests().values()
        .filter(|tx| matches!(&tx.kind, RunningShellTransactionKind::AgentAction { action_id } if action_id == &action.id))
        .map(|tx| tx.command.clone()).collect::<Vec<_>>();
    let correction_queued = service.agent_provider_task_is_pending(&turn.turn_id);
    let native_owned = service.agent_action_has_native_owner(&turn.turn_id, &action.id);
    let probe_active = service.turn_has_running_readiness_probe(&turn.turn_id);
    let readiness = service.pane_readiness_state("%1");
    let original_still_owned = original_marker.as_ref().is_none_or(|marker| {
        service
            .running_shell_transactions_for_tests()
            .contains_key(marker)
    });
    let live_pane_plan = service.pane_patch_has_live_plan_for_tests(&turn.turn_id, &action.id);
    let refusal_retained = service
        .agent_turn_contexts()
        .get(&turn.turn_id)
        .is_some_and(|context| {
            context.blocks().iter().any(|block| {
                block
                    .content
                    .contains("pane shell mode changed before apply_patch dispatch")
            })
        });
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();
    service.terminate_all_pane_processes().unwrap();

    if mode_change == PatchModeChange::BeforeRead {
        assert!(reads.is_empty());
        assert!(
            !native_owned,
            "the pane patch was offered to a native worker"
        );
        assert!(!live_pane_plan, "the refused patch still owns a live plan");
        assert!(
            correction_queued,
            "the refused patch did not reach failure feedback"
        );
        assert!(
            refusal_retained,
            "correction lacks the original mode refusal"
        );
        return;
    }
    assert!(original_still_owned, "the original marker must remain live");
    if mode_change == PatchModeChange::RedispatchInPane {
        assert!(
            !probe_active,
            "redispatch issued a probe over a live command"
        );
        assert_eq!(readiness, PaneReadinessState::Busy);
    }
    assert!(
        !native_owned,
        "an issued pane action acquired a native owner"
    );
    assert_eq!(reads.len(), 1);
    let expected_command = if issued_shell {
        "pwd"
    } else {
        &expected.command
    };
    assert!(
        reads[0] == expected_command,
        "readiness changed the original pane command"
    );
}

/// Verifies incomplete `apply_patch` read transport retries once from a fresh
/// snapshot before write planning.
///
/// The read phase carries base64-framed file snapshots that Rust must parse
/// before it can generate the write phase. A truncated first observation must
/// not fall through to snapshot parsing or create a write transaction from
/// partial bytes. Instead, the runtime takes one fresh snapshot of the same
/// path and only plans the write after the retry supplies complete transport.
#[test]
fn runtime_apply_patch_read_phase_truncation_retries_with_fresh_snapshot() {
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
    service
        .agent_shell_store_mut()
        .set_log_level("%1", AgentLogLevel::Verbose)
        .unwrap();
    service.permission_policy_mut().set_approval_bypass(true);

    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-apply-patch-truncated-read-retry","input":"create a note"}}"#,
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


                actions: vec![mez_agent::AgentAction {
                    id: "patch-1".to_string(),

                    payload: mez_agent::AgentActionPayload::ApplyPatch {
                        patch: "*** Begin Patch\n*** Add File: target/truncated-read-note.txt\n+alpha\n*** End Patch"
                            .to_string(),
                        strip: None,
                    },
                }],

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
    assert_eq!(execution.action_results[0].status, ActionStatus::Running);
    let marker = service
        .running_shell_transactions_for_tests()
        .keys()
        .next()
        .cloned()
        .expect("apply_patch read transaction should be running");
    let transaction = service
        .running_shell_transactions_mut_for_tests()
        .get_mut(&marker)
        .unwrap();
    transaction.observed_output_preview = "partial apply_patch read transport".to_string();
    transaction.observed_output_bytes = transaction.observed_output_preview.len();
    transaction.observed_output_truncated = true;
    service
        .observe_agent_shell_transaction_start("%1", &marker, "turn-1", "agent-%1", "%1")
        .unwrap();
    service
        .observe_agent_shell_transaction_end("%1", &marker, "turn-1", "agent-%1", "%1", 0)
        .unwrap();

    let retry_marker = service
        .running_shell_transactions_for_tests()
        .keys()
        .next()
        .cloned()
        .expect("truncated read should dispatch one fresh read transaction");
    let retry_transaction = service
        .running_shell_transactions_for_tests()
        .get(&retry_marker)
        .expect("fresh read transaction should remain running");
    assert!(
        retry_transaction
            .command
            .contains("__MEZ_APPLY_PATCH_READ_PHASE__"),
        "{}",
        retry_transaction.command
    );
    assert!(
        !retry_transaction
            .command
            .contains("__MEZ_APPLY_PATCH_WRITE_PHASE__"),
        "{}",
        retry_transaction.command
    );
    let snapshot = concat!(
        "__MEZ_SHELL_OUTPUT_BASE64_BEGIN__\n",
        "X19NRVpfQVBQTFlfUEFUQ0hfUkVBRF9CRUdJTl9fCl9fTUVaX0FQUExZX1BBVENIX0ZJTEVfQkVHSU5fXwpQQVRIX0I2\n",
        "NCBkR0Z5WjJWMEwzUnlkVzVqWVhSbFpDMXlaV0ZrTFc1dmRHVXVkSGgwClJFU09MVkVEX0I2NCBMMmh2YldVdmJtVnBi\n",
        "QzlFYjJOMWJXVnVkSE12Y21Wd2IzTXZiV1Y2ZW1GdWFXNWxMM1JoY21kbGRDOTBjblZ1WTJGMFpXUXRjbVZoWkMxdWIz\n",
        "UmxMblI0ZEE9PQpTVEFUVVMgbWlzc2luZwpfX01FWl9BUFBMWV9QQVRDSF9GSUxFX0VORF9fCl9fTUVaX0FQUExZX1BB\n",
        "VENIX1JFQURfRU5EX18K\n",
        "__MEZ_SHELL_OUTPUT_BASE64_END__\n",
    );
    let retry_transaction = service
        .running_shell_transactions_mut_for_tests()
        .get_mut(&retry_marker)
        .unwrap();
    retry_transaction.observed_output_preview = "partial apply_patch read transport".to_string();
    retry_transaction.observed_output_bytes = snapshot.len();
    retry_transaction.observed_output_truncated = true;
    let state_key = RuntimeSessionService::apply_patch_batch_state_key("turn-1", "patch-1");
    service.append_apply_patch_batch_transport(&state_key, snapshot.as_bytes());
    service
        .observe_agent_shell_transaction_start("%1", &retry_marker, "turn-1", "agent-%1", "%1")
        .unwrap();
    service
        .observe_agent_shell_transaction_end("%1", &retry_marker, "turn-1", "agent-%1", "%1", 0)
        .unwrap();
    let write_transaction = service
        .running_shell_transactions_for_tests()
        .values()
        .find(|transaction| {
            matches!(
                transaction.kind,
                RunningShellTransactionKind::AgentAction { ref action_id }
                    if action_id == "patch-1"
            ) && transaction
                .command
                .contains("__MEZ_APPLY_PATCH_WRITE_PHASE__")
        })
        .expect("complete retry transport should dispatch the verified write phase");
    assert!(
        !write_transaction.command.contains(
            "apply_patch read phase output was truncated or transport-incomplete before Rust could build the write phase"
        ),
        "{}",
        write_transaction.command
    );
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        !pane_text.contains("__MEZ_APPLY_PATCH_WRITE_PHASE__"),
        "internal apply-patch write phase leaked into verbose presentation: {pane_text}"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a generated apply-patch write phase rechecks the live policy after
/// its read phase completes.
///
/// A semantic patch begins with a pane-shell snapshot read and only then
/// constructs the concrete write command. Tightening the policy during that
/// interval must prevent the generated write from reaching the pane, rather
/// than reusing the initial read action's authorization result.
#[test]
fn runtime_apply_patch_generated_write_rechecks_narrowed_policy() {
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
    service.permission_policy_mut().approval_policy = ApprovalPolicy::HostAccess;

    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-apply-patch-policy-narrowing","input":"create a note"}}"#,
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


                actions: vec![mez_agent::AgentAction {
                    id: "patch-1".to_string(),

                    payload: mez_agent::AgentActionPayload::ApplyPatch {
                        patch: "*** Begin Patch\n*** Add File: target/policy-narrowed-note.txt\n+alpha\n*** End Patch"
                            .to_string(),
                        strip: None,
                    },
                }],

            }),
            provider_transcript_events: Vec::new(),
        },
    };
    service.remove_pending_agent_provider_task("turn-1");
    service
        .execute_agent_turn_with_provider(
            "turn-1",
            &provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    let marker = service
        .running_shell_transactions_for_tests()
        .keys()
        .next()
        .cloned()
        .expect("apply-patch read transaction should be running");
    let snapshot = concat!(
        "__MEZ_SHELL_OUTPUT_BASE64_BEGIN__\n",
        "X19NRVpfQVBQTFlfUEFUQ0hfUkVBRF9CRUdJTl9fCl9fTUVaX0FQUExZX1BBVENIX0ZJTEVfQkVHSU5fXwpQQVRIX0I2\n",
        "NCBkR0Z5WjJWMEwzUnlkVzVqWVhSbFpDMXlaV0ZrTFc1dmRHVXVkSGgwClJFU09MVkVEX0I2NCBMMmh2YldVdmJtVnBi\n",
        "QzlFYjJOMWJXVnVkSE12Y21Wd2IzTXZiV1Y2ZW1GdWFXNWxMM1JoY21kbGRDOTBjblZ1WTJGMFpXUXRjbVZoWkMxdWIz\n",
        "UmxMblI0ZEE9PQpTVEFUVVMgbWlzc2luZwpfX01FWl9BUFBMWV9QQVRDSF9GSUxFX0VORF9fCl9fTUVaX0FQUExZX1BB\n",
        "VENIX1JFQURfRU5EX18K\n",
        "__MEZ_SHELL_OUTPUT_BASE64_END__\n",
    );
    let transaction = service
        .running_shell_transactions_mut_for_tests()
        .get_mut(&marker)
        .unwrap();
    transaction.observed_output_preview = "partial apply_patch read transport".to_string();
    transaction.observed_output_bytes = snapshot.len();
    transaction.observed_output_truncated = true;
    let state_key = RuntimeSessionService::apply_patch_batch_state_key("turn-1", "patch-1");
    service.append_apply_patch_batch_transport(&state_key, snapshot.as_bytes());
    service.permission_policy_mut().add_rule(
        mez_agent::permissions::CommandRule::new(
            ["apply_patch"],
            RuleDecision::Forbid,
            RuleMatch::Exact,
        )
        .unwrap(),
    );

    service
        .observe_agent_shell_transaction_start("%1", &marker, "turn-1", "agent-%1", "%1")
        .unwrap();
    service
        .observe_agent_shell_transaction_end("%1", &marker, "turn-1", "agent-%1", "%1", 0)
        .unwrap();

    assert!(service.running_shell_transactions_for_tests().is_empty());
    assert!(service.agent_turn_executions().get("turn-1").is_none());
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a pane-shell `apply_patch` action does not switch execution mode after dispatch.
///
/// Shell-backed `apply_patch` runs as a read transaction followed by a verified
/// Verifies full internal `apply_patch` read transport survives preview truncation.
///
/// The shell-backed read phase feeds a bounded pane preview for display and a
/// full internal transport buffer for Rust write planning. Large read outputs
/// may truncate the preview, but a complete internal snapshot should still let
/// the runtime build the verified write phase instead of surfacing the preview
/// truncation diagnostic.
#[test]
fn runtime_apply_patch_uses_full_read_transport_when_preview_truncates() {
    exercise_apply_patch_full_read_transport(false);
}

/// An issued snapshot read still settles at exhaustion, but its generated
/// write must remain pending under the original patch occurrence.
#[test]
fn runtime_budget_pane_patch_read_retains_write_phase_at_exhaustion() {
    exercise_apply_patch_full_read_transport(true);
}

fn exercise_apply_patch_full_read_transport(exhaust_before_end: bool) {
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

    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"agent-apply-patch-retained-read","input":"create a note"}}"#,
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


                actions: vec![mez_agent::AgentAction {
                    id: "patch-1".to_string(),

                    payload: mez_agent::AgentActionPayload::ApplyPatch {
                        patch: "*** Begin Patch\n*** Add File: target/truncated-read-note.txt\n+alpha\n*** End Patch"
                            .to_string(),
                        strip: None,
                    },
                }],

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
    assert_eq!(execution.action_results[0].status, ActionStatus::Running);
    let marker = service
        .running_shell_transactions_for_tests()
        .keys()
        .next()
        .cloned()
        .expect("apply_patch read transaction should be running");
    let snapshot = concat!(
        "__MEZ_SHELL_OUTPUT_BASE64_BEGIN__\n",
        "X19NRVpfQVBQTFlfUEFUQ0hfUkVBRF9CRUdJTl9fCl9fTUVaX0FQUExZX1BBVENIX0ZJTEVfQkVHSU5fXwpQQVRIX0I2\n",
        "NCBkR0Z5WjJWMEwzUnlkVzVqWVhSbFpDMXlaV0ZrTFc1dmRHVXVkSGgwClJFU09MVkVEX0I2NCBMMmh2YldVdmJtVnBi\n",
        "QzlFYjJOMWJXVnVkSE12Y21Wd2IzTXZiV1Y2ZW1GdWFXNWxMM1JoY21kbGRDOTBjblZ1WTJGMFpXUXRjbVZoWkMxdWIz\n",
        "UmxMblI0ZEE9PQpTVEFUVVMgbWlzc2luZwpfX01FWl9BUFBMWV9QQVRDSF9GSUxFX0VORF9fCl9fTUVaX0FQUExZX1BB\n",
        "VENIX1JFQURfRU5EX18K\n",
        "__MEZ_SHELL_OUTPUT_BASE64_END__\n",
    );
    let transaction = service
        .running_shell_transactions_mut_for_tests()
        .get_mut(&marker)
        .unwrap();
    transaction.observed_output_preview = "partial apply_patch read transport".to_string();
    transaction.observed_output_bytes = snapshot.len();
    transaction.observed_output_truncated = true;
    let state_key = RuntimeSessionService::apply_patch_batch_state_key("turn-1", "patch-1");
    service.append_apply_patch_batch_transport(&state_key, snapshot.as_bytes());
    service
        .observe_agent_shell_transaction_start("%1", &marker, "turn-1", "agent-%1", "%1")
        .unwrap();
    let budget_root = exhaust_before_end.then(|| {
        let root = temp_root("runtime-budget-pane-patch-read");
        install_pane_patch_zero_budget(&mut service, &root);
        root
    });
    service
        .observe_agent_shell_transaction_end("%1", &marker, "turn-1", "agent-%1", "%1", 0)
        .unwrap();

    if let Some(root) = budget_root {
        let pending = service
            .pending_pane_patch_phase_for_tests("turn-1", "patch-1")
            .cloned();
        let actual = service.agent_turn_executions()["turn-1"].action_results[0].clone();
        let no_transaction = service.running_shell_transactions_for_tests().is_empty();
        let duplicate = service
            .observe_agent_shell_transaction_end("%1", &marker, "turn-1", "agent-%1", "%1", 0)
            .unwrap();
        let same_pending =
            service.pending_pane_patch_phase_for_tests("turn-1", "patch-1") == pending.as_ref();
        let no_duplicate_transaction = service.running_shell_transactions_for_tests().is_empty();
        service.terminate_all_pane_processes().unwrap();
        drop(service);
        fs::remove_dir_all(root).unwrap();
        assert!(
            no_transaction,
            "the original read should retire without issuing the write"
        );
        assert_eq!(actual, execution.action_results[0]);
        assert_eq!(duplicate, 0);
        assert!(same_pending);
        assert!(
            no_duplicate_transaction,
            "duplicate settlement must not issue a write"
        );
        let actions = &execution.response.action_batch.as_ref().unwrap().actions;
        let mez_agent::AgentActionPayload::ApplyPatch { patch, .. } = &actions[0].payload else {
            panic!("expected the original fixture patch");
        };
        let boundary =
            mez_agent::semantic_patch_planning::ApplyPatchPathBoundary::CurrentDirectoryOnly;
        let snapshot = mez_agent::decode_shell_output_transport_with_diagnostics(snapshot);
        let expected = mez_agent::semantic_patch_planning::apply_patch_write_plan_from_read_outputs_with_boundary(
            patch, &[snapshot.output], &boundary,
        ).unwrap();
        assert!(expected.command.contains("__MEZ_APPLY_PATCH_WRITE_PHASE__"));
        let pending = pending.expect("the generated write should remain pending");
        assert_eq!(pending.path_boundary, boundary);
        assert_eq!(pending.plan, expected);
        return;
    }
    let write_transaction = service
        .running_shell_transactions_for_tests()
        .values()
        .find(|transaction| {
            matches!(
                transaction.kind,
                RunningShellTransactionKind::AgentAction { ref action_id }
                    if action_id == "patch-1"
            )
        })
        .expect("complete internal read transport should dispatch apply_patch write phase");
    assert!(
        write_transaction
            .command
            .contains("__MEZ_APPLY_PATCH_WRITE_PHASE__"),
        "{}",
        write_transaction.command
    );
    assert!(
        !write_transaction.command.contains(
            "apply_patch read phase output was truncated or transport-incomplete before Rust could build the write phase"
        ),
        "{}",
        write_transaction.command
    );
    service.terminate_all_pane_processes().unwrap();
}

fn install_pane_patch_zero_budget(service: &mut RuntimeSessionService, root: &Path) {
    use crate::runtime::RuntimeBudgetActivityPreparation;
    use crate::storage::token_usage::budget::policy_projection::{
        BudgetConfigPolicy, BudgetPolicyPublication,
    };
    use crate::storage::token_usage::{TokenUsageStore, new_token_usage_event_id};
    use mez_agent::token_budget::{BudgetLimits, BudgetReceiptId, TokenLimit};

    let store = TokenUsageStore::new(root.join("budget.sqlite"));
    store
        .initialize(crate::runtime::current_unix_seconds())
        .unwrap();
    let projection = store.budget_policy_projection().unwrap();
    let publication = BudgetPolicyPublication {
        namespace: projection.namespace,
        id: BudgetReceiptId::new(new_token_usage_event_id()).unwrap(),
        expected_revision: projection.revision,
        previous_digest: "a".repeat(64),
        proposed: BudgetConfigPolicy {
            source: "primary".into(),
            digest: "b".repeat(64),
            limits: BudgetLimits {
                input: TokenLimit::Limited(0),
                output: TokenLimit::Unlimited,
            },
        },
        supersedes: None,
    };
    store.begin_budget_policy_publication(&publication).unwrap();
    store
        .reconcile_budget_policy_publication(&publication, &publication.proposed.digest)
        .unwrap();
    service.set_token_usage_store(store);
    service.set_agent_transcript_store(AgentTranscriptStore::new(root.join("transcripts")));
    service.enable_runtime_budget_membership_for_tests();
    let membership = service
        .prepare_runtime_budget_membership("turn-1")
        .unwrap()
        .unwrap();
    service
        .apply_runtime_budget_membership(membership.execute())
        .unwrap();
    let RuntimeBudgetActivityPreparation::Read(read) =
        service.prepare_budget_activity_claim("turn-1")
    else {
        panic!("the original patch turn should retain budget membership");
    };
    service.apply_budget_activity_read(*read.execute());
    assert!(service.budget_activity_has_only_numeric_hold_for_tests("turn-1"));
}

#[test]
/// Verifies apply-patch snapshot reads select the larger internal output bound.
///
/// A single large target can expand beyond the ordinary shell output ceiling
/// after snapshot base64 encoding. Read phases must use the runtime snapshot
/// ceiling, while write phases retain the ordinary action-output bound.
fn runtime_apply_patch_read_uses_snapshot_output_ceiling() {
    let read = mez_agent::semantic_patch_planning::apply_patch_read_plan_for_paths(
        &["large.txt".to_string()].into_iter().collect(),
    );
    assert_eq!(
        crate::runtime::agent::shell_transaction_output_max_raw_bytes(&read.command),
        crate::runtime::RUNTIME_APPLY_PATCH_SNAPSHOT_OBSERVATION_LIMIT_BYTES
    );
    assert_eq!(
        crate::runtime::agent::shell_transaction_output_max_raw_bytes(
            "# __MEZ_APPLY_PATCH_WRITE_PHASE__"
        ),
        mez_agent::SHELL_OUTPUT_BASE64_MAX_RAW_BYTES
    );
}

/// Verifies `/loop` schedules another work iteration after a completed turn
/// that emitted an `apply_patch` action.
///
/// The spec keys loop continuation to emitted patch actions, not to the final
/// settled action-result type. Multi-phase `apply_patch` work leaves the turn
/// running until shell settlement, so this regression confirms the controller
/// still observes the original semantic patch action and queues iteration two.
#[test]
fn runtime_agent_loop_continues_after_apply_patch_iteration() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-loop-apply-patch"));
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service.permission_policy_mut().set_approval_bypass(true);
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
            content: "create a note".to_string(),
        })
        .unwrap();
    // This original parent row was appended outside runtime bookkeeping. Keep
    // its actual binding frontier coherent before the first loop admission;
    // otherwise the live task would reserve sequences as if no source existed.
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 1)
        .unwrap();
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let target_rel = format!(
        "target/mez-loop-apply-patch-{}-{unique}/note.txt",
        std::process::id()
    );
    let target = PathBuf::from(&target_rel);
    fs::create_dir_all(target.parent().unwrap()).unwrap();

    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-loop","method":"agent/shell/command","params":{"idempotency_key":"agent-loop","input":"/loop create a note"}}"#,
        &primary,
    );
    assert!(start.contains(r#""kind":"mutated""#), "{start}");
    assert!(start.contains("state=running"), "{start}");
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

                actions: vec![mez_agent::AgentAction {
                    id: "patch-1".to_string(),

                    payload: mez_agent::AgentActionPayload::ApplyPatch {
                        patch: format!(
                            "*** Begin Patch\n*** Add File: {target_rel}\n+alpha\n*** End Patch"
                        ),
                        strip: None,
                    },
                }],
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
    for _ in 0..300 {
        let _ = service.poll_pane_outputs(8192).unwrap();
        if service.running_shell_transactions_for_tests().is_empty() {
            break;
        }
        wait_for_pane_process_activity(&service, "%1", Duration::from_millis(10));
    }
    assert!(service.running_shell_transactions_for_tests().is_empty());
    let completion_provider = RuntimeBatchProvider {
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
    };
    let completions = service
        .poll_agent_provider_tasks_with_provider(&completion_provider, 1)
        .unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].terminal_state, AgentTurnState::Completed);
    assert_eq!(
        service
            .agent_loop_state("%1")
            .unwrap_or_else(|| {
                panic!(
                    "loop continuation missing: {}",
                    service
                        .pane_screen("%1")
                        .unwrap()
                        .normal_content_lines()
                        .join("\n")
                )
            })
            .iteration,
        2
    );
    assert_eq!(service.agent_loop_turn("turn-2").unwrap().iteration, 2);
    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == "turn-2")
            .map(|turn| turn.state),
        Some(AgentTurnState::Running)
    );
    fs::remove_dir_all(target.parent().unwrap()).unwrap();
}

/// Verifies loop-owned work turns retain the first iteration's operation start
/// for elapsed-time presentation while preserving their own physical start
/// timestamps for execution policy.
///
/// A later iteration is a distinct `AgentTurnRecord`, so resolving display
/// time from that record alone would reset the user-visible loop duration.
/// Removing the controller also verifies terminal cleanup falls back safely to
/// physical turn timing instead of retaining stale ownership.
#[test]
fn runtime_agent_loop_display_duration_uses_operation_start_and_falls_back_safely() {
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    service
        .execute_agent_shell_loop_command("%1", "/loop review this document")
        .unwrap();
    let first_turn = service
        .agent_turn_ledger()
        .turns()
        .last()
        .cloned()
        .expect("loop invocation should create its first work turn");
    let loop_id = service
        .agent_loop_turn(&first_turn.turn_id)
        .expect("first work turn should be loop-owned")
        .loop_id
        .clone();
    let operation_started_at = first_turn.started_at_unix_seconds.saturating_sub(60);
    service
        .agent_loop_state_mut_by_id(&loop_id)
        .expect("loop controller should remain active")
        .operation_started_at_unix_seconds = operation_started_at;

    let display_duration_started_at = service.agent_display_duration_started_at(&first_turn);
    assert_eq!(display_duration_started_at, operation_started_at);

    service.remove_agent_loop_state_by_id(&loop_id);

    assert_eq!(display_duration_started_at, operation_started_at);
    assert_eq!(
        service.agent_display_duration_started_at(&first_turn),
        first_turn.started_at_unix_seconds
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a delayed `apply_patch` read completion is inert after a provider
/// continuation supersedes the action that owned the shell transaction.
///
/// Pane output can arrive after the active action batch has advanced. The
/// ordinary shell settlement path treats that marker as stale, and the
/// apply-patch read follow-up must preserve that behavior instead of failing
/// the pane-process supervisor while looking up the removed action.
#[test]
fn runtime_stale_apply_patch_read_completion_is_inert() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(90, 30).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    wait_until_primary_shell_foreground(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service.permission_policy_mut().set_approval_bypass(true);

    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"stale-apply-patch-read","input":"patch a note"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    service.remove_pending_agent_provider_task("turn-1");
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "patch response".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {

                rationale: "test action batch rationale".to_string(),


                actions: vec![mez_agent::AgentAction {
                    id: "patch-stale".to_string(),

                    payload: mez_agent::AgentActionPayload::ApplyPatch {
                        patch: "*** Begin Patch\n*** Add File: target/stale-patch-note.txt\n+note\n*** End Patch"
                            .to_string(),
                        strip: None,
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
    assert_eq!(execution.terminal_state, AgentTurnState::Running);
    let marker = service
        .running_shell_transactions_for_tests()
        .keys()
        .next()
        .cloned()
        .expect("apply_patch read transaction should be running");
    service
        .agent_turn_executions_mut()
        .get_mut("turn-1")
        .unwrap()
        .response
        .action_batch
        .as_mut()
        .unwrap()
        .actions
        .clear();

    service
        .observe_agent_shell_transaction_start("%1", &marker, "turn-1", "agent-%1", "%1")
        .unwrap();
    assert_eq!(
        service
            .observe_agent_shell_transaction_end("%1", &marker, "turn-1", "agent-%1", "%1", 0,)
            .unwrap(),
        0
    );
    assert!(service.running_shell_transactions_for_tests().is_empty());
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies display-only `say` actions can show raw Mezzanine patch examples.
///
/// When a user asks to see a patch, the patch text is ordinary assistant
/// output and must not be parsed as markdown structure, executed as a semantic
/// mutation, or collapsed into a no-output placeholder.
#[test]
fn runtime_agent_markdown_say_displays_raw_mez_patch_examples() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(96, 24).unwrap(), 120)
        .unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(96, 24).unwrap(), 120).unwrap(),
    );
    let patch = "*** Begin Patch\n*** Update File: docs/example.md\n@@\n-old\n+new\n*** End Patch";

    service
        .append_agent_assistant_content_to_terminal_buffer(
            "%1",
            patch,
            mez_agent::AGENT_OUTPUT_TEXT_MARKDOWN_CONTENT_TYPE,
        )
        .unwrap();

    let pane_text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(pane_text.contains("mez> *** Begin Patch"), "{pane_text}");
    assert!(
        pane_text.contains("     *** Update File: docs/example.md"),
        "{pane_text}"
    );
    assert!(pane_text.contains("     +new"), "{pane_text}");
    assert!(!pane_text.contains("[mez: no output]"), "{pane_text}");
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies native local execution bypasses pane readiness before starting a
/// host-side child process.
///
/// Native mode does not send input to the pane shell, so alternate-screen TUIs
/// and other non-ready pane states must not block model-authored local actions,
/// Verifies pre-execution `apply_patch` transport failures are model
/// correctable.
///
/// A pane input write timeout means the runtime could not deliver the generated
/// write command, not that the user request is impossible. The model should
/// receive bounded correction feedback so it can retry with a smaller or
/// different file action instead of failing through immediately.
#[test]
fn runtime_apply_patch_pane_input_failure_queues_model_self_correction() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    service.permission_policy_mut().set_approval_bypass(true);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "write the file")
        .unwrap();
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == started.turn_id)
        .cloned()
        .expect("started turn should be recorded");
    service.remove_pending_agent_provider_task(&turn.turn_id);

    let action = mez_agent::AgentAction {
        id: "patch-transport".to_string(),

        payload: mez_agent::AgentActionPayload::ApplyPatch {
            patch: "*** Begin Patch\n*** Add File: src/generated.rs\n+content\n*** End Patch"
                .to_string(),
            strip: None,
        },
    };
    let failed = mez_agent::ActionResult::failed(
        &turn,
        &action,
        ActionStatus::Failed,
        "pane_input_write_failed",
        "pane input write failed while sending shell action",
    )
    .unwrap();
    let mut execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture(&turn.turn_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "write transport failure".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test action batch rationale".to_string(),

                actions: vec![action],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![failed],
        final_turn: false,
        terminal_state: AgentTurnState::Failed,
    };

    append_test_execution_assistant_context(&mut service, &turn, &execution);
    let queued = service
        .queue_agent_failure_feedback_for_correction(
            &turn,
            &mut execution,
            "apply_patch_transport_failed",
        )
        .unwrap();

    assert!(queued);
    assert_eq!(execution.terminal_state, AgentTurnState::Running);
    assert!(
        service
            .pending_agent_provider_tasks()
            .iter()
            .any(|task| task.turn_id == turn.turn_id)
    );
    assert_eq!(
        service
            .agent_failure_feedback_attempts_for_tests()
            .values()
            .copied()
            .collect::<Vec<_>>(),
        vec![1]
    );
    let durable = service.agent_turn_contexts().get(&turn.turn_id).unwrap();
    let context = runtime_prepared_context_for_turn(&service, &turn.turn_id);
    assert!(context.blocks().iter().any(|block| {
        block.source == ContextSourceKind::ActionResult
            && block
                .content
                .contains("[action_result patch-transport apply_patch failed]")
            && block.content.contains("pane_input_write_failed")
    }));
    assert!(durable.blocks().iter().all(|block| {
        block.source != ContextSourceKind::RuntimeHint || block.label != "action failure feedback"
    }));
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a successful apply-patch snapshot read is not treated as a file
/// mutation and suppressed when the same read needs to run again.
///
/// Snapshot commands repeat when an action retries transport recovery or a
/// later patch in the same logical turn targets the same path. Only a completed
/// write phase proves that a mutation already succeeded.
#[test]
fn runtime_successful_apply_patch_read_is_not_suppressed_as_duplicate_mutation() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 40).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    wait_until_primary_shell_foreground(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service.permission_policy_mut().set_approval_bypass(true);

    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"duplicate-patch-status","input":"create a note"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    let action = mez_agent::AgentAction {
        id: "patch-duplicate".to_string(),

        payload: mez_agent::AgentActionPayload::ApplyPatch {
            patch: "*** Begin Patch\n*** Add File: target/duplicate-patch-status.txt\n+visible\n*** End Patch"
                .to_string(),
            strip: None,
        },
    };
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "duplicate patch fixture".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "exercise duplicate patch suppression".to_string(),

                actions: vec![action],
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
    assert_eq!(execution.action_results[0].status, ActionStatus::Running);

    let command = service
        .running_shell_transactions_for_tests()
        .values()
        .find(|transaction| {
            matches!(
                transaction.kind,
                RunningShellTransactionKind::AgentAction { ref action_id }
                    if action_id == "patch-duplicate"
            )
        })
        .expect("initial apply_patch transaction should be running")
        .command
        .clone();
    service.running_shell_transactions_mut_for_tests().clear();
    service.record_shell_dispatch_success("turn-1", &command);
    mark_test_pane_ready(&mut service, "%1");

    let resumed = service
        .dispatch_stored_running_shell_actions("turn-1")
        .unwrap()
        .unwrap();

    assert_eq!(resumed.action_results[0].status, ActionStatus::Running);
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .any(|transaction| transaction.command == command),
        "the repeated snapshot read should be dispatched"
    );
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    let status =
        "agent: duplicate file mutation skipped because the same mutation already succeeded";
    assert!(!pane_text.contains(status), "{pane_text}");
    service.terminate_all_pane_processes().unwrap();
}
