//! Agent prompt editing navigation tests.

use super::*;

/// Restore real snapshot topology and durable agent bindings before attaching
/// any client. The fresh editor must recall structured history and load Tab
/// candidates independently, without entering agent mode again.
#[test]
fn runtime_snapshot_restored_agent_prompt_recalls_and_completes_on_first_attach() {
    use crate::storage::snapshot::SnapshotRestoreExt;
    use mez_mux::readline::{ReadlineHistoryEntry, ReadlinePasteRange};

    let root = temp_root("snapshot-agent-prompt");
    let store = AgentTranscriptStore::new(root.join("transcript"));
    let snapshots = SnapshotRepository::new(root.join("snapshots"));
    let skill_dir = root.join("config/skills/snapshot-fixture");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: snapshot-fixture\ndescription: Snapshot completion fixture\ndiscovery: true\n---\nBody.\n",
    )
    .unwrap();
    let mut original = test_runtime_service();
    original.set_agent_transcript_store(store.clone());
    let conversation = original
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    let saved = ReadlineHistoryEntry {
        text: "recall first\nsecond".into(),
        collapsed_paste_ranges: vec![ReadlinePasteRange { start: 7, end: 19 }],
    };
    store
        .append_structured_prompt_history(&conversation, &saved)
        .unwrap();
    original.checkpoint_agent_session_metadata().unwrap();
    original
        .create_live_snapshot(&snapshots, "prompt", None)
        .unwrap();
    drop(original);

    let restored = snapshots
        .restore_session(
            "prompt",
            ResolvedShell::new(PathBuf::from("/bin/sh"), ShellSource::FallbackBinSh),
        )
        .unwrap();
    let mut service = RuntimeServiceFixture::new().build_with_session(restored.session);
    service.set_config_root(root.join("config"));
    service.set_agent_transcript_store(store);
    service
        .restore_agent_sessions_for_restored_snapshot(false)
        .unwrap();
    assert_eq!(
        service.agent_prompt_inputs_for_tests()["%1"]
            .prompt
            .buffer
            .structured_history_entry(0),
        Some(saved.clone())
    );

    let primary = service
        .attach_primary(
            "first-after-snapshot",
            true,
            Size::new(80, 24).unwrap(),
            120,
        )
        .unwrap();
    let apply = |service: &mut RuntimeSessionService, packets: &[&[u8]]| {
        let report = service
            .apply_attached_terminal_step_plan(
                &primary,
                &AttachedTerminalClientStepPlan {
                    actions: packets
                        .iter()
                        .map(|bytes| TerminalClientLoopAction::ForwardToPane(bytes.to_vec()))
                        .collect(),
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .unwrap();
        assert_eq!(report.forwarded_bytes, 0);
    };
    apply(&mut service, &[b"recall\x12"]);
    let buffer = &service.agent_prompt_inputs_for_tests()["%1"].prompt.buffer;
    assert_eq!(buffer.structured_history_entry(0), Some(saved.clone()));
    assert_eq!(buffer.expanded_line(), saved.text);
    assert_ne!(buffer.line(), saved.text, "recalled paste stays collapsed");
    if !service.agent_prompt_inputs_for_tests()["%1"].selector_extra_candidates_loaded {
        service.complete_agent_prompt_selector_refresh_for_tests("%1");
    }
    apply(&mut service, &[b"\x1b", b"\x1b", b"$snapshot-fix\t"]);
    assert_eq!(
        service.agent_prompt_inputs_for_tests()["%1"]
            .prompt
            .buffer
            .line()
            .trim_end(),
        "$snapshot-fixture"
    );
    let live = service.agent_shell_store().get("%1").unwrap();
    assert_eq!(live.session_id, conversation);
    assert_eq!(live.visibility, mez_agent::AgentShellVisibility::Visible);
    assert!(service.pending_agent_provider_tasks().is_empty());
    service.clear_agent_prompt_inputs();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn runtime_reattached_agent_prompt_recalls_saved_history_without_inheriting_draft() {
    let mut service = test_runtime_service();
    let root = temp_root("reattached-agent-prompt-history");
    let store = AgentTranscriptStore::new(root.clone());
    service.set_config_root(root.clone());
    let skill_dir = root.join("skills/reattach-fixture");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: reattach-fixture\ndescription: Generated completion fixture\ndiscovery: true\n---\nFixture body.\n",
    )
    .unwrap();
    let size = Size::new(80, 24).unwrap();
    let primary = service.attach_primary("first", true, size, 120).unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    store
        .append_prompt_history(&conversation, "saved fixture prompt")
        .unwrap();
    service.set_agent_transcript_store(store);
    service.reload_agent_prompt_history_for_pane("%1").unwrap();
    service
        .apply_attached_agent_prompt_input_for_pane(&primary, "%1", b"old client draft")
        .unwrap();
    let second_pane = service
        .session
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    let second = second_pane.as_str();
    let second_conversation = service
        .agent_shell_store_mut()
        .enter_or_resume(second)
        .unwrap()
        .session_id
        .clone();
    service.session.select_pane(&primary, "%1").unwrap();
    service.detach_primary(&primary, size).unwrap();
    let replacement = service
        .attach_primary("replacement", true, size, 121)
        .unwrap();
    assert_ne!(primary, replacement);
    let report = service
        .apply_attached_terminal_step_plan(
            &replacement,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(
                    b"saved\x12".to_vec(),
                )],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    let line = service
        .agent_prompt_inputs_for_tests()
        .get("%1")
        .unwrap()
        .prompt
        .buffer
        .line()
        .to_owned();
    let session = service.agent_shell_store().get("%1").unwrap();
    let binding = (session.session_id.clone(), session.visibility);
    if !service.agent_prompt_inputs_for_tests()["%1"].selector_extra_candidates_loaded {
        service.complete_agent_prompt_selector_refresh_for_tests("%1");
    }
    service
        .apply_attached_terminal_step_plan(
            &replacement,
            &AttachedTerminalClientStepPlan {
                actions: vec![
                    TerminalClientLoopAction::ForwardToPane(b"\x1b".to_vec()),
                    TerminalClientLoopAction::ForwardToPane(b"\x1b".to_vec()),
                    TerminalClientLoopAction::ForwardToPane(b"$reattach-fix\t".to_vec()),
                ],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    let completed = service.agent_prompt_inputs_for_tests()["%1"]
        .prompt
        .buffer
        .line()
        .to_owned();
    service.session.select_pane(&replacement, second).unwrap();
    let sibling_report = service
        .apply_attached_terminal_step_plan(
            &replacement,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(
                    b"saved\x12".to_vec(),
                )],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    if !service.agent_prompt_inputs_for_tests()[second].selector_extra_candidates_loaded {
        service.complete_agent_prompt_selector_refresh_for_tests(second);
    }
    let sibling_line = service.agent_prompt_inputs_for_tests()[second]
        .prompt
        .buffer
        .line()
        .to_owned();
    let sibling_tab = service
        .apply_attached_terminal_step_plan(
            &replacement,
            &AttachedTerminalClientStepPlan {
                actions: vec![
                    TerminalClientLoopAction::ForwardToPane(b"\x1b".to_vec()),
                    TerminalClientLoopAction::ForwardToPane(b"\x1b".to_vec()),
                    TerminalClientLoopAction::ForwardToPane(b"$reattach-fix\t".to_vec()),
                ],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    let sibling_completed = service.agent_prompt_inputs_for_tests()[second]
        .prompt
        .buffer
        .line()
        .to_owned();
    let sibling = service.agent_shell_store().get(second).unwrap();
    let sibling_binding = (sibling.session_id.clone(), sibling.visibility);
    let first_line_after_focus = service.agent_prompt_inputs_for_tests()["%1"]
        .prompt
        .buffer
        .line()
        .to_owned();
    service.clear_agent_prompt_inputs();
    fs::remove_dir_all(root).unwrap();
    assert_eq!(report.forwarded_bytes, 0);
    assert_eq!(
        binding,
        (conversation, mez_agent::AgentShellVisibility::Visible)
    );
    assert_eq!(line, "saved fixture prompt");
    assert_eq!(completed.trim_end(), "$reattach-fixture");
    assert_eq!(sibling_report.forwarded_bytes, 0);
    assert_eq!(
        sibling_binding,
        (
            second_conversation,
            mez_agent::AgentShellVisibility::Visible
        )
    );
    // Recall is intentionally shared across conversations; editor drafts are not.
    assert_eq!(sibling_line, "saved fixture prompt");
    assert_eq!(sibling_tab.forwarded_bytes, 0);
    assert_eq!(sibling_completed.trim_end(), "$reattach-fixture");
    assert_eq!(first_line_after_focus, completed);
}

/// Unreadable recall is local to the editor. Both halves of a split paste
/// still reach it, and a fresh client can load history once the store is fixed.
#[test]
fn runtime_reattached_agent_prompt_recall_failure_is_advisory() {
    let root = temp_root("reattached-recall-failure");
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_runtime_service();
    let size = Size::new(80, 24).unwrap();
    let first = service.attach_primary("first", true, size, 120).unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service.set_agent_transcript_store(store.clone());
    service.set_agent_pane_screen("%1", &conversation, TerminalScreen::new(size, 10).unwrap());
    let before = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines();
    let history_path = store.prompt_history_file(&conversation).unwrap();
    fs::create_dir_all(history_path.parent().unwrap()).unwrap();
    fs::write(&history_path, b"not a database").unwrap();
    assert!(store.structured_prompt_history(&conversation).is_err());

    service.detach_primary(&first, size).unwrap();
    let second = service.attach_primary("second", true, size, 121).unwrap();
    let input = |service: &mut RuntimeSessionService, client, bytes: &[u8]| {
        let report = service
            .apply_attached_terminal_step_plan(
                client,
                &AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(bytes.to_vec())],
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .unwrap();
        assert_eq!(report.forwarded_bytes, 0);
    };
    input(&mut service, &second, b"draft \x1b[200~first\n");
    assert!(
        service
            .primary_error_status_overlay()
            .is_some_and(|text| text.contains("prompt history unavailable"))
    );
    input(&mut service, &second, b"second\x1b[201~ tail");
    let editor = &service.agent_prompt_inputs_for_tests()["%1"];
    assert_eq!(editor.prompt.buffer.line(), "draft first\nsecond tail");
    assert!(editor.prompt.buffer.history().is_empty());
    assert!(service.primary_error_status_overlay().is_none());
    assert_eq!(
        service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines(),
        before
    );
    assert!(!store.presentation_path(&conversation).unwrap().exists());

    service.detach_primary(&second, size).unwrap();
    fs::remove_file(history_path).unwrap();
    store
        .append_prompt_history(&conversation, "healthy recall")
        .unwrap();
    let third = service.attach_primary("third", true, size, 122).unwrap();
    assert!(service.primary_error_status_overlay().is_none());
    input(&mut service, &third, b"healthy\x12");
    assert_eq!(
        service.agent_prompt_inputs_for_tests()["%1"]
            .prompt
            .buffer
            .line(),
        "healthy recall"
    );
    assert!(service.pending_agent_provider_tasks().is_empty());
    service.clear_agent_prompt_inputs();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies shared prompt history remains editor-only until a recalled prompt
/// is submitted into the currently bound conversation.
///
/// Loading or browsing history from another conversation must not append pane
/// rows or presentation records. Submission records the recalled prompt once
/// under the active conversation and never under its original conversation.
#[test]
fn runtime_shared_prompt_history_does_not_bleed_into_pane_logs() {
    let mut service = test_runtime_service();
    let transcript_store = AgentTranscriptStore::new(temp_root("shared-prompt-no-log-bleed"));
    transcript_store
        .append_prompt_history("conversation-a", "prompt from a")
        .unwrap();
    transcript_store
        .append_prompt_history("conversation-b", "prompt from b")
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
        .agent_shell_store_mut()
        .bind_conversation("%1", "conversation-b", 0)
        .unwrap();
    service.set_agent_pane_screen(
        "%1",
        "conversation-b",
        TerminalScreen::new(Size::new(80, 24).unwrap(), 10).unwrap(),
    );
    let screen_before = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines();

    service.reload_agent_prompt_history_for_pane("%1").unwrap();
    assert_eq!(
        service
            .agent_prompt_inputs_for_tests()
            .get("%1")
            .unwrap()
            .prompt
            .buffer
            .history(),
        &[String::from("prompt from a"), String::from("prompt from b")]
    );
    assert_eq!(
        service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines(),
        screen_before
    );
    assert!(
        !transcript_store
            .presentation_path("conversation-a")
            .unwrap()
            .exists()
    );
    assert!(
        !transcript_store
            .presentation_path("conversation-b")
            .unwrap()
            .exists()
    );

    service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(b"\x1b[A".to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    assert_eq!(
        service
            .agent_prompt_inputs_for_tests()
            .get("%1")
            .unwrap()
            .prompt
            .buffer
            .line(),
        "prompt from b"
    );
    assert_eq!(
        service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines(),
        screen_before
    );
    assert!(
        !transcript_store
            .presentation_path("conversation-a")
            .unwrap()
            .exists()
    );
    assert!(
        !transcript_store
            .presentation_path("conversation-b")
            .unwrap()
            .exists()
    );

    service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(b"\r".to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    assert!(
        !transcript_store
            .presentation_path("conversation-a")
            .unwrap()
            .exists()
    );
    let entries = transcript_store
        .inspect_presentation("conversation-b")
        .unwrap();
    let submitted_prompts = entries
        .iter()
        .filter(|entry| entry.source_text.as_deref() == Some("prompt from b"))
        .collect::<Vec<_>>();
    assert_eq!(submitted_prompts.len(), 1, "{entries:?}");
}

/// Verifies Up/Down move through soft-wrapped prompt rows before history.
///
/// Long single-line drafts can occupy multiple visible rows, but ordinary Up
/// and Down keys still operate on the rendered prompt rows before falling back
/// to the submitted-prompt history contract at the first or last row.
#[test]
fn runtime_agent_prompt_up_moves_within_soft_wrapped_draft_before_history() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(22, 8).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.reload_agent_prompt_history_for_pane("%1").unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(22, 8).unwrap(), 10).unwrap(),
    );
    {
        let prompt_state = service
            .agent_prompt_inputs_mut_for_tests()
            .get_mut("%1")
            .unwrap();
        prompt_state.prompt.buffer.set_history(vec![
            "first saved prompt".to_string(),
            "second saved prompt".to_string(),
        ]);
        prompt_state
            .prompt
            .buffer
            .set_line("alpha beta gamma delta");
    }
    let original_cursor = service
        .agent_prompt_inputs_for_tests()
        .get("%1")
        .unwrap()
        .prompt
        .buffer
        .cursor();

    let report = service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(b"\x1b[A".to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();

    assert_eq!(report.forwarded_bytes, 0);
    assert_eq!(report.agent_prompt_inputs_applied, 1);
    let prompt_state = service.agent_prompt_inputs_for_tests().get("%1").unwrap();
    assert_eq!(prompt_state.prompt.buffer.line(), "alpha beta gamma delta");
    assert!(prompt_state.prompt.buffer.cursor() < original_cursor);

    service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(b"\x1b[B".to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    let prompt_state = service.agent_prompt_inputs_for_tests().get("%1").unwrap();
    assert_eq!(prompt_state.prompt.buffer.line(), "alpha beta gamma delta");

    service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(b"\x1b[A".to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(b"\x1b[A".to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    let prompt_state = service.agent_prompt_inputs_for_tests().get("%1").unwrap();
    assert_eq!(prompt_state.prompt.buffer.line(), "second saved prompt");
}

/// Verifies pane-local agent prompt navigation uses the rendered pane width
/// after reserving the shared right divider.
///
/// Split-pane agent prompts must wrap and move vertically on the same columns
/// the terminal renderer uses. Otherwise Up can move the cursor sideways on the
/// current visual row instead of to the row above.
#[test]
fn runtime_agent_prompt_navigation_uses_split_pane_render_width() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(30, 8).unwrap(), 120)
        .unwrap();
    service
        .session
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    service.session.select_pane(&primary, "%1").unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.reload_agent_prompt_history_for_pane("%1").unwrap();
    {
        let prompt_state = service
            .agent_prompt_inputs_mut_for_tests()
            .get_mut("%1")
            .unwrap();
        prompt_state.prompt.buffer.set_line("abcde fghij klmno");
    }
    let original_cursor = service
        .agent_prompt_inputs_for_tests()
        .get("%1")
        .unwrap()
        .prompt
        .buffer
        .cursor();

    let report = service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(b"\x1b[A".to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();

    assert_eq!(report.forwarded_bytes, 0);
    assert_eq!(report.agent_prompt_inputs_applied, 1);
    let prompt_state = service.agent_prompt_inputs_for_tests().get("%1").unwrap();
    assert_eq!(prompt_state.prompt.buffer.line(), "abcde fghij klmno");
    assert!(prompt_state.prompt.buffer.cursor() < original_cursor);
    assert_eq!(prompt_state.prompt.buffer.cursor(), "abcde".len());
}

/// Verifies wrapped agent prompt navigation scrolls the visible prompt window
/// to keep the editing cursor on-screen.
///
/// Agent prompt rendering caps visible input rows at half the pane body. Moving
/// upward through a taller multiline draft must shift the rendered prompt
/// window instead of leaving the cursor on an off-screen row that cannot be
/// edited in place.
#[test]
fn runtime_agent_prompt_navigation_scrolls_visible_rows_with_cursor() {
    let mut service = test_runtime_service_with_size(Size::new(24, 8).unwrap());
    let primary = service
        .attach_primary("primary", true, Size::new(24, 8).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.reload_agent_prompt_history_for_pane("%1").unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(24, 8).unwrap(), 10).unwrap(),
    );
    {
        let prompt_state = service
            .agent_prompt_inputs_mut_for_tests()
            .get_mut("%1")
            .unwrap();
        prompt_state
            .prompt
            .buffer
            .set_line("row1\nrow2\nrow3\nrow4\nrow5\nrow6\nrow7");
    }

    let report = service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(
                    b"\x1b[A\x1b[A\x1b[A\x1b[A\x1b[A\x1b[A".to_vec(),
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
    assert_eq!(report.agent_prompt_inputs_applied, 1);
    let prompt_state = service.agent_prompt_inputs_for_tests().get("%1").unwrap();
    assert_eq!(prompt_state.prompt.buffer.cursor(), "row1".len());
    let config = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap();
    let view = service
        .render_client_view(ClientViewRole::Primary, Size::new(24, 8).unwrap(), &config)
        .unwrap()
        .unwrap();
    let view_text = view.lines.join("\n");
    assert!(view_text.contains("⟩ row1"), "{view_text}");
    assert!(!view_text.contains("row7"), "{view_text}");
}

/// Verifies pane-local prompt height changes immediately resize only the owning
/// PTY. Split panes can hold prompts with different wrapped heights, so typing
/// into one pane must not leave that pane at a stale process size or borrow the
/// sibling pane's prompt reservation.
#[test]
fn runtime_agent_prompt_height_resize_is_pane_local() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(30, 8).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let second_pane = service
        .split_pane_with_process(&primary, SplitDirection::Vertical, Some("cat >/dev/null"))
        .unwrap()
        .pane_id;
    service.session.select_pane(&primary, "%1").unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.reload_agent_prompt_history_for_pane("%1").unwrap();

    let initial_first = service.find_pane_descriptor("%1").unwrap().size;
    let initial_second = service
        .find_pane_descriptor(second_pane.as_str())
        .unwrap()
        .size;
    let report = service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(
                    b"alpha beta gamma delta".to_vec(),
                )],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();

    assert_eq!(report.agent_prompt_inputs_applied, 1);
    assert!(report.view_refresh_required);
    let resized_first = service.find_pane_descriptor("%1").unwrap().size;
    let resized_second = service
        .find_pane_descriptor(second_pane.as_str())
        .unwrap()
        .size;

    assert_eq!(resized_first.columns, initial_first.columns);
    assert!(
        resized_first.rows < initial_first.rows,
        "owning pane PTY should shrink when its prompt wraps: {initial_first:?} -> {resized_first:?}"
    );
    assert_eq!(resized_second, initial_second);

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies application-cursor-mode arrows still drive agent prompt navigation.
///
/// PTY applications can leave the pane in application cursor mode, which causes
/// the attached terminal router to forward SS3 arrow sequences. The
/// Mezzanine-owned agent prompt must normalize those bytes before applying
/// readline navigation.
#[test]
fn runtime_agent_prompt_accepts_application_cursor_arrow_sequences() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(22, 8).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.reload_agent_prompt_history_for_pane("%1").unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(22, 8).unwrap(), 10).unwrap(),
    );
    {
        let prompt_state = service
            .agent_prompt_inputs_mut_for_tests()
            .get_mut("%1")
            .unwrap();
        prompt_state
            .prompt
            .buffer
            .set_line("alpha beta gamma delta");
    }
    let original_cursor = service
        .agent_prompt_inputs_for_tests()
        .get("%1")
        .unwrap()
        .prompt
        .buffer
        .cursor();

    let report = service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(b"\x1bOA".to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();

    assert_eq!(report.forwarded_bytes, 0);
    assert_eq!(report.agent_prompt_inputs_applied, 1);
    let prompt_state = service.agent_prompt_inputs_for_tests().get("%1").unwrap();
    assert_eq!(prompt_state.prompt.buffer.line(), "alpha beta gamma delta");
    assert!(prompt_state.prompt.buffer.cursor() < original_cursor);
}

/// Verifies runtime agent prompts keep Up/Down within explicit multiline draft
/// rows before recalling submitted prompt history.
#[test]
fn runtime_agent_prompt_up_moves_within_multiline_draft_before_history() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(24, 8).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.reload_agent_prompt_history_for_pane("%1").unwrap();
    service.set_pane_screen(
        "%1".to_string(),
        TerminalScreen::new(Size::new(24, 8).unwrap(), 10).unwrap(),
    );
    {
        let prompt_state = service
            .agent_prompt_inputs_mut_for_tests()
            .get_mut("%1")
            .unwrap();
        prompt_state.prompt.buffer.set_history(vec![
            "first saved prompt".to_string(),
            "second saved prompt".to_string(),
        ]);
        prompt_state
            .prompt
            .buffer
            .set_line("first line\nsecond line\nthird line");
    }

    let original_cursor = service
        .agent_prompt_inputs_for_tests()
        .get("%1")
        .unwrap()
        .prompt
        .buffer
        .cursor();
    let report = service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(b"\x1b[A".to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();

    assert_eq!(report.forwarded_bytes, 0);
    assert_eq!(report.agent_prompt_inputs_applied, 1);
    let prompt_state = service.agent_prompt_inputs_for_tests().get("%1").unwrap();
    assert_eq!(
        prompt_state.prompt.buffer.line(),
        "first line\nsecond line\nthird line"
    );
    assert!(prompt_state.prompt.buffer.cursor() < original_cursor);
}

/// Verifies that pane-local agent mode does not make the primary client modal.
/// Mux navigation can still focus another pane, and ordinary text input after
/// that focus change must go to the newly active shell instead of being
/// captured by the original pane's agent prompt.
#[test]
fn runtime_agent_prompt_allows_navigation_and_other_pane_input() {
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
    let input = b"echo outside agent\n".to_vec();
    let step = AttachedTerminalClientStepPlan {
        actions: vec![
            TerminalClientLoopAction::ExecuteMux(MuxAction::SplitPaneVertical),
            TerminalClientLoopAction::ForwardToPane(input.clone()),
        ],
        output_lines: Vec::new(),
        output_line_style_spans: Vec::new(),
        input_hangup: false,
        output_hangup: false,
        error_roles: Vec::new(),
    };

    let report = service
        .apply_attached_terminal_step_plan(&primary, &step)
        .unwrap();

    assert_eq!(report.mux_actions_applied, 1);
    assert_eq!(report.forwarded_bytes, input.len());
    assert_eq!(report.agent_prompt_inputs_applied, 0);
    assert!(service.pending_agent_provider_tasks().is_empty());
    assert_eq!(
        service.session().windows()[0].active_pane().id.as_str(),
        "%2"
    );
    assert!(!service.agent_prompt_inputs_for_tests().contains_key("%2"));
    service.terminate_all_pane_processes().unwrap();
}
