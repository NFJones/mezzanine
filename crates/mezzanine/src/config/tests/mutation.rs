//! Config mutation tests.

use super::*;
use crate::config::{initial_config_toml, persist_config_text, validate_config_file};

/// Verifies config mutation sets toml scalar and plans reload.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn config_mutation_sets_toml_scalar_and_plans_reload() {
    let plan = plan_config_mutation(
        ConfigFormat::Toml,
        "[history]\nlines = 10000\n",
        ConfigScope::Primary,
        set_integer("history.lines", 2000),
    )
    .unwrap();

    assert!(plan.changed);
    assert!(plan.reload_required);
    assert!(plan.validation.valid);
    assert_eq!(
        extract_config_values(ConfigFormat::Toml, &plan.text).get("history.lines"),
        Some(&"2000".to_string())
    );
}

/// Verifies config mutation sets string array values.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn config_mutation_sets_string_array_values() {
    let plan = plan_config_mutation(
        ConfigFormat::Toml,
        "[mcp_servers.fs]\ncommand = \"mcp-fs\"\n",
        ConfigScope::Primary,
        set_string_array("mcp_servers.fs.args", &["--root", "."]),
    )
    .unwrap();

    assert!(plan.changed);
    assert!(plan.validation.valid);
    assert_eq!(
        extract_config_values(ConfigFormat::Toml, &plan.text).get("mcp_servers.fs.args"),
        Some(&r#"["--root", "."]"#.to_string())
    );

    let json = plan_config_mutation(
        ConfigFormat::Json,
        r#"{"mcp_servers":{"fs":{"command":"mcp-fs"}}}"#,
        ConfigScope::Primary,
        set_string_array("mcp_servers.fs.args", &["--root", "."]),
    )
    .unwrap();

    assert!(json.changed);
    assert!(json.validation.valid);
    let raw_json_args = extract_config_values(ConfigFormat::Json, &json.text)
        .get("mcp_servers.fs.args")
        .cloned()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&raw_json_args).unwrap(),
        serde_json::json!(["--root", "."])
    );
}

/// Verifies config mutation sets nested MCP external-capability scalars.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn config_mutation_sets_mcp_external_capability_nested_scalars() {
    let usage_plan = plan_config_mutation(
        ConfigFormat::Toml,
        "[mcp_servers.fs]\ncommand = \"mcp-fs\"\n",
        ConfigScope::Primary,
        set_string(
            "mcp_servers.fs.external_capability.usage_instructions",
            "Use read_file only when the task needs file contents.",
        ),
    )
    .unwrap();

    assert!(usage_plan.changed);
    assert!(usage_plan.validation.valid);
    assert_eq!(
        extract_config_values(ConfigFormat::Toml, &usage_plan.text)
            .get("mcp_servers.fs.external_capability.usage_instructions"),
        Some(&"Use read_file only when the task needs file contents.".to_string())
    );

    let purpose_plan = plan_config_mutation(
        ConfigFormat::Toml,
        "[mcp_servers.fs]\ncommand = \"mcp-fs\"\n",
        ConfigScope::Primary,
        set_string(
            "mcp_servers.fs.external_capability.purpose",
            "Filesystem read operations",
        ),
    )
    .unwrap();

    assert!(purpose_plan.changed);
    assert!(purpose_plan.validation.valid);
    assert_eq!(
        extract_config_values(ConfigFormat::Toml, &purpose_plan.text)
            .get("mcp_servers.fs.external_capability.purpose"),
        Some(&"Filesystem read operations".to_string())
    );

    let safety_plan = plan_config_mutation(
        ConfigFormat::Toml,
        "[mcp_servers.fs]\ncommand = \"mcp-fs\"\n[mcp_servers.fs.external_capability]\npurpose = \"Filesystem write operations\"\n",
        ConfigScope::Primary,
        set_boolean(
            "mcp_servers.fs.external_capability.mutates_filesystem_outside_shell",
            true,
        ),
    )
    .unwrap();

    assert!(safety_plan.changed);
    assert!(safety_plan.validation.valid);
    assert_eq!(
        extract_config_values(ConfigFormat::Toml, &safety_plan.text)
            .get("mcp_servers.fs.external_capability.mutates_filesystem_outside_shell"),
        Some(&"true".to_string())
    );
}

/// Verifies config mutation unsets yaml scalar.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn config_mutation_unsets_yaml_scalar() {
    let plan = plan_config_mutation(
        ConfigFormat::Yaml,
        "history:\n  lines: 10000\n  persist: true\n",
        ConfigScope::Primary,
        unset("history.persist"),
    )
    .unwrap();

    assert!(plan.changed);
    assert!(plan.validation.valid);
    assert_eq!(
        extract_config_values(ConfigFormat::Yaml, &plan.text).get("history.lines"),
        Some(&"10000".to_string())
    );
    assert!(!extract_config_values(ConfigFormat::Yaml, &plan.text).contains_key("history.persist"));
}

/// Verifies config mutation rejects validation failure.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn config_mutation_rejects_validation_failure() {
    let error = plan_config_mutation(
        ConfigFormat::Toml,
        "[permissions]\napproval_policy = \"ask\"\n",
        ConfigScope::Primary,
        set_string("permissions.approval_policy", "on-failure"),
    )
    .unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::Config);
    assert!(error.message().contains("permissions.approval_policy"));
}

/// Verifies generic mutations can set and reset the prospective subagent naming
/// policy while invalid values fail before they can replace the valid document.
///
/// This scalar belongs to the normal mutation planner rather than a bespoke
/// command path. The check protects both schema allowlisting and transactional
/// validation, so a rejected requested value cannot persist as a partial edit.
#[test]
fn config_mutation_handles_subagent_name_mode_transactionally() {
    let source = "[agents]\nname_mode = \"machine\"\n";
    let mut set = plan_config_mutation(
        ConfigFormat::Toml,
        source,
        ConfigScope::Primary,
        set_string("agents.name_mode", "machine"),
    )
    .unwrap();
    for mode in ["alien", "human", "literal"] {
        set = plan_config_mutation(
            ConfigFormat::Toml,
            &set.text,
            ConfigScope::Primary,
            set_string("agents.name_mode", mode),
        )
        .unwrap();
        assert!(set.changed);
        assert_eq!(
            extract_config_values(ConfigFormat::Toml, &set.text).get("agents.name_mode"),
            Some(&mode.to_string())
        );
    }

    let invalid = plan_config_mutation(
        ConfigFormat::Toml,
        &set.text,
        ConfigScope::Primary,
        set_string("agents.name_mode", "robot"),
    )
    .unwrap_err();
    assert!(
        invalid
            .message()
            .contains("agents.name_mode must be machine, alien, human, or literal")
    );

    let reset = plan_config_mutation(
        ConfigFormat::Toml,
        &set.text,
        ConfigScope::Primary,
        unset("agents.name_mode"),
    )
    .unwrap();
    assert!(reset.changed);
    assert!(
        !extract_config_values(ConfigFormat::Toml, &reset.text).contains_key("agents.name_mode")
    );
}

/// Verifies config mutation rejects unsupported nested paths and container sets.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn config_mutation_rejects_unsupported_nested_paths_and_container_sets() {
    let nested_error = plan_config_mutation(
        ConfigFormat::Toml,
        "[mcp_servers.fs.env]\nLOG_LEVEL = \"debug\"\n",
        ConfigScope::Primary,
        set_string("mcp_servers.fs.env.LOG_LEVEL", "trace"),
    )
    .unwrap_err();

    assert_eq!(nested_error.kind(), crate::error::MezErrorKind::Config);
    assert!(nested_error.message().contains("three segments"));

    let container_error = plan_config_mutation(
        ConfigFormat::Json,
        r#"{"history":{"lines":10000}}"#,
        ConfigScope::Primary,
        set_string("history", "oops"),
    )
    .unwrap_err();

    assert_eq!(container_error.kind(), crate::error::MezErrorKind::Config);
    assert!(container_error.message().contains("nested container"));
}

/// Verifies config mutation unsets nested containers.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn config_mutation_unsets_nested_containers() {
    let plan = plan_config_mutation(
        ConfigFormat::Json,
        r#"{"mcp_servers":{"fs":{"command":"mcp-fs","env":{"LOG_LEVEL":"debug"}}},"history":{"lines":10000}}"#,
        ConfigScope::Primary,
        unset("mcp_servers.fs"),
    )
    .unwrap();

    assert!(plan.changed);
    assert!(plan.validation.valid);
    let values = extract_config_values(ConfigFormat::Json, &plan.text);
    assert!(!values.keys().any(|path| path.starts_with("mcp_servers.fs")));
    assert_eq!(values.get("history.lines"), Some(&"10000".to_string()));

    let yaml = plan_config_mutation(
        ConfigFormat::Yaml,
        "mcp_servers:\n  fs:\n    command: mcp-fs\n    env:\n      LOG_LEVEL: debug\nhistory:\n  lines: 10000\n",
        ConfigScope::Primary,
        unset("mcp_servers.fs"),
    )
    .unwrap();

    assert!(yaml.changed);
    assert!(yaml.validation.valid);
    let values = extract_config_values(ConfigFormat::Yaml, &yaml.text);
    assert!(!values.keys().any(|path| path.starts_with("mcp_servers.fs")));
    assert_eq!(values.get("history.lines"), Some(&"10000".to_string()));
}

/// Verifies config mutation persists json scalar with private posture.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn config_mutation_persists_json_scalar_with_private_posture() {
    let root = temp_root("persist");
    fs::create_dir_all(&root).unwrap();
    let path = root.join("config.json");
    fs::write(&path, r#"{"history":{"lines":10000}}"#).unwrap();

    let plan = persist_config_mutation(
        &path,
        ConfigScope::Primary,
        set_boolean("history.persist", true),
    )
    .unwrap();

    assert!(plan.changed);
    assert!(plan.validation.valid);
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(
        extract_config_values(ConfigFormat::Json, &text).get("history.persist"),
        Some(&"true".to_string())
    );

    let _ = fs::remove_dir_all(root);
}

/// Verifies that async config mutation persistence uses the same planning,
/// validation, and private-file behavior as the synchronous mutation path.
#[tokio::test]
async fn config_mutation_persists_json_scalar_with_private_posture_async() {
    let root = temp_root("persist-async");
    fs::create_dir_all(&root).unwrap();
    let path = root.join("config.json");
    fs::write(&path, r#"{"history":{"lines":10000}}"#).unwrap();

    let plan = persist_config_mutation_async(
        &path,
        ConfigScope::Primary,
        set_boolean("history.persist", true),
    )
    .await
    .unwrap();
    let validation = validate_config_file_async(&path, ConfigScope::Primary)
        .await
        .unwrap();

    assert!(plan.changed);
    assert!(plan.validation.valid);
    assert!(validation.valid);
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(
        extract_config_values(ConfigFormat::Json, &text).get("history.persist"),
        Some(&"true".to_string())
    );

    let _ = fs::remove_dir_all(root);
}

/// Verifies related sandbox settings are composed in memory and validated
/// only as one complete document, allowing atomic transitions that would have
/// invalid intermediate states.
#[test]
fn config_mutation_batch_validates_only_the_final_document() {
    let plan = crate::config::plan_config_mutations(
        ConfigFormat::Toml,
        "version = 25\n[permissions]\nsandbox = \"policy-only\"\n",
        ConfigScope::Primary,
        vec![
            set_string("permissions.sandbox", "bubblewrap"),
            set_string("permissions.bubblewrap.git_user_name", "Sandbox Author"),
            set_string(
                "permissions.bubblewrap.git_user_email",
                "sandbox@example.invalid",
            ),
        ],
    )
    .unwrap();

    assert!(plan.changed);
    assert!(plan.reload_required);
    assert!(plan.validation.valid);
    assert_eq!(plan.mutations.len(), 3);
    let values = extract_config_values(ConfigFormat::Toml, &plan.text);
    assert_eq!(
        values.get("permissions.sandbox"),
        Some(&"bubblewrap".to_string())
    );
    assert_eq!(
        values.get("permissions.bubblewrap.git_user_name"),
        Some(&"Sandbox Author".to_string())
    );
    assert_eq!(
        values.get("permissions.bubblewrap.git_user_email"),
        Some(&"sandbox@example.invalid".to_string())
    );
}

/// Verifies a complete theme palette composes through one final-document validation.
///
/// Agent-authored theme batches can contain aliases plus every UI color slot.
/// This pure planner regression keeps that breadth without pane startup or
/// persistence, while runtime coverage uses a representative multi-action batch.
#[test]
fn config_mutation_batch_materializes_complete_theme_palette() {
    let mut mutations = [
        ("primary", "#ffc72c"),
        ("danger", "#b00020"),
        ("foreground", "#241400"),
    ]
    .into_iter()
    .map(|(name, value)| set_string(&format!("theme.aliases.{name}"), value))
    .collect::<Vec<_>>();
    mutations.extend(UI_COLOR_SLOT_NAMES.iter().map(|slot| {
        let alias = if slot.contains("error") || slot.contains("danger") {
            "danger"
        } else if slot.ends_with("_bg") {
            "primary"
        } else {
            "foreground"
        };
        set_string(&format!("theme.colors.{slot}"), alias)
    }));

    let plan = crate::config::plan_config_mutations(
        ConfigFormat::Toml,
        DEFAULT_CONFIG_TOML,
        ConfigScope::Primary,
        mutations,
    )
    .unwrap();

    assert!(plan.changed);
    assert!(plan.reload_required);
    assert!(plan.validation.valid);
    assert_eq!(plan.mutation_changed.len(), 3 + UI_COLOR_SLOT_NAMES.len());
    assert!(plan.mutation_changed.iter().any(|changed| *changed));
    let values = extract_config_values(ConfigFormat::Toml, &plan.text);
    assert_eq!(
        values.get("theme.aliases.primary"),
        Some(&"#ffc72c".to_string())
    );
    assert_eq!(
        values.get("theme.colors.prompt_bg"),
        Some(&"primary".to_string())
    );
    assert_eq!(
        values.get("theme.colors.agent_transcript_error_fg"),
        Some(&"danger".to_string())
    );
    for slot in UI_COLOR_SLOT_NAMES {
        let expected = if slot.contains("error") || slot.contains("danger") {
            "danger"
        } else if slot.ends_with("_bg") {
            "primary"
        } else {
            "foreground"
        };
        assert_eq!(
            values
                .get(&format!("theme.colors.{slot}"))
                .map(String::as_str),
            Some(expected),
            "missing or incorrect complete-palette slot {slot}"
        );
    }
}

/// Verifies configuration mutation rejects removed nested custom-toolchain
/// paths before constructing a final document for persistence.
#[test]
fn config_mutation_batch_rejects_removed_custom_toolchain_definition_paths() {
    let error = crate::config::plan_config_mutations(
        ConfigFormat::Toml,
        &format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[permissions]\nsandbox = \"bubblewrap\"\n"
        ),
        ConfigScope::Primary,
        vec![
            set_string_array(
                "permissions.bubblewrap.custom_toolchains.acme.roots",
                &["/opt/acme"],
            ),
            set_string_array(
                "permissions.bubblewrap.custom_toolchains.acme.path_entries",
                &["0:bin"],
            ),
            set_string_array(
                "permissions.bubblewrap.custom_toolchains.acme.required_executables",
                &["0:bin/acme"],
            ),
            set_string(
                "permissions.bubblewrap.custom_toolchains.acme.environment.ACME_HOME",
                "0:.",
            ),
        ],
    )
    .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("configuration mutation supports only scalar paths up to three segments"),
        "{error}"
    );
}

/// Verifies one invalid final value rejects the whole batch without returning
/// partially mutated text for persistence.
#[test]
fn config_mutation_batch_rejects_invalid_final_document() {
    let error = crate::config::plan_config_mutations(
        ConfigFormat::Toml,
        "version = 25\n[permissions]\napproval_policy = \"ask\"\n",
        ConfigScope::Primary,
        vec![
            set_string("permissions.sandbox", "bubblewrap"),
            set_string("permissions.approval_policy", "unsupported"),
        ],
    )
    .unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::Config);
    assert!(error.message().contains("mutation batch rejected"));
    assert!(error.message().contains("permissions.approval_policy"));
}

/// Verifies live mutation opens only the documented named-pill leaves instead
/// of broadly allowing arbitrary deep frame configuration paths.
#[test]
fn config_mutation_allows_only_supported_named_pill_leaves() {
    let source = format!(
        "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.pane]\nright_status = \"#{{pill.model}}\"\n[frames.pane.pills.model]\nfield = \"agent.model\"\n"
    );
    let label = plan_config_mutation(
        ConfigFormat::Toml,
        &source,
        ConfigScope::Primary,
        set_string("frames.pane.pills.model.label", "Model"),
    )
    .unwrap();
    assert!(label.changed);

    let conditions = plan_config_mutation(
        ConfigFormat::Toml,
        &label.text,
        ConfigScope::Primary,
        set_string_array("frames.pane.pills.model.when", &["agent-view", "nonempty"]),
    )
    .unwrap();
    assert!(conditions.changed);
    let pane_foreground = plan_config_mutation(
        ConfigFormat::Toml,
        &conditions.text,
        ConfigScope::Primary,
        set_string("frames.pane.pills.model.foreground", "primary_text"),
    )
    .unwrap();
    assert!(pane_foreground.changed);

    let command_source = format!(
        "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.pane]\nright_status = \"#{{pill.branch}}\"\n[frames.pane.pills.branch]\ncommand = \"pwd\"\ncwd = \"pane\"\n"
    );
    let command = plan_config_mutation(
        ConfigFormat::Toml,
        &command_source,
        ConfigScope::Primary,
        set_string(
            "frames.pane.pills.branch.command",
            "git branch --show-current",
        ),
    )
    .unwrap();
    assert!(command.changed);
    let interval = plan_config_mutation(
        ConfigFormat::Toml,
        &command.text,
        ConfigScope::Primary,
        ConfigMutation {
            path: "frames.pane.pills.branch.interval_seconds".to_string(),
            operation: ConfigMutationOperation::Set(ConfigMutationValue::Integer(10)),
        },
    )
    .unwrap();
    assert!(interval.changed);
    let action = plan_config_mutation(
        ConfigFormat::Toml,
        &interval.text,
        ConfigScope::Primary,
        set_string(
            "frames.pane.pills.branch.on_click",
            "terminal:copy-mode -t {pane}",
        ),
    )
    .unwrap();
    assert!(action.changed);

    let window = plan_config_mutation(
        ConfigFormat::Toml,
        &format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n"),
        ConfigScope::Primary,
        set_string("frames.window.pills.build.command", "printf ok"),
    )
    .unwrap();
    assert!(window.changed);
    let window_background = plan_config_mutation(
        ConfigFormat::Toml,
        &window.text,
        ConfigScope::Primary,
        set_string("frames.window.pills.build.background", "primary"),
    )
    .unwrap();
    assert!(window_background.changed);

    for path in [
        "frames.pane.pills.model.unknown",
        "frames.window.pills.build.unknown",
        "frames.window.pills.build.style",
        "frames.pane.pills.model.style.extra",
    ] {
        let error = plan_config_mutation(
            ConfigFormat::Toml,
            &conditions.text,
            ConfigScope::Primary,
            set_string(path, "value"),
        )
        .unwrap_err();
        assert!(error.message().contains("not supported"), "{path}: {error}");
    }
}

/// Pane status presets support set and removal through the ordinary scalar
/// mutation path; higher-level reset requests canonicalize to this unset form.
#[test]
fn config_mutation_updates_and_removes_pane_status_preset() {
    let source = format!(
        "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.pane]\nstatus_preset = \"standard\"\n"
    );
    let set = plan_config_mutation(
        ConfigFormat::Toml,
        &source,
        ConfigScope::Primary,
        set_string("frames.pane.status_preset", "minimal"),
    )
    .unwrap();
    assert_eq!(
        extract_config_values(ConfigFormat::Toml, &set.text).get("frames.pane.status_preset"),
        Some(&"minimal".to_string())
    );

    let unset_plan = plan_config_mutation(
        ConfigFormat::Toml,
        &set.text,
        ConfigScope::Primary,
        unset("frames.pane.status_preset"),
    )
    .unwrap();
    assert!(
        !extract_config_values(ConfigFormat::Toml, &unset_plan.text)
            .contains_key("frames.pane.status_preset")
    );
}

/// Invalid preset replacement rejects the complete mutation plan without
/// yielding partially updated configuration text for persistence.
#[test]
fn config_mutation_rejects_invalid_pane_status_preset_atomically() {
    let source = format!(
        "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.pane]\nstatus_preset = \"standard\"\n"
    );
    let error = plan_config_mutation(
        ConfigFormat::Toml,
        &source,
        ConfigScope::Primary,
        set_string("frames.pane.status_preset", "dense"),
    )
    .unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::Config);
    assert!(error.message().contains("frames.pane.status_preset"));
    assert_eq!(
        extract_config_values(ConfigFormat::Toml, &source).get("frames.pane.status_preset"),
        Some(&"standard".to_string())
    );
}

/// Provider-facing metadata exposes reset for the preset path; reset reaches
/// this planner as the same removal operation covered above.
#[test]
fn pane_status_preset_metadata_advertises_reset() {
    let annotation = crate::config::schema::config_change_setting_path_annotations()
        .into_iter()
        .find(|annotation| annotation.pattern == "frames.pane.status_preset")
        .expect("pane status preset mutation metadata");

    assert!(annotation.operations.contains(&"set"));
    assert!(annotation.operations.contains(&"unset"));
    assert!(annotation.operations.contains(&"reset"));
}

/// Verifies a validated replacement document is what the next load observes.
///
/// This is the reload witness: the file on disk after persistence is read
/// back through the normal file validation path and reports the new value,
/// not the one the process started with.
#[test]
fn persisted_config_text_is_what_the_next_load_observes() {
    let root = std::env::temp_dir().join(format!(
        "mez-config-reload-{}-{}",
        std::process::id(),
        std::thread::current().name().unwrap_or("main")
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("config.toml");
    let initial = initial_config_toml().unwrap();
    std::fs::write(&path, &initial).unwrap();

    let before = validate_config_file(&path, ConfigScope::Primary).unwrap();
    assert!(
        before.valid,
        "default document must validate: {:?}",
        before.diagnostics
    );

    let plan = plan_config_mutation(
        ConfigFormat::Toml,
        &initial,
        ConfigScope::Primary,
        set_integer("history.lines", 2500),
    )
    .unwrap();
    assert!(plan.changed);
    persist_config_text(&path, ConfigScope::Primary, &plan.text).unwrap();

    let reloaded = validate_config_file(&path, ConfigScope::Primary).unwrap();
    assert!(
        reloaded.valid,
        "persisted document must validate: {:?}",
        reloaded.diagnostics
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        extract_config_values(ConfigFormat::Toml, &text).get("history.lines"),
        Some(&"2500".to_string())
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Verifies a rejected replacement leaves the previous document untouched.
///
/// This is the rollback witness: the write path must refuse invalid text and
/// leave the prior file byte-identical, so a failed apply cannot half-apply.
#[test]
fn rejected_config_text_leaves_the_previous_document_in_place() {
    let root = std::env::temp_dir().join(format!(
        "mez-config-rollback-{}-{}",
        std::process::id(),
        std::thread::current().name().unwrap_or("main")
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("config.toml");
    let initial = initial_config_toml().unwrap();
    std::fs::write(&path, &initial).unwrap();

    let invalid = format!("{initial}\n[history]\nlines = 0\n");
    let outcome = persist_config_text(&path, ConfigScope::Primary, &invalid);
    assert!(outcome.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), initial);
    let _ = std::fs::remove_dir_all(&root);
}
