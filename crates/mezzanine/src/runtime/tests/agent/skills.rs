//! Runtime tests for agent skills behavior.

use super::*;

mod lifecycle;
mod shared;

/// Actor-style manual preparation must discover current project overlays before
/// capturing configuration freshness, then recheck on result adoption. A disk
/// edit or newly rejected trust decision invalidates the old prepared source;
/// the compactor cannot run using stale project context/policy.
#[test]
fn runtime_manual_compaction_preparation_refreshes_project_policy() {
    for change in ["overlay", "trust"] {
        let mut service = test_runtime_service();
        let root = temp_root(&format!("compact-project-refresh-{change}"));
        let project = root.join("repo");
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::create_dir_all(project.join(".mezzanine")).unwrap();
        let overlay = project.join(".mezzanine/config.toml");
        fs::write(
            &overlay,
            format!(
                "version = {}\n[history]\nlines=11\n",
                crate::config::CURRENT_CONFIG_SCHEMA_VERSION
            ),
        )
        .unwrap();
        service.set_config_root(root.join("config"));
        service.replace_config_layers(vec![ConfigLayer {name:"primary".into(),path:None,format:ConfigFormat::Toml,scope:ConfigScope::Primary,trusted:true,
            text:"[history]\nlines=3\n[agents]\ndefault_provider=\"openai\"\ndefault_model_profile=\"default\"\n[providers.openai]\nkind=\"openai\"\nmodels=[\"fixture-model\"]\ndefault_model=\"fixture-model\"\n[model_profiles.default]\nprovider=\"openai\"\nmodel=\"fixture-model\"\ncontext_window_tokens=128000\n".into()}]).unwrap();
        service.set_pane_current_working_directory("%1", project.clone());
        service.set_project_trust_store(overlay_trust_store(&project, &project, None), None);
        let store = AgentTranscriptStore::new(root.join("transcripts"));
        for sequence in 1..=3 {
            store
                .append(&TranscriptEntry {
                    conversation_id: "project-compact".into(),
                    sequence,
                    created_at_unix_seconds: sequence,
                    role: TranscriptRole::Assistant,
                    turn_id: format!("project-{sequence}"),
                    agent_id: "agent-%1".into(),
                    pane_id: "%1".into(),
                    content: format!("eligible project source {sequence}"),
                })
                .unwrap();
        }
        service.set_agent_transcript_store(store.clone());
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        service
            .agent_shell_store_mut()
            .bind_conversation("%1", "project-compact", 3)
            .unwrap();
        service.use_agent_source_preparation_adapter();
        let primary = service
            .attach_primary("project-compact", true, Size::new(100, 30).unwrap(), 1)
            .unwrap();
        assert_eq!(service.terminal_history_limit(), 3);
        let response = service
            .execute_agent_shell_command(&primary, "/compact")
            .unwrap();
        assert!(response.contains("state=preparing"), "{response}");
        assert_eq!(service.terminal_history_limit(), 11);
        assert!(overlay_layer_is_trusted(&service, &overlay));
        let work = service.take_manual_compaction_preparations().pop().unwrap();
        let source = work.execute_source();
        if change == "overlay" {
            fs::write(
                &overlay,
                format!(
                    "version = {}\n[history]\nlines=13\n",
                    crate::config::CURRENT_CONFIG_SCHEMA_VERSION
                ),
            )
            .unwrap();
        } else {
            service.set_project_trust_store(
                overlay_trust_store(&project, &project, Some(TrustDecision::Rejected)),
                None,
            );
        }
        assert!(
            service
                .complete_manual_compaction_preparation(&work, source)
                .is_err()
        );
        if change == "overlay" {
            assert_eq!(service.terminal_history_limit(), 13);
        } else {
            assert!(!overlay_layer_is_trusted(&service, &overlay));
            assert_eq!(service.terminal_history_limit(), 3);
        }
        assert!(!service.agent_is_compacting("%1"));
        assert!(service.pending_agent_compaction_task_ids().is_empty());
        assert!(store.compaction_epoch("project-compact").unwrap().is_none());
        fs::remove_dir_all(root).unwrap();
    }
}

/// Opted-in provider batches discover metadata and load a selected document in
/// separate continuations, using the same captured schema and runtime reducer.
/// Discovery cannot expose document bodies or paths before explicit selection.
#[test]
fn runtime_model_skill_provider_continuations_discover_then_load() {
    let root = temp_root("model-skill-provider-continuation");
    fs::create_dir_all(root.join("skills/review")).unwrap();
    fs::write(
        root.join("skills/review/SKILL.md"),
        "---\nname: review\ndescription: Review safely\ndiscovery: true\n---\nBODY_SENTINEL\n",
    )
    .unwrap();
    let mut service = test_runtime_service();
    service.set_config_root(root.clone());
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".into(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nenabled_actions = [\"say\", \"request_skills\", \"call_skill\"]\n"
                .into(),
        }])
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "review using an eligible workflow")
        .unwrap();
    for (id, payload) in [
        ("discover", mez_agent::AgentActionPayload::RequestSkills),
        (
            "load",
            mez_agent::AgentActionPayload::CallSkill {
                name: "review".into(),
                additional_context: None,
            },
        ),
    ] {
        service.remove_pending_agent_provider_task(&started.turn_id);
        let provider = RuntimeBatchProvider {
            response: mez_agent::ModelResponse {
                provider: "runtime-batch".into(),
                model: "test".into(),
                raw_text: "skill fixture".into(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Vec::new(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "use selected workflow".into(),
                    actions: vec![mez_agent::AgentAction {
                        id: id.into(),
                        payload,
                    }],
                }),
                provider_transcript_events: Vec::new(),
            },
        };
        let execution = service
            .execute_agent_turn_with_provider(
                &started.turn_id,
                &provider,
                runtime_model_profile("runtime-batch", "test"),
            )
            .unwrap();
        assert_eq!(
            execution.action_results[0].status,
            mez_agent::ActionStatus::Succeeded
        );
        let text = format!("{:?}", execution.action_results[0].content);
        assert_eq!(text.contains("BODY_SENTINEL"), id == "load", "{text}");
        if id == "discover" {
            assert!(!text.contains("SKILL.md"), "{text}");
        }
    }
    fs::remove_dir_all(root).unwrap();
}

/// Verifies skill catalog lookup logs a compact normal-mode action line.
///
/// Non-effecting skill discovery still needs the same execution visibility as
/// other runtime actions so the pane shows that the agent performed a catalog
/// lookup instead of silently continuing provider turns.
#[test]
fn runtime_skill_lookup_logs_styled_action_line_in_normal_mode() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let action = mez_agent::AgentAction {
        id: "skill-catalog-1".to_string(),

        payload: mez_agent::AgentActionPayload::RequestSkills,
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
        .find(|line| line.text.contains("agent: skill lookup:"))
        .unwrap();
    assert!(
        action_line
            .text
            .contains("agent: skill lookup: available skills"),
        "{action_line:?}"
    );
    let theme = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap()
        .ui_theme;
    let prefix_column = display_column_for_fragment(&action_line.text, "agent:");
    let action_column = display_column_for_fragment(&action_line.text, "skill lookup");
    let prefix_rendition = styled_line_rendition_at(action_line, prefix_column);
    let action_rendition = styled_line_rendition_at(action_line, action_column);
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
}

/// Verifies skill loading logs the selected skill name and appended task
/// context in a compact normal-mode action line.
///
/// Loaded skills can materially change the next provider step, so the pane
/// should expose both the invoked skill and the extra context that shaped the
/// load request.
#[test]
fn runtime_skill_load_logs_styled_action_line_in_normal_mode() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let action = mez_agent::AgentAction {
        id: "skill-load-1".to_string(),

        payload: mez_agent::AgentActionPayload::CallSkill {
            name: "review".to_string(),
            additional_context: Some("focus on context replay churn".to_string()),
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
    assert!(pane_text.contains("agent: skill load: review"));
    assert!(pane_text.contains("context=focus on context replay churn"));
    let action_line = styled_lines
        .iter()
        .find(|line| line.text.contains("agent: skill load:"))
        .unwrap();
    let theme = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap()
        .ui_theme;
    let prefix_column = display_column_for_fragment(&action_line.text, "agent:");
    let action_column = display_column_for_fragment(&action_line.text, "skill load");
    let argument_column = display_column_for_fragment(&action_line.text, "review");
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

/// Verifies agent work refreshes project overlays from the active pane's cwd.
///
/// The daemon may start outside the repository. Before an agent prompt runs,
/// the runtime should discover `.mezzanine/config.*` under the pane project,
/// block for trust, apply the trusted overlay, and expose trusted project
/// skills through the same catalog used by `/list-skills` and `$skill`.
#[test]
fn runtime_agent_prompt_refreshes_project_overlay_and_project_skills_from_pane_cwd() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-project-refresh");
    let config_root = root.join("config-root");
    let project_root = root.join("repo");
    let nested = project_root.join("src");
    let overlay_dir = project_root.join(".mezzanine");
    let skill_dir = overlay_dir.join("skills/review");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(&skill_dir).unwrap();
    let overlay_path = overlay_dir.join("config.toml");
    fs::write(
        &overlay_path,
        format!(
            "version = {}\n[history]\nlines = 11\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Project review workflow\n---\n\nReview this repository.\n",
    )
    .unwrap();
    service.set_config_root(config_root.clone());
    service.set_project_trust_store(
        ProjectTrustStore::default(),
        Some(config_root.join("project-trust.sqlite")),
    );
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[history]\nlines = 3\n".to_string(),
        }])
        .unwrap();
    service.set_pane_current_working_directory("%1".to_string(), nested.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let blocked_prompt = service
        .execute_agent_shell_command(&primary, "summarize this project")
        .unwrap();
    assert!(
        blocked_prompt.contains("project trust decision pending"),
        "{blocked_prompt}"
    );
    assert!(service.agent_turn_ledger().turns().is_empty());
    assert_eq!(service.terminal_history_limit(), 3);
    assert!(
        service
            .config_layers()
            .iter()
            .any(|layer| layer.path.as_ref() == Some(&overlay_path) && !layer.trusted)
    );

    let trust = service.dispatch_runtime_control_body(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"trust-refresh","method":"project/trust/decide","params":{{"project_root":"{}","decision":"trust","idempotency_key":"trust-refresh"}}}}"#,
            json_escape(&project_root.to_string_lossy())
        ),
        &primary,
    );
    assert!(trust.contains(r#""state":"trusted""#), "{trust}");
    assert_eq!(service.terminal_history_limit(), 11);

    let skills = service
        .execute_agent_shell_command(&primary, "/list-skills")
        .unwrap();
    assert!(
        skills.contains(r#""body":null"#),
        "the deferred lane acknowledges /list-skills before its catalog read: {skills}"
    );
    let skills = service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /list-skills lane applies its catalog display");
    assert!(skills.contains("Project review workflow"), "{skills}");
    assert!(
        skills.contains("| `$review` | project | Project review workflow |"),
        "{skills}"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies deferred catalog acceptance does not synchronously discover or
/// install a project overlay before handing the command to its worker.
///
/// Project prompt admission remains the boundary that refreshes and applies
/// project configuration. A catalog command may still discover trusted project
/// skills from its worker-owned roots, but its terminal-step acknowledgement
/// must not read overlay files or mutate the actor-owned configuration layers.
#[test]
fn runtime_deferred_catalog_acceptance_does_not_install_project_overlay() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-deferred-catalog-no-overlay-refresh");
    let config_root = root.join("config-root");
    let project_root = root.join("repo");
    let nested = project_root.join("src");
    let overlay_path = project_root.join(".mezzanine/config.toml");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(overlay_path.parent().unwrap()).unwrap();
    fs::write(
        &overlay_path,
        format!(
            "version = {}\n[history]\nlines = 11\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    service.set_config_root(config_root);
    service.set_project_trust_store(overlay_trust_store(&project_root, &nested, None), None);
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[history]\nlines = 3\n".to_string(),
        }])
        .unwrap();
    service.set_pane_current_working_directory("%1".to_string(), nested);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let response = service
        .execute_agent_shell_command(&primary, "/list-skills")
        .unwrap();

    assert!(response.contains(r#""body":null"#), "{response}");
    assert_eq!(service.terminal_history_limit(), 3);
    assert!(
        service
            .config_layers()
            .iter()
            .all(|layer| layer.path.as_ref() != Some(&overlay_path)),
        "deferred acceptance must not install project configuration"
    );
    assert_eq!(service.take_pending_deferred_agent_commands().len(), 1);
    let _ = fs::remove_dir_all(root);
}

/// Builds one project-trust store with an optional deeper nested decision.
fn overlay_trust_store(
    project_root: &Path,
    nested_root: &Path,
    nested_state: Option<TrustDecision>,
) -> ProjectTrustStore {
    let mut store = ProjectTrustStore::default();
    store
        .decide_at(project_root.to_path_buf(), TrustDecision::Trusted, None, 1)
        .unwrap();
    if let Some(state) = nested_state {
        store
            .decide_at(nested_root.to_path_buf(), state, None, 2)
            .unwrap();
    }
    store
}

/// Returns whether the loaded layer for one overlay file is currently trusted.
fn overlay_layer_is_trusted(service: &RuntimeSessionService, overlay_path: &Path) -> bool {
    service
        .config_layers()
        .iter()
        .find(|layer| layer.path.as_deref() == Some(overlay_path))
        .expect("overlay layer should be loaded")
        .trusted
}

/// Incremental discovery must compose the same root-to-leaf order as a cold load.
#[test]
fn prompt_overlay_parent_insertion_preserves_nested_precedence() {
    let root = temp_root("runtime-overlay-parent-insertion");
    let project = root.join("repo");
    let nested = project.join("sub");
    let parent_overlay = project.join(".mezzanine/config.toml");
    let child_overlay = nested.join(".mezzanine/config.toml");
    fs::create_dir_all(project.join(".git")).unwrap();
    let write_overlay = |path: &Path, lines| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let version = crate::config::CURRENT_CONFIG_SCHEMA_VERSION;
        fs::write(
            path,
            format!("version = {version}\n[history]\nlines = {lines}\n"),
        )
        .unwrap();
    };
    write_overlay(&child_overlay, 11);
    let make_service = || {
        let mut service = test_runtime_service();
        service.set_pane_current_working_directory("%1".to_string(), nested.clone());
        service.set_project_trust_store(overlay_trust_store(&project, &nested, None), None);
        service
    };
    let mut warm = make_service();
    warm.refresh_project_config_layers_for_pane("%1").unwrap();
    assert_eq!(warm.terminal_history_limit(), 11);

    write_overlay(&parent_overlay, 13);
    let mut cold = make_service();
    cold.refresh_project_config_layers_for_pane("%1").unwrap();
    warm.refresh_project_config_layers_for_pane("%1").unwrap();
    assert_eq!(cold.terminal_history_limit(), 11);
    assert_eq!(warm.terminal_history_limit(), cold.terminal_history_limit());
    let overlay_order = |service: &crate::runtime::RuntimeSessionService| {
        service
            .config_layers()
            .iter()
            .filter(|layer| layer.scope == ConfigScope::ProjectOverlay)
            .map(|layer| layer.path.clone().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(overlay_order(&warm), [parent_overlay, child_overlay]);
    fs::remove_dir_all(root).unwrap();
}

/// Verifies an overlay under a marker-less nested root never applies while the
/// deepest stored decision for that root is rejected or revoked.
///
/// Repository discovery walks past the marker-less nested directory up to the
/// trusted ancestor, so the ancestor decision must not stamp the nested overlay
/// as trusted. A nested root without its own decision keeps the recursive parent
/// trust, and clearing or revoking that decision withdraws the overlay again.
#[test]
fn nested_overlay_trust_follows_the_deepest_decision_for_a_marker_less_root() {
    let mut service = test_runtime_service();
    let root = temp_root("runtime-overlay-nested-decision");
    let config_root = root.join("config-root");
    let project_root = root.join("repo");
    let nested_root = project_root.join("vendor/nested");
    let working_directory = nested_root.join("src");
    let overlay_directory = nested_root.join(".mezzanine");
    let overlay_path = overlay_directory.join("config.toml");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    fs::create_dir_all(&overlay_directory).unwrap();
    fs::write(
        &overlay_path,
        format!(
            "version = {}\n[history]\nlines = 11\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    service.set_config_root(config_root);
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[history]\nlines = 3\n".to_string(),
        }])
        .unwrap();
    service.set_pane_current_working_directory("%1".to_string(), working_directory);

    // A marker-less nested root with no stored decision keeps parent trust.
    service.set_project_trust_store(overlay_trust_store(&project_root, &nested_root, None), None);
    service
        .refresh_project_config_layers_for_pane("%1")
        .unwrap();
    assert!(overlay_layer_is_trusted(&service, &overlay_path));
    assert_eq!(service.terminal_history_limit(), 11);

    // A deeper rejection withdraws the nested overlay during the refresh that
    // stamps every discovered overlay file.
    service.set_project_trust_store(
        overlay_trust_store(&project_root, &nested_root, Some(TrustDecision::Rejected)),
        None,
    );
    service
        .refresh_project_config_layers_for_pane("%1")
        .unwrap();
    assert!(!overlay_layer_is_trusted(&service, &overlay_path));
    assert_eq!(service.terminal_history_limit(), 3);

    // Reconciliation withdraws a newly rejected decision on an existing layer.
    service.set_project_trust_store(overlay_trust_store(&project_root, &nested_root, None), None);
    service
        .refresh_project_config_layers_for_pane("%1")
        .unwrap();
    assert!(overlay_layer_is_trusted(&service, &overlay_path));
    service.set_project_trust_store(
        overlay_trust_store(&project_root, &nested_root, Some(TrustDecision::Rejected)),
        None,
    );
    assert_eq!(
        service.reconcile_project_overlay_trust(),
        vec!["project".to_string()]
    );
    assert!(!overlay_layer_is_trusted(&service, &overlay_path));
    // Trust refresh applies the recomposed layers right after reconciliation.
    service.apply_runtime_config_layers().unwrap();
    assert_eq!(service.terminal_history_limit(), 3);

    // Revocation withdraws the overlay through the same reconciliation.
    service.set_project_trust_store(overlay_trust_store(&project_root, &nested_root, None), None);
    service
        .refresh_project_config_layers_for_pane("%1")
        .unwrap();
    assert!(overlay_layer_is_trusted(&service, &overlay_path));
    service.set_project_trust_store(
        overlay_trust_store(&project_root, &nested_root, Some(TrustDecision::Revoked)),
        None,
    );
    assert_eq!(
        service.reconcile_project_overlay_trust(),
        vec!["project".to_string()]
    );
    assert!(!overlay_layer_is_trusted(&service, &overlay_path));
    service.apply_runtime_config_layers().unwrap();
    assert_eq!(service.terminal_history_limit(), 3);

    let _ = fs::remove_dir_all(root);
}

/// Verifies explicit `$skill` prompt syntax loads the selected skill into the
/// next turn context and appends trailing prompt text as skill-specific
/// semantic context. The raw prompt remains present so the user's latest input
/// is still the visible turn instruction.
#[test]
fn runtime_agent_context_explicit_skill_prompt_loads_skill_context() {
    let config_root = temp_root("runtime-skill-context");
    let skill_dir = config_root.join("skills/review");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review workflow\n---\n\nCheck tests and risks.\n",
    )
    .unwrap();
    let mut service = test_runtime_service();
    service.set_config_root(config_root);

    let context = service
        .agent_context_for_pane_prompt("%1", "$review focus src/lib.rs", 0)
        .unwrap();
    let skill_block = context
        .blocks()
        .iter()
        .find(|block| block.label == "explicit skill review")
        .expect("missing explicit skill context block");
    let prompt_block = context
        .blocks()
        .iter()
        .find(|block| block.label == "user prompt")
        .expect("missing raw user prompt block");

    assert_eq!(skill_block.source, ContextSourceKind::SkillInstruction);
    assert!(skill_block.content.contains("name: review"));
    assert!(skill_block.content.contains("Check tests and risks."));
    assert!(
        skill_block
            .content
            .contains("## Additional context\n\nfocus src/lib.rs")
    );
    assert_eq!(prompt_block.content, "$review focus src/lib.rs");
}

/// Verifies explicit `$create-skill` prompt syntax loads the built-in skill
/// authoring workflow even when no user or project skills have been installed.
/// This keeps the built-in workflow available as normal skill context instead
/// of requiring a separate command or bootstrap file.
#[test]
fn runtime_agent_context_builtin_create_skill_prompt_loads_builtin_context() {
    let mut service = test_runtime_service();

    let context = service
        .agent_context_for_pane_prompt(
            "%1",
            "$create-skill create a project skill for release notes",
            0,
        )
        .unwrap();
    let skill_block = context
        .blocks()
        .iter()
        .find(|block| block.label == "explicit skill create-skill")
        .expect("missing explicit built-in skill context block");

    assert_eq!(skill_block.source, ContextSourceKind::SkillInstruction);
    assert!(skill_block.content.contains("Source: builtin"));
    assert!(skill_block.content.contains("name: create-skill"));
    assert!(skill_block.content.contains("Project scope:"));
    assert!(
        skill_block
            .content
            .contains("Invocation state: this skill is already loaded"),
        "{}",
        skill_block.content
    );
    assert!(
        skill_block
            .content
            .contains("## Additional context\n\ncreate a project skill for release notes")
    );
    assert!(
        context
            .blocks()
            .iter()
            .all(|block| block.label != "explicit skill invocation create-skill")
    );
}

/// Verifies persisted skill payloads are not replayed into later model context.
///
/// This covers both newly compact skill-action transcripts and legacy
/// transcripts that may already contain an expanded `SKILL.md` body from an
/// earlier build. The next ordinary prompt should see the raw user request and
/// assistant/tool evidence, not stale skill workflow instructions.
#[test]
fn runtime_agent_context_omits_persisted_skill_payloads_from_replay() {
    let transcript_root = temp_root("runtime-skill-transcript-replay");
    let transcript_store = AgentTranscriptStore::new(transcript_root.clone());
    let mut service = test_runtime_service();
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
    for (sequence, role, content) in [
        (
            1,
            mez_agent::transcript::TranscriptRole::User,
            "# Skill: review\n\nSource: project\nPath: skills/review/SKILL.md\n\nInvocation state: this skill is already loaded for the current turn.\n\nReview workflow body.",
        ),
        (
            2,
            mez_agent::transcript::TranscriptRole::Tool,
            "action_id=skill-1 action_type=call_skill status=Succeeded\ncontent:\n# Skill: review\n\nReview workflow body.",
        ),
        (
            3,
            mez_agent::transcript::TranscriptRole::Tool,
            "action_id=catalog-1 action_type=request_skills status=Succeeded\ncontent:\nAvailable skills:\n- review (project) - Review workflow body.",
        ),
        (
            4,
            mez_agent::transcript::TranscriptRole::User,
            "$review focus src/lib.rs",
        ),
        (
            5,
            mez_agent::transcript::TranscriptRole::Assistant,
            "I reviewed the requested area.",
        ),
    ] {
        transcript_store
            .append(&mez_agent::transcript::TranscriptEntry {
                conversation_id: conversation_id.clone(),
                sequence,
                created_at_unix_seconds: 100,
                role,
                turn_id: format!("turn-{sequence}"),
                agent_id: "agent-%1".to_string(),
                pane_id: "%1".to_string(),
                content: content.to_string(),
            })
            .unwrap();
    }
    service
        .agent_shell_store_mut()
        .record_transcript_entries("%1", 5)
        .unwrap();

    let context = service
        .agent_context_for_pane_prompt("%1", "continue", 0)
        .unwrap();
    let replayed = context
        .blocks()
        .iter()
        .filter(|block| {
            matches!(
                block.source,
                ContextSourceKind::TranscriptUser
                    | ContextSourceKind::TranscriptAssistant
                    | ContextSourceKind::TranscriptTool
            )
        })
        .map(|block| block.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");

    assert!(replayed.contains("$review focus src/lib.rs"), "{replayed}");
    assert!(
        replayed.contains("I reviewed the requested area."),
        "{replayed}"
    );
    assert!(!replayed.contains("# Skill:"), "{replayed}");
    assert!(!replayed.contains("Review workflow body"), "{replayed}");
    assert!(!replayed.contains("Available skills:"), "{replayed}");
    let _ = fs::remove_dir_all(transcript_root);
}

/// Verifies explicit `$skill` prompts do not allow a model to loop by loading
/// the same skill again.
///
/// A `$create-skill ...` prompt has already loaded the built-in skill into the
/// turn context. If the model responds with `call_skill(create-skill)` instead
/// of requesting a concrete execution capability, the strict request surface
/// should reject the action before runtime skill execution can start another
/// successful continuation.
#[test]
fn runtime_explicit_skill_prompt_rejects_redundant_call_skill_loop() {
    let mut service = test_runtime_service();
    service.disable_agent_log_timestamps_for_tests();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "$create-skill create a review skill")
        .unwrap();
    service.remove_pending_agent_provider_task(&started.turn_id);
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "load create skill again".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "load skill authoring context".to_string(),

                actions: vec![mez_agent::AgentAction {
                    id: "skill-loop".to_string(),

                    payload: mez_agent::AgentActionPayload::CallSkill {
                        name: "create-skill".to_string(),
                        additional_context: Some("create a review skill".to_string()),
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        },
    };

    let execution = service
        .execute_agent_turn_with_provider(
            &started.turn_id,
            &provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Failed);
    assert!(
        !service
            .pending_agent_provider_tasks()
            .iter()
            .any(|task| task.turn_id == started.turn_id)
    );
    assert!(
        execution
            .response
            .raw_text
            .contains("maap action type call_skill is not allowed"),
        "{}",
        execution.response.raw_text
    );
    assert!(
        !execution
            .request
            .allowed_actions
            .action_type_names()
            .contains(&"request_capability")
    );
    assert!(
        !execution
            .request
            .allowed_actions
            .action_type_names()
            .contains(&"call_skill")
    );
    assert!(execution.action_results.is_empty());
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(pane_text.contains("MAAP validation failed"), "{pane_text}");
    assert!(pane_text.contains("call_skill is not"), "{pane_text}");
    assert!(pane_text.contains("BudgetExhausted"), "{pane_text}");
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies explicit `$skill` prompts do not need an additional skill catalog
/// lookup before acting on the already-loaded workflow.
///
/// The model-facing action surface suppresses `request_skills` once a full
/// skill body is in context. A provider that still emits the forbidden lookup
/// is rejected at MAAP validation rather than handed to the runtime skill
/// executor as another recoverable lookup.
#[test]
fn runtime_explicit_skill_prompt_rejects_redundant_skill_catalog_lookup() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "$create-skill create a review skill")
        .unwrap();
    service.remove_pending_agent_provider_task(&started.turn_id);
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "request skills again".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "check available skill workflows".to_string(),

                actions: vec![mez_agent::AgentAction {
                    id: "skill-catalog-loop".to_string(),

                    payload: mez_agent::AgentActionPayload::RequestSkills,
                }],
            }),
            provider_transcript_events: Vec::new(),
        },
    };

    let execution = service
        .execute_agent_turn_with_provider(
            &started.turn_id,
            &provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Failed);
    assert!(
        execution
            .response
            .raw_text
            .contains("maap action type request_skills is not allowed"),
        "{}",
        execution.response.raw_text
    );
    assert!(
        !execution
            .request
            .allowed_actions
            .action_type_names()
            .contains(&"request_skills")
    );
    assert!(execution.action_results.is_empty());
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies `/list-skills` displays the effective pane skill catalog with the
/// same `$skill` invocation syntax accepted by explicit skill prompts. This
/// gives users a discoverable way to see and select available workflows before
/// submitting a prompt.
#[test]
fn runtime_agent_shell_list_skills_displays_effective_catalog() {
    let config_root = temp_root("runtime-list-skills");
    let skill_dir = config_root.join("skills/review");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review workflow\n---\n\nCheck tests and risks.\n",
    )
    .unwrap();
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(config_root);

    let response = service
        .execute_agent_shell_command(&primary, "/list-skills")
        .unwrap();
    assert!(
        response.contains(r#""body":null"#),
        "the deferred lane acknowledges /list-skills before its catalog read: {response}"
    );
    let response = service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /list-skills lane applies its catalog display");

    assert!(response.contains("## Skills"), "{response}");
    assert!(response.contains("Start a prompt with `$`"), "{response}");
    assert!(
        response.contains("`$<skill-name> [additional context]`"),
        "{response}"
    );
    assert!(
        response.contains("| `$create-skill` | user | Create or modify concise Mezzanine skills"),
        "{response}"
    );
    assert!(
        response.contains(
            "| `$add-issues` | user | Use when recent findings should be turned into mez issue tracker entries. |"
        ),
        "{response}"
    );
    assert!(
        response.contains(
            "| `$fix-issues` | user | Work the current project's mez issues to verified resolution in the main agent, using one persistent subagent only for independent review. |"
        ),
        "{response}"
    );
    assert!(
        response.contains("| `$fix-issues-parallel` | user |"),
        "{response}"
    );
    assert!(
        response.contains("| `$review` | user | Review workflow |"),
        "{response}"
    );
}

/// Verifies `/list-skills` shows the built-in skill-authoring workflow when the
/// current pane has no user or trusted-project skills. This makes skill
/// creation discoverable before any external skill directories exist.
#[test]
fn runtime_agent_shell_list_skills_reports_builtin_catalog_without_external_skills() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(temp_root("runtime-list-skills-empty"));

    let response = service
        .execute_agent_shell_command(&primary, "/list-skills")
        .unwrap();
    assert!(
        response.contains(r#""body":null"#),
        "the deferred lane acknowledges /list-skills before its catalog read: {response}"
    );
    let response = service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /list-skills lane applies its catalog display");

    assert!(
        response.contains("| `$create-skill` | user | Create or modify concise Mezzanine skills"),
        "{response}"
    );
    assert!(
        response.contains(
            "| `$add-issues` | user | Use when recent findings should be turned into mez issue tracker entries. |"
        ),
        "{response}"
    );
    assert!(
        response.contains(
            "| `$fix-issues` | user | Work the current project's mez issues to verified resolution in the main agent, using one persistent subagent only for independent review. |"
        ),
        "{response}"
    );
    assert!(
        response.contains("| `$fix-issues-parallel` | user |"),
        "{response}"
    );
    assert!(
        !response.contains("No skills are currently available."),
        "{response}"
    );
    assert!(response.contains("Start a prompt with `$`"), "{response}");
}

/// Verifies `/sync-builtin-skills` reports managed built-in skill sync results
/// and preserves user overrides in the user configuration root.
#[test]
fn runtime_agent_shell_sync_builtin_skills_reports_user_scope_results() {
    let config_root = temp_root("runtime-sync-builtin-skills");
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(config_root.clone());
    fs::write(
        config_root.join("skills/create-skill/SKILL.md"),
        "---
name: create-skill
description: Custom skill workflow
---

Keep this override.
",
    )
    .unwrap();

    let response = service
        .execute_agent_shell_command(&primary, "/sync-builtin-skills")
        .unwrap();
    assert!(
        response.contains(r#""body":null"#),
        "the deferred lane acknowledges /sync-builtin-skills: {response}"
    );
    let response = service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /sync-builtin-skills applies its report");

    assert!(response.contains("## Built-in skill sync"), "{response}");
    assert!(
        response.contains("8 built-in skills checked; 0 changed."),
        "{response}"
    );
    assert!(
        response.contains("| `$create-skill` | preserved-override |"),
        "{response}"
    );
    let override_text =
        fs::read_to_string(config_root.join("skills/create-skill/SKILL.md")).unwrap();
    assert!(override_text.contains("Keep this override."));
}

/// Verifies the deferred catalog read uses the pane's own discovery inputs.
///
/// A worker renders the catalog from the roots the actor captured, so this pins
/// the deferred body against the body the inline lane produced from
/// `effective_skill_catalog_for_pane`: if the prepared inputs ever stop matching
/// the inline discovery inputs, the two bodies diverge and the assertions below
/// fail instead of users seeing a different catalog.
#[test]
fn runtime_agent_shell_deferred_list_skills_matches_the_pane_catalog() {
    let config_root = temp_root("runtime-list-skills-parity");
    let skill_dir = config_root.join("skills/review");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review workflow\n---\n\nCheck tests and risks.\n",
    )
    .unwrap();
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(config_root);

    service
        .execute_agent_shell_command(&primary, "/list-skills")
        .unwrap();
    let dispatch = service
        .take_pending_deferred_agent_commands()
        .into_iter()
        .next()
        .expect("a deferred command submission queues one dispatch");
    assert_eq!(dispatch.command, "list-skills");
    let work = service
        .claim_agent_command_work(
            &dispatch.primary_client_id,
            &dispatch.pane_id,
            &dispatch.command,
            &dispatch.input,
            dispatch.claim_generation,
            &dispatch.conversation_id,
        )
        .unwrap()
        .expect("the current generation claims its work");

    let crate::runtime::RuntimeAgentCommandAsyncOutcome::Response { body } =
        crate::runtime::RuntimeSessionService::execute_deferred_agent_command(&work)
    else {
        panic!("the catalog executor must produce a response body");
    };
    let inline = crate::runtime::runtime_agent_shell_command_response_json(
        "%1",
        "/list-skills",
        Some(&crate::runtime::AgentShellCommandOutcome::Display {
            command: "list-skills".to_string(),
            body: crate::runtime::commands::lists::runtime_agent_skill_catalog_body(
                &service.effective_skill_catalog_for_pane("%1"),
            ),
        }),
    );
    assert_eq!(
        body, inline,
        "the deferred read must use the pane's own catalog discovery inputs"
    );
    assert!(
        body.contains("| `$review` | user | Review workflow |"),
        "{body}"
    );
}

/// Verifies a pane accepts only one deferred command transaction at a time.
///
/// A second same-pane command must report a clear conflict instead of silently
/// superseding the first command's result. The accepted command remains
/// claimable and settles exactly once.
#[test]
fn runtime_agent_shell_deferred_lane_refuses_same_pane_supersession() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(temp_root("runtime-list-skills-superseded"));

    service
        .execute_agent_shell_command(&primary, "/list-skills")
        .unwrap();
    let conflict = service
        .execute_agent_shell_command(&primary, "/list-skills")
        .expect_err("a second command cannot supersede the active transaction");
    assert_eq!(conflict.kind(), crate::error::MezErrorKind::Conflict);
    assert!(conflict.message().contains("already active"), "{conflict}");
    let dispatches = service.take_pending_deferred_agent_commands();
    assert_eq!(
        dispatches.len(),
        1,
        "the refused submission must not queue another dispatch"
    );

    let work = service
        .claim_agent_command_work(
            &dispatches[0].primary_client_id,
            &dispatches[0].pane_id,
            &dispatches[0].command,
            &dispatches[0].input,
            dispatches[0].claim_generation,
            &dispatches[0].conversation_id,
        )
        .unwrap()
        .expect("the accepted command remains claimable");

    let outcome = crate::runtime::RuntimeSessionService::execute_deferred_agent_command(&work);
    assert!(
        service.complete_agent_command_work(&work, outcome).unwrap(),
        "the accepted command applies its display"
    );
    let duplicate = service
        .complete_agent_command_work(
            &work,
            crate::runtime::RuntimeAgentCommandAsyncOutcome::Failed {
                message: "duplicate".to_string(),
                kind: crate::error::MezErrorKind::InvalidState,
            },
        )
        .unwrap();
    assert!(!duplicate, "a settled command cannot settle twice");
}

/// Verifies a deferred command remains owned by its pane conversation after detach.
///
/// Attachment identity is transport state, not command ownership. Detaching the
/// submitter must therefore preserve the command for the same live pane/session.
#[test]
fn runtime_agent_shell_deferred_lane_survives_submitter_detach() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(temp_root("runtime-list-skills-detached"));

    service
        .execute_agent_shell_command(&primary, "/list-skills")
        .unwrap();
    let dispatch = service
        .take_pending_deferred_agent_commands()
        .into_iter()
        .next()
        .expect("a deferred command submission queues one dispatch");
    service
        .detach_primary(&primary, Size::new(80, 24).unwrap())
        .unwrap();

    let claim = service
        .claim_agent_command_work(
            &dispatch.primary_client_id,
            &dispatch.pane_id,
            &dispatch.command,
            &dispatch.input,
            dispatch.claim_generation,
            &dispatch.conversation_id,
        )
        .unwrap()
        .expect("the live pane conversation still owns the command");
    let outcome = crate::runtime::RuntimeSessionService::execute_deferred_agent_command(&claim);
    assert!(
        service
            .complete_agent_command_work(&claim, outcome)
            .unwrap(),
        "the detached submitter does not invalidate pane-owned completion"
    );
}

/// Verifies `/new` fences the old command before replacement work is submitted.
///
/// Conversation identity is part of the command owner. The authoritative
/// replacement command must cancel old work immediately, so the fresh
/// conversation can accept its own deferred command before a late old worker
/// reports completion.
#[test]
fn runtime_agent_shell_deferred_lane_fences_replaced_conversation() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(temp_root("runtime-list-skills-replaced-conversation"));

    service
        .execute_agent_shell_command(&primary, "/list-skills")
        .unwrap();
    let old_dispatch = service
        .take_pending_deferred_agent_commands()
        .into_iter()
        .next()
        .expect("the old conversation queues one command");
    let old_work = service
        .claim_agent_command_work(
            &old_dispatch.primary_client_id,
            &old_dispatch.pane_id,
            &old_dispatch.command,
            &old_dispatch.input,
            old_dispatch.claim_generation,
            &old_dispatch.conversation_id,
        )
        .unwrap()
        .expect("the old conversation claims its command");

    let replaced = service
        .execute_agent_shell_command(&primary, "/new")
        .unwrap();
    assert!(replaced.contains("new=true"), "{replaced}");
    assert_eq!(
        service.agent_command_lifecycle_phase_for_tests("%1"),
        Some(crate::runtime::RuntimeAgentCommandLifecyclePhase::Cancelled)
    );

    service
        .execute_agent_shell_command(&primary, "/list-skills")
        .expect("the replacement conversation accepts work before stale settlement");
    let replacement_dispatch = service
        .take_pending_deferred_agent_commands()
        .into_iter()
        .next()
        .expect("the replacement conversation queues one command");
    let replacement_work = service
        .claim_agent_command_work(
            &replacement_dispatch.primary_client_id,
            &replacement_dispatch.pane_id,
            &replacement_dispatch.command,
            &replacement_dispatch.input,
            replacement_dispatch.claim_generation,
            &replacement_dispatch.conversation_id,
        )
        .unwrap()
        .expect("the replacement conversation claims its command");

    let old_outcome =
        crate::runtime::RuntimeSessionService::execute_deferred_agent_command(&old_work);
    assert!(
        !service
            .complete_agent_command_work(&old_work, old_outcome)
            .unwrap(),
        "the replaced conversation must not receive the stale result"
    );
    assert!(
        !service
            .complete_agent_command_work(
                &old_work,
                crate::runtime::RuntimeAgentCommandAsyncOutcome::Failed {
                    message: "late stale result".to_string(),
                    kind: crate::error::MezErrorKind::InvalidState,
                },
            )
            .unwrap(),
        "a late stale result cannot settle the replacement command"
    );
    let replacement_outcome =
        crate::runtime::RuntimeSessionService::execute_deferred_agent_command(&replacement_work);
    assert!(
        service
            .complete_agent_command_work(&replacement_work, replacement_outcome)
            .unwrap(),
        "the replacement conversation keeps its own settlement"
    );
}

/// Verifies `/clear` and direct `/resume` cancel queued work at their actual
/// conversation-replacement boundaries.
///
/// Both commands replace the pane conversation synchronously. Neither may leave
/// the old queued transaction active long enough to reject a command submitted
/// by the replacement conversation.
#[test]
fn runtime_agent_shell_replacement_commands_cancel_queued_deferred_work() {
    for replacement in ["/clear", "/resume saved-command-owner"] {
        let mut service = test_runtime_service();
        let root = temp_root("runtime-command-owner-replacement");
        let transcript_store = AgentTranscriptStore::new(root.clone());
        transcript_store
            .append(&mez_agent::transcript::TranscriptEntry {
                conversation_id: "saved-command-owner".to_string(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: mez_agent::transcript::TranscriptRole::User,
                turn_id: "turn-saved-command-owner".to_string(),
                agent_id: "agent-%9".to_string(),
                pane_id: "%9".to_string(),
                content: "saved prompt".to_string(),
            })
            .unwrap();
        service.set_agent_transcript_store(transcript_store);
        service.set_config_root(root.clone());
        let primary = service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();

        service
            .execute_agent_shell_command(&primary, "/list-skills")
            .unwrap();
        assert_eq!(
            service.take_pending_deferred_agent_commands().len(),
            1,
            "the old conversation queues one command"
        );
        let response = service
            .execute_agent_shell_command(&primary, replacement)
            .unwrap();
        assert!(!response.contains("agent command error"), "{response}");
        if replacement == "/clear" {
            assert_eq!(
                service.agent_command_lifecycle_phase_for_tests("%1"),
                Some(crate::runtime::RuntimeAgentCommandLifecyclePhase::Cancelled),
                "{replacement} must cancel the old owner"
            );
        } else {
            assert_eq!(
                service.agent_command_lifecycle_phase_for_tests("%1"),
                Some(crate::runtime::RuntimeAgentCommandLifecyclePhase::Queued),
                "{replacement} must replace the old owner with its deferred resume"
            );
            service
                .run_pending_deferred_agent_command_for_tests()
                .unwrap()
                .expect("the replacement resume settles before later work is accepted");
        }
        service
            .execute_agent_shell_command(&primary, "/list-skills")
            .expect("the replacement conversation immediately accepts deferred work");
        assert_eq!(service.take_pending_deferred_agent_commands().len(), 1);
        let _ = fs::remove_dir_all(root);
    }
}

/// Verifies a late `/resume` failure restores the original conversation's
/// claimed deferred command instead of cancelling it during target setup.
///
/// Resume remains rollback-capable until its final checkpoint succeeds. A
/// command owned by the prior conversation must therefore remain claimed and
/// settle exactly once when an injected post-authority failure restores that
/// conversation.
#[test]
fn runtime_agent_shell_failed_resume_preserves_claimed_deferred_work() {
    let mut service = test_runtime_service();
    let root = temp_root("runtime-command-owner-resume-rollback");
    let transcript_store = AgentTranscriptStore::new(root.clone());
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "resume-rollback-target".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-resume-rollback-target".to_string(),
            agent_id: "agent-%9".to_string(),
            pane_id: "%9".to_string(),
            content: "saved prompt".to_string(),
        })
        .unwrap();
    service.set_agent_transcript_store(transcript_store);
    service.set_config_root(root.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let original_conversation = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();

    service
        .execute_agent_shell_command(&primary, "/list-skills")
        .unwrap();
    let dispatch = service
        .take_pending_deferred_agent_commands()
        .into_iter()
        .next()
        .unwrap();
    let work = service
        .claim_agent_command_work(
            &dispatch.primary_client_id,
            &dispatch.pane_id,
            &dispatch.command,
            &dispatch.input,
            dispatch.claim_generation,
            &dispatch.conversation_id,
        )
        .unwrap()
        .unwrap();

    let previous_names = service.snapshot_primary_agent_names();
    let previous_name = service.primary_agent_display_name("%1").map(str::to_string);
    service.fail_next_agent_resume_after_authority_restore_for_tests();
    let error = service
        .execute_agent_shell_resume_command("%1", "/resume resume-rollback-target")
        .unwrap_err();
    assert!(
        error.message().contains("post-authority restoration"),
        "{error}"
    );
    assert_eq!(service.snapshot_primary_agent_names(), previous_names);
    assert_eq!(
        service.primary_agent_display_name("%1"),
        previous_name.as_deref()
    );
    assert_eq!(
        service
            .agent_shell_store()
            .get("%1")
            .map(|session| session.session_id.as_str()),
        Some(original_conversation.as_str())
    );
    assert_eq!(
        service.agent_command_lifecycle_phase_for_tests("%1"),
        Some(crate::runtime::RuntimeAgentCommandLifecyclePhase::Claimed)
    );

    let outcome = crate::runtime::RuntimeSessionService::execute_deferred_agent_command(&work);
    assert!(service.complete_agent_command_work(&work, outcome).unwrap());
    assert!(
        !service
            .complete_agent_command_work(
                &work,
                crate::runtime::RuntimeAgentCommandAsyncOutcome::Failed {
                    message: "duplicate rollback settlement".to_string(),
                    kind: crate::error::MezErrorKind::InvalidState,
                },
            )
            .unwrap()
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies direct kill and graceful supervisor shutdown terminalize queued and
/// claimed deferred commands before their worker service stops.
#[test]
fn runtime_deferred_commands_cancel_at_shutdown_boundaries() {
    let mut killed = test_runtime_service();
    let primary = killed
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    killed
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    killed.set_config_root(temp_root("runtime-command-owner-kill"));
    killed
        .execute_agent_shell_command(&primary, "/list-skills")
        .unwrap();
    killed.kill_session(&primary, true).unwrap();
    assert_eq!(
        killed.agent_command_lifecycle_phase_for_tests("%1"),
        Some(crate::runtime::RuntimeAgentCommandLifecyclePhase::Cancelled)
    );

    let mut stopping = test_runtime_service();
    let primary = stopping
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    stopping
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    stopping.set_config_root(temp_root("runtime-command-owner-stopping"));
    stopping
        .execute_agent_shell_command(&primary, "/list-skills")
        .unwrap();
    let dispatch = stopping
        .take_pending_deferred_agent_commands()
        .into_iter()
        .next()
        .unwrap();
    stopping
        .claim_agent_command_work(
            &dispatch.primary_client_id,
            &dispatch.pane_id,
            &dispatch.command,
            &dispatch.input,
            dispatch.claim_generation,
            &dispatch.conversation_id,
        )
        .unwrap()
        .unwrap();
    assert!(
        stopping
            .apply_supervisor_shutdown_event("graceful test shutdown", false)
            .unwrap()
    );
    assert_eq!(
        stopping.agent_command_lifecycle_phase_for_tests("%1"),
        Some(crate::runtime::RuntimeAgentCommandLifecyclePhase::Cancelled)
    );
}

/// Verifies removed-pane cleanup cancels an accepted deferred command.
///
/// A worker may still hold the old dispatch after pane removal, but cleanup must
/// retire its actor-owned transaction so the stale dispatch cannot be claimed or
/// later paint into a recreated prompt surface.
#[test]
fn runtime_agent_shell_deferred_lane_cancels_removed_pane() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(temp_root("runtime-list-skills-removed-pane"));

    service
        .execute_agent_shell_command(&primary, "/list-skills")
        .unwrap();
    let dispatch = service
        .take_pending_deferred_agent_commands()
        .into_iter()
        .next()
        .expect("the pane queues one command before removal");
    service.cleanup_removed_pane_runtime_state("%1").unwrap();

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
        "removed-pane cleanup must retire the queued command"
    );
}
