//! Runtime executor-owned action presentation progress regressions.
//!
//! These tests keep provisional executor observations outside canonical action
//! results and durable presentation until an exact settlement promotes them.

mod provider_composition;

use super::*;
use mez_agent::{
    ActionPresentationComponentIdentity, ActionPresentationExecutionIdentity,
    ActionPresentationProgress,
};

/// Feature-ON uses the production managed-transaction output ingress, not a
/// fabricated presentation row. The first observed output displays one clock;
/// later cumulative output clips the original boundary and keeps blank margin
/// with the same entry/time. No process/provider I/O is performed by this
/// existing typed-transaction fixture, and model context remains byte-exact.
#[test]
fn runtime_log_timestamps_native_preview_ingress_retains_cropped_boundary() {
    let (mut service, turn) =
        running_action_progress_fixture(shell_action(), "timestamp-marker", "sleep 1");
    service.replace_config_layers(vec![ConfigLayer {
        name: "timestamp-preview".into(), path: None, format: ConfigFormat::Toml,
        scope: ConfigScope::Primary, trusted: true,
        text: "[terminal]\nagent_log_timestamps = true\nagent_wrap_column_cap = 48\nshell_output_preview_lines = 3\n".into(),
    }]).unwrap();
    let context = service.agent_turn_contexts()[&turn.turn_id].clone();
    service.presentation.occurrence_clock_millis = Some(Some(3_723_000));
    service.record_running_shell_transaction_output("%1", b"first output\n");
    let screen = service.agent_pane_screen("%1").unwrap();
    let entry = screen
        .normal_styled_content_lines()
        .iter()
        .find(|row| row.text.contains("first output"))
        .unwrap()
        .presentation
        .clone()
        .unwrap();
    assert!(entry.first_row);
    let copy = CopyMode::from_screen(screen, 24).unwrap();
    assert!(
        copy.lines()
            .iter()
            .any(|row| row.starts_with("01:02:03 │ ") && row.contains("first output"))
    );
    service.presentation.occurrence_clock_millis = Some(Some(99_999_000));
    service.record_running_shell_transaction_output("%1", "later output\n".repeat(6).as_bytes());
    let screen = service.agent_pane_screen("%1").unwrap();
    let canonical = screen.normal_styled_content_lines();
    let retained = canonical
        .iter()
        .filter_map(|row| row.presentation.as_ref())
        .filter(|row| row.id == entry.id)
        .collect::<Vec<_>>();
    assert!(!retained.is_empty());
    assert!(
        retained
            .iter()
            .all(|row| !row.first_row && row.occurrence == entry.occurrence)
    );
    let copy = CopyMode::from_screen(screen, 24).unwrap();
    assert!(
        copy.lines()
            .iter()
            .filter(|row| row.contains("later output"))
            .all(|row| row.starts_with("         │ "))
    );
    assert_eq!(service.agent_turn_contexts()[&turn.turn_id], context);
    let owner = crate::runtime::render::RuntimeAgentShellPreviewOwner {
        turn_id: turn.turn_id,
        action_id: "shell-1".into(),
        marker: "timestamp-marker".into(),
    };
    assert!(service.settle_agent_shell_output_preview("%1", &owner));
    assert_eq!(
        service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_styled_content_lines(),
        canonical
    );
}

/// The actual managed transaction ingress, not only typed progress helpers,
/// knows whether a cumulative preview includes its original beginning. First
/// short output is a boundary; later tail clipping keeps the original ID/time
/// and removes only first-row proof. This fixture performs no process I/O.
#[test]
fn runtime_occurrence_native_transaction_ingress_keeps_boundary_and_stamp() {
    let (mut service, _) =
        running_action_progress_fixture(shell_action(), "live-marker", "sleep 1");
    service.presentation.occurrence_clock_millis = Some(Some(1234));
    service.record_running_shell_transaction_output("%1", b"first output\n");
    let before = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_styled_content_lines();
    let entry = before
        .iter()
        .find(|row| row.text.contains("first output"))
        .unwrap()
        .presentation
        .as_ref()
        .unwrap()
        .clone();
    assert!(entry.first_row);
    assert_eq!(entry.occurrence.unix_millis, Some(1234));
    service.presentation.occurrence_clock_millis = Some(Some(9000));
    let tail = "later output\n".repeat(service.terminal_shell_output_preview_lines() + 1);
    service.record_running_shell_transaction_output("%1", tail.as_bytes());
    let after = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_styled_content_lines();
    let entries = after
        .iter()
        .filter_map(|row| row.presentation.as_ref())
        .filter(|row| row.id == entry.id)
        .collect::<Vec<_>>();
    assert!(!entries.is_empty());
    assert!(
        entries
            .iter()
            .all(|row| !row.first_row && row.occurrence == entry.occurrence)
    );
}

/// Hidden promotion retains the original observation on the existing promoted
/// receipt, even when no display section is eligible. Visibility transitions
/// cannot turn that receipt into a fresh observation or execution authority.
#[test]
fn runtime_occurrence_hidden_progress_promotion_retains_original_stamp() {
    for initially_hidden in [false, true] {
        let action = patch_action();
        let (mut service, turn) = running_action_progress_fixture(
            action.clone(),
            "hidden-marker",
            "# __MEZ_APPLY_PATCH_WRITE_PHASE__",
        );
        service.presentation.occurrence_clock_millis = Some(Some(1234));
        if initially_hidden {
            service.agent_shell_store_mut().request_exit("%1").unwrap();
        }
        let progress = transaction_progress(
            &turn.turn_id,
            &action.id,
            "hidden-marker",
            1,
            ActionPresentationComponentIdentity::confirmed_mutation(0, "note.txt"),
            "--- a/note.txt\n+++ b/note.txt\n@@ -1 +1 @@\n-old\n+new\n",
        );
        assert!(
            service
                .apply_action_presentation_progress(progress.clone())
                .unwrap()
        );
        let before = service.action_presentation_progress_entries_for_tests("%1");
        assert_eq!(before.len(), 1);
        if !initially_hidden {
            service.agent_shell_store_mut().request_exit("%1").unwrap();
        }
        service.presentation.occurrence_clock_millis = Some(Some(9000));
        assert!(
            service
                .promote_confirmed_action_presentation_progress(&progress)
                .unwrap()
        );
        assert_eq!(
            service.action_presentation_progress_counts_for_tests("%1"),
            (0, 1)
        );
        assert_eq!(
            service.action_presentation_progress_entries_for_tests("%1"),
            before
        );
        assert_eq!(before[0].occurrence.unix_millis, Some(1234));
    }
}

/// A cropped shell component retains its identity/time but never promotes its
/// newest visible tail into an original entry boundary. The same false marker
/// survives success persistence and semantic replay after later clock changes.
#[test]
fn runtime_occurrence_cropped_shell_progress_keeps_stamp_without_first_row() {
    let action = shell_action();
    let (mut service, turn) =
        running_action_progress_fixture(action.clone(), "crop-marker", "sleep 1");
    let store = AgentTranscriptStore::new(temp_root("occurrence-cropped-progress"));
    service.set_agent_transcript_store(store.clone());
    service.presentation.occurrence_clock_millis = Some(Some(1234));
    let source = "x".repeat(20_000);
    let progress = transaction_progress(
        &turn.turn_id,
        &action.id,
        "crop-marker",
        1,
        ActionPresentationComponentIdentity::ShellOutput,
        &source,
    );
    assert!(
        service
            .apply_action_presentation_progress(progress.clone())
            .unwrap()
    );
    let entry = service.action_presentation_progress_entries_for_tests("%1")[0].clone();
    let rows = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_styled_content_lines();
    let matched = rows
        .iter()
        .filter_map(|row| row.presentation.as_ref())
        .filter(|row| row.id == entry.id)
        .collect::<Vec<_>>();
    assert!(!matched.is_empty());
    assert!(
        matched
            .iter()
            .all(|row| !row.first_row && row.occurrence == entry.occurrence)
    );
    service.presentation.occurrence_clock_millis = Some(Some(9000));
    let result = mez_agent::ActionResult::succeeded(&turn, &action, vec![source], None);
    assert!(
        service
            .reconcile_action_presentation_progress(&progress, &result)
            .unwrap()
    );
    let entries = store.inspect_presentation(&turn.conversation_id).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].presentation.as_ref().unwrap().occurrence,
        entry.occurrence
    );
    assert!(!entries[0].presentation.as_ref().unwrap().first_row);
    set_agent_pane_screen_for_test(
        &mut service,
        "%1",
        TerminalScreen::new(Size::new(30, 10).unwrap(), 120).unwrap(),
    );
    service
        .replay_agent_presentation_entries_to_terminal_buffer("%1", &entries)
        .unwrap();
    let rows = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_styled_content_lines();
    let matched = rows
        .iter()
        .filter_map(|row| row.presentation.as_ref())
        .filter(|row| row.id == entry.id)
        .collect::<Vec<_>>();
    assert!(!matched.is_empty());
    assert!(
        matched
            .iter()
            .all(|row| !row.first_row && row.occurrence == entry.occurrence)
    );
}

/// Transaction-specific previews under one accepted action are independent
/// occurrences even for equal command text. Repeated callbacks for the same
/// marker cannot append another row or sample a replacement timestamp.
#[test]
fn runtime_occurrence_transaction_commands_have_distinct_marker_owners() {
    let action = shell_action();
    let (mut service, turn) =
        running_action_progress_fixture(action.clone(), "command-marker", "sleep 1");
    let execution = service.agent_turn_executions()[&turn.turn_id].clone();
    service
        .retain_provider_presentation_order("%1", &execution)
        .unwrap();
    service
        .queue_ordered_provider_header("%1", &execution, &action)
        .unwrap();
    service
        .flush_ordered_provider_headers("%1", &execution)
        .unwrap();
    for (marker, time) in [
        ("transaction-a", 1234),
        ("transaction-b", 2345),
        ("transaction-a", 9000),
    ] {
        service.presentation.occurrence_clock_millis = Some(Some(time));
        service
            .queue_ordered_provider_transaction_command(
                "%1",
                &execution,
                &action,
                "printf equal",
                marker,
            )
            .unwrap();
    }
    let rows = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_styled_content_lines();
    let entries = rows
        .iter()
        .filter_map(|row| row.presentation.as_ref())
        .filter(|entry| entry.first_row && entry.id.starts_with("transaction-command:"))
        .collect::<Vec<_>>();
    assert_eq!(entries.len(), 2);
    assert_ne!(entries[0].id, entries[1].id);
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.occurrence.unix_millis)
            .collect::<Vec<_>>(),
        vec![Some(1234), Some(2345)]
    );
}

/// Commands retained behind an unfinished predecessor keep their original
/// transaction acceptance stamps through duplicate callbacks and delayed flush.
/// The eventual semantic source and copy projection remain exact command bytes.
#[test]
fn runtime_occurrence_delayed_transaction_queue_keeps_original_stamps() {
    let first = shell_action();
    let mut second = first.clone();
    second.id = "shell-2".into();
    let (mut service, turn) =
        running_action_progress_fixture(first.clone(), "delayed-marker", "sleep 1");
    let store = AgentTranscriptStore::new(temp_root("occurrence-delayed-commands"));
    service.set_agent_transcript_store(store.clone());
    let mut execution = service.agent_turn_executions()[&turn.turn_id].clone();
    execution
        .response
        .action_batch
        .as_mut()
        .unwrap()
        .actions
        .push(second.clone());
    execution
        .action_results
        .push(mez_agent::ActionResult::running(
            &turn,
            &second,
            Vec::new(),
            None,
        ));
    service
        .retain_provider_presentation_order("%1", &execution)
        .unwrap();
    service
        .queue_ordered_provider_header("%1", &execution, &second)
        .unwrap();
    for (marker, time) in [
        ("delayed-a", 1234),
        ("delayed-b", 2345),
        ("delayed-a", 9000),
    ] {
        service.presentation.occurrence_clock_millis = Some(Some(time));
        service
            .queue_ordered_provider_transaction_command(
                "%1",
                &execution,
                &second,
                "printf equal",
                marker,
            )
            .unwrap();
    }
    assert!(
        !service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .iter()
            .any(|row| row.contains("printf equal"))
    );
    execution.action_results[0] =
        mez_agent::ActionResult::succeeded(&turn, &first, Vec::new(), None);
    service
        .queue_ordered_provider_header("%1", &execution, &first)
        .unwrap();
    service
        .flush_ordered_provider_headers("%1", &execution)
        .unwrap();
    let rows = store.inspect_presentation(&turn.conversation_id).unwrap();
    let commands = rows
        .iter()
        .filter(|row| {
            row.presentation
                .as_ref()
                .is_some_and(|entry| entry.id.starts_with("transaction-command:"))
        })
        .collect::<Vec<_>>();
    assert_eq!(commands.len(), 2);
    assert_eq!(
        commands
            .iter()
            .map(|row| row.presentation.as_ref().unwrap().occurrence.unix_millis)
            .collect::<Vec<_>>(),
        vec![Some(1234), Some(2345)]
    );
    for row in commands {
        let source = crate::storage::transcript::activity::ActivitySource::decode(
            row.source_text.as_deref().unwrap(),
        )
        .unwrap();
        assert_eq!(source.source, "printf equal");
    }
}

/// Installs one running action and an exact managed-shell transaction marker.
///
/// The fixture deliberately bypasses process I/O: these tests exercise the
/// actor-owned identity and compositor boundary after an executor has already
/// produced a typed cumulative progress snapshot.
fn running_action_progress_fixture(
    action: mez_agent::AgentAction,
    marker: &str,
    transaction_command: &str,
) -> (RuntimeSessionService, mez_agent::AgentTurnRecord) {
    let mut service = test_runtime_service();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "exercise executor progress")
        .unwrap();
    service.remove_pending_agent_provider_task(&started.turn_id);
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == started.turn_id)
        .cloned()
        .unwrap();
    service.agent_turn_executions_mut().insert(
        turn.turn_id.clone(),
        mez_agent::AgentTurnExecution {
            request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
            response: mez_agent::ModelResponse {
                provider: "runtime-batch".to_string(),
                model: "test".to_string(),
                raw_text: "running action progress fixture".to_string(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "exercise executor progress".to_string(),

                    actions: vec![action.clone()],
                }),
                provider_transcript_events: Vec::new(),
            },
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: std::collections::BTreeMap::new(),
            action_results: vec![mez_agent::ActionResult::running(
                &turn,
                &action,
                Vec::new(),
                None,
            )],
            final_turn: false,
            terminal_state: AgentTurnState::Running,
        },
    );
    service.register_running_shell_transaction(
        marker.to_string(),
        RunningShellTransactionRef {
            turn_id: turn.turn_id.clone(),
            kind: RunningShellTransactionKind::AgentAction {
                action_id: action.id.clone(),
            },
            pane_id: "%1".to_string(),
            command: transaction_command.to_string(),
            started_at_unix_ms: 0,
            timeout_ms: None,
            pending_input_payload: None,
            observed_output_bytes: 0,
            observed_output_preview: String::new(),
            observed_output_truncated: false,
        },
        false,
    );
    (service, turn)
}

fn shell_action() -> mez_agent::AgentAction {
    mez_agent::AgentAction {
        id: "shell-1".to_string(),

        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Observe a running shell command".to_string(),
            command: "sleep 1".to_string(),
            interactive: false,
            stateful: false,
            timeout_ms: None,
        },
    }
}

fn patch_action() -> mez_agent::AgentAction {
    mez_agent::AgentAction {
        id: "patch-1".to_string(),

        payload: mez_agent::AgentActionPayload::ApplyPatch {
            patch: "*** Begin Patch\n*** Add File: note.txt\n+new\n*** End Patch".to_string(),
            strip: None,
        },
    }
}

fn transaction_progress(
    turn_id: &str,
    action_id: &str,
    marker: &str,
    revision: u64,
    component: ActionPresentationComponentIdentity,
    source: &str,
) -> ActionPresentationProgress {
    ActionPresentationProgress::new(
        turn_id,
        action_id,
        ActionPresentationExecutionIdentity::Transaction(marker.to_string()),
        revision,
        component,
        source,
    )
}

/// Executor revisions and retirement must preserve one pending steering tail
/// without capturing it in a progress baseline or changing canonical chronology.
#[test]
fn runtime_executor_progress_keeps_pending_steering_at_tail() {
    let (mut service, turn) =
        running_action_progress_fixture(shell_action(), "marker-steering", "sleep 1");
    service
        .inject_agent_steering_with_display("%1", "exact guidance", "pending guidance")
        .unwrap();
    let context = service.agent_turn_contexts()[&turn.turn_id].clone();
    for revision in [1, 2] {
        assert!(
            service
                .apply_action_presentation_progress(transaction_progress(
                    &turn.turn_id,
                    "shell-1",
                    "marker-steering",
                    revision,
                    ActionPresentationComponentIdentity::ShellOutput,
                    &format!("executor revision {revision}"),
                ))
                .unwrap()
        );
        let text = service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n");
        assert_eq!(text.matches("pending guidance").count(), 1, "{text}");
        assert!(
            text.find(&format!("executor revision {revision}")).unwrap()
                < text.find("pending guidance").unwrap(),
            "{text}"
        );
    }
    service.retire_action_presentation_progress_for_turn(&turn.turn_id);
    service
        .append_agent_status_text_to_terminal_buffer("%1", "after retirement")
        .unwrap();
    let text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(text.matches("pending guidance").count(), 1, "{text}");
    assert!(!text.contains("executor revision"), "{text}");
    assert_eq!(service.agent_turn_contexts()[&turn.turn_id], context);
}

/// Verifies a row-only pane resize rebases retained action-progress state so a
/// later revision cannot restore the previous screen height.
#[test]
fn runtime_row_only_resize_rebases_running_action_progress() {
    let (mut service, turn) =
        running_action_progress_fixture(shell_action(), "marker-rows", "sleep 1");
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    assert!(
        service
            .apply_action_presentation_progress(transaction_progress(
                &turn.turn_id,
                "shell-1",
                "marker-rows",
                1,
                ActionPresentationComponentIdentity::ShellOutput,
                "progress before row resize",
            ))
            .unwrap()
    );
    let old_size = service.agent_pane_screen("%1").unwrap().size();

    service
        .resize_attached_primary_terminal(&primary, Size::new(80, 30).unwrap())
        .unwrap();

    let resized_size = service.agent_pane_screen("%1").unwrap().size();
    assert_eq!(resized_size.columns, old_size.columns);
    assert!(
        resized_size.rows > old_size.rows,
        "{old_size:?} -> {resized_size:?}"
    );
    assert!(
        service
            .apply_action_presentation_progress(transaction_progress(
                &turn.turn_id,
                "shell-1",
                "marker-rows",
                2,
                ActionPresentationComponentIdentity::ShellOutput,
                "progress after row resize",
            ))
            .unwrap()
    );
    assert_eq!(
        service.agent_pane_screen("%1").unwrap().size(),
        resized_size
    );
    assert!(
        service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .iter()
            .any(|line| line.contains("progress after row resize"))
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies live shell progress wraps to the configured agent column cap and
/// retains only the newest physical rows after wrapping.
#[test]
fn runtime_shell_action_progress_honors_configured_column_cap() {
    let (mut service, turn) =
        running_action_progress_fixture(shell_action(), "marker-cap", "sleep 1");
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[terminal]\nagent_wrap_column_cap = 16\nshell_output_preview_lines = 3\n"
                .to_string(),
        }])
        .unwrap();

    assert!(
        service
            .apply_action_presentation_progress(transaction_progress(
                &turn.turn_id,
                "shell-1",
                "marker-cap",
                1,
                ActionPresentationComponentIdentity::ShellOutput,
                "discarddiscard alpha beta gamma 0123456789abcdefghij",
            ))
            .unwrap()
    );

    let visible = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines();
    let progress_rows = visible
        .iter()
        .filter(|line| {
            line.contains("gamma")
                || line.contains("efghij")
                || line.chars().any(|character| character.is_ascii_digit())
        })
        .collect::<Vec<_>>();
    assert_eq!(progress_rows.len(), 3, "{visible:?}");
    assert!(
        progress_rows
            .iter()
            .all(|line| unicode_width::UnicodeWidthStr::width(line.as_str()) <= 16),
        "{visible:?}"
    );
    assert!(
        visible.iter().all(|line| !line.contains("discarddiscard")),
        "{visible:?}"
    );
}

/// Verifies debug-visible provisional read output uses the same configured
/// cap for whitespace wrapping and hard splitting of unbroken tokens.
#[test]
fn runtime_provisional_read_progress_honors_configured_column_cap() {
    let (mut service, turn) = running_action_progress_fixture(
        patch_action(),
        "read-cap",
        "# __MEZ_APPLY_PATCH_READ_PHASE__",
    );
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[terminal]\nagent_wrap_column_cap = 16\n".to_string(),
        }])
        .unwrap();
    service
        .agent_shell_store_mut()
        .set_log_level("%1", AgentLogLevel::Debug)
        .unwrap();

    assert!(
        service
            .apply_action_presentation_progress(transaction_progress(
                &turn.turn_id,
                "patch-1",
                "read-cap",
                1,
                ActionPresentationComponentIdentity::ProvisionalReadBody,
                "read alpha beta 0123456789abcdefghij",
            ))
            .unwrap()
    );

    let visible = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines();
    let progress_rows = visible
        .iter()
        .filter(|line| {
            line.contains("read")
                || line.contains("alpha")
                || line.contains("beta")
                || line.chars().any(|character| character.is_ascii_digit())
        })
        .collect::<Vec<_>>();
    assert!(progress_rows.len() >= 3, "{visible:?}");
    assert!(
        progress_rows
            .iter()
            .all(|line| unicode_width::UnicodeWidthStr::width(line.as_str()) <= 16),
        "{visible:?}"
    );
}

/// Verifies exact execution identity and monotonically newer component revisions
/// fence executor progress before it can replace the pane. The first accepted
/// source composes over an existing shell-preview baseline, while a stale marker,
/// stale revision, and update after an unrelated screen lineage all leave that
/// baseline and the intervening pane content unchanged.
#[test]
fn runtime_action_progress_fences_identity_revision_and_screen_lineage() {
    let (mut service, turn) =
        running_action_progress_fixture(shell_action(), "marker-1", "sleep 1");
    service
        .append_agent_command_preview_to_terminal_buffer("%1", "sleep 1")
        .unwrap();
    service
        .update_agent_shell_output_preview(
            "%1",
            crate::runtime::render::RuntimeAgentShellPreviewOwner {
                turn_id: turn.turn_id.clone(),
                action_id: "shell-1".to_string(),
                marker: "marker-1".to_string(),
            },
            1,
            &["shell-preview-baseline".to_string()],
        )
        .unwrap();

    assert!(
        service
            .apply_action_presentation_progress(transaction_progress(
                &turn.turn_id,
                "shell-1",
                "marker-1",
                2,
                ActionPresentationComponentIdentity::ShellOutput,
                "executor-progress-new",
            ))
            .unwrap()
    );
    let composed = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(composed.contains("shell-preview-baseline"), "{composed}");
    assert!(composed.contains("executor-progress-new"), "{composed}");

    assert!(
        !service
            .apply_action_presentation_progress(transaction_progress(
                &turn.turn_id,
                "shell-1",
                "marker-stale",
                3,
                ActionPresentationComponentIdentity::ShellOutput,
                "wrong-marker-output",
            ))
            .unwrap()
    );
    assert!(
        !service
            .apply_action_presentation_progress(transaction_progress(
                &turn.turn_id,
                "shell-1",
                "marker-1",
                1,
                ActionPresentationComponentIdentity::ShellOutput,
                "stale-revision-output",
            ))
            .unwrap()
    );

    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let mut replacement = service.agent_pane_screen("%1").unwrap().clone();
    replacement.feed(b"\r\nintervening-lineage\r\n");
    service.set_agent_pane_screen("%1".to_string(), conversation_id, replacement);
    let before_stale_lineage = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        !service
            .apply_action_presentation_progress(transaction_progress(
                &turn.turn_id,
                "shell-1",
                "marker-1",
                3,
                ActionPresentationComponentIdentity::ShellOutput,
                "stale-lineage-output",
            ))
            .unwrap()
    );
    let after_stale_lineage = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(after_stale_lineage, before_stale_lineage);
    assert!(after_stale_lineage.contains("intervening-lineage"));
    assert!(!after_stale_lineage.contains("stale-lineage-output"));
}

/// Verifies retiring executor progress preserves a full pane's viewport origin.
///
/// Progress rows may scroll durable content while they are visible. Retirement
/// must clear that exact suffix from the installed composite rather than
/// rebuilding from the older baseline and moving every visible row.
#[test]
fn runtime_action_progress_retirement_preserves_bottom_viewport_origin() {
    let (mut service, turn) =
        running_action_progress_fixture(shell_action(), "marker-bottom", "sleep 1");
    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let mut screen = TerminalScreen::new(Size::new(60, 5).unwrap(), 40).unwrap();
    screen.feed(b"durable-zero\r\ndurable-one\r\ndurable-two\r\ndurable-three\r\ndurable-four");
    service.set_agent_pane_screen("%1", conversation_id, screen);

    assert!(
        service
            .apply_action_presentation_progress(transaction_progress(
                &turn.turn_id,
                "shell-1",
                "marker-bottom",
                1,
                ActionPresentationComponentIdentity::ShellOutput,
                "progress-one\nprogress-two\nprogress-three",
            ))
            .unwrap()
    );
    let projected = service.agent_pane_screen("%1").unwrap();
    let history_len = projected.history().len();
    assert!(
        projected
            .visible_lines()
            .iter()
            .any(|line| line.contains("progress-three"))
    );

    assert_eq!(
        service
            .retire_action_presentation_progress_for_action(&turn.turn_id, "shell-1")
            .retired,
        1
    );

    let retired = service.agent_pane_screen("%1").unwrap();
    assert_eq!(retired.history().len(), history_len);
    assert_eq!(retired.visible_lines()[0], "durable-four");
    assert!(
        retired
            .visible_lines()
            .iter()
            .all(|line| !line.contains("progress-"))
    );
    assert_eq!(retired.cursor_state().row, 1);
}

/// Verifies ordinary read bodies remain hidden in normal logging mode even
/// when an exact managed read-phase marker and running action accept their
/// typed source. Acceptance may retain bounded reconciliation state, but it
/// must not bypass the same visibility gate used by final result rendering.
#[test]
fn runtime_action_progress_hidden_read_body_does_not_render_in_normal_mode() {
    let (mut service, turn) = running_action_progress_fixture(
        patch_action(),
        "read-marker",
        "# __MEZ_APPLY_PATCH_READ_PHASE__",
    );
    assert!(
        service
            .apply_action_presentation_progress(transaction_progress(
                &turn.turn_id,
                "patch-1",
                "read-marker",
                1,
                ActionPresentationComponentIdentity::ProvisionalReadBody,
                "hidden-read-body",
            ))
            .unwrap()
    );
    let pane_text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(!pane_text.contains("hidden-read-body"), "{pane_text}");
    assert_eq!(
        service.action_presentation_progress_counts_for_tests("%1"),
        (1, 0)
    );
}

/// Optional envelope failure must not expand a settled shell tail on replay.
/// An oversized accepted rationale forces fallback while exact result matching
/// still authorizes presentation promotion, not another execution.
#[test]
fn activity_progress_envelope_fallback_replays_only_visible_tail() {
    let action = shell_action();
    let (mut service, turn) =
        running_action_progress_fixture(action.clone(), "fallback-marker", "sleep 1");
    let store = AgentTranscriptStore::new(temp_root("progress-envelope-fallback"));
    service.set_agent_transcript_store(store.clone());
    service
        .agent_turn_executions_mut()
        .get_mut(&turn.turn_id)
        .unwrap()
        .response
        .action_batch
        .as_mut()
        .unwrap()
        .rationale = "r".repeat(2 * 1024 * 1024 + 1);
    let output = "omitted-prefix\nrow1\nrow2\nrow3\nrow4\nvisible-tail";
    let progress = transaction_progress(
        &turn.turn_id,
        &action.id,
        "fallback-marker",
        1,
        ActionPresentationComponentIdentity::ShellOutput,
        output,
    );
    assert!(
        service
            .apply_action_presentation_progress(progress.clone())
            .unwrap()
    );
    let result = mez_agent::ActionResult::succeeded(&turn, &action, vec![output.into()], None);
    assert!(
        service
            .reconcile_action_presentation_progress(&progress, &result)
            .unwrap()
    );
    let live = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(!live.contains("omitted-prefix"));
    assert!(live.contains("visible-tail"));
    let entries = store.inspect_presentation(&turn.conversation_id).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].source_content_type.as_deref(),
        Some("application/vnd.mezzanine.agent-presentation.styled-lines+json; charset=utf-8")
    );
    set_agent_pane_screen_for_test(
        &mut service,
        "%1",
        TerminalScreen::new(Size::new(80, 20).unwrap(), 120).unwrap(),
    );
    service
        .replay_agent_presentation_entries_to_terminal_buffer("%1", &entries)
        .unwrap();
    let replay = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(!replay.contains("omitted-prefix"), "{replay}");
    assert!(replay.contains("visible-tail"));
    assert_eq!(
        store.inspect_presentation(&turn.conversation_id).unwrap(),
        entries
    );
}

/// Exact success promotes retained output; failure rolls it back without
/// altering the canonical result or redispatching execution.
#[test]
fn runtime_action_progress_reconciles_provisional_results_without_replay() {
    let action = shell_action();
    let (mut service, turn) =
        running_action_progress_fixture(action.clone(), "marker-1", "sleep 1");
    let store = AgentTranscriptStore::new(temp_root("settled-progress-activity"));
    service.set_agent_transcript_store(store.clone());
    let failed_progress = transaction_progress(
        &turn.turn_id,
        &action.id,
        "marker-1",
        1,
        ActionPresentationComponentIdentity::ShellOutput,
        "provisional-failure-output",
    );
    assert!(
        service
            .apply_action_presentation_progress(failed_progress.clone())
            .unwrap()
    );
    let failed = mez_agent::ActionResult::failed(
        &turn,
        &action,
        ActionStatus::Failed,
        "test_failure",
        "executor failed",
    )
    .unwrap();
    assert!(
        !service
            .reconcile_action_presentation_progress(&failed_progress, &failed)
            .unwrap()
    );
    let rolled_back = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(!rolled_back.contains("provisional-failure-output"));

    assert!(
        store
            .inspect_presentation(&turn.conversation_id)
            .unwrap()
            .is_empty()
    );
    let successful_progress = transaction_progress(
        &turn.turn_id,
        &action.id,
        "marker-1",
        2,
        ActionPresentationComponentIdentity::ShellOutput,
        "exact-success-output",
    );
    service.presentation.occurrence_clock_millis = Some(Some(1234));
    assert!(
        service
            .apply_action_presentation_progress(successful_progress.clone())
            .unwrap()
    );
    let succeeded = mez_agent::ActionResult::succeeded(
        &turn,
        &action,
        vec!["exact-success-output".to_string()],
        None,
    );
    let canonical_before = succeeded.clone();
    service.presentation.occurrence_clock_millis = Some(Some(9000));
    assert!(
        service
            .reconcile_action_presentation_progress(&successful_progress, &succeeded)
            .unwrap()
    );
    assert_eq!(succeeded, canonical_before);
    let promoted = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(promoted.matches("exact-success-output").count(), 1);
    let promoted_screen = service.agent_pane_screen("%1").unwrap().clone();
    let promoted_lineage = service
        .agent_pane_screen_lineage("%1", &turn.conversation_id)
        .unwrap();

    assert_eq!(
        service
            .retire_action_presentation_progress_for_action(&turn.turn_id, &action.id)
            .retired,
        1
    );
    assert_eq!(service.agent_pane_screen("%1").unwrap(), &promoted_screen);
    assert_eq!(
        service.agent_pane_screen_lineage("%1", &turn.conversation_id),
        Some(promoted_lineage)
    );
    assert_eq!(
        service.action_presentation_progress_counts_for_tests("%1"),
        (0, 0)
    );
    let entries = store.inspect_presentation(&turn.conversation_id).unwrap();
    assert_eq!(entries.len(), 1);
    let source = crate::storage::transcript::activity::ActivitySource::decode(
        entries[0].source_text.as_deref().unwrap(),
    )
    .unwrap();
    assert_eq!(source.status, "succeeded");
    assert_eq!(source.action_id.as_deref(), Some(action.id.as_str()));
    assert_eq!(source.transaction.as_deref(), Some("transaction:marker-1"));
    assert_eq!(
        entries[0]
            .presentation
            .as_ref()
            .unwrap()
            .occurrence
            .unix_millis,
        Some(1234)
    );
    assert!(source.mutation.is_none());
    let retained: Vec<(String, String)> = serde_json::from_str(&source.source).unwrap();
    assert_eq!(
        retained,
        vec![("status".to_string(), "exact-success-output".to_string())]
    );
    set_agent_pane_screen_for_test(
        &mut service,
        "%1",
        TerminalScreen::new(Size::new(80, 20).unwrap(), 120).unwrap(),
    );
    service
        .replay_agent_presentation_entries_to_terminal_buffer("%1", &entries)
        .unwrap();
    let replay = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(replay.matches("exact-success-output").count(), 1);
    assert!(!replay.contains("provisional-failure-output"));
    assert!(!replay.contains("[["));
    assert_eq!(
        store.inspect_presentation(&turn.conversation_id).unwrap(),
        entries
    );
}

/// Verifies an executor-confirmed semantic mutation uses the readable static
/// diff renderer, promotes exactly once, and remains in the durable baseline
/// when a later action settlement fails. Repeated promotion and failure
/// reconciliation must not duplicate the already-confirmed diff section.
#[test]
fn runtime_action_progress_confirmed_diff_survives_failure_without_duplicates() {
    let action = patch_action();
    let (mut service, turn) = running_action_progress_fixture(
        action.clone(),
        "write-marker",
        "# __MEZ_APPLY_PATCH_WRITE_PHASE__",
    );
    let store = AgentTranscriptStore::new(temp_root("confirmed-activity-attribution"));
    service.set_agent_transcript_store(store.clone());
    let diff = "diff --git a/note.txt b/note.txt\n--- a/note.txt\n+++ b/note.txt\n@@ -1 +1 @@\n-old\n+confirmed-new\n";
    let progress = transaction_progress(
        &turn.turn_id,
        &action.id,
        "write-marker",
        1,
        ActionPresentationComponentIdentity::confirmed_mutation(0, "note.txt"),
        diff,
    );
    assert!(
        service
            .apply_action_presentation_progress(progress.clone())
            .unwrap()
    );
    assert!(
        service
            .promote_confirmed_action_presentation_progress(&progress)
            .unwrap()
    );
    assert!(
        !service
            .promote_confirmed_action_presentation_progress(&progress)
            .unwrap()
    );
    let failed = mez_agent::ActionResult::failed(
        &turn,
        &action,
        ActionStatus::Failed,
        "later_failure",
        "a later patch section failed",
    )
    .unwrap();
    assert!(
        !service
            .reconcile_action_presentation_progress(&progress, &failed)
            .unwrap()
    );
    let pane_text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(pane_text.matches("confirmed-new").count(), 1, "{pane_text}");
    let entries = store.inspect_presentation(&turn.conversation_id).unwrap();
    assert_eq!(entries.len(), 1);
    let source = crate::storage::transcript::activity::ActivitySource::decode(
        entries[0].source_text.as_deref().unwrap(),
    )
    .unwrap();
    assert_eq!(
        source.kind,
        crate::storage::transcript::activity::ActivityComponentKind::ConfirmedMutation
    );
    assert_eq!(source.status, "confirmed");
    assert_eq!(source.action_id.as_deref(), Some(action.id.as_str()));
    assert_eq!(source.action_ordinal, Some(0));
    assert_eq!(
        source.transaction.as_deref(),
        Some("transaction:write-marker")
    );
    assert_eq!(source.mutation.as_ref().unwrap().section_index, 0);
    assert_eq!(source.mutation.as_ref().unwrap().path, "note.txt");
    assert_eq!(source.source, diff);
    assert_eq!(
        service.action_presentation_progress_counts_for_tests("%1"),
        (0, 1)
    );
}

#[test]
fn runtime_action_progress_promotion_reserves_and_retains_failed_publication() {
    let action = patch_action();
    let (mut service, turn) = running_action_progress_fixture(
        action.clone(),
        "custody-marker",
        "# __MEZ_APPLY_PATCH_WRITE_PHASE__",
    );
    let root = temp_root("action-progress-promotion-custody");
    let store = AgentTranscriptStore::new(root.clone());
    service.set_agent_transcript_store(store.clone());
    service.presentation.occurrence_clock_millis = Some(Some(1234));
    let diff = "--- a/note.txt\n+++ b/note.txt\n@@ -1 +1 @@\n-old\n+confirmed-custody\n";
    let progress = transaction_progress(
        &turn.turn_id,
        &action.id,
        "custody-marker",
        1,
        ActionPresentationComponentIdentity::confirmed_mutation(0, "note.txt"),
        diff,
    );
    assert!(
        service
            .apply_action_presentation_progress(progress.clone())
            .unwrap()
    );
    let occurrence = service.action_presentation_progress_entries_for_tests("%1");
    assert_eq!(occurrence.len(), 1);
    assert_eq!(occurrence[0].occurrence.unix_millis, Some(1234));
    let lineage = service.agent_pane_screen_lineage("%1", &turn.conversation_id);
    let screen = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines();
    let path = store.presentation_path(&turn.conversation_id).unwrap();

    service
        .persistence
        .limit_static_presentation_rows_for_tests(0);
    assert!(
        !service
            .promote_confirmed_action_presentation_progress(&progress)
            .unwrap()
    );
    service
        .persistence
        .limit_static_presentation_rows_for_tests(1);
    service.hold_agent_presentation_installs_for_tests(true);
    let error = service
        .promote_confirmed_action_presentation_progress(&progress)
        .unwrap_err();
    service.hold_agent_presentation_installs_for_tests(false);
    assert!(error.message().contains("held pre-install"), "{error}");
    assert_eq!(
        service.action_presentation_progress_counts_for_tests("%1"),
        (1, 0)
    );
    assert_eq!(
        service.action_presentation_progress_entries_for_tests("%1"),
        occurrence
    );
    assert_eq!(
        service.agent_pane_screen_lineage("%1", &turn.conversation_id),
        lineage
    );
    assert_eq!(
        service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines(),
        screen
    );
    assert!(!path.exists());

    std::fs::create_dir_all(path.with_file_name("presentation-index.tsv.pending")).unwrap();
    service.presentation.occurrence_clock_millis = Some(Some(9000));
    assert!(
        service
            .promote_confirmed_action_presentation_progress(&progress)
            .unwrap()
    );
    assert!(
        !service
            .promote_confirmed_action_presentation_progress(&progress)
            .unwrap()
    );
    assert!(service.ordinary_presentation_write_failed("%1"));
    assert_eq!(
        service.action_presentation_progress_counts_for_tests("%1"),
        (0, 1)
    );
    let rows = store.inspect_presentation(&turn.conversation_id).unwrap();
    assert_eq!(rows.len(), 1);
    {
        let mut retained = service
            .persistence
            .failed_static_presentation_rows_for_tests();
        let (row, destination, stage) = retained.next().unwrap();
        assert!(retained.next().is_none());
        assert_eq!(destination, path);
        assert_eq!(row.presentation.as_ref(), Some(&occurrence[0]));
        assert_eq!(row.source_text, rows[0].source_text);
        assert_eq!(row.display_lines, rows[0].display_lines);
        assert_eq!(row.copy_lines, rows[0].copy_lines);
        assert_eq!(row.style_names, rows[0].style_names);
        assert_eq!(row.ansi_text, rows[0].ansi_text);
        assert!(matches!(
            stage,
            crate::runtime::PresentationAppendFailureStage::UncertainWithAssignment {
                first: 1,
                last: 1,
                ..
            }
        ));
        let source = crate::storage::transcript::activity::ActivitySource::decode(
            row.source_text.as_deref().unwrap(),
        )
        .unwrap();
        assert_eq!(source.source, diff);
        assert_eq!(
            source.transaction.as_deref(),
            Some("transaction:custody-marker")
        );
    }
    drop(service);
    std::fs::remove_dir_all(root).unwrap();
}

/// Multiple positively confirmed endpoints share an exact transaction group,
/// but retain separate section evidence. Explicit detail from another pane and
/// source-backed replay must preserve both sections without new durable rows.
#[test]
fn activity_confirmed_sections_share_transaction_without_losing_endpoints() {
    let action = patch_action();
    let (mut service, turn) = running_action_progress_fixture(
        action.clone(),
        "sections-marker",
        "# __MEZ_APPLY_PATCH_WRITE_PHASE__",
    );
    let store = AgentTranscriptStore::new(temp_root("activity-confirmed-sections"));
    service.set_agent_transcript_store(store.clone());
    for (section, path, text) in [
        (0, "note.txt", "first-effect"),
        (1, "other.txt", "second-effect"),
    ] {
        let diff = format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-old\n+{text}\n"
        );
        let progress = transaction_progress(
            &turn.turn_id,
            &action.id,
            "sections-marker",
            1,
            ActionPresentationComponentIdentity::confirmed_mutation(section, path),
            &diff,
        );
        assert!(
            service
                .apply_action_presentation_progress(progress.clone())
                .unwrap()
        );
        assert!(
            service
                .promote_confirmed_action_presentation_progress(&progress)
                .unwrap()
        );
        assert!(
            !service
                .promote_confirmed_action_presentation_progress(&progress)
                .unwrap()
        );
    }
    let entries = store.inspect_presentation(&turn.conversation_id).unwrap();
    assert_eq!(entries.len(), 2);
    let read = crate::runtime::commands::read_context_browser_for_command(
        &store,
        &turn.conversation_id,
        "%2",
        "/show-context activity 2",
    )
    .unwrap();
    assert_eq!(read.browser.records().len(), 1);
    assert!(read.browser.is_detail_view());
    let mut export_browser = read.browser.clone();
    let mez_mux::record_browser::RecordBrowserOutcome::CopyRequested { markdown } = export_browser
        .apply_action(mez_mux::record_browser::RecordBrowserAction::CopyActive)
        .unwrap()
    else {
        panic!("activity export expected");
    };
    let export: serde_json::Value = serde_json::from_str(&markdown).unwrap();
    let components: Vec<(u64, crate::storage::transcript::activity::ActivitySource)> =
        serde_json::from_value(export["components"].clone()).unwrap();
    assert_eq!(components.len(), entries.len());
    for ((sequence, source), entry) in components.iter().zip(&entries) {
        assert_eq!(*sequence, entry.sequence);
        assert_eq!(
            *source,
            crate::storage::transcript::activity::ActivitySource::decode(
                entry.source_text.as_deref().unwrap()
            )
            .unwrap()
        );
    }
    for source in [
        "note.txt",
        "other.txt",
        "first-effect",
        "second-effect",
        "Confirmed section 0",
        "Confirmed section 1",
    ] {
        assert!(
            read.markdown.contains(source),
            "{source}: {}",
            read.markdown
        );
    }
    set_agent_pane_screen_for_test(
        &mut service,
        "%1",
        TerminalScreen::new(Size::new(80, 20).unwrap(), 120).unwrap(),
    );
    service
        .replay_agent_presentation_entries_to_terminal_buffer("%1", &entries)
        .unwrap();
    let replay = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(replay.matches("first-effect").count(), 1);
    assert_eq!(replay.matches("second-effect").count(), 1);
    assert_eq!(
        store.inspect_presentation(&turn.conversation_id).unwrap(),
        entries
    );
}
