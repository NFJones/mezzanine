//! Agent shell records tests.

use super::*;

/// Returns the registered agent command line for one overlay selection.
///
/// Overlay selections carry only opaque identities, so tests resolve the
/// product-registered target instead of reading a command string that rendered
/// text could have supplied.
fn registered_agent_command(
    service: &crate::runtime::RuntimeSessionService,
    selection_index: usize,
) -> Option<String> {
    service
        .primary_display_overlay_action_targets()
        .get(selection_index)
        .and_then(|target| target.agent_command_line())
}

/// Verifies agent-shell record browsers keep their typed browser state after
/// the Markdown display response opens the primary overlay.
///
/// `/show-issues` and `/show-memories` cross a JSON display-response boundary
/// before the terminal UI decides whether to open a modal pager. Retaining the
/// browser beside the rendered overlay is the prerequisite for later key-driven
/// filtering, detail navigation, and save prompts to act on structured browser
/// state instead of reparsing displayed Markdown.
#[test]
fn runtime_agent_shell_record_browser_display_retains_overlay_state() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 12).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    let browser = mez_mux::record_browser::RecordBrowser::new(
        "Issues",
        vec![mez_mux::record_browser::RecordBrowserRecord {
            id: "issue-1".to_string(),
            open_command: Some("/show-issues issue-1".to_string()),
            title: "First issue".to_string(),
            metadata: vec![("kind".to_string(), "task".to_string())],
            markdown: "Body".to_string(),
        }],
        Vec::new(),
    )
    .unwrap();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: "# Issues\n\n- [`issue-1`](mez-agent:%2Fshow-issues%20issue-1)".to_string(),
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();

    let overlay = service
        .primary_display_overlay()
        .expect("record-browser display should open an overlay");
    let record_browser = overlay
        .record_browser
        .as_ref()
        .expect("overlay should retain record-browser state");
    assert_eq!(record_browser.pane_id, pane_id);
    assert_eq!(record_browser.command, "show-issues");
    assert_eq!(record_browser.browser.render_page().title, "Issues");
    assert!(service.pending_record_browser_overlays_is_empty());
}

/// Verifies `y` copies the focused record's canonical detail source through
/// the shared paste buffer and host clipboard adapter without closing the pager.
#[test]
fn runtime_record_browser_copy_key_copies_focused_record_to_clipboard() {
    let _clipboard_guard = TEST_HOST_CLIPBOARD_TEST_LOCK.lock().unwrap();
    TEST_HOST_CLIPBOARD_WRITES.lock().unwrap().clear();
    let mut service = test_runtime_service();
    *service.host_clipboard_mut_for_tests() =
        HostClipboard::new(record_host_clipboard_copy, empty_host_clipboard_read);
    let primary = service
        .attach_primary("primary", true, Size::new(80, 12).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    let browser = mez_mux::record_browser::RecordBrowser::new(
        "Issues",
        vec![mez_mux::record_browser::RecordBrowserRecord {
            id: "issue-copy".to_string(),
            open_command: Some("/show-issues issue-copy".to_string()),
            title: "Copy me".to_string(),
            metadata: vec![("kind".to_string(), "task".to_string())],
            markdown: "Copy body".to_string(),
        }],
        Vec::new(),
    )
    .unwrap();
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();

    apply_record_browser_input(&mut service, &primary, b"y");

    let copied = service.paste_buffers().get("record-browser").unwrap();
    assert!(copied.contains("# Copy me"), "{copied}");
    assert!(copied.contains("Copy body"), "{copied}");
    assert_eq!(
        TEST_HOST_CLIPBOARD_WRITES.lock().unwrap().as_slice(),
        [copied]
    );
    let overlay = service.primary_display_overlay().unwrap();
    assert!(overlay.record_browser.is_some());
    assert!(
        overlay
            .lines
            .iter()
            .all(|line| !line.contains("Error:") && !line.contains("copied to clipboard")),
        "{:?}",
        overlay.lines
    );
    assert_eq!(
        service.primary_error_status_overlay(),
        Some("mez: Focused record copied to clipboard.")
    );
    let config = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap();
    let view = service
        .render_client_view(ClientViewRole::Primary, Size::new(80, 12).unwrap(), &config)
        .unwrap()
        .unwrap();
    let notice_row = view
        .lines
        .iter()
        .position(|line| line.contains("Focused record copied to clipboard"))
        .expect("copy success notice should be rendered");
    assert!(
        view.line_style_spans[notice_row].iter().any(|span| {
            span.rendition == config.ui_theme.colors.agent_status_running.rendition()
        })
    );
}

/// Verifies a failed host clipboard write keeps the focused record available in
/// the internal copy buffer and reports the failure without dismissing the pager.
#[test]
fn runtime_record_browser_copy_key_reports_host_clipboard_failure() {
    let _clipboard_guard = TEST_HOST_CLIPBOARD_TEST_LOCK.lock().unwrap();
    TEST_HOST_CLIPBOARD_WRITES.lock().unwrap().clear();
    let mut service = test_runtime_service();
    *service.host_clipboard_mut_for_tests() =
        HostClipboard::new(record_failed_host_clipboard_copy, empty_host_clipboard_read);
    let primary = service
        .attach_primary("primary", true, Size::new(80, 12).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    let browser = mez_mux::record_browser::RecordBrowser::new(
        "Issues",
        vec![mez_mux::record_browser::RecordBrowserRecord {
            id: "issue-copy-failure".to_string(),
            open_command: Some("/show-issues issue-copy-failure".to_string()),
            title: "Copy failure".to_string(),
            metadata: Vec::new(),
            markdown: "Retained body".to_string(),
        }],
        Vec::new(),
    )
    .unwrap();
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();

    apply_record_browser_input(&mut service, &primary, b"y");

    assert!(
        service
            .paste_buffers()
            .get("record-browser")
            .is_some_and(|copied| copied.contains("Retained body"))
    );
    assert!(service.primary_display_overlay().is_some());
    assert!(
        service
            .primary_display_overlay()
            .unwrap()
            .lines
            .iter()
            .any(|line| {
                line.contains("Could not copy the focused record to the host clipboard")
            })
    );
    assert!(service.primary_error_status_overlay().is_none());
}

/// Verifies record-browser arrows cycle across rows and Ctrl+Up/Ctrl+Down move
/// the retained cursor by five records.
///
/// Browsing long record lists must remain fast without losing a stable logical
/// selection, including when movement crosses either end of the list.
#[test]
fn runtime_record_browser_cursor_wraps_and_ctrl_arrows_move_five_records() {
    let mut service = test_runtime_service();
    let size = Size::new(80, 30).unwrap();
    let primary = service.attach_primary("primary", true, size, 120).unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    let records = (0..100)
        .map(|index| mez_mux::record_browser::RecordBrowserRecord {
            id: format!("issue-{index}"),
            open_command: Some(format!("/show-issues issue-{index}")),
            title: format!("Issue {index}"),
            metadata: Vec::new(),
            markdown: String::new(),
        })
        .collect();
    let browser =
        mez_mux::record_browser::RecordBrowser::new("Issues", records, Vec::new()).unwrap();
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();

    apply_record_browser_input(&mut service, &primary, b"\x1b[1;5B");
    assert_eq!(
        service
            .primary_display_overlay()
            .unwrap()
            .record_browser
            .as_ref()
            .unwrap()
            .browser
            .active_record_id(),
        Some("issue-5")
    );

    apply_record_browser_input(&mut service, &primary, b"\x1b[1;5A");
    assert_eq!(
        service
            .primary_display_overlay()
            .unwrap()
            .record_browser
            .as_ref()
            .unwrap()
            .browser
            .active_record_id(),
        Some("issue-0")
    );

    apply_record_browser_input(&mut service, &primary, b"\x1b[A");
    assert_eq!(
        service
            .primary_display_overlay()
            .unwrap()
            .record_browser
            .as_ref()
            .unwrap()
            .browser
            .active_record_id(),
        Some("issue-99")
    );
    apply_record_browser_input(&mut service, &primary, b"\x1b[B");
    assert_eq!(
        service
            .primary_display_overlay()
            .unwrap()
            .record_browser
            .as_ref()
            .unwrap()
            .browser
            .active_record_id(),
        Some("issue-0")
    );
}

/// Verifies submitting the generic pager search keeps its match highlight and
/// narrows a record-browser list to matching rows.
///
/// Record lists can contain many similarly shaped rows, so search must reduce
/// the browsable set rather than only moving the viewport to one substring.
#[test]
fn runtime_record_browser_search_filters_rows_while_retaining_match_state() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 12).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    let browser = mez_mux::record_browser::RecordBrowser::new(
        "Issues",
        vec![
            mez_mux::record_browser::RecordBrowserRecord {
                id: "issue-match".to_string(),
                open_command: Some("/show-issues issue-match".to_string()),
                title: "Needle issue".to_string(),
                metadata: Vec::new(),
                markdown: String::new(),
            },
            mez_mux::record_browser::RecordBrowserRecord {
                id: "issue-other".to_string(),
                open_command: Some("/show-issues issue-other".to_string()),
                title: "Other issue".to_string(),
                metadata: Vec::new(),
                markdown: String::new(),
            },
        ],
        Vec::new(),
    )
    .unwrap();
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();

    apply_record_browser_input(&mut service, &primary, b"/");
    apply_record_browser_input(&mut service, &primary, b"Needle");
    apply_record_browser_input(&mut service, &primary, b"\r");

    let overlay = service.primary_display_overlay().unwrap();
    assert_eq!(overlay.search_query.as_deref(), Some("Needle"));
    assert!(overlay.search_match.is_some());
    assert!(
        overlay
            .lines
            .iter()
            .any(|line| line.contains("issue-match"))
    );
    assert!(
        !overlay
            .lines
            .iter()
            .any(|line| line.contains("issue-other"))
    );
    assert_eq!(overlay.selections.len(), 1);
}

/// Verifies kind-selector navigation preserves the retained record cursor.
///
/// The selector and record links share an overlay presentation, but moving a
/// selector row must not replace the selected record that the browser retains
/// for later detail navigation.
#[test]
fn runtime_record_browser_kind_selector_navigation_preserves_record_cursor() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 12).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    let mut browser = mez_mux::record_browser::RecordBrowser::new(
        "Issues",
        vec![
            mez_mux::record_browser::RecordBrowserRecord {
                id: "issue-1".to_string(),
                open_command: Some("/show-issues issue-1".to_string()),
                title: "First issue".to_string(),
                metadata: vec![("kind".to_string(), "task".to_string())],
                markdown: "First body".to_string(),
            },
            mez_mux::record_browser::RecordBrowserRecord {
                id: "issue-2".to_string(),
                open_command: Some("/show-issues issue-2".to_string()),
                title: "Second issue".to_string(),
                metadata: vec![("kind".to_string(), "defect".to_string())],
                markdown: "Second body".to_string(),
            },
        ],
        vec![
            mez_mux::record_browser::RecordBrowserFilterChoice {
                label: "all kinds".to_string(),
                value: String::new(),
            },
            mez_mux::record_browser::RecordBrowserFilterChoice {
                label: "defect".to_string(),
                value: "defect".to_string(),
            },
        ],
    )
    .unwrap();
    browser.set_table_id_column("Issue");
    browser.set_table_columns_with_labels(vec![
        ("Summary".to_string(), "summary".to_string()),
        ("Kind".to_string(), "kind".to_string()),
    ]);
    browser.set_active_index(1);
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();

    apply_record_browser_input(&mut service, &primary, b"k");
    let overlay = service
        .primary_display_overlay()
        .expect("kind selector should retain the display overlay");
    assert!(
        service
            .primary_display_overlay_action_targets()
            .iter()
            .all(|target| target.agent_command_line().is_none()),
        "kind-selector focus must exclude record-link selections: {:?}",
        overlay.selections
    );
    let selector_view = service
        .render_client_view(
            ClientViewRole::Primary,
            Size::new(80, 12).unwrap(),
            &TerminalClientLoopConfig::default(),
        )
        .unwrap()
        .unwrap();
    let all_kinds_row = selector_view
        .lines
        .iter()
        .position(|line| line.contains("all kinds"))
        .expect("kind selector should render the all-kinds choice");
    let defect_row = selector_view
        .lines
        .iter()
        .position(|line| line.contains("defect"))
        .expect("kind selector should render the defect choice");
    let all_kinds_column =
        display_column_for_fragment(&selector_view.lines[all_kinds_row], "all kinds");
    let defect_column = display_column_for_fragment(&selector_view.lines[defect_row], "defect");
    let active_rendition = styled_line_rendition_at(
        &TerminalStyledLine {
            text: selector_view.lines[all_kinds_row].clone(),
            style_spans: selector_view.line_style_spans[all_kinds_row].clone(),
            copy_text: None,
            copy_source: None,
            presentation: None,
        },
        all_kinds_column,
    );
    let inactive_rendition = styled_line_rendition_at(
        &TerminalStyledLine {
            text: selector_view.lines[defect_row].clone(),
            style_spans: selector_view.line_style_spans[defect_row].clone(),
            copy_text: None,
            copy_source: None,
            presentation: None,
        },
        defect_column,
    );
    assert_eq!(
        active_rendition.foreground,
        Some(service.ui_theme().colors.agent_model.foreground)
    );
    assert_eq!(
        active_rendition.background,
        Some(service.ui_theme().colors.agent_model.background)
    );
    assert_eq!(
        inactive_rendition.foreground,
        Some(service.ui_theme().colors.display_overlay.foreground)
    );
    assert_eq!(inactive_rendition.background, None);

    apply_record_browser_input(&mut service, &primary, b"\x1b[B");

    let moved_view = service
        .render_client_view(
            ClientViewRole::Primary,
            Size::new(80, 12).unwrap(),
            &TerminalClientLoopConfig::default(),
        )
        .unwrap()
        .unwrap();
    let moved_all_kinds_rendition = styled_line_rendition_at(
        &TerminalStyledLine {
            text: moved_view.lines[all_kinds_row].clone(),
            style_spans: moved_view.line_style_spans[all_kinds_row].clone(),
            copy_text: None,
            copy_source: None,
            presentation: None,
        },
        all_kinds_column,
    );
    let moved_defect_rendition = styled_line_rendition_at(
        &TerminalStyledLine {
            text: moved_view.lines[defect_row].clone(),
            style_spans: moved_view.line_style_spans[defect_row].clone(),
            copy_text: None,
            copy_source: None,
            presentation: None,
        },
        defect_column,
    );
    assert_eq!(
        moved_all_kinds_rendition.foreground,
        Some(service.ui_theme().colors.display_overlay.foreground)
    );
    assert_eq!(moved_all_kinds_rendition.background, None);
    assert_eq!(
        moved_defect_rendition.foreground,
        Some(service.ui_theme().colors.agent_model.foreground)
    );
    assert_eq!(
        moved_defect_rendition.background,
        Some(service.ui_theme().colors.agent_model.background)
    );

    let browser = &service
        .primary_display_overlay()
        .unwrap()
        .record_browser
        .as_ref()
        .unwrap()
        .browser;
    assert_eq!(browser.active_index(), 1);
    assert_eq!(browser.active_record_id(), Some("issue-2"));
    assert_eq!(
        browser
            .prompt_selection()
            .map(|selection| selection.active_index),
        Some(1)
    );
}

/// Verifies an overflowing kind selector scrolls its End-selected option into
/// the modal viewport instead of leaving keyboard focus on an invisible row.
#[test]
fn runtime_record_browser_kind_selector_keeps_end_selection_visible() {
    let size = Size::new(80, 6).unwrap();
    let mut service = test_runtime_service();
    let primary = service.attach_primary("primary", true, size, 120).unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    let choices = (0..8)
        .map(|index| mez_mux::record_browser::RecordBrowserFilterChoice {
            label: format!("kind-{index}"),
            value: format!("kind-{index}"),
        })
        .collect();
    let browser = mez_mux::record_browser::RecordBrowser::new(
        "Issues",
        vec![mez_mux::record_browser::RecordBrowserRecord {
            id: "issue-1".to_string(),
            open_command: Some("/show-issues issue-1".to_string()),
            title: "First issue".to_string(),
            metadata: Vec::new(),
            markdown: "Body".to_string(),
        }],
        choices,
    )
    .unwrap();
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();

    apply_record_browser_input(&mut service, &primary, b"k");
    apply_record_browser_input(&mut service, &primary, b"\x1b[F");

    let overlay = service.primary_display_overlay().unwrap();
    assert_eq!(overlay.active_selection_index, Some(7));
    assert!(mez_mux::overlay::overlay_selection_index_is_visible(
        overlay, 7, size
    ));
}

/// Verifies returning from a deeply scrolled detail restores visible list rows
/// immediately, without a follow-up arrow or wheel event repairing the viewport.
///
/// Both a single-row table and a scrolled multi-row table retain their focused
/// record and list offset. Resizing while detail is open additionally requires
/// the restored viewport to be clamped to the new layout rather than blindly
/// reusing coordinates from the old terminal size.
#[test]
fn runtime_record_browser_detail_return_restores_visible_list_viewport() {
    for (record_count, resize) in [(1, false), (20, false), (20, true)] {
        let mut service = test_runtime_service();
        let mut size = Size::new(120, 12).unwrap();
        let primary = service.attach_primary("primary", true, size, 120).unwrap();
        let pane_id = service.active_pane_id().unwrap().to_string();
        let records = (0..record_count)
            .map(|index| mez_mux::record_browser::RecordBrowserRecord {
                id: format!("issue-{index}"),
                open_command: Some(format!("/show-issues issue-{index}")),
                title: format!("Issue {index}"),
                metadata: vec![("summary".to_string(), format!("Issue {index}"))],
                markdown: "Detail paragraph.\n\n".repeat(200),
            })
            .collect();
        let mut browser =
            mez_mux::record_browser::RecordBrowser::new("Issues", records, Vec::new()).unwrap();
        browser.set_table_id_column("Issue");
        browser.set_table_columns_with_labels(vec![("Summary".to_string(), "summary".to_string())]);
        let page = browser.render_page();
        service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
        let response = crate::runtime::runtime_agent_shell_command_response_json(
            &pane_id,
            "/show-issues",
            Some(&crate::runtime::AgentShellCommandOutcome::Display {
                command: "show-issues".to_string(),
                body: page.raw_markdown,
            }),
        );
        service
            .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
            .unwrap();
        for _ in 1..record_count {
            apply_record_browser_input(&mut service, &primary, b"\x1b[B");
        }
        let list = service.primary_display_overlay().unwrap();
        let list_offset = list.scroll_offset;
        let list_lines = list.lines.len();
        let active_id = list
            .record_browser
            .as_ref()
            .unwrap()
            .browser
            .active_record_id()
            .unwrap()
            .to_string();
        apply_record_browser_input(&mut service, &primary, b"\r");
        for _ in 0..10 {
            apply_record_browser_input(&mut service, &primary, b"\x1b[6~");
        }
        assert!(service.primary_display_overlay().unwrap().scroll_offset > list_lines);
        if resize {
            size = Size::new(80, 30).unwrap();
            service
                .resize_attached_primary_terminal(&primary, size)
                .unwrap();
        }
        apply_record_browser_input(&mut service, &primary, b"\x1b");
        let list = service.primary_display_overlay().unwrap();
        assert!(
            !list
                .record_browser
                .as_ref()
                .unwrap()
                .browser
                .is_detail_view()
        );
        assert_eq!(
            list.record_browser
                .as_ref()
                .unwrap()
                .browser
                .active_record_id(),
            Some(active_id.as_str())
        );
        assert!(
            mez_mux::overlay::overlay_selection_index_is_visible(
                list,
                list.active_selection_index.unwrap(),
                size
            ),
            "returned list must immediately show its focused record: {list:?}"
        );
        if !resize {
            assert_eq!(list.scroll_offset, list_offset);
        }
        apply_record_browser_input(&mut service, &primary, b"\r");
        assert_eq!(service.primary_display_overlay().unwrap().scroll_offset, 0);
    }
}

/// Verifies retained record browsers reflow from raw Markdown when the primary
/// terminal becomes narrower and paginate the resulting physical rows.
///
/// Rewrapping previously rendered strings would compound indentation and lose
/// Markdown structure. The resize path must instead rerender the retained
/// browser, bound every selectable body row after its two-cell gutter, and make
/// the modal footer count the expanded physical-row collection.
#[test]
fn runtime_record_browser_resize_reflows_rows_and_footer_counts_physical_lines() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 6).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    let browser = mez_mux::record_browser::RecordBrowser::new(
        "Issues",
        vec![mez_mux::record_browser::RecordBrowserRecord {
            id: "issue-1".to_string(),
            open_command: Some("/show-issues issue-1".to_string()),
            title: "A record title with enough words to occupy several physical rows when rendered as a capped detail but not when rendered in the wider list view".to_string(),
            metadata: vec![("kind".to_string(), "defect".to_string())],
            markdown: "A detail body with enough words to wrap.".to_string(),
        }],
        Vec::new(),
    )
    .unwrap();
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();
    let wide_line_count = service.primary_display_overlay().unwrap().lines.len();

    apply_record_browser_input(&mut service, &primary, b"\r");
    let detail_line_count = service.primary_display_overlay().unwrap().lines.len();
    assert!(detail_line_count > wide_line_count);
    apply_record_browser_input(&mut service, &primary, b"\x1b");
    assert_eq!(
        service.primary_display_overlay().unwrap().lines.len(),
        wide_line_count
    );

    service
        .resize_attached_primary_terminal(&primary, Size::new(20, 6).unwrap())
        .unwrap();

    let overlay = service.primary_display_overlay().unwrap();
    assert!(overlay.lines.len() > wide_line_count, "{overlay:?}");
    assert!(
        overlay
            .lines
            .iter()
            .all(|line| unicode_width::UnicodeWidthStr::width(line.as_str()) <= 18),
        "{overlay:?}"
    );
    let fixed_prefix_rows = mez_mux::overlay::overlay_fixed_prefix_rows(overlay);
    let physical_body_line_count = overlay.lines.len().saturating_sub(fixed_prefix_rows);
    let view = service
        .render_client_view(
            ClientViewRole::Primary,
            Size::new(20, 6).unwrap(),
            &TerminalClientLoopConfig::default(),
        )
        .unwrap()
        .unwrap();
    assert!(
        view.lines
            .last()
            .is_some_and(|footer| footer.contains(&format!("/{physical_body_line_count}"))),
        "{view:?}"
    );
}

/// Verifies RecordBrowser list chrome remains fixed while record rows move
/// through keyboard, page, and wheel navigation on a short terminal.
#[test]
fn runtime_record_browser_keeps_list_framing_fixed_while_paging() {
    let mut service = test_runtime_service_with_size(Size::new(60, 12).unwrap());
    let size = Size::new(60, 12).unwrap();
    let primary = service.attach_primary("primary", true, size, 120).unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let records = (0..20)
        .map(|index| mez_mux::record_browser::RecordBrowserRecord {
            id: format!("issue-{index:02}"),
            open_command: Some(format!("/show-issues issue-{index:02}")),
            title: format!("Issue {index:02} with a title that wraps in the table"),
            metadata: vec![("kind".to_string(), "task".to_string())],
            markdown: format!("Body {index}"),
        })
        .collect();
    let browser =
        mez_mux::record_browser::RecordBrowser::new("Issues", records, Vec::new()).unwrap();
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();

    let overlay = service.primary_display_overlay().unwrap();
    let fixed_prefix_rows = mez_mux::overlay::overlay_fixed_prefix_rows(overlay);
    assert!(fixed_prefix_rows >= 4, "{overlay:?}");
    let initial_view = service
        .render_client_view(
            ClientViewRole::Primary,
            size,
            &TerminalClientLoopConfig::default(),
        )
        .unwrap()
        .unwrap();
    let fixed_screen_rows = initial_view.lines[1..=fixed_prefix_rows].to_vec();

    apply_record_browser_input(&mut service, &primary, b"\x1b[1;5B");
    apply_record_browser_input(&mut service, &primary, b"\x1b[6~");
    service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::HandleMouse(
                    MouseAction::ScrollDisplayOverlay { lines: 2 },
                )],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();

    let overlay = service.primary_display_overlay().unwrap();
    assert!(overlay.scroll_offset > 0, "{overlay:?}");
    let moved_view = service
        .render_client_view(
            ClientViewRole::Primary,
            size,
            &TerminalClientLoopConfig::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(moved_view.lines[1..=fixed_prefix_rows], fixed_screen_rows);
    assert!(
        moved_view.lines.iter().any(|line| line.starts_with("> ")),
        "{moved_view:?}"
    );
}

/// Builds an issue browser fixture for focused-fix hotkey tests.
fn focused_issue_fix_browser_fixture(
    name: &str,
) -> (
    RuntimeSessionService,
    mez_core::ids::ClientId,
    String,
    PathBuf,
    Vec<String>,
) {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 12).unwrap(), 120)
        .unwrap();
    let root = temp_root(name);
    let config_root = root.join("config");
    fs::create_dir_all(&config_root).unwrap();
    service.set_config_root(config_root.clone());
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[issues]\nenabled = true\n".to_string(),
        }])
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let project = crate::storage::issues::project_key_for_working_directory(
        service
            .pane_current_working_directory(&pane_id)
            .unwrap_or_else(|| config_root.clone()),
    );
    let store = crate::storage::issues::IssueStore::under_config_root(config_root);
    let older = store
        .add_issue(
            project.clone(),
            mez_agent::issues::IssueKind::Defect,
            "Older focused issue".to_string(),
            Some("Older body".to_string()),
            None,
            1,
        )
        .unwrap();
    let recent = store
        .add_issue(
            project,
            mez_agent::issues::IssueKind::Task,
            "Recent focused issue".to_string(),
            Some("Recent body".to_string()),
            None,
            2,
        )
        .unwrap();
    let response = service
        .execute_agent_shell_command(&primary, "/show-issues")
        .unwrap();
    assert!(
        response.contains(r#""body":null"#),
        "the deferred lane acknowledges /show-issues: {response}"
    );
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /show-issues browser applies");
    (service, primary, pane_id, root, vec![recent.id, older.id])
}

/// Verifies `/show-issues` renders priority between state and updated and
/// populates the column from each canonical issue record.
#[test]
fn runtime_agent_shell_show_issues_renders_priority_column() {
    let (service, _primary, _pane_id, root, _issue_ids) =
        focused_issue_fix_browser_fixture("runtime-show-issues-priority-column");
    let page = service
        .primary_display_overlay()
        .unwrap()
        .record_browser
        .as_ref()
        .unwrap()
        .browser
        .render_page();
    assert!(
        page.raw_markdown
            .contains("| Issue | Summary | Project | Kind | State | Priority | Updated |"),
        "{}",
        page.raw_markdown
    );
    assert!(
        page.raw_markdown.contains("| 10 |"),
        "{}",
        page.raw_markdown
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies explicitly state-filtered issue browsers omit the closed-record
/// toggle because their source cannot change between active and resolved rows.
///
/// The implicit issue browser retains the `r` toggle, but `--state open` has a
/// fixed backend state and must not advertise an input that the runtime ignores.
#[test]
fn runtime_issue_browser_explicit_state_omits_closed_toggle_hint() {
    let (mut service, primary, _pane_id, root, _) =
        focused_issue_fix_browser_fixture("runtime-show-issues-explicit-state-footer");
    apply_record_browser_input(&mut service, &primary, b"\x1b");

    service
        .execute_agent_shell_command(&primary, "/show-issues --state open")
        .unwrap();
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the explicit-state issue browser applies");

    let footer = service
        .render_client_view(
            ClientViewRole::Primary,
            Size::new(120, 12).unwrap(),
            &TerminalClientLoopConfig::default(),
        )
        .unwrap()
        .unwrap()
        .lines
        .last()
        .cloned()
        .unwrap_or_default();
    assert!(!footer.contains("r: closed"), "{footer}");
    let page = service
        .primary_display_overlay()
        .and_then(|overlay| overlay.record_browser.as_ref())
        .unwrap()
        .browser
        .render_page();
    assert!(!page.raw_markdown.contains("`r` closed/active"), "{page:?}");

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies `f` from the issue list dispatches `$fix-issues` for only the
/// selected issue through the current pane agent.
#[test]
fn runtime_issue_browser_fix_hotkey_dispatches_only_selected_list_issue() {
    let (mut service, primary, pane_id, root, issue_ids) =
        focused_issue_fix_browser_fixture("runtime-issue-fix-list");
    let selected_id = service
        .primary_display_overlay()
        .and_then(|overlay| overlay.record_browser.as_ref())
        .and_then(|record_browser| record_browser.browser.active_record_id())
        .unwrap()
        .to_string();

    apply_record_browser_input(&mut service, &primary, b"f");

    assert!(service.primary_display_overlay().is_none());

    let turn_id = service
        .agent_shell_store()
        .get(&pane_id)
        .and_then(|session| session.running_turn_id.as_deref())
        .unwrap();
    let prompt = service
        .agent_turn_contexts()
        .get(turn_id)
        .unwrap()
        .blocks()
        .iter()
        .find(|block| block.label == "user prompt")
        .unwrap()
        .content
        .as_str();
    assert!(prompt.contains("$fix-issues"), "{prompt}");
    assert!(prompt.contains(&selected_id), "{prompt}");
    assert!(
        prompt.contains("Do not query, modify, or resolve any other issue"),
        "{prompt}"
    );
    assert!(
        issue_ids
            .iter()
            .filter(|issue_id| issue_id.as_str() != selected_id)
            .all(|issue_id| !prompt.contains(issue_id)),
        "{prompt}"
    );
    service.stop_agent_turn_for_pane(&pane_id).unwrap();
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies `f` from an open issue detail dispatches the same selected-only
/// `$fix-issues` prompt as the list view.
#[test]
fn runtime_issue_browser_fix_hotkey_dispatches_from_detail_view() {
    let (mut service, primary, pane_id, root, _) =
        focused_issue_fix_browser_fixture("runtime-issue-fix-detail");
    let selected_id = service
        .primary_display_overlay()
        .and_then(|overlay| overlay.record_browser.as_ref())
        .and_then(|record_browser| record_browser.browser.active_record_id())
        .unwrap()
        .to_string();
    apply_record_browser_input(&mut service, &primary, b"\r");
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the selected issue detail settles on the command worker");
    assert_eq!(
        service
            .primary_display_overlay()
            .and_then(|overlay| overlay.record_browser.as_ref())
            .map(|record_browser| record_browser.browser.render_page().title),
        Some("Recent focused issue".to_string())
    );

    apply_record_browser_input(&mut service, &primary, b"f");

    assert!(service.primary_display_overlay().is_none());

    let turn_id = service
        .agent_shell_store()
        .get(&pane_id)
        .and_then(|session| session.running_turn_id.as_deref())
        .unwrap();
    let prompt = service
        .agent_turn_contexts()
        .get(turn_id)
        .unwrap()
        .blocks()
        .iter()
        .find(|block| block.label == "user prompt")
        .unwrap()
        .content
        .as_str();
    assert!(prompt.contains("$fix-issues"), "{prompt}");
    assert!(prompt.contains(&selected_id), "{prompt}");
    assert!(
        prompt.contains("Do not query, modify, or resolve any other issue"),
        "{prompt}"
    );
    service.stop_agent_turn_for_pane(&pane_id).unwrap();
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies `f` rejects a busy pane agent while retaining the issue browser's
/// selected record and presenting an inline error.
#[test]
fn runtime_issue_browser_fix_hotkey_rejects_busy_agent_without_losing_selection() {
    let (mut service, primary, pane_id, root, _) =
        focused_issue_fix_browser_fixture("runtime-issue-fix-busy");
    let selected_id = service
        .primary_display_overlay()
        .and_then(|overlay| overlay.record_browser.as_ref())
        .and_then(|record_browser| record_browser.browser.active_record_id())
        .unwrap()
        .to_string();
    let busy = service
        .start_agent_prompt_turn(&pane_id, "already working")
        .unwrap();

    apply_record_browser_input(&mut service, &primary, b"f");

    assert_eq!(
        service
            .agent_shell_store()
            .get(&pane_id)
            .and_then(|session| session.running_turn_id.as_deref()),
        Some(busy.turn_id.as_str())
    );
    let browser = &service
        .primary_display_overlay()
        .unwrap()
        .record_browser
        .as_ref()
        .unwrap()
        .browser;
    assert_eq!(browser.active_record_id(), Some(selected_id.as_str()));
    assert!(
        browser
            .render_page()
            .markdown
            .contains("pane agent is busy"),
        "{}",
        browser.render_page().markdown
    );
    service.stop_agent_turn_for_pane(&pane_id).unwrap();
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a failed deferred issue-detail read cannot transfer its parent
/// browser frame to a later `/show-issues` result.
///
/// Detail loading is intentionally deferred so SQLite cannot block overlay
/// input. If the selected row is deleted before that worker reads it, the
/// worker fails; reopening the browser afterward must not inherit the stale
/// parent frame and make Escape resurrect the old list.
#[test]
fn runtime_issue_browser_failed_detail_does_not_leak_parent_stack() {
    let (mut service, primary, pane_id, root, issue_ids) =
        focused_issue_fix_browser_fixture("runtime-issue-detail-failure-stack");
    let selected_id = service
        .primary_display_overlay()
        .and_then(|overlay| overlay.record_browser.as_ref())
        .and_then(|record_browser| record_browser.browser.active_record_id())
        .unwrap()
        .to_string();
    let project = crate::storage::issues::project_key_for_working_directory(
        service
            .pane_current_working_directory(&pane_id)
            .unwrap_or_else(|| root.join("config")),
    );
    let store = crate::storage::issues::IssueStore::under_config_root(root.join("config"));

    apply_record_browser_input(&mut service, &primary, b"\r");
    assert!(
        store
            .delete_issue(project, selected_id.clone())
            .unwrap()
            .deleted
    );
    let failed = service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred deleted-issue read settles its empty detail");
    assert!(failed.contains("No issues found."), "{failed}");

    service
        .execute_agent_shell_command(&primary, "/show-issues")
        .unwrap();
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the reopened issue browser applies");
    apply_record_browser_input(&mut service, &primary, b"\x1b");
    assert!(
        service.primary_display_overlay().is_none(),
        "the reopened browser must not inherit the failed detail's parent frame"
    );
    assert!(issue_ids.iter().any(|id| id != &selected_id));
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a detail command cancelled before its worker claim releases its
/// retained parent browser frame.
///
/// A pane can leave its agent shell after an issue row queues a deferred detail
/// read but before a worker claims it. That abandoned command must drop the
/// parent frame immediately rather than retaining the entire browser until the
/// pane is later torn down.
#[test]
fn runtime_issue_browser_preclaim_cancel_releases_parent_stack() {
    let (mut service, primary, pane_id, root, _) =
        focused_issue_fix_browser_fixture("runtime-issue-detail-preclaim-cancel");

    apply_record_browser_input(&mut service, &primary, b"\r");
    assert_eq!(
        service.pending_record_browser_overlay_claim_stack_count_for_tests(),
        1,
        "the deferred detail claim owns its parent browser frame"
    );
    let dispatch = service
        .take_pending_deferred_agent_commands()
        .into_iter()
        .next()
        .expect("the detail command queues one deferred dispatch");
    service
        .agent_shell_store_mut()
        .request_exit(&pane_id)
        .unwrap();

    assert!(
        service
            .claim_agent_command_work(
                &dispatch.primary_client_id,
                &dispatch.pane_id,
                &dispatch.command,
                &dispatch.input,
                dispatch.claim_generation,
                &dispatch.conversation_id,
            )
            .unwrap()
            .is_none(),
        "a hidden agent shell cannot hand its detail read to a worker"
    );
    assert_eq!(
        service.pending_record_browser_overlay_claim_stack_count_for_tests(),
        0,
        "the abandoned detail claim releases its parent browser frame"
    );
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies pane teardown releases an unclaimed issue-detail parent frame.
///
/// A pane can be removed after its issue browser queues a deferred detail read
/// but before a worker claims the command. Teardown must discard that retained
/// browser frame with every other pane-owned presentation artifact.
#[test]
fn runtime_issue_browser_teardown_releases_parent_stack() {
    let (mut service, primary, pane_id, root, _) =
        focused_issue_fix_browser_fixture("runtime-issue-detail-teardown-stack");

    apply_record_browser_input(&mut service, &primary, b"\r");
    assert_eq!(
        service.pending_record_browser_overlay_claim_stack_count_for_tests(),
        1,
        "the queued detail owns its parent browser frame"
    );
    service
        .cleanup_removed_pane_runtime_state(&pane_id)
        .unwrap();
    assert_eq!(
        service.pending_record_browser_overlay_claim_stack_count_for_tests(),
        0,
        "pane teardown releases the unclaimed parent browser frame"
    );
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies `/show-issues` overlays expose record-browser footer help and keep
/// Enter routed through the focused Markdown selection.
///
/// The browser intercepts filter and save keys directly, but Select should
/// still fall through to the shared overlay selection path so the focused
/// record opens as a child detail view.
#[test]
fn runtime_agent_shell_record_browser_footer_and_enter_open_detail() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 12).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-record-browser-footer-enter");
    let config_root = root.join("config");
    fs::create_dir_all(&config_root).unwrap();
    service.set_config_root(config_root.clone());
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[issues]
enabled = true
"
            .to_string(),
        }])
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let project = crate::storage::issues::project_key_for_working_directory(
        service
            .pane_current_working_directory(&pane_id)
            .unwrap_or_else(|| config_root.clone()),
    );
    let store = crate::storage::issues::IssueStore::under_config_root(config_root.clone());
    let older_issue = store
        .add_issue(
            project.clone(),
            mez_agent::issues::IssueKind::Defect,
            "Second issue".to_string(),
            Some("Second body".to_string()),
            None,
            1,
        )
        .unwrap();
    let recent_issue = store
        .add_issue(
            project.clone(),
            mez_agent::issues::IssueKind::Task,
            "First issue".to_string(),
            Some("First body".to_string()),
            None,
            2,
        )
        .unwrap();
    let resolved_issue = store
        .add_issue(
            project.clone(),
            mez_agent::issues::IssueKind::Task,
            "Closed issue".to_string(),
            None,
            None,
            3,
        )
        .unwrap();
    store
        .update_issue(
            project.clone(),
            resolved_issue.id.clone(),
            mez_agent::issues::IssueUpdate {
                state: Some(mez_agent::issues::IssueState::Resolved),
                ..mez_agent::issues::IssueUpdate::default()
            },
            4,
        )
        .unwrap();
    let cross_project_issue = store
        .add_issue(
            "/other/project".to_string(),
            mez_agent::issues::IssueKind::Task,
            "Cross-project issue".to_string(),
            Some("Cross-project body".to_string()),
            None,
            3,
        )
        .unwrap();

    let response = service
        .execute_agent_shell_command(&primary, "/show-issues")
        .unwrap();
    assert!(
        response.contains(r#""body":null"#),
        "the deferred lane acknowledges /show-issues: {response}"
    );
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /show-issues browser applies");

    let overlay_view = service
        .render_client_view(
            ClientViewRole::Primary,
            Size::new(120, 12).unwrap(),
            &TerminalClientLoopConfig::default(),
        )
        .unwrap()
        .unwrap();
    let footer = overlay_view.lines.last().cloned().unwrap_or_default();
    assert!(footer.contains("esc: back"), "{footer}");
    assert!(footer.contains("enter: open"), "{footer}");
    assert!(footer.contains("a: all"), "{footer}");
    assert!(footer.contains("r: closed"), "{footer}");
    assert!(footer.contains("k: kind"), "{footer}");
    assert!(footer.contains("p: project"), "{footer}");
    assert!(footer.contains("x: text"), "{footer}");
    assert!(footer.contains("s: save"), "{footer}");
    let overlay = service.primary_display_overlay().unwrap();
    let page = overlay
        .record_browser
        .as_ref()
        .unwrap()
        .browser
        .render_page();
    assert!(
        page.raw_markdown
            .contains("| Issue | Summary | Project | Kind | State | Priority | Updated |"),
        "{}",
        page.raw_markdown
    );
    assert!(
        page.raw_markdown.contains("First issue"),
        "{}",
        page.raw_markdown
    );
    assert_eq!(
        overlay
            .selections
            .iter()
            .map(|selection| selection.logical_id)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        2
    );
    let recent_selection_index = overlay
        .selections
        .iter()
        .position(|selection| selection.logical_id == 0)
        .unwrap();
    let older_selection_index = overlay
        .selections
        .iter()
        .position(|selection| selection.logical_id == 1)
        .unwrap();
    assert_eq!(overlay.active_selection_index, Some(recent_selection_index));
    assert_eq!(
        registered_agent_command(&service, recent_selection_index).as_deref(),
        Some(format!("/show-issues {}", recent_issue.id).as_str())
    );
    assert_eq!(
        registered_agent_command(&service, older_selection_index).as_deref(),
        Some(format!("/show-issues {}", older_issue.id).as_str())
    );
    assert!(
        !overlay_view
            .lines
            .iter()
            .any(|line| line.contains(&cross_project_issue.id)),
        "{overlay_view:?}"
    );
    assert!(
        !overlay
            .record_browser
            .as_ref()
            .unwrap()
            .browser
            .records()
            .iter()
            .any(|record| record.id == resolved_issue.id)
    );

    apply_record_browser_input(&mut service, &primary, b"r");
    assert!(
        service
            .run_pending_record_browser_refresh_for_tests()
            .unwrap(),
        "the closed-issue toggle claims its page"
    );
    let overlay = service.primary_display_overlay().unwrap();
    assert!(
        overlay
            .record_browser
            .as_ref()
            .unwrap()
            .browser
            .records()
            .iter()
            .any(|record| record.id == resolved_issue.id)
    );

    apply_record_browser_input(&mut service, &primary, b"r");
    assert!(
        service
            .run_pending_record_browser_refresh_for_tests()
            .unwrap(),
        "the second closed-issue toggle claims its page again"
    );

    let toggle_all = service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(b"a".to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    assert_eq!(toggle_all.forwarded_bytes, 0);
    assert!(
        service
            .run_pending_record_browser_refresh_for_tests()
            .unwrap(),
        "the scope toggle claims its page"
    );
    let overlay = service.primary_display_overlay().unwrap();
    assert!(
        overlay
            .lines
            .iter()
            .any(|line| line.contains("all projects"))
    );
    assert!(
        overlay
            .record_browser
            .as_ref()
            .unwrap()
            .browser
            .records()
            .iter()
            .any(|record| record.id == cross_project_issue.id)
    );
    for _ in 0..4 {
        let active_issue_id = service
            .primary_display_overlay()
            .and_then(|overlay| overlay.record_browser.as_ref())
            .and_then(|record_browser| record_browser.browser.active_record_id())
            .map(str::to_string);
        if active_issue_id.as_deref() == Some(cross_project_issue.id.as_str()) {
            break;
        }
        apply_record_browser_input(&mut service, &primary, b"\x1b[B");
    }
    assert_eq!(
        service
            .primary_display_overlay()
            .and_then(|overlay| overlay.record_browser.as_ref())
            .and_then(|record_browser| record_browser.browser.active_record_id()),
        Some(cross_project_issue.id.as_str())
    );
    apply_record_browser_input(&mut service, &primary, b"\r");
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the cross-project issue detail settles on the command worker");
    let overlay = service
        .primary_display_overlay()
        .expect("Enter should keep the cross-project detail overlay open");
    assert_eq!(
        overlay
            .record_browser
            .as_ref()
            .unwrap()
            .browser
            .render_page()
            .title,
        "Cross-project issue"
    );
    assert!(
        overlay
            .record_browser
            .as_ref()
            .unwrap()
            .browser
            .records()
            .iter()
            .any(|record| record.title == "Cross-project issue")
    );
    assert!(
        overlay
            .lines
            .iter()
            .any(|line| line.contains("Cross-project body"))
    );
    apply_record_browser_input(&mut service, &primary, b"\x1b");
    let browser = service
        .primary_display_overlay()
        .and_then(|overlay| overlay.record_browser.as_ref())
        .expect("Escape should restore the all-projects issue browser");
    assert!(!browser.browser.is_detail_view());
    assert!(
        browser
            .browser
            .records()
            .iter()
            .any(|record| record.id == recent_issue.id)
    );
    assert!(
        browser
            .browser
            .records()
            .iter()
            .any(|record| record.id == older_issue.id)
    );
    assert!(
        browser
            .browser
            .records()
            .iter()
            .any(|record| record.id == cross_project_issue.id)
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies Escape restores the parent record-browser list after a selected
/// record opens a child detail view.
///
/// The detail command crosses the agent-shell display response boundary, so
/// the parent browser and pager cursor must survive in the retained view stack
/// instead of being replaced permanently by the child overlay.
#[test]
fn runtime_agent_shell_record_browser_escape_restores_parent_view_stack() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 12).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    let parent_browser = mez_mux::record_browser::RecordBrowser::new(
        "Issues",
        vec![
            mez_mux::record_browser::RecordBrowserRecord {
                id: "issue-1".to_string(),
                open_command: Some("/show-issues issue-1".to_string()),
                title: "First issue".to_string(),
                metadata: vec![("kind".to_string(), "task".to_string())],
                markdown: "First body".to_string(),
            },
            mez_mux::record_browser::RecordBrowserRecord {
                id: "issue-2".to_string(),
                open_command: Some("/show-issues issue-2".to_string()),
                title: "Second issue".to_string(),
                metadata: vec![("kind".to_string(), "defect".to_string())],
                markdown: "Second body".to_string(),
            },
        ],
        Vec::new(),
    )
    .unwrap();
    let mut child_browser = mez_mux::record_browser::RecordBrowser::new(
        "Issue detail",
        vec![mez_mux::record_browser::RecordBrowserRecord {
            id: "issue-1".to_string(),
            open_command: Some("/show-issues issue-1".to_string()),
            title: "First issue".to_string(),
            metadata: vec![("kind".to_string(), "task".to_string())],
            markdown: "First body".to_string(),
        }],
        Vec::new(),
    )
    .unwrap();
    child_browser.show_first_record_detail();
    let child_page = child_browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", child_browser, None);
    service.set_pending_record_browser_overlay_stack_for_tests(
        &pane_id,
        "show-issues",
        vec![
            crate::runtime::service_state::RuntimeRecordBrowserOverlayFrame {
                command: "show-issues".to_string(),
                source: None,
                browser: parent_browser,
                scroll_offset: 0,
                active_selection_index: Some(1),
            },
        ],
    );
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues issue-1",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: child_page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();
    assert_eq!(
        service
            .primary_display_overlay()
            .and_then(|overlay| overlay.record_browser.as_ref())
            .map(|record_browser| record_browser.browser.render_page().title),
        Some("First issue".to_string())
    );

    let report = service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(b"\x1b".to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();

    assert_eq!(report.forwarded_bytes, 0);
    assert!(report.view_refresh_required);
    let overlay = service
        .primary_display_overlay()
        .expect("Escape should keep the restored parent overlay open");
    let record_browser = overlay
        .record_browser
        .as_ref()
        .expect("restored overlay should keep record-browser state");
    assert_eq!(record_browser.browser.render_page().title, "Issues");
    assert!(record_browser.stack.is_empty());
    assert_eq!(record_browser.browser.active_record_id(), Some("issue-2"));
    assert_eq!(overlay.active_selection_index, Some(1));
    assert!(overlay.lines.iter().any(|line| line.contains("issue-2")));
}

/// Verifies a failed nested record command retains the parent browser rather
/// than closing it before a child overlay has successfully opened.
#[test]
fn runtime_agent_shell_failed_nested_record_command_preserves_parent_overlay() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 12).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let browser = mez_mux::record_browser::RecordBrowser::new(
        "Issues",
        (0..20)
            .map(|index| mez_mux::record_browser::RecordBrowserRecord {
                id: format!("issue-{index}"),
                open_command: Some("/show-issues \"".to_string()),
                title: format!("Issue {index}"),
                metadata: vec![("kind".to_string(), "task".to_string())],
                markdown: format!("Body {index}"),
            })
            .collect(),
        Vec::new(),
    )
    .unwrap();
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();

    apply_record_browser_input(&mut service, &primary, b"\x1b[1;5B");
    apply_record_browser_input(&mut service, &primary, b"\x1b[6~");
    let overlay = service.primary_display_overlay().unwrap();
    let expected_id = overlay
        .record_browser
        .as_ref()
        .and_then(|record_browser| record_browser.browser.active_record_id())
        .map(str::to_string)
        .unwrap();
    let expected_scroll_offset = overlay.scroll_offset;
    assert!(expected_scroll_offset > 0);

    let failing_action_id = service
        .primary_display_overlay()
        .and_then(|overlay| {
            overlay
                .active_selection_index
                .and_then(|index| overlay.selections.get(index))
                .map(|selection| selection.action_id)
        })
        .expect("parent overlay must expose the active registered action");
    service
        .execute_primary_display_overlay_action(&primary, failing_action_id)
        .unwrap();

    let overlay = service
        .primary_display_overlay()
        .expect("failed nested command must retain the parent overlay");
    let record_browser = overlay
        .record_browser
        .as_ref()
        .expect("parent overlay must retain record-browser state");
    assert_eq!(record_browser.browser.render_page().title, "Issues");
    assert_eq!(
        record_browser.browser.active_record_id(),
        Some(expected_id.as_str())
    );
    assert_eq!(overlay.scroll_offset, expected_scroll_offset);
}

/// Verifies `/show-context` renders only the active pane conversation in
/// transcript order and deletes the entry selected with pager arrow keys.
#[test]
fn runtime_agent_shell_show_context_deletes_the_selected_active_session_entry() {
    let root = temp_root("runtime-show-context-delete");
    let _ = fs::remove_dir_all(&root);
    let transcript_store = AgentTranscriptStore::new(root.clone());
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(100, 14).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let conversation_id = service
        .agent_shell_store()
        .get(&pane_id)
        .unwrap()
        .session_id
        .clone();
    transcript_store
        .append_many(&[
            TranscriptEntry {
                conversation_id: conversation_id.clone(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: TranscriptRole::User,
                turn_id: "turn-1".to_string(),
                agent_id: "agent-%1".to_string(),
                pane_id: pane_id.clone(),
                content: "first context entry".to_string(),
            },
            TranscriptEntry {
                conversation_id: conversation_id.clone(),
                sequence: 2,
                created_at_unix_seconds: 2,
                role: TranscriptRole::Assistant,
                turn_id: "turn-1".to_string(),
                agent_id: "agent-%1".to_string(),
                pane_id: pane_id.clone(),
                content: "second context entry".to_string(),
            },
            TranscriptEntry {
                conversation_id: conversation_id.clone(),
                sequence: 3,
                created_at_unix_seconds: 3,
                role: TranscriptRole::User,
                turn_id: "turn-2".to_string(),
                agent_id: "agent-%1".to_string(),
                pane_id: pane_id.clone(),
                content: "third context entry".to_string(),
            },
        ])
        .unwrap();
    transcript_store
        .append(&TranscriptEntry {
            conversation_id: "other-conversation".to_string(),
            sequence: 1,
            created_at_unix_seconds: 4,
            role: TranscriptRole::User,
            turn_id: "other-turn".to_string(),
            agent_id: "agent-%2".to_string(),
            pane_id: "%2".to_string(),
            content: "other pane context".to_string(),
        })
        .unwrap();
    service
        .agent_shell_store_mut()
        .record_transcript_entries(&pane_id, 3)
        .unwrap();

    let response = service
        .execute_agent_shell_command(&primary, "/show-context")
        .unwrap();
    assert!(
        response.contains(r#""body":null"#),
        "the deferred lane acknowledges /show-context: {response}"
    );
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /show-context pager applies its page");
    let overlay = service.primary_display_overlay().unwrap();
    let page = overlay
        .record_browser
        .as_ref()
        .unwrap()
        .browser
        .render_page();
    assert!(
        page.raw_markdown
            .contains("| Sequence | Summary | Role | Turn | Agent | Created |"),
        "{}",
        page.raw_markdown
    );
    assert!(
        page.raw_markdown.contains("first context entry"),
        "{}",
        page.raw_markdown
    );
    assert!(
        page.raw_markdown.contains("1970-01-01T00:00:01Z"),
        "{}",
        page.raw_markdown
    );
    assert_eq!(
        overlay
            .selections
            .iter()
            .map(|selection| selection.logical_id)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );
    for (logical_id, command) in [
        (0, "/show-context 1"),
        (1, "/show-context 2"),
        (2, "/show-context 3"),
    ] {
        assert!(
            overlay
                .selections
                .iter()
                .enumerate()
                .any(|(index, selection)| {
                    selection.logical_id == logical_id
                        && registered_agent_command(&service, index).as_deref() == Some(command)
                }),
            "{overlay:?}"
        );
    }
    assert!(
        !overlay
            .lines
            .iter()
            .any(|line| line.contains("other pane context"))
    );

    // The detail form runs in the same lane: the sequence argument opens the named
    // entry instead of the list page, and Esc returns the browser to its list.
    let detail_ack = service
        .execute_agent_shell_command(&primary, "/show-context 1")
        .unwrap();
    assert!(
        detail_ack.contains(r#""body":null"#),
        "the deferred lane acknowledges the detail form: {detail_ack}"
    );
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /show-context detail applies");
    let detail = service
        .primary_display_overlay()
        .and_then(|overlay| overlay.record_browser.as_ref())
        .expect("the detail keeps the context browser")
        .browser
        .render_page();
    assert!(
        detail.markdown.contains("first context entry"),
        "the sequence form shows the named entry: {}",
        detail.markdown
    );
    assert!(
        !detail.markdown.contains("| Sequence |"),
        "the sequence form opens the detail rather than the list: {}",
        detail.markdown
    );
    apply_record_browser_input(&mut service, &primary, b"\x1b");

    apply_record_browser_input(&mut service, &primary, b"\x1b[B");

    let overlay = service.primary_display_overlay().unwrap();
    let record_browser = overlay.record_browser.as_ref().unwrap();
    let second_selection_index = overlay
        .selections
        .iter()
        .position(|selection| selection.logical_id == 1)
        .unwrap();
    assert_eq!(record_browser.browser.active_index(), 1);
    assert_eq!(overlay.active_selection_index, Some(second_selection_index));
    assert_eq!(record_browser.browser.active_record_id(), Some("2"));

    apply_record_browser_input(&mut service, &primary, b"d");

    assert!(
        service
            .run_pending_record_browser_refresh_for_tests()
            .unwrap(),
        "the context delete claims the page it left"
    );
    let overlay = service.primary_display_overlay().unwrap();
    let record_browser = overlay.record_browser.as_ref().unwrap();
    let successor_selection_index = overlay
        .selections
        .iter()
        .position(|selection| selection.logical_id == 1)
        .unwrap();
    assert_eq!(record_browser.browser.active_index(), 1);
    assert_eq!(
        overlay.active_selection_index,
        Some(successor_selection_index)
    );
    assert_eq!(record_browser.browser.active_record_id(), Some("2"));
    assert_eq!(
        overlay
            .selections
            .iter()
            .map(|selection| selection.logical_id)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        2
    );
    assert_eq!(
        registered_agent_command(&service, successor_selection_index).as_deref(),
        Some("/show-context 2")
    );

    apply_record_browser_input(&mut service, &primary, b"d");

    let entries = transcript_store.inspect(&conversation_id).unwrap();
    assert!(
        service
            .run_pending_record_browser_refresh_for_tests()
            .unwrap(),
        "the second context delete claims its page"
    );
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].content, "first context entry");
    assert_eq!(
        service
            .agent_shell_store()
            .get(&pane_id)
            .unwrap()
            .transcript_entries,
        1
    );
    let overlay = service.primary_display_overlay().unwrap();
    let record_browser = overlay.record_browser.as_ref().unwrap();
    assert_eq!(record_browser.browser.active_index(), 0);
    assert_eq!(overlay.active_selection_index, Some(0));
    assert_eq!(record_browser.browser.active_record_id(), Some("1"));
    assert!(overlay.lines.iter().any(|line| line.contains("Sequence")));
    assert!(
        !overlay
            .lines
            .iter()
            .any(|line| line.contains("other pane context"))
    );
    assert!(transcript_store.inspect("other-conversation").is_ok());
    let _ = fs::remove_dir_all(root);
}

/// Verifies the Save prompt completes relative paths against the owning pane
/// directory and accepts the selected literal path without shell escaping.
///
/// Record-browser exports must not resolve completion candidates against the
/// Mezzanine process directory because a pane can be operating in a different
/// project. The accepted completion must also be the path submitted to the
/// existing pane-relative save boundary.
#[test]
fn runtime_record_browser_save_prompt_completes_against_pane_directory() {
    let root = temp_root("runtime-record-browser-save-completion");
    let _ = fs::remove_dir_all(&root);
    let pane_root = root.join("pane");
    fs::create_dir_all(&pane_root).unwrap();
    fs::write(pane_root.join("report.md"), "existing").unwrap();
    fs::write(pane_root.join("report.txt"), "existing").unwrap();

    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 12).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service.set_pane_current_working_directory(pane_id.clone(), pane_root.clone());
    let browser = mez_mux::record_browser::RecordBrowser::new(
        "Issues",
        vec![mez_mux::record_browser::RecordBrowserRecord {
            id: "issue-1".to_string(),
            open_command: None,
            title: "First issue".to_string(),
            metadata: Vec::new(),
            markdown: "Body".to_string(),
        }],
        Vec::new(),
    )
    .unwrap();
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();

    apply_record_browser_input(&mut service, &primary, b"s");
    apply_record_browser_input(&mut service, &primary, b"rep");
    let overlay = service.primary_display_overlay().unwrap();
    let shadow_line = overlay
        .lines
        .iter()
        .position(|line| line == "Save to: report.md")
        .and_then(|index| overlay.line_style_spans.get(index))
        .expect("save completion should render a presentation-only shadow suffix");
    assert!(shadow_line.iter().any(|span| span.rendition.dim));
    assert!(matches!(
        overlay.record_browser.as_ref().and_then(|record_browser| record_browser.browser.prompt()),
        Some(mez_mux::record_browser::RecordBrowserPrompt::Save { input }) if input == "rep"
    ));
    apply_record_browser_input(&mut service, &primary, b"\t");

    assert_eq!(
        service
            .primary_display_overlay()
            .and_then(|overlay| overlay.record_browser.as_ref())
            .and_then(|record_browser| record_browser.browser.prompt())
            .map(|prompt| match prompt {
                mez_mux::record_browser::RecordBrowserPrompt::Save { input } => input.clone(),
                _ => String::new(),
            }),
        Some("report.md".to_string())
    );

    apply_record_browser_input(&mut service, &primary, b"\t");
    assert_eq!(
        service
            .primary_display_overlay()
            .and_then(|overlay| overlay.record_browser.as_ref())
            .and_then(|record_browser| record_browser.browser.prompt())
            .map(|prompt| match prompt {
                mez_mux::record_browser::RecordBrowserPrompt::Save { input } => input.clone(),
                _ => String::new(),
            }),
        Some("report.txt".to_string())
    );

    apply_record_browser_input(&mut service, &primary, b"\x1b[Z");
    assert_eq!(
        service
            .primary_display_overlay()
            .and_then(|overlay| overlay.record_browser.as_ref())
            .and_then(|record_browser| record_browser.browser.prompt())
            .map(|prompt| match prompt {
                mez_mux::record_browser::RecordBrowserPrompt::Save { input } => input.clone(),
                _ => String::new(),
            }),
        Some("report.md".to_string())
    );

    apply_record_browser_input(&mut service, &primary, b"\r");
    assert!(pane_root.join("report.md").is_file());
    let _ = fs::remove_dir_all(root);
}

/// Verifies editable record-browser prompts treat printable pager hotkeys as
/// literal UTF-8 text so absolute paths and project globs can be entered one
/// terminal event at a time without closing the overlay or starting search.
#[test]
fn runtime_record_browser_editable_prompts_accept_pager_hotkey_characters() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 12).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    let mut browser = mez_mux::record_browser::RecordBrowser::new(
        "Issues",
        vec![mez_mux::record_browser::RecordBrowserRecord {
            id: "issue-1".to_string(),
            open_command: None,
            title: "First issue".to_string(),
            metadata: Vec::new(),
            markdown: "Body".to_string(),
        }],
        Vec::new(),
    )
    .unwrap();
    browser.enable_project_filter();
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, None);
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();

    apply_record_browser_input(&mut service, &primary, b"s");
    for input in [b"/".as_slice(), b"q", b"/", b"a"] {
        apply_record_browser_input(&mut service, &primary, input);
    }
    assert!(matches!(
        service
            .primary_display_overlay()
            .and_then(|overlay| overlay.record_browser.as_ref())
            .and_then(|record_browser| record_browser.browser.prompt()),
        Some(mez_mux::record_browser::RecordBrowserPrompt::Save { input }) if input == "/q/a"
    ));

    apply_record_browser_input(&mut service, &primary, b"\x1b");
    apply_record_browser_input(&mut service, &primary, b"p");
    for input in [b"/".as_slice(), b"q", b"/", b"*"] {
        apply_record_browser_input(&mut service, &primary, input);
    }
    assert!(matches!(
        service
            .primary_display_overlay()
            .and_then(|overlay| overlay.record_browser.as_ref())
            .and_then(|record_browser| record_browser.browser.prompt()),
        Some(mez_mux::record_browser::RecordBrowserPrompt::Filter { field: mez_mux::record_browser::RecordBrowserFilterField::ProjectGlob, input }) if input == "/q/*"
    ));
}

/// Verifies a submitted pager filter claims its page in the refresh lane.
///
/// The issues browser's filter prompt applies the glob to its retained source,
/// and the rebuild that follows reads the issues store off the actor, so the
/// page settles through the same lane as every other refresh.
#[test]
fn runtime_agent_shell_record_browser_filter_claims_its_page() {
    let root = temp_root("runtime-record-browser-filter-claim");
    let _ = fs::remove_dir_all(&root);
    let config_root = root.join("config");
    fs::create_dir_all(&config_root).unwrap();
    let mut service = test_runtime_service();
    service.set_config_root(config_root.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 12).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    // One issue under the pane's project, so the settled empty page proves the
    // submitted filter reached the rows rather than an empty store.
    let project = crate::storage::issues::project_key_for_working_directory(
        service
            .pane_current_working_directory(&pane_id)
            .unwrap_or_else(|| config_root.clone()),
    );
    crate::storage::issues::IssueStore::under_config_root(&config_root)
        .add_issue(
            project.clone(),
            mez_agent::issues::IssueKind::Task,
            "Filtered issue".to_string(),
            Some("Filtered body".to_string()),
            None,
            1,
        )
        .unwrap();
    let source = crate::runtime::service_state::RuntimeRecordBrowserOverlaySource::Issues {
        project_glob: Some(project.clone()),
        default_project_glob: Some(project.clone()),
        kind: None,
        state: None,
        active_only: false,
        text: None,
        limit: 20,
    };
    let browser = crate::runtime::RuntimeSessionService::read_issue_browser_for_refresh(
        crate::storage::issues::issue_database_location(&config_root, None),
        &source,
    )
    .unwrap();
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(&pane_id, "show-issues", browser, Some(source));
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();
    assert_eq!(
        service
            .primary_display_overlay()
            .and_then(|overlay| overlay.record_browser.as_ref())
            .map(|record_browser| record_browser.browser.records().len()),
        Some(1),
        "the fixture opens on the project's issue"
    );

    // A claim from another pane's key must not settle here even when its source
    // matches: pane keys are not bumped on registration, so the live key has to
    // name the overlay that made the claim.
    let live_source = service
        .active_record_browser_source()
        .expect("the issues browser keeps its source");
    let foreign = crate::runtime::RuntimeRecordBrowserRefreshWork {
        refresh_key: "foreign-pane".to_string(),
        generation: 0,
        active_source: live_source.clone(),
        source: live_source.clone(),
        intent: crate::runtime::RuntimeRecordBrowserRefreshIntent::RefreshInPlace {
            active_record_id: None,
        },
        transcript_store: None,
        config_root: Some(config_root.clone()),
        issue_database_path: Some(crate::storage::issues::issue_database_location(
            &config_root,
            None,
        )),
        prompt_width: 40,
        title_policy: service.agent_session_title_policy(),
    };
    let foreign_page = crate::runtime::RuntimeSessionService::read_issue_browser_for_refresh(
        crate::storage::issues::issue_database_location(&config_root, None),
        &live_source,
    )
    .unwrap();
    assert!(
        !service
            .complete_record_browser_refresh(
                &foreign,
                crate::runtime::RuntimeRecordBrowserRefreshOutcome::Rebuilt {
                    browser: Box::new(foreign_page),
                    source: live_source.clone(),
                    active_index: None,
                },
            )
            .unwrap(),
        "a claim from another pane key must not settle here"
    );
    assert_eq!(
        service
            .primary_display_overlay()
            .and_then(|overlay| overlay.record_browser.as_ref())
            .map(|record_browser| record_browser.browser.records().len()),
        Some(1),
        "the dropped claim leaves the displayed page alone"
    );

    // A pane key is invalidated when its overlay closes and re-opens, so an
    // in-flight page cannot land in the browser that replaces it even when the
    // filters are identical.
    apply_record_browser_input(&mut service, &primary, b"p");
    for input in [b"x".as_slice(), b"y"] {
        apply_record_browser_input(&mut service, &primary, input);
    }
    apply_record_browser_input(&mut service, &primary, b"\r");
    let reopened_source = service
        .active_record_browser_source()
        .expect("the filtered browser keeps its source");
    assert!(service.dismiss_primary_display_overlay());
    let browser = crate::runtime::RuntimeSessionService::read_issue_browser_for_refresh(
        crate::storage::issues::issue_database_location(&config_root, None),
        &reopened_source,
    )
    .unwrap();
    let page = browser.render_page();
    service.register_pending_record_browser_overlay(
        &pane_id,
        "show-issues",
        browser,
        Some(reopened_source),
    );
    let response = crate::runtime::runtime_agent_shell_command_response_json(
        &pane_id,
        "/show-issues",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "show-issues".to_string(),
            body: page.raw_markdown,
        }),
    );
    service
        .set_agent_prompt_response_display_output_for_tests(&pane_id, &response)
        .unwrap();
    assert!(
        !service
            .run_pending_record_browser_refresh_for_tests()
            .unwrap(),
        "a re-opened pane overlay must not inherit the claim its predecessor queued"
    );

    // Submit a project filter that matches nothing, so the settled page is empty
    // and the retained source proves the filter reached the worker.
    apply_record_browser_input(&mut service, &primary, b"p");
    for input in [b"n".as_slice(), b"o", b"n", b"e"] {
        apply_record_browser_input(&mut service, &primary, input);
    }
    apply_record_browser_input(&mut service, &primary, b"\r");
    assert!(
        service
            .run_pending_record_browser_refresh_for_tests()
            .unwrap(),
        "the submitted filter claims its page"
    );
    let overlay = service.primary_display_overlay().unwrap();
    let record_browser = overlay.record_browser.as_ref().unwrap();
    assert!(record_browser.browser.records().is_empty());
    let crate::runtime::service_state::RuntimeRecordBrowserOverlaySource::Issues {
        project_glob,
        ..
    } = record_browser.source.as_ref().unwrap()
    else {
        panic!("the filtered browser keeps an issue source");
    };
    assert_eq!(project_glob.as_deref(), Some("none"));
    let _ = fs::remove_dir_all(root);
}

/// Verifies `/list-personalities` renders only safe configured profile metadata
/// and applies the focused row through the pane-local personality command.
/// Narrow box and stacked layouts must retain two logical selectable rows,
/// and cursor activation must apply the same profile at either width.
#[test]
fn runtime_record_browser_stacked_personalities_keep_selection() {
    for columns in [35, 34, 20] {
        let mut service = test_runtime_service();
        let primary = service
            .attach_primary("primary", true, Size::new(columns, 24).unwrap(), 120)
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        service.replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(), path: None, format: ConfigFormat::Toml,
            scope: ConfigScope::Primary, trusted: true,
            text: "[agents]\ndefault_personality = \"alpha\"\n[personalities.alpha]\nname = \"Alpha\"\n[personalities.bravo]\nname = \"Bravo\"\n".to_string(),
        }]).unwrap();
        service
            .execute_agent_shell_command(&primary, "/list-personalities")
            .unwrap();
        service
            .run_pending_deferred_agent_command_for_tests()
            .unwrap()
            .unwrap();
        let overlay = service.primary_display_overlay().unwrap();
        let ids = overlay
            .selections
            .iter()
            .map(|selection| selection.logical_id)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(ids.len(), 2, "width={columns}, overlay={overlay:?}");
        let stale_action = overlay.selections[0].action_id;
        for (index, selection) in overlay.selections.iter().enumerate() {
            let column = mez_mux::overlay::overlay_rendered_selection_start(overlay, selection);
            assert_eq!(
                mez_mux::overlay::overlay_selection_index_at_position(
                    overlay,
                    selection.line_index,
                    column,
                ),
                Some(index)
            );
        }
        apply_record_browser_input(&mut service, &primary, b"\x1b[B");
        apply_record_browser_input(&mut service, &primary, b"\r");
        assert_eq!(
            service
                .integration
                .agent_personality_selections()
                .get("%1")
                .map(String::as_str),
            Some("bravo")
        );
        apply_record_browser_input(&mut service, &primary, b"/");
        apply_record_browser_input(&mut service, &primary, b"Bravo");
        apply_record_browser_input(&mut service, &primary, b"\r");
        let filtered = service.primary_display_overlay().unwrap();
        assert!(
            filtered
                .selections
                .iter()
                .all(|selection| selection.logical_id == 1)
        );
        let action = filtered.selections[0].action_id;
        service
            .integration
            .agent_personality_selections_mut()
            .remove("%1");
        service
            .execute_primary_display_overlay_action(&primary, stale_action)
            .unwrap();
        assert!(
            service
                .integration
                .agent_personality_selections()
                .get("%1")
                .is_none()
        );
        let observer = service
            .session
            .attach_observer_with_terminal("observer", None, 1)
            .unwrap();
        assert!(
            !service
                .execute_primary_display_overlay_action(&observer, action)
                .unwrap()
        );
        service
            .execute_primary_display_overlay_action(&primary, action)
            .unwrap();
        assert_eq!(
            service
                .integration
                .agent_personality_selections()
                .get("%1")
                .map(String::as_str),
            Some("bravo")
        );
        apply_record_browser_input(&mut service, &primary, b"/");
        apply_record_browser_input(&mut service, &primary, b"no-such-profile");
        apply_record_browser_input(&mut service, &primary, b"\r");
        assert!(
            service
                .primary_display_overlay()
                .unwrap()
                .selections
                .is_empty()
        );
        service
            .integration
            .agent_personality_selections_mut()
            .remove("%1");
        apply_record_browser_input(&mut service, &primary, b"\r");
        assert!(
            service
                .integration
                .agent_personality_selections()
                .get("%1")
                .is_none(),
            "zero-match Enter applied a hidden profile"
        );
    }
}

/// Verifies `/list-personalities` renders only safe configured profile metadata
/// and applies the focused row through the pane-local personality command.
///
/// The record browser must preserve deterministic profile ordering, identify
/// the inherited default, and refresh in place after Enter without exposing
/// configured system instructions or opening a record detail page.
#[test]
fn runtime_agent_shell_list_personalities_selects_the_focused_profile() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 16).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\ndefault_personality = \"alpha\"\n[personalities.alpha]\nname = \"Alpha\"\nsystem_prompt = \"alpha secret instructions\"\nresponse_style = \"terse\"\nplanning_enabled = true\n[personalities.bravo]\nname = \"Bravo\"\ninstructions = \"bravo secret instructions\"\nrouting_enabled = false\n"
                .to_string(),
        }])
        .unwrap();

    let ack = service
        .execute_agent_shell_command(&primary, "/list-personalities")
        .unwrap();
    assert!(
        ack.contains(r#""body":null"#),
        "the deferred lane acknowledges /list-personalities: {ack}"
    );
    let response = service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred personality table applies its page");
    assert!(response.contains(r#""kind":"display""#), "{response}");
    assert!(
        response.contains(r#""command":"list-personalities""#),
        "{response}"
    );
    assert!(!response.contains("secret instructions"), "{response}");

    let overlay = service.primary_display_overlay().unwrap();
    let browser = &overlay.record_browser.as_ref().unwrap().browser;
    let page = browser.render_page();
    assert!(
        page.raw_markdown.contains(
            "| Personality | Name | Selected | Selection source | Response style | Model profile | Planning | Routing |"
        ),
        "{}",
        page.raw_markdown
    );
    assert!(
        page.raw_markdown
            .contains("| `alpha` | Alpha | yes | default | terse | inherit | on | inherit |"),
        "{}",
        page.raw_markdown
    );
    assert!(
        page.raw_markdown
            .contains("| `bravo` | Bravo | no | — | default | inherit | inherit | off |"),
        "{}",
        page.raw_markdown
    );
    assert!(!page.raw_markdown.contains("secret instructions"));
    assert_eq!(browser.active_record_id(), Some("alpha"));

    let personality_view = service
        .render_client_view(
            ClientViewRole::Primary,
            Size::new(120, 16).unwrap(),
            &TerminalClientLoopConfig::default(),
        )
        .unwrap()
        .unwrap();
    let footer = personality_view.lines.last().cloned().unwrap_or_default();
    for unsupported_hint in ["a: all", "k: kind", "p: project", "x: text"] {
        assert!(!footer.contains(unsupported_hint), "{footer}");
    }
    for input in [b"a".as_slice(), b"k", b"p", b"x"] {
        apply_record_browser_input(&mut service, &primary, input);
        assert!(
            service
                .primary_display_overlay()
                .and_then(|overlay| overlay.record_browser.as_ref())
                .and_then(|record_browser| record_browser.browser.prompt())
                .is_none()
        );
    }

    apply_record_browser_input(&mut service, &primary, b"\x1b[B");
    apply_record_browser_input(&mut service, &primary, b"\r");

    assert_eq!(
        service
            .integration
            .agent_personality_selections()
            .get(&pane_id)
            .map(String::as_str),
        Some("bravo")
    );
    let overlay = service.primary_display_overlay().unwrap();
    let browser = &overlay.record_browser.as_ref().unwrap().browser;
    assert_eq!(browser.active_record_id(), Some("bravo"));
    assert!(!browser.is_detail_view());
    let refreshed = browser.render_page().raw_markdown;
    assert!(
        refreshed.contains("| `alpha` | Alpha | no | — | terse | inherit | on | inherit |"),
        "{refreshed}"
    );
    assert!(
        refreshed.contains("| `bravo` | Bravo | yes | pane | default | inherit | inherit | off |"),
        "{refreshed}"
    );
}

/// Verifies `/list-personalities` rejects arguments and renders a useful,
/// non-actionable empty browser when no personality profiles are configured.
#[test]
fn runtime_agent_shell_list_personalities_validates_arguments_and_empty_state() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 12).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();

    let invalid = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"personalities-invalid","method":"agent/shell/command","params":{"idempotency_key":"personalities-invalid","input":"/list-personalities extra"}}"#,
        &primary,
    );
    assert!(
        invalid.contains("list-personalities does not accept arguments"),
        "{invalid}"
    );

    let ack = service
        .execute_agent_shell_command(&primary, "/list-personalities")
        .unwrap();
    assert!(
        ack.contains(r#""body":null"#),
        "the deferred lane acknowledges /list-personalities: {ack}"
    );
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred personality table applies its page");
    let overlay = service.primary_display_overlay().unwrap();
    assert!(
        matches!(
            overlay
                .record_browser
                .as_ref()
                .and_then(|state| state.source.as_ref()),
            Some(
                crate::runtime::service_state::RuntimeRecordBrowserOverlaySource::Personalities {
                    pane_id: source_pane,
                }
            ) if source_pane == &pane_id
        ),
        "the deferred table keeps the pane-keyed overlay source"
    );
    let browser = &overlay.record_browser.as_ref().unwrap().browser;
    assert!(browser.records().is_empty());
    assert!(
        browser
            .render_page()
            .raw_markdown
            .contains("No personalities are configured. Add profiles under `[personalities]`.")
    );

    apply_record_browser_input(&mut service, &primary, b"\r");
    assert!(
        service
            .integration
            .agent_personality_selections()
            .is_empty()
    );
}

/// Verifies an obsolete pane-local personality selection does not suppress a
/// still-valid configured default or mislabel the effective selection source.
///
/// Config reloads may remove a profile while retained pane metadata still
/// names it. The browser must recover by marking the configured default rather
/// than presenting every row as unselected.
#[test]
fn runtime_agent_shell_list_personalities_falls_back_from_stale_pane_selection() {
    let mut service = test_runtime_service();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\ndefault_personality = \"alpha\"\n[personalities.alpha]\nname = \"Alpha\"\n"
                .to_string(),
        }])
        .unwrap();
    service
        .integration
        .agent_personality_selections_mut()
        .insert(pane_id.clone(), "removed-profile".to_string());

    let browser = service.personality_record_browser(&pane_id).unwrap();
    let markdown = browser.render_page().raw_markdown;

    assert_eq!(browser.active_record_id(), Some("alpha"));
    assert!(
        markdown.contains(
            "| `alpha` | Alpha | yes | default | default | inherit | inherit | inherit |"
        ),
        "{markdown}"
    );
}

/// Verifies `/show-approvals` projects the pending queue through the deferred
/// lane and still refuses an unknown approval id with the inline error body.
///
/// The pending queue is actor-owned, so the claim captures a copy: this pins the
/// acknowledgement, the applied page, the installed overlay source, and that the
/// not-found refusal arrives as an error body rather than a panic.
#[test]
fn runtime_agent_shell_show_approvals_defers_and_refuses_unknown_ids() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let approval_id = service
        .queue_blocked_approval(pending_approval_request(
            "agent-lane",
            &pane_id,
            "cargo lane",
        ))
        .unwrap();

    let ack = service
        .execute_agent_shell_command(&primary, "/show-approvals")
        .unwrap();
    assert!(
        ack.contains(r#""body":null"#),
        "the deferred lane acknowledges /show-approvals: {ack}"
    );
    let page = service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred approval browser applies its page");
    assert!(page.contains(&approval_id), "{page}");
    let overlay = service.primary_display_overlay().unwrap();
    assert!(
        matches!(
            overlay
                .record_browser
                .as_ref()
                .and_then(|state| state.source.as_ref()),
            Some(crate::runtime::service_state::RuntimeRecordBrowserOverlaySource::Approvals)
        ),
        "the deferred browser keeps the approvals overlay source"
    );

    let refused = service
        .execute_agent_shell_command(&primary, "/show-approvals missing-approval")
        .unwrap();
    assert!(refused.contains(r#""body":null"#), "{refused}");
    let refused = service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred refusal applies an error body");
    assert!(
        refused.contains("pending approval was not found"),
        "{refused}"
    );
    assert!(
        refused.contains("(not_found)"),
        "the deferred refusal carries the inline error kind: {refused}"
    );
}

/// Opens the `/show-approvals` browser through the deferred lane.
///
/// `/show-approvals` defers its queue projection, so the command is submitted for
/// its acknowledgement and the pending work is applied before the caller inspects
/// the overlay or drives it with key input.
fn open_show_approvals(service: &mut RuntimeSessionService, primary: &mez_core::ids::ClientId) {
    let ack = service
        .execute_agent_shell_command(primary, "/show-approvals")
        .unwrap();
    assert!(
        ack.contains(r#""body":null"#),
        "the deferred lane acknowledges /show-approvals: {ack}"
    );
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred approval browser applies its page");
}

/// Sends one key sequence through the attached terminal into the active pager.
fn apply_record_browser_input(
    service: &mut RuntimeSessionService,
    primary: &mez_core::ids::ClientId,
    input: &[u8],
) {
    service
        .apply_attached_terminal_step_plan(
            primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(input.to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
}

/// Builds one pending approval fixture with the fields rendered by the live
/// approval browser and consumed by the canonical decision boundary.
fn pending_approval_request(
    requesting_agent_id: &str,
    pane_id: &str,
    action_summary: &str,
) -> BlockedApprovalRequest {
    BlockedApprovalRequest {
        id: String::new(),
        requesting_agent_id: requesting_agent_id.to_string(),
        pane_id: pane_id.to_string(),
        parent_agent_chain: vec![requesting_agent_id.to_string()],
        action_kind: "shell_command".to_string(),
        action_summary: action_summary.to_string(),
        declared_effects: vec!["process_control".to_string()],
        matched_rules: vec!["default.prompt".to_string()],
        read_scopes: vec![".".to_string()],
        write_scopes: Vec::new(),
        cooperation_mode: None,
        created_at_unix_seconds: None,
        decided_at_unix_seconds: None,
        decided_by_client_id: None,
        state: mez_agent::permissions::BlockedApprovalState::Pending,
        decision: None,
        redirect_instruction: None,
    }
}

/// A prompt-publication failure can leave a pending request without its
/// continuation reference. That record alone cannot authorize a patch.
#[test]
fn runtime_budget_patch_approval_without_origin_stays_pending() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 14).unwrap(), 120)
        .unwrap();
    service.enable_runtime_budget_membership_for_tests();
    let mut request = pending_approval_request("agent-%1", "%1", "apply_patch");
    request.action_kind = "apply_patch".into();
    // Queue the public request without the continuation normally installed
    // after prompt publication. Exercise the real decision ingress below.
    let approval_id = service.queue_blocked_approval(request).unwrap();
    let response = service.dispatch_runtime_control_body(
        &serde_json::json!({
            "jsonrpc":"2.0", "id":"missing-patch-origin", "method":"approval/decide",
            "params": {"approval_id":approval_id, "decision":"approve", "idempotency_key":"missing-patch-origin"}
        }).to_string(),
        &primary,
    );
    let response: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert!(response.get("error").is_some(), "{response}");
    let retained = service.blocked_approvals().get(&approval_id).unwrap();
    assert_eq!(
        retained.state,
        mez_agent::permissions::BlockedApprovalState::Pending
    );
    assert_eq!(retained.decision, None);
}

/// Verifies `/show-approvals` projects the live cross-agent queue and routes
/// approve-once and deny hotkeys through the canonical decision boundary.
///
/// The selected stable approval id must be decided, the neighboring request
/// must remain pending, and each decision must refresh the retained pager
/// without forwarding input to the pane.
#[test]
fn runtime_agent_shell_show_approvals_decides_selected_stable_ids() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 14).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let first_id = service
        .queue_blocked_approval(pending_approval_request(
            "agent-first",
            &pane_id,
            "cargo check",
        ))
        .unwrap();
    let second_id = service
        .queue_blocked_approval(pending_approval_request(
            "agent-second",
            &pane_id,
            "cargo test --all-targets",
        ))
        .unwrap();

    open_show_approvals(&mut service, &primary);
    let overlay = service.primary_display_overlay().unwrap();
    let page = overlay
        .record_browser
        .as_ref()
        .unwrap()
        .browser
        .render_page();
    assert!(
        page.raw_markdown
            .contains("| Approval | Summary | Pane | Agent | Action |"),
        "{}",
        page.raw_markdown
    );
    assert!(
        page.raw_markdown.contains("cargo check"),
        "{}",
        page.raw_markdown
    );
    assert!(
        overlay
            .lines
            .iter()
            .any(|line| line.contains("agent-first"))
    );
    assert!(
        overlay
            .lines
            .iter()
            .any(|line| line.contains("agent-second"))
    );
    assert_eq!(overlay.selections.len(), 2);
    assert_eq!(overlay.active_selection_index, Some(0));
    let first_selection = &overlay.selections[0];
    assert_eq!(
        registered_agent_command(&service, 0).as_deref(),
        Some(format!("/show-approvals {first_id}").as_str())
    );
    assert_eq!(first_selection.width, first_id.len());
    assert!(
        overlay.lines[first_selection.line_index].contains(&first_id),
        "{overlay:?}"
    );
    let second_selection = &overlay.selections[1];
    assert_eq!(
        registered_agent_command(&service, 1).as_deref(),
        Some(format!("/show-approvals {second_id}").as_str())
    );
    assert_eq!(second_selection.width, second_id.len());
    assert!(
        overlay.lines[second_selection.line_index].contains(&second_id),
        "{overlay:?}"
    );
    let view = service
        .render_client_view(
            ClientViewRole::Primary,
            Size::new(120, 14).unwrap(),
            &TerminalClientLoopConfig::default(),
        )
        .unwrap()
        .unwrap();
    let footer = view.lines.last().cloned().unwrap_or_default();
    assert!(footer.contains("a: approve once"), "{footer}");
    assert!(footer.contains("d: deny"), "{footer}");
    let first_row = view
        .lines
        .iter()
        .position(|line| line.contains(&first_id))
        .expect("approval pager should render the first approval ID link");
    let second_row = view
        .lines
        .iter()
        .position(|line| line.contains(&second_id))
        .expect("approval pager should render the second approval ID link");
    let first_column = display_column_for_fragment(&view.lines[first_row], &first_id);
    let second_column = display_column_for_fragment(&view.lines[second_row], &second_id);
    let first_rendition = styled_line_rendition_at(
        &TerminalStyledLine {
            text: view.lines[first_row].clone(),
            style_spans: view.line_style_spans[first_row].clone(),
            copy_text: None,
            copy_source: None,
            presentation: None,
        },
        first_column,
    );
    let second_rendition = styled_line_rendition_at(
        &TerminalStyledLine {
            text: view.lines[second_row].clone(),
            style_spans: view.line_style_spans[second_row].clone(),
            copy_text: None,
            copy_source: None,
            presentation: None,
        },
        second_column,
    );
    assert!(first_rendition.underline, "{view:?}");
    assert_eq!(
        first_rendition.background,
        Some(service.ui_theme().colors.agent_model.background),
        "{view:?}"
    );
    assert_ne!(
        second_rendition.background,
        Some(service.ui_theme().colors.agent_model.background),
        "{view:?}"
    );

    apply_record_browser_input(&mut service, &primary, b"\x1b[B");
    let overlay = service.primary_display_overlay().unwrap();
    assert_eq!(overlay.active_selection_index, Some(1));
    assert_eq!(
        registered_agent_command(&service, 1).as_deref(),
        Some(format!("/show-approvals {second_id}").as_str())
    );
    let moved_view = service
        .render_client_view(
            ClientViewRole::Primary,
            Size::new(120, 14).unwrap(),
            &TerminalClientLoopConfig::default(),
        )
        .unwrap()
        .unwrap();
    let moved_first_rendition = styled_line_rendition_at(
        &TerminalStyledLine {
            text: moved_view.lines[first_row].clone(),
            style_spans: moved_view.line_style_spans[first_row].clone(),
            copy_text: None,
            copy_source: None,
            presentation: None,
        },
        first_column,
    );
    let moved_second_rendition = styled_line_rendition_at(
        &TerminalStyledLine {
            text: moved_view.lines[second_row].clone(),
            style_spans: moved_view.line_style_spans[second_row].clone(),
            copy_text: None,
            copy_source: None,
            presentation: None,
        },
        second_column,
    );
    assert_ne!(
        moved_first_rendition.background,
        Some(service.ui_theme().colors.agent_model.background),
        "{moved_view:?}"
    );
    assert!(moved_second_rendition.underline, "{moved_view:?}");
    assert_eq!(
        moved_second_rendition.background,
        Some(service.ui_theme().colors.agent_model.background),
        "{moved_view:?}"
    );
    apply_record_browser_input(&mut service, &primary, b"a");

    assert_eq!(
        service.blocked_approvals().get(&second_id).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Approved
    );
    assert_eq!(
        service.blocked_approvals().get(&first_id).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Pending
    );
    let overlay = service.primary_display_overlay().unwrap();
    let browser = &overlay.record_browser.as_ref().unwrap().browser;
    assert_eq!(browser.active_record_id(), Some(first_id.as_str()));
    assert_eq!(overlay.selections.len(), 1);

    apply_record_browser_input(&mut service, &primary, b"d");

    assert_eq!(
        service.blocked_approvals().get(&first_id).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Disapproved
    );
    let overlay = service.primary_display_overlay().unwrap();
    assert!(
        overlay
            .lines
            .iter()
            .any(|line| line.contains("No pending approvals."))
    );
    assert!(overlay.selections.is_empty());
}

/// Verifies a wrapped approval ID keeps physical link fragments associated
/// with one logical pager record.
///
/// The first link intentionally wraps at a narrow terminal width. Moving down
/// must focus and decide the second approval rather than the second fragment of
/// the first ID, which would otherwise leave the final approval link unfocused.
#[test]
fn runtime_agent_shell_show_approvals_maps_wrapped_links_to_logical_records() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(26, 14).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let first_id = service
        .queue_blocked_approval(pending_approval_request(
            "agent-first",
            &pane_id,
            "cargo check",
        ))
        .unwrap();
    let second_id = service
        .queue_blocked_approval(pending_approval_request(
            "agent-second",
            &pane_id,
            "cargo test",
        ))
        .unwrap();

    open_show_approvals(&mut service, &primary);

    let overlay = service.primary_display_overlay().unwrap();
    let first_fragment_count = overlay
        .selections
        .iter()
        .filter(|selection| selection.logical_id == 0)
        .count();
    assert!(first_fragment_count > 1, "{overlay:?}");
    let second_selection_index = overlay
        .selections
        .iter()
        .position(|selection| selection.logical_id == 1)
        .expect("second approval should retain an ID link");
    assert_eq!(
        registered_agent_command(&service, second_selection_index).as_deref(),
        Some(format!("/show-approvals {second_id}").as_str())
    );

    apply_record_browser_input(&mut service, &primary, b"\x1b[B");

    let overlay = service.primary_display_overlay().unwrap();
    assert_eq!(overlay.active_selection_index, Some(second_selection_index));
    assert_eq!(
        overlay.selections[second_selection_index].logical_id, 1,
        "down should focus the second logical approval rather than a fragment of the first"
    );

    apply_record_browser_input(&mut service, &primary, b"a");

    assert_eq!(
        service.blocked_approvals().get(&second_id).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Approved
    );
    assert_eq!(
        service.blocked_approvals().get(&first_id).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Pending
    );
}

/// Verifies one attached-terminal read containing multiple arrow keys advances
/// a retained approval browser once per logical key.
///
/// Terminal reads are byte batches rather than key events. The overlay input
/// boundary must frame every CSI sequence before reduction or the whole batch
/// is ignored and the selector appears immovable in a live terminal.
#[test]
fn runtime_agent_shell_show_approvals_frames_batched_arrow_input() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 14).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    for agent_id in ["agent-first", "agent-second", "agent-third"] {
        service
            .queue_blocked_approval(pending_approval_request(agent_id, &pane_id, "cargo check"))
            .unwrap();
    }

    open_show_approvals(&mut service, &primary);

    apply_record_browser_input(&mut service, &primary, b"\x1b[B\x1b[1;2B");

    let overlay = service.primary_display_overlay().unwrap();
    assert_eq!(
        overlay
            .active_selection_index
            .and_then(|index| overlay.selections.get(index))
            .map(|selection| selection.logical_id),
        Some(2)
    );
}

/// Verifies approving the final external action returns control to the pager
/// before the action's network transport begins.
///
/// Approval input runs inside the serialized runtime actor. It must only mark
/// the action running and queue worker-owned transport work; otherwise a slow
/// request prevents the empty approval pager from processing Escape and makes
/// the attached client appear frozen.
#[test]
fn runtime_agent_shell_show_approvals_closes_while_external_action_is_queued() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 14).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    mark_test_pane_ready(&mut service, "%1");
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"agent-prompt","method":"agent/shell/command","params":{"idempotency_key":"approval-pager-external-action","input":"fetch the release notes"}}"#,
        &primary,
    );
    assert!(start.contains(r#""state":"running""#), "{start}");
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "fetching release notes".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "fetch the requested release notes".to_string(),

                actions: vec![mez_agent::AgentAction {
                    id: "fetch-approval".to_string(),

                    payload: mez_agent::AgentActionPayload::FetchUrl {
                        url: "https://example.test/releases".to_string(),
                        format: None,
                        max_bytes: None,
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
    assert_eq!(execution.terminal_state, AgentTurnState::Blocked);
    let approval_id = service.blocked_approvals().pending()[0].id.clone();

    open_show_approvals(&mut service, &primary);
    apply_record_browser_input(&mut service, &primary, b"a");

    assert_eq!(
        service.blocked_approvals().get(&approval_id).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Approved
    );
    assert_eq!(
        service.pending_approved_external_actions(),
        vec![("turn-1".to_string(), "fetch-approval".to_string())]
    );
    assert!(
        service
            .primary_display_overlay()
            .unwrap()
            .lines
            .iter()
            .any(|line| line.contains("No pending approvals."))
    );

    apply_record_browser_input(&mut service, &primary, b"\x1b");

    assert!(service.primary_display_overlay().is_none());
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies approval decision keys remain ordinary search text while the
/// retained browser search editor is active.
///
/// Approval-specific shortcuts must not bypass the generic browser input
/// precedence or decide a request while the user is entering a query.
#[test]
fn runtime_agent_shell_show_approvals_preserves_search_input_precedence() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 14).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let approval_id = service
        .queue_blocked_approval(pending_approval_request(
            "agent-search",
            &pane_id,
            "cargo audit",
        ))
        .unwrap();

    open_show_approvals(&mut service, &primary);
    apply_record_browser_input(&mut service, &primary, b"/");
    apply_record_browser_input(&mut service, &primary, b"a");

    assert_eq!(
        service.blocked_approvals().get(&approval_id).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Pending
    );
    assert_eq!(
        service
            .primary_display_overlay()
            .unwrap()
            .search_input
            .as_deref(),
        Some("a")
    );
}

/// Verifies literal `q` and slash characters remain query text while an
/// approval browser search editor is active, without changing global bindings.
#[test]
fn runtime_agent_shell_record_browser_search_accepts_literal_q_and_slash() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 14).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    service
        .queue_blocked_approval(pending_approval_request(
            "agent-literal-search",
            &pane_id,
            "cargo audit",
        ))
        .unwrap();

    open_show_approvals(&mut service, &primary);
    apply_record_browser_input(&mut service, &primary, b"/");
    apply_record_browser_input(&mut service, &primary, b"q");
    apply_record_browser_input(&mut service, &primary, b"/");

    assert_eq!(
        service
            .primary_display_overlay()
            .unwrap()
            .search_input
            .as_deref(),
        Some("q/")
    );
}

/// Verifies a record-browser refresh clears an unmatched search status instead
/// of letting it hide the controls for the refreshed approval list.
#[test]
fn runtime_agent_shell_record_browser_refresh_clears_stale_search_status() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 14).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let approval_id = service
        .queue_blocked_approval(pending_approval_request(
            "agent-search-refresh",
            &pane_id,
            "cargo audit",
        ))
        .unwrap();

    open_show_approvals(&mut service, &primary);
    apply_record_browser_input(&mut service, &primary, b"/");
    apply_record_browser_input(&mut service, &primary, b"absent");
    apply_record_browser_input(&mut service, &primary, b"\r");

    assert_eq!(
        service
            .primary_display_overlay()
            .unwrap()
            .search_status
            .as_deref(),
        Some("pattern not found: absent")
    );

    apply_record_browser_input(&mut service, &primary, b"a");

    assert_eq!(
        service.blocked_approvals().get(&approval_id).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Pending
    );
    apply_record_browser_input(&mut service, &primary, b"/");
    apply_record_browser_input(&mut service, &primary, approval_id.as_bytes());
    apply_record_browser_input(&mut service, &primary, b"\r");
    apply_record_browser_input(&mut service, &primary, b"a");

    assert_eq!(
        service.blocked_approvals().get(&approval_id).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Approved
    );
    let overlay = service.primary_display_overlay().unwrap();
    assert_eq!(overlay.search_input, None);
    assert_eq!(overlay.search_query, None);
    assert_eq!(overlay.search_match, None);
    assert_eq!(overlay.search_status, None);
}

/// Verifies a concurrently settled approval cannot transfer a browser
/// decision to the row that moves into its former list position.
///
/// The stale stable id must be sent through `approval/decide`, its error must
/// remain visible after refresh, and the neighboring request must stay pending.
#[test]
fn runtime_agent_shell_show_approvals_rejects_stale_selected_id() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 14).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let stale_id = service
        .queue_blocked_approval(pending_approval_request(
            "agent-stale",
            &pane_id,
            "cargo check",
        ))
        .unwrap();
    let neighboring_id = service
        .queue_blocked_approval(pending_approval_request(
            "agent-neighbor",
            &pane_id,
            "cargo test",
        ))
        .unwrap();

    open_show_approvals(&mut service, &primary);
    let settle = format!(
        r#"{{"jsonrpc":"2.0","id":"concurrent","method":"approval/decide","params":{{"approval_id":"{stale_id}","decision":"disapprove","idempotency_key":"concurrent-settlement"}}}}"#
    );
    let settle_response = service.dispatch_runtime_control_body(&settle, &primary);
    assert!(settle_response.contains(r#""result""#), "{settle_response}");

    apply_record_browser_input(&mut service, &primary, b"a");

    assert_eq!(
        service
            .blocked_approvals()
            .get(&neighboring_id)
            .unwrap()
            .state,
        mez_agent::permissions::BlockedApprovalState::Pending
    );
    let overlay = service.primary_display_overlay().unwrap();
    let browser = &overlay.record_browser.as_ref().unwrap().browser;
    assert_eq!(browser.active_record_id(), Some(neighboring_id.as_str()));
    assert!(
        overlay.lines.iter().any(|line| line.contains("Error:")),
        "{overlay:?}"
    );
}

/// Verifies `/show-memories` renders a selectable stable-ID table and opens the
/// memory selected with pager arrow keys.
///
/// The list order is backend-defined, so this test reads the rendered stable
/// IDs before moving. One Down-arrow must select the other logical record, and
/// Enter must open that selected record's detail rather than a table fragment.
#[test]
fn runtime_agent_shell_show_memories_opens_arrow_selected_table_record() {
    let root = temp_root("runtime-show-memories-table");
    let _ = fs::remove_dir_all(&root);
    let config_root = root.join("config");
    fs::create_dir_all(&config_root).unwrap();
    let mut service = test_runtime_service();
    service.set_config_root(config_root.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(120, 14).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let store = crate::storage::memory::PersistentMemoryStore::under_config_root(&config_root);
    for (id, updated_at, content) in [
        ("memory-table-first", 10, "first memory detail"),
        ("memory-table-second", 20, "second memory detail"),
    ] {
        store
            .upsert(MemoryRecord::new_with_defaults(
                id,
                mez_agent::memory::MemoryScope::Global,
                updated_at,
                updated_at,
                mez_agent::memory::MemorySource::Agent,
                50,
                content,
            ))
            .unwrap();
    }

    let response = service
        .execute_agent_shell_command(&primary, "/show-memories --scope global")
        .unwrap();
    assert!(
        response.contains(r#""body":null"#),
        "the deferred lane acknowledges /show-memories: {response}"
    );
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /show-memories browser applies");
    let overlay = service.primary_display_overlay().unwrap();
    let page = overlay
        .record_browser
        .as_ref()
        .unwrap()
        .browser
        .render_page();
    assert!(
        page.raw_markdown
            .contains("| UUID | Summary | Scope | Kind | State | Priority | Updated |"),
        "{}",
        page.raw_markdown
    );
    assert!(
        page.raw_markdown.contains("first memory detail"),
        "{}",
        page.raw_markdown
    );
    assert_eq!(
        overlay
            .selections
            .iter()
            .map(|selection| selection.logical_id)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        2
    );
    let second_selection_index = overlay
        .selections
        .iter()
        .position(|selection| selection.logical_id == 1)
        .unwrap();
    assert_eq!(overlay.active_selection_index, Some(0));
    let second_id = overlay.record_browser.as_ref().unwrap().browser.records()[1]
        .id
        .clone();
    assert_eq!(
        registered_agent_command(&service, second_selection_index).as_deref(),
        Some(format!("/show-memories {second_id}").as_str())
    );
    let expected_detail = store.inspect(&second_id).unwrap().content;

    apply_record_browser_input(&mut service, &primary, b"\x1b[B");
    let overlay = service.primary_display_overlay().unwrap();
    assert_eq!(overlay.active_selection_index, Some(second_selection_index));
    assert_eq!(
        overlay
            .record_browser
            .as_ref()
            .unwrap()
            .browser
            .active_record_id(),
        Some(second_id.as_str())
    );

    apply_record_browser_input(&mut service, &primary, b"\r");
    let overlay = service.primary_display_overlay().unwrap();
    assert!(
        overlay
            .lines
            .iter()
            .any(|line| line.contains(&expected_detail)),
        "{overlay:?}"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies the memory record browser deletes its selected durable record and
/// refreshes the same pager to an empty, valid selection state.
#[test]
fn runtime_agent_shell_show_memories_deletes_the_selected_record() {
    let root = temp_root("runtime-show-memories-delete");
    let _ = fs::remove_dir_all(&root);
    let config_root = root.join("config");
    fs::create_dir_all(&config_root).unwrap();
    let mut service = test_runtime_service();
    service.set_config_root(config_root.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(100, 14).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let store = crate::storage::memory::PersistentMemoryStore::under_config_root(&config_root);
    store
        .upsert(MemoryRecord::new_with_defaults(
            "memory-delete",
            mez_agent::memory::MemoryScope::Global,
            10,
            10,
            mez_agent::memory::MemorySource::Agent,
            50,
            "delete this memory from the pager",
        ))
        .unwrap();

    let response = service
        .execute_agent_shell_command(&primary, "/show-memories memory-delete")
        .unwrap();
    assert!(
        response.contains(r#""body":null"#),
        "the deferred lane acknowledges /show-memories detail: {response}"
    );
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /show-memories detail applies");
    apply_record_browser_input(&mut service, &primary, b"d");

    assert!(store.inspect("memory-delete").is_err());
    assert!(
        service
            .run_pending_record_browser_refresh_for_tests()
            .unwrap(),
        "the memory delete claims the page it left"
    );
    let overlay = service.primary_display_overlay().unwrap();
    assert!(
        overlay
            .lines
            .iter()
            .any(|line| line.contains("No memories found."))
    );
    assert_eq!(overlay.active_selection_index, None);
    let _ = fs::remove_dir_all(root);
}

/// Verifies the `/show-memories` gate: the browser form defers and installs its
/// overlay through the completion, while the `--save` form keeps the inline
/// page write.
#[test]
fn runtime_agent_shell_show_memories_defers_its_browser_and_refuses_save() {
    let root = temp_root("runtime-show-memories-deferred");
    let _ = fs::remove_dir_all(&root);
    let config_root = root.join("config");
    fs::create_dir_all(&config_root).unwrap();
    let mut service = test_runtime_service();
    service.set_config_root(config_root.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(100, 14).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let store = crate::storage::memory::PersistentMemoryStore::under_config_root(&config_root);
    store
        .upsert(MemoryRecord::new_with_defaults(
            "memory-deferred",
            mez_agent::memory::MemoryScope::Global,
            10,
            10,
            mez_agent::memory::MemorySource::Agent,
            50,
            "deferred memory row",
        ))
        .unwrap();

    let show = service
        .execute_agent_shell_command(&primary, "/show-memories --scope global")
        .unwrap();
    assert!(
        show.contains(r#""body":null"#),
        "the deferred lane acknowledges /show-memories: {show}"
    );
    assert!(
        service.pending_record_browser_overlays_is_empty(),
        "the overlay must arrive with the settled outcome"
    );
    let body = service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /show-memories browser applies");
    assert!(body.contains("deferred memory row"), "{body}");
    let overlay = service
        .primary_display_overlay()
        .expect("the deferred memory browser opens its overlay");
    assert_eq!(
        overlay
            .record_browser
            .as_ref()
            .expect("the overlay retains the memory browser")
            .command,
        "show-memories"
    );

    // The --save form writes a page file, so it keeps the inline path.
    let save_path = root.join("memories-page.md");
    let saved = service
        .execute_agent_shell_command(
            &primary,
            &format!("/show-memories --save {}", save_path.display()),
        )
        .unwrap();
    assert!(saved.contains("show-memories saved path="), "{saved}");
    assert!(
        save_path.exists(),
        "the inline --save form writes its page file"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies issue pager deletion reports an open dependent in-place, then
/// succeeds after that dependent is resolved without closing the pager.
#[test]
fn runtime_agent_shell_show_issues_blocks_open_dependents_then_deletes() {
    let root = temp_root("runtime-show-issues-delete");
    let _ = fs::remove_dir_all(&root);
    let config_root = root.join("config");
    fs::create_dir_all(&config_root).unwrap();
    let mut service = test_runtime_service();
    service.set_config_root(config_root.clone());
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[issues]\nenabled = true\n".to_string(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 14).unwrap(), 120)
        .unwrap();
    let pane_id = service.active_pane_id().unwrap().to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();
    let project = crate::storage::issues::project_key_for_working_directory(
        service
            .pane_current_working_directory(&pane_id)
            .unwrap_or_else(|| config_root.clone()),
    );
    let store = crate::storage::issues::IssueStore::under_config_root(config_root.clone());
    let prerequisite = store
        .add_issue(
            project.clone(),
            mez_agent::issues::IssueKind::Task,
            "Pager prerequisite".to_string(),
            None,
            None,
            10,
        )
        .unwrap();
    let dependent = store
        .add_issue_with_dependencies(
            mez_agent::issues::NewIssueRecord {
                project: project.clone(),
                kind: mez_agent::issues::IssueKind::Task,
                state: None,
                priority: mez_agent::issues::DEFAULT_ISSUE_PRIORITY,
                title: "Open dependent".to_string(),
                body: None,
                notes: None,
                depends_on: vec![prerequisite.id.clone()],
            },
            20,
        )
        .unwrap();

    let response = service
        .execute_agent_shell_command(&primary, &format!("/show-issues {}", prerequisite.id))
        .unwrap();
    assert!(
        response.contains(r#""body":null"#),
        "the deferred lane acknowledges /show-issues detail: {response}"
    );
    service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /show-issues detail applies");
    apply_record_browser_input(&mut service, &primary, b"d");

    assert!(
        store
            .get_issue(project.clone(), prerequisite.id.clone())
            .unwrap()
            .is_some()
    );
    let overlay = service.primary_display_overlay().unwrap();
    assert!(
        overlay
            .lines
            .iter()
            .any(|line| line.contains(&dependent.id))
    );

    store
        .update_issue(
            project.clone(),
            prerequisite.id.clone(),
            mez_agent::issues::IssueUpdate {
                state: Some(mez_agent::issues::IssueState::Resolved),
                ..mez_agent::issues::IssueUpdate::default()
            },
            25,
        )
        .unwrap();
    store
        .update_issue(
            project.clone(),
            dependent.id,
            mez_agent::issues::IssueUpdate {
                state: Some(mez_agent::issues::IssueState::Resolved),
                ..mez_agent::issues::IssueUpdate::default()
            },
            30,
        )
        .unwrap();
    apply_record_browser_input(&mut service, &primary, b"d");

    assert!(store.get_issue(project, prerequisite.id).unwrap().is_none());
    assert!(
        service
            .run_pending_record_browser_refresh_for_tests()
            .unwrap(),
        "the issue delete claims the page it left"
    );
    let overlay = service.primary_display_overlay().unwrap();
    assert!(
        !overlay
            .lines
            .iter()
            .any(|line| line.contains("Pager prerequisite"))
    );
    let _ = fs::remove_dir_all(root);
}
