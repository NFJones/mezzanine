//! Config validation tests.

use super::*;

/// The borrowed semantic document and public diagnostics agree across all
/// supported formats, including several independent errors in one layer.
#[test]
fn shared_semantic_document_preserves_cross_format_diagnostics() {
    for (format, valid, invalid) in [
        (
            ConfigFormat::Toml,
            "[agents]\nturn_timeout_ms = 1000\nprovider_error_retry_limit = 2\n",
            "[agents]\nturn_timeout_ms = 0\nprovider_error_retry_limit = -1\n",
        ),
        (
            ConfigFormat::Json,
            r#"{"agents":{"turn_timeout_ms":1000,"provider_error_retry_limit":2}}"#,
            r#"{"agents":{"turn_timeout_ms":0,"provider_error_retry_limit":-1}}"#,
        ),
        (
            ConfigFormat::Yaml,
            "agents:\n  turn_timeout_ms: 1000\n  provider_error_retry_limit: 2\n",
            "agents:\n  turn_timeout_ms: 0\n  provider_error_retry_limit: -1\n",
        ),
    ] {
        let (validation, document) =
            super::super::validate_config_text_with_document(format, valid, ConfigScope::Primary);
        assert!(validation.valid, "{format:?}: {:?}", validation.diagnostics);
        assert_eq!(
            document.unwrap().unwrap()["agents"]["turn_timeout_ms"],
            1000
        );
        let (validation, document) =
            super::super::validate_config_text_with_document(format, invalid, ConfigScope::Primary);
        assert_eq!(
            validation,
            validate_config_text(format, invalid, ConfigScope::Primary)
        );
        assert!(document.is_some());
        assert!(
            validation
                .diagnostics
                .iter()
                .any(|d| d.path == "agents.turn_timeout_ms")
        );
        assert!(
            validation
                .diagnostics
                .iter()
                .any(|d| d.path == "agents.provider_error_retry_limit")
        );
    }
}

/// Duration validation preserves scalar types, including quoted-number rejection,
/// while accepting both the disable value and the maximum supported lifetime.
#[test]
fn zen_focus_duration_typed_validation() {
    for (value, valid) in [
        ("0", true),
        ("1", true),
        ("60000", true),
        ("60001", false),
        ("-1", false),
        ("1.5", false),
        ("true", false),
        ("\"1000\"", false),
    ] {
        let result = validate_config_text(
            ConfigFormat::Toml,
            &format!("[terminal]\nzen_focus_label_duration_ms = {value}\n"),
            ConfigScope::Primary,
        );
        assert_eq!(result.valid, valid, "{value}: {:?}", result.diagnostics);
    }
}

/// Verifies that custom subagent profiles are part of the baseline config
/// schema, including nested shell environment overrides, while unknown profile
/// keys remain rejected.
#[test]
fn validates_custom_subagent_profile_schema() {
    let valid = validate_config_text(
        ConfigFormat::Toml,
        "[subagents.reviewer]\nname = \"Reviewer\"\ndescription = \"Reviews changes\"\nterminal = true\nallowed_actions = [\"say\", \"shell_command\"]\ndeveloper_instructions = \"Focus on correctness.\"\nmodel_profile = \"default\"\npermission_preset = \"read-only\"\nmcp_servers = [\"filesystem\"]\ndefault_cooperation_mode = \"explore-only\"\ndefault_read_scopes = [\"src\"]\ndefault_write_scopes = []\n[subagents.reviewer.shell_env]\nREVIEW_MODE = \"strict\"\n",
        ConfigScope::Primary,
    );

    assert!(valid.valid, "{:?}", valid.diagnostics);

    let invalid = validate_config_text(
        ConfigFormat::Toml,
        "[subagents.reviewer]\nunknown = true\n",
        ConfigScope::Primary,
    );

    assert!(!invalid.valid);
    assert!(invalid.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "subagents.reviewer.unknown"
            && diagnostic.message == "unknown subagent profile configuration key"
    }));
}

/// Verifies profile action restrictions use only non-empty, provider-visible
/// action names so invalid child authority fails during config validation.
#[test]
fn validates_subagent_profile_allowed_actions() {
    for (value, valid) in [
        ("[\"say\"]", true),
        ("[]", false),
        ("[\"request_capability\"]", false),
        ("[\"unknown\"]", false),
    ] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[subagents.reviewer]\nallowed_actions = {value}\n"),
            ConfigScope::Primary,
        );
        assert_eq!(
            validation.valid, valid,
            "{value}: {:?}",
            validation.diagnostics
        );
    }
}

/// Verifies that user-defined personality profiles are part of the baseline
/// config schema while unknown profile keys remain rejected.
///
/// Personality profiles affect provider prompt construction and pane-local
/// agent preferences, so their table shape must be validated before runtime
/// config application stores those values in live agent state.
#[test]
fn validates_custom_personality_profile_schema() {
    let valid = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\ncustom_system_prompt = \"Follow local conventions.\"\ndefault_personality = \"careful\"\n[personalities.careful]\nname = \"Careful\"\nsystem_prompt = \"Be precise.\"\nresponse_style = \"terse\"\nmodel_profile = \"default\"\nplanning_enabled = true\nrouting_enabled = true\n",
        ConfigScope::Primary,
    );

    assert!(valid.valid, "{:?}", valid.diagnostics);

    let invalid = validate_config_text(
        ConfigFormat::Toml,
        "[personalities.careful]\nunknown = true\n",
        ConfigScope::Primary,
    );

    assert!(!invalid.valid);
    assert!(invalid.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "personalities.careful.unknown"
            && diagnostic.message == "unknown personality profile configuration key"
    }));
}

/// Verifies that named model profiles are accepted as a first-class
/// configuration table, including nested non-secret provider options, while
/// unknown model-profile keys are rejected.
#[test]
fn validates_named_model_profile_schema() {
    let valid = validate_config_text(
        ConfigFormat::Toml,
        "[model_profiles.default]\nprovider = \"openai\"\nmodel = \"gpt-5.2\"\nreasoning_profile = \"medium\"\nlatency_preference = \"default\"\nmultimodal_required = false\ncontext_window_tokens = 128000\nmax_output_tokens = 12000\nsafety_tier = \"high\"\nprivacy_tier = \"standard\"\nresidency = \"global\"\napproval_policy = \"ask\"\nfallback_profiles = [\"fast\"]\n",
        ConfigScope::Primary,
    );

    assert!(valid.valid, "{:?}", valid.diagnostics);

    let invalid = validate_config_text(
        ConfigFormat::Toml,
        "[model_profiles.default]\nunknown = true\n",
        ConfigScope::Primary,
    );

    assert!(!invalid.valid);
    assert!(invalid.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "model_profiles.default.unknown"
            && diagnostic.message == "unknown model profile configuration key"
    }));

    let invalid_approval_policy = validate_config_text(
        ConfigFormat::Toml,
        "[model_profiles.default]\napproval_policy = \"on-request\"\n",
        ConfigScope::Primary,
    );

    assert!(!invalid_approval_policy.valid);
    assert!(
        invalid_approval_policy
            .diagnostics
            .iter()
            .any(|diagnostic| {
                diagnostic.path == "model_profiles.default.approval_policy"
                    && diagnostic.message
                        == "unsupported approval policy; use ask, auto-allow, full-access, or host-access"
            })
    );

    for key in ["max_input_tokens", "max_output_tokens"] {
        let invalid_token_limit = validate_config_text(
            ConfigFormat::Toml,
            &format!("[model_profiles.default]\n{key} = 0\n"),
            ConfigScope::Primary,
        );

        assert!(!invalid_token_limit.valid);
        assert!(invalid_token_limit.diagnostics.iter().any(|diagnostic| {
            diagnostic.path == format!("model_profiles.default.{key}")
                && diagnostic.message
                    == format!("model_profiles.default.{key} must be a positive integer")
        }));
    }
}

/// Verifies structured provider-model records accept reusable metadata and
/// reject legacy arrays, malformed fields, invalid limits, and identity
/// collisions under the current schema.
///
/// Provider-local validation must run before runtime profile or picker
/// materialization so every consumer receives one unambiguous model identity.
#[test]
fn validates_structured_provider_model_schema() {
    let valid = validate_config_text(
        ConfigFormat::Toml,
        "version = 78\n[providers.custom]\nkind = \"openai-compatible\"\ndefault_model = \"model.a\"\n[providers.custom.models.primary]\nid = \"model.a\"\ndisplay_name = \"Model A\"\naliases = [\"fast\"]\ncontext_window_tokens = 200000\nmax_input_tokens = 180000\nmax_output_tokens = 16000\nreasoning_levels = [\"low\", \"high\"]\ncapabilities = [\"vision\", \"tool_use\"]\n[providers.custom.models.primary.provider_options]\nservice_tier = \"priority\"\n",
        ConfigScope::Primary,
    );
    assert!(valid.valid, "{:?}", valid.diagnostics);

    for (body, expected_path) in [
        (
            "[providers.custom]\nmodels = [\"legacy\"]\n",
            "providers.custom.models",
        ),
        (
            "[providers.custom.models.primary]\nid = \"\"\n",
            "providers.custom.models.primary.id",
        ),
        (
            "[providers.custom.models.primary]\nid = \"model-a\"\ncontext_window_tokens = 0\n",
            "providers.custom.models.primary.context_window_tokens",
        ),
        (
            "[providers.custom.models.primary]\nid = \"model-a\"\naliases = [\"\"]\n",
            "providers.custom.models.primary.aliases",
        ),
        (
            "[providers.custom.models.primary]\nid = \"model-a\"\nreasoning_levels = [\"high\", \"\"]\n",
            "providers.custom.models.primary.reasoning_levels",
        ),
        (
            "[providers.custom.models.primary]\nid = \"model-a\"\nunknown = true\n",
            "providers.custom.models.primary.unknown",
        ),
        (
            "[providers.custom.models.first]\nid = \"model-a\"\naliases = [\"shared\"]\n[providers.custom.models.second]\nid = \"shared\"\n",
            "providers.custom.models.second.id",
        ),
    ] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("version = 78\n{body}"),
            ConfigScope::Primary,
        );
        assert!(!validation.valid, "{body}");
        assert!(
            validation
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.path == expected_path),
            "{body}: {:?}",
            validation.diagnostics
        );
    }
}

/// Verifies user-selected token limits are accepted while model options cannot
/// contain credential material.
///
/// Providers remain authoritative for whether configured token combinations
/// are accepted; local validation only requires positive integer values.
#[test]
fn validates_provider_model_inheritance_and_non_secret_options() {
    let user_limits = validate_config_text(
        ConfigFormat::Toml,
        "version = 78\n[providers.custom.models.primary]\nid = \"model-a\"\ncontext_window_tokens = 100\nmax_input_tokens = 101\n[model_profiles.work]\nprovider = \"custom\"\nmodel = \"model-a\"\nmax_input_tokens = 102\n",
        ConfigScope::Primary,
    );
    assert!(user_limits.valid, "{:?}", user_limits.diagnostics);

    let secret_option = validate_config_text(
        ConfigFormat::Toml,
        "version = 78\n[providers.custom.models.primary]\nid = \"model-a\"\n[providers.custom.models.primary.provider_options]\napi_key = \"not-allowed\"\n",
        ConfigScope::Primary,
    );
    assert!(!secret_option.valid);
    assert!(secret_option.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "providers.custom.models.primary.provider_options.api_key"
    }));
}

/// Verifies that implementation-exposed audit config keys remain listed in the
/// normative Section 8.2 configuration table.
#[test]
fn specification_lists_all_audit_schema_keys() {
    let specification = include_str!("../../../../../SPEC.md");

    for key in super::super::schema::AUDIT_KEYS {
        assert!(
            specification.contains(&format!("`{key}`")),
            "SPEC.md must list audit.{key}"
        );
    }
}

/// Published current-schema declarations must match the executable version;
/// otherwise a copied project overlay is rejected despite following the docs.
#[test]
fn published_current_schema_version_matches_binary() {
    let version = CURRENT_CONFIG_SCHEMA_VERSION;
    let spec = include_str!("../../../../../SPEC.md");
    let reference = include_str!("../../../../../docs/configuration/reference.md");
    let overview = include_str!("../../../../../docs/configuration/overview.md");
    let example = include_str!("../../../../../docs/examples/config.toml");
    assert!(spec.contains(&format!(
        "schema version {version} is the current implemented configuration schema version"
    )));
    assert!(reference.contains(&format!("current config schema version is `{version}`")));
    assert!(reference.contains(&format!("| `version` | integer | `{version}` |")));
    assert!(overview.contains(&format!("current schema is version `{version}`")));
    let example: toml::Value = toml::from_str(example).unwrap();
    assert_eq!(example["version"].as_integer(), Some(version as i64));
}

/// Verifies rejects invalid frame display values.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn rejects_invalid_frame_display_values() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[frames.window]\nenabled = \"yes\"\nposition = \"middle\"\nstyle = \"blink\"\n[frames.pane]\nposition = \"side\"\nstyle = \"loud\"\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "frames.window.enabled"
            && diagnostic.message == "frames.window.enabled must be true or false"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "frames.window.position"
            && diagnostic.message == "frames.window.position must be top, bottom, or border"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "frames.window.style"
            && diagnostic.message
                == "frames.window.style must be default, bold, underline, inverse, or reverse"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "frames.pane.position"
            && diagnostic.message == "frames.pane.position must be top, bottom, or border"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "frames.pane.style"
            && diagnostic.message
                == "frames.pane.style must be default, bold, underline, inverse, or reverse"
    }));
}

/// Verifies allows declared dynamic config maps.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn allows_declared_dynamic_config_maps() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[keys.command_bindings]\nrefresh = \"refresh-client\"\n[providers.openai.options]\nreasoning_effort = \"medium\"\n[hooks.notify.env]\nLOG_LEVEL = \"debug\"\n[extensions.example]\nenabled = true\n",
        ConfigScope::Primary,
    );

    assert!(validation.valid, "{:?}", validation.diagnostics);
}

/// Verifies rejects forbidden session default command.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn rejects_forbidden_session_default_command() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[session]\ndefault_command = \"vim\"\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert!(
        validation
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.path == "session.default_command")
    );
}

/// Verifies rejects shell path override.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn rejects_shell_path_override() {
    let validation = validate_config_text(
        ConfigFormat::Yaml,
        "shell:\n  path: /bin/bash\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert!(
        validation
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.path == "shell.path")
    );
}

/// Verifies rejects auth secrets in json config.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn rejects_auth_secrets_in_json_config() {
    let validation = validate_config_text(
        ConfigFormat::Json,
        r#"{ "auth": { "access_token": "secret" } }"#,
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(validation.diagnostics[0].path, "auth.access_token");
}

/// Verifies rejects project overlay secret material.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn rejects_project_overlay_secret_material() {
    let validation = validate_config_text(
        ConfigFormat::Yaml,
        "providers:\n  local:\n    token: secret\n",
        ConfigScope::ProjectOverlay,
    );

    assert!(!validation.valid);
    assert_eq!(validation.diagnostics[0].path, "providers.local.token");
}

/// Verifies validates known mcp server keys.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn validates_known_mcp_server_keys() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[mcp_servers.fs]\ncommand = \"mcp-fs\"\nargs = [\"--root\", \".\"]\nenv_vars = [\"MCP_TOKEN\"]\ncwd = \".\"\nenabled_tools = [\"read_file\"]\ndisabled_tools = [\"delete_file\"]\nstartup_timeout_sec = 10\ntool_timeout_sec = 60\nenabled = true\napproval = \"prompt\"\n[mcp_servers.fs.env]\nLOG_LEVEL = \"debug\"\n[mcp_servers.fs.http_headers]\nX_Client = \"mez\"\n[mcp_servers.fs.tool_approvals]\nread_file = \"prompt\"\n[mcp_servers.fs.external_capability]\npurpose = \"File reads and project tree inspection\"\nusage_instructions = \"Use read_file only when the task needs file contents.\"\n",
        ConfigScope::Primary,
    );

    assert!(validation.valid, "{:?}", validation.diagnostics);
}

/// Verifies rejects unknown mcp server keys.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn rejects_unknown_mcp_server_keys() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[mcp_servers.fs]\nmagic = true\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(validation.diagnostics[0].path, "mcp_servers.fs.magic");
}

/// Verifies rejects inline mcp secret material.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn rejects_inline_mcp_secret_material() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[mcp_servers.fs.env]\nAPI_TOKEN = \"secret\"\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(
        validation.diagnostics[0].path,
        "mcp_servers.fs.env.API_TOKEN"
    );
}

/// Verifies rejects unsupported permission modes.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn rejects_unsupported_permission_modes() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[permissions]\napproval_policy = \"on-failure\"\npreset = \"unsupported\"\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert!(
        validation
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.path == "permissions.approval_policy")
    );
    assert!(
        validation
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.path == "permissions.preset")
    );
}

/// Verifies host access is accepted only as a primary user permission and is
/// rejected from project overlays and model profiles with a stable diagnostic.
#[test]
fn host_access_is_user_only_primary_policy() {
    let primary = validate_config_text(
        ConfigFormat::Toml,
        "[permissions]\napproval_policy = \"host-access\"\n",
        ConfigScope::Primary,
    );
    let overlay = validate_config_text(
        ConfigFormat::Toml,
        &format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[permissions]\napproval_policy = \"host-access\"\n"
        ),
        ConfigScope::ProjectOverlay,
    );
    let profile = validate_config_text(
        ConfigFormat::Toml,
        "[model_profiles.unsafe]\napproval_policy = \"host-access\"\n",
        ConfigScope::Primary,
    );

    assert!(primary.valid, "{:?}", primary.diagnostics);
    for validation in [overlay, profile] {
        assert!(!validation.valid);
        assert!(
            validation
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.message.starts_with("user_only_host_access:") })
        );
    }
}

/// Verifies trusted project overlays cannot change the sandbox or execution
/// authority that protects an agent able to write project-local config.
#[test]
fn project_overlays_cannot_change_execution_authority() {
    let overlay = validate_config_text(
        ConfigFormat::Toml,
        &format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n\
             [permissions]\n\
             approval_policy = \"full-access\"\n\
             preset = \"auto\"\n\
             sandbox = \"policy-only\"\n\
             read_scopes = [\".\", \"/tmp\"]\n\
             write_scopes = [\".\"]\n\
             network_policy = \"allow\"\n\
             destructive_action_policy = \"allow\"\n\
             bypass_mode = false\n\
             [permissions.bubblewrap]\n\
             executable = \"/usr/local/bin/bwrap\"\n\
             [model_profiles.default]\n\
             approval_policy = \"full-access\"\n"
        ),
        ConfigScope::ProjectOverlay,
    );

    assert!(!overlay.valid);
    for path in [
        "permissions.approval_policy",
        "permissions.preset",
        "permissions.sandbox",
        "permissions.read_scopes",
        "permissions.write_scopes",
        "permissions.network_policy",
        "permissions.destructive_action_policy",
        "permissions.bypass_mode",
        "permissions.bubblewrap.executable",
        "model_profiles.default.approval_policy",
    ] {
        assert!(overlay.diagnostics.iter().any(|diagnostic| {
            diagnostic.path == path
                && diagnostic
                    .message
                    .starts_with("primary_user_only_execution_authority:")
        }));
    }
}

/// Verifies that configuration cannot directly enter the explicit approval
/// bypass state. The specification requires bypass activation to go through an
/// obvious user-selected flow with primary authority and audit visibility, so
/// config validation must still allow the documented default `false` value
/// while rejecting an enabling value before it reaches the runtime policy.
#[test]
fn rejects_config_enabled_approval_bypass_mode() {
    let enabled = validate_config_text(
        ConfigFormat::Toml,
        "[permissions]\nbypass_mode = true\n",
        ConfigScope::Primary,
    );
    let disabled = validate_config_text(
        ConfigFormat::Toml,
        "[permissions]\nbypass_mode = false\n",
        ConfigScope::Primary,
    );

    assert!(!enabled.valid);
    assert_eq!(enabled.diagnostics[0].path, "permissions.bypass_mode");
    assert!(
        enabled.diagnostics[0]
            .message
            .contains("cannot be enabled from configuration")
    );
    assert!(disabled.valid, "{:?}", disabled.diagnostics);
}

/// Verifies rejects invalid history limit values.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn rejects_invalid_history_limit_values() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[history]\nlines = 0\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(validation.diagnostics[0].path, "history.lines");
    assert!(
        validation.diagnostics[0]
            .message
            .contains("positive integer")
    );

    let rotation_validation = validate_config_text(
        ConfigFormat::Toml,
        "[history]\nrotate_lines = 0\n",
        ConfigScope::Primary,
    );

    assert!(!rotation_validation.valid);
    assert_eq!(
        rotation_validation.diagnostics[0].path,
        "history.rotate_lines"
    );
    assert!(
        rotation_validation.diagnostics[0]
            .message
            .contains("positive integer")
    );
}

/// Verifies rejects invalid agent concurrency values.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn rejects_invalid_agent_concurrency_values() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\nmax_concurrent_agents = 0\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(
        validation.diagnostics[0].path,
        "agents.max_concurrent_agents"
    );
    assert!(
        validation.diagnostics[0]
            .message
            .contains("positive integer")
    );
}

/// Verifies scheduler queue count and byte budgets must both remain positive
/// so live configuration cannot silently disable finite admission control.
#[test]
fn rejects_invalid_agent_scheduler_queue_limits() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\nmax_queued_turns = 0\nmax_queued_bytes = 0\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "agents.max_queued_turns"
            && diagnostic.message.contains("positive integer")
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "agents.max_queued_bytes"
            && diagnostic.message.contains("positive integer")
    }));
}

/// Verifies the Tokio worker count must remain positive so runtime construction
/// cannot silently recreate the single-thread scheduler starvation condition.
#[test]
fn rejects_zero_runtime_cpu_count() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[runtime]\ncpu_count = 0\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(validation.diagnostics[0].path, "runtime.cpu_count");
    assert!(
        validation.diagnostics[0]
            .message
            .contains("positive integer")
    );
}

/// Verifies rejects invalid action-failure retry limits.
///
/// Retry limits must be positive so model-correctable action failures have a
/// clear bounded repair policy instead of an ambiguous zero-attempt state.
#[test]
fn rejects_invalid_action_failure_retry_limit_values() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\naction_failure_retry_limit = 0\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(
        validation.diagnostics[0].path,
        "agents.action_failure_retry_limit"
    );
    assert!(
        validation.diagnostics[0]
            .message
            .contains("positive integer")
    );
}

/// Rejects invalid scalar types and values outside the phase-local repair bound.
#[test]
fn validates_maap_repair_attempt_limit_values() {
    for (value, valid) in [
        ("0", true),
        ("5", true),
        ("15", true),
        ("16", false),
        ("-1", false),
        ("1.5", false),
        ("\"5\"", false),
    ] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[agents]\nmaap_repair_attempt_limit = {value}\n"),
            ConfigScope::Primary,
        );
        assert_eq!(
            validation.valid, valid,
            "{value}: {:?}",
            validation.diagnostics
        );
        if !valid {
            assert!(
                validation
                    .diagnostics
                    .iter()
                    .any(|diagnostic| { diagnostic.path == "agents.maap_repair_attempt_limit" })
            );
        }
    }
}

/// Verifies provider retry count accepts zero as an explicit disable while
/// rejecting negative, fractional, quoted, or out-of-range values.
#[test]
fn validates_provider_error_retry_limit_values() {
    for value in ["-1", "1.5", "\"5\"", "4294967296"] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[agents]\nprovider_error_retry_limit = {value}\n"),
            ConfigScope::Primary,
        );
        assert!(!validation.valid, "accepted provider retry limit {value}");
        assert!(validation.diagnostics.iter().any(|diagnostic| {
            diagnostic.path == "agents.provider_error_retry_limit"
                && diagnostic.message.contains("non-negative integer")
        }));
    }
    assert!(
        validate_config_text(
            ConfigFormat::Toml,
            "[agents]\nprovider_error_retry_limit = 0\n",
            ConfigScope::Primary,
        )
        .valid
    );
}

/// Verifies unlimited provider retries require an explicit boolean rather
/// than overloading the finite retry-count field or accepting string aliases.
#[test]
fn validates_provider_error_retry_unlimited_values() {
    for value in ["\"true\"", "1", "[]"] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[agents]\nprovider_error_retry_unlimited = {value}\n"),
            ConfigScope::Primary,
        );
        assert!(!validation.valid, "accepted unlimited retry value {value}");
        assert!(validation.diagnostics.iter().any(|diagnostic| {
            diagnostic.path == "agents.provider_error_retry_unlimited"
                && diagnostic.message.contains("true or false")
        }));
    }
}

/// Verifies agent-turn deadlines reject zero and non-integer values.
///
/// A turn must always have a finite positive wall-clock budget so runtime
/// adapters can distinguish an expired deadline from a dispatchable timeout.
#[test]
fn rejects_invalid_agent_turn_timeout_values() {
    for value in ["0", "-1", "1.5", "\"1800000\""] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[agents]\nturn_timeout_ms = {value}\n"),
            ConfigScope::Primary,
        );

        assert!(!validation.valid, "accepted timeout value {value}");
        assert!(validation.diagnostics.iter().any(|diagnostic| {
            diagnostic.path == "agents.turn_timeout_ms"
                && diagnostic.message.contains("positive integer")
        }));
    }
}

/// Verifies native shell defaults reject nonpositive, nonnumeric, and unsafe
/// long durations before runtime dispatch can create an unbounded command.
#[test]
fn rejects_invalid_native_shell_timeout_values() {
    for value in ["0", "-1", "1.5", "\"600000\"", "86400001"] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[agents]\nnative_shell_timeout_ms = {value}\n"),
            ConfigScope::Primary,
        );

        assert!(
            !validation.valid,
            "accepted native shell timeout value {value}"
        );
        assert!(validation.diagnostics.iter().any(|diagnostic| {
            diagnostic.path == "agents.native_shell_timeout_ms"
                && diagnostic.message.contains("integer from 1 to 86400000")
        }));
    }
}

/// Verifies agent shell mode rejects unsupported enum values.
///
/// Only the pane and native transports have defined runtime behavior; any
/// other value must fail validation instead of silently selecting one.
#[test]
fn rejects_invalid_agent_shell_mode_values() {
    for value in ["\"spawned\"", "\"direct\"", "3", "\"\"", "\"Native\""] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[agents]\nshell_mode = {value}\n"),
            ConfigScope::Primary,
        );

        assert!(!validation.valid, "accepted shell mode {value}");
        assert!(validation.diagnostics.iter().any(|diagnostic| {
            diagnostic.path == "agents.shell_mode" && diagnostic.message.contains("pane or native")
        }));
    }
}

/// Verifies the saved-session title policy accepts only defined title sources.
///
/// Otherwise an operator could select a source with no derivation rule and the
/// resume browser would silently fall back to a different title.
#[test]
fn validates_agent_session_title_policy_values() {
    for value in ["generated", "objective", "last_prompt", "first_prompt"] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[agents]\nsession_title_policy = \"{value}\"\n"),
            ConfigScope::Primary,
        );

        assert!(
            validation.valid,
            "rejected title policy {value}: {:?}",
            validation.diagnostics
        );
    }
    for value in ["\"model\"", "\"Generated\"", "3", "\"\""] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[agents]\nsession_title_policy = {value}\n"),
            ConfigScope::Primary,
        );

        assert!(!validation.valid, "accepted title policy {value}");
        assert!(validation.diagnostics.iter().any(|diagnostic| {
            diagnostic.path == "agents.session_title_policy"
                && diagnostic.message.contains("generated, objective")
        }));
    }
}

/// Verifies the pane peer-message log mode accepts only defined modes.
///
/// Otherwise an operator could select a mode with no echo rule and the pane log
/// would silently keep a different one, including for runtime bridge traffic.
#[test]
fn validates_agent_peer_message_log_mode_values() {
    for value in ["normal", "verbose"] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[agents]\npeer_message_log_mode = \"{value}\"\n"),
            ConfigScope::Primary,
        );

        assert!(
            validation.valid,
            "rejected peer message log mode {value}: {:?}",
            validation.diagnostics
        );
    }
    for value in ["\"quiet\"", "\"Normal\"", "3", "\"\""] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[agents]\npeer_message_log_mode = {value}\n"),
            ConfigScope::Primary,
        );

        assert!(!validation.valid, "accepted peer message log mode {value}");
        assert!(validation.diagnostics.iter().any(|diagnostic| {
            diagnostic.path == "agents.peer_message_log_mode"
                && diagnostic.message.contains("normal or verbose")
        }));
    }
}

/// Verifies subagent display-name mode accepts only its three exact allocation
/// policies and reports the shared runtime validation message for every invalid
/// authored representation.
///
/// The mode selects behavior for future child creation, so accepting a typo or
/// non-string value would silently substitute a different naming policy. Static
/// validation must instead reject it before startup, reload, or mutation apply.
#[test]
fn validates_agent_subagent_name_mode_values() {
    for (format, text) in [
        (ConfigFormat::Toml, "[agents]\nname_mode = \"machine\"\n"),
        (ConfigFormat::Toml, "[agents]\nname_mode = \"alien\"\n"),
        (ConfigFormat::Json, r#"{"agents":{"name_mode":"human"}}"#),
        (ConfigFormat::Yaml, "agents:\n  name_mode: literal\n"),
    ] {
        let validation = validate_config_text(format, text, ConfigScope::Primary);

        assert!(
            validation.valid,
            "rejected subagent name mode {format:?}: {:?}",
            validation.diagnostics
        );
    }
    for (format, text) in [
        (ConfigFormat::Toml, "[agents]\nname_mode = \"robot\"\n"),
        (ConfigFormat::Toml, "[agents]\nname_mode = \"nonhuman\"\n"),
        (ConfigFormat::Toml, "[agents]\nname_mode = \"Human\"\n"),
        (ConfigFormat::Toml, "[agents]\nname_mode = 3\n"),
        (ConfigFormat::Toml, "[agents]\nname_mode = \"\"\n"),
        (ConfigFormat::Json, r#"{"agents":{"name_mode":3}}"#),
        (ConfigFormat::Yaml, "agents:\n  name_mode: robot\n"),
    ] {
        let validation = validate_config_text(format, text, ConfigScope::Primary);

        assert!(
            !validation.valid,
            "accepted subagent name mode {format:?}: {text}"
        );
        assert!(validation.diagnostics.iter().any(|diagnostic| {
            diagnostic.path == "agents.name_mode"
                && diagnostic.message
                    == "agents.name_mode must be machine, alien, human, or literal"
        }));
    }
}

/// Verifies the optional title model-profile override names a real profile.
///
/// A bad name must be rejected rather than silently replaced by the
/// conversation profile, which would spend the profile the operator
/// redirected away from.
#[test]
fn validates_agent_session_title_model_profile_values() {
    let named_profile = "[agents]\nsession_title_model_profile = \"title-tiny\"\n\n[model_profiles.title-tiny]\nprovider = \"openai\"\nmodel = \"gpt-5\"\n";
    for text in [
        "[agents]\nsession_title_policy = \"generated\"\n",
        "[agents]\nsession_title_model_profile = \"\"\n",
        named_profile,
    ] {
        let validation = validate_config_text(ConfigFormat::Toml, text, ConfigScope::Primary);
        assert!(
            !validation
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.path == "agents.session_title_model_profile"),
            "rejected title model profile input {text:?}: {:?}",
            validation.diagnostics
        );
    }

    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\nsession_title_model_profile = \"missing-profile\"\n",
        ConfigScope::Primary,
    );
    assert!(!validation.valid, "accepted an unknown title model profile");
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "agents.session_title_model_profile"
            && diagnostic.message.contains("model_profiles")
    }));
}

/// Verifies the static action allowlist accepts executable actions and rejects
/// empty, duplicate, unknown, non-string, and controller-only entries.
#[test]
fn validates_agent_enabled_action_names() {
    let valid = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\nenabled_actions = [\"say\", \"shell_command\", \"apply_patch\"]\n",
        ConfigScope::Primary,
    );
    assert!(valid.valid, "{:?}", valid.diagnostics);

    for value in [
        "[]",
        "[\"say\", \"say\"]",
        "[\"unknown\"]",
        "[\"request_capability\"]",
        "[\"say\", 3]",
        "\"say\"",
    ] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[agents]\nenabled_actions = {value}\n"),
            ConfigScope::Primary,
        );
        assert!(!validation.valid, "accepted enabled_actions {value}");
        assert!(
            validation
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.path == "agents.enabled_actions" })
        );
    }
}

/// Verifies schema 20 rejects the removed implementation-pressure setting.
///
/// Primary migration deletes the schema-19 key before validation. A document
/// that already claims schema 20 must not silently retain obsolete behavior.
#[test]
fn rejects_removed_implementation_pressure_setting_in_schema_20() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "version = 20\n[agents]\nimplementation_pressure_after_shell_actions = 3\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "agents.implementation_pressure_after_shell_actions"
            && diagnostic.message.contains("unknown")
    }));
}

/// Verifies rejects invalid agent loop iteration limits.
///
/// A zero loop limit would make `/loop` unable to perform even the initial work
/// iteration while still accepting a command whose purpose is bounded automatic
/// continuation, so validation requires a positive integer.
#[test]
fn rejects_invalid_agent_loop_limit_values() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\nloop_limit = 0\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(validation.diagnostics[0].path, "agents.loop_limit");
    assert!(
        validation.diagnostics[0]
            .message
            .contains("positive integer")
    );
}

/// Verifies rejects invalid compaction raw-retention percentages.
///
/// The retained raw tail is configured as a percentage of the active model
/// context budget. Zero or over-100 values would either remove the exact recent
/// tail or exceed the budget contract, so validation rejects them before
/// runtime compaction can apply the setting.
#[test]
fn rejects_invalid_compaction_raw_retention_percent_values() {
    let zero = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\ncompaction_raw_retention_percent = 0\n",
        ConfigScope::Primary,
    );
    let too_large = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\ncompaction_raw_retention_percent = 101\n",
        ConfigScope::Primary,
    );
    let valid = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\ncompaction_raw_retention_percent = 25\n",
        ConfigScope::Primary,
    );

    assert!(!zero.valid);
    assert_eq!(
        zero.diagnostics[0].path,
        "agents.compaction_raw_retention_percent"
    );
    assert!(
        zero.diagnostics[0]
            .message
            .contains("integer from 1 to 100")
    );
    assert!(!too_large.valid);
    assert_eq!(
        too_large.diagnostics[0].path,
        "agents.compaction_raw_retention_percent"
    );
    assert!(valid.valid, "{:?}", valid.diagnostics);
}

/// Verifies rejects invalid root subagent width values.
///
/// The root delegation limit bounds how many direct helpers a pane agent can
/// keep active. A zero value would make every configured pane agent unable to
/// delegate while still advertising subagent capability, so validation must
/// reject it before runtime policy is applied.
#[test]
fn rejects_invalid_root_subagent_width_values() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\nmax_root_subagents = 0\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(validation.diagnostics[0].path, "agents.max_root_subagents");
    assert!(
        validation.diagnostics[0]
            .message
            .contains("positive integer")
    );
}

/// Verifies rejects invalid nested subagent width values.
///
/// Child subagents can delegate further only within a configured branching
/// factor. Zero would make the delegation contract depend on parent depth in a
/// surprising way, so the static validator keeps the runtime policy strictly
/// positive and diagnosable.
#[test]
fn rejects_invalid_child_subagent_width_values() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\nmax_subagents_per_subagent = 0\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(
        validation.diagnostics[0].path,
        "agents.max_subagents_per_subagent"
    );
    assert!(
        validation.diagnostics[0]
            .message
            .contains("positive integer")
    );
}

/// Verifies rejects invalid subagent depth values.
///
/// Depth controls whether a spawned child can create another generation of
/// helpers. A positive value keeps the root-agent and child-agent cases
/// distinct while preventing accidental recursive delegation loops.
#[test]
fn rejects_invalid_subagent_depth_values() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\nmax_depth = 0\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(validation.diagnostics[0].path, "agents.max_depth");
    assert!(
        validation.diagnostics[0]
            .message
            .contains("positive integer")
    );
}

/// Verifies rejects invalid subagent pane bucket values.
///
/// Subagent windows use a positive pane-capacity limit before a new background
/// window is created. Zero would strand placement policy without a usable
/// bucket, so the static validator must reject it at config load time.
#[test]
fn rejects_invalid_subagent_window_capacity_values() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\nmax_subagent_panes_per_window = 0\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(
        validation.diagnostics[0].path,
        "agents.max_subagent_panes_per_window"
    );
    assert!(
        validation.diagnostics[0]
            .message
            .contains("positive integer")
    );
}

/// Verifies rejects unsupported subagent wait policy values.
///
/// Parent/subagent coordination changes scheduler semantics, so the static
/// validator must reject typos before runtime config application can fall back
/// to an unintended default.
#[test]
fn rejects_invalid_subagent_wait_policy_values() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\nsubagent_wait_policy = \"background\"\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert_eq!(
        validation.diagnostics[0].path,
        "agents.subagent_wait_policy"
    );
    assert!(
        validation.diagnostics[0]
            .message
            .contains("unsupported subagent wait policy")
    );
}

/// Verifies active-turn sleep inhibition accepts only its explicit host-power
/// policy values, preventing misspellings from silently disabling or enabling
/// idle-sleep behavior.
#[test]
fn rejects_invalid_active_turn_sleep_inhibition_values() {
    let valid = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\nactive_turn_sleep_inhibition = \"system-and-display\"\n",
        ConfigScope::Primary,
    );
    let invalid = validate_config_text(
        ConfigFormat::Toml,
        "[agents]\nactive_turn_sleep_inhibition = \"always\"\n",
        ConfigScope::Primary,
    );

    assert!(valid.valid);
    assert!(!invalid.valid);
    assert!(invalid.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "agents.active_turn_sleep_inhibition"
            && diagnostic.message
                == "agents.active_turn_sleep_inhibition must be disabled, system, or system-and-display"
    }));
}

/// Verifies rejects unsupported local action executor values.
///
/// The executor setting controls whether accepted local MAAP actions are sent
/// through the pane shell or through a strict native transport. Validation must
/// reject typos so local file and process effects cannot silently use the wrong
/// Verifies rejects invalid terminal term and profile values.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn rejects_invalid_terminal_term_and_profile_values() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[terminal]\nterm = \"\"\nprofile = \"ansi\"\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert!(
        validation
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.path == "terminal.term")
    );
    assert!(
        validation
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.path == "terminal.profile")
    );
}

/// Verifies rejects invalid terminal presentation values.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn rejects_invalid_terminal_presentation_values() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[terminal]\npane_spawn_directory = \"daemon\"\npane_spawn_view = \"editor\"\ncursor_style = \"beam\"\ncursor_blink = \"sometimes\"\nemoji_width = \"auto\"\nzen_mode = \"sometimes\"\nreduced_motion = \"sometimes\"\nstreaming_output = \"sometimes\"\nenhanced_keyboard_reporting = \"sometimes\"\ncompletion_attention_flashing = \"sometimes\"\ncursor_blink_interval_ms = 0\nresize_debounce_ms = 0\nclipboard_read_timeout_ms = 0\nclipboard_read_max_bytes = 0\nrender_rate_limit_fps = -1\n",
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.pane_spawn_directory"
            && diagnostic.message == "terminal.pane_spawn_directory must be home or same-directory"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.pane_spawn_view"
            && diagnostic.message == "terminal.pane_spawn_view must be shell or agent"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.cursor_style"
            && diagnostic.message == "terminal.cursor_style must be block, underline, or bar"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.cursor_blink"
            && diagnostic.message == "terminal.cursor_blink must be true or false"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.zen_mode"
            && diagnostic.message == "terminal.zen_mode must be true or false"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.reduced_motion"
            && diagnostic.message == "terminal.reduced_motion must be true or false"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.streaming_output"
            && diagnostic.message == "terminal.streaming_output must be true or false"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.enhanced_keyboard_reporting"
            && diagnostic.message == "terminal.enhanced_keyboard_reporting must be true or false"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.completion_attention_flashing"
            && diagnostic.message == "terminal.completion_attention_flashing must be true or false"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.emoji_width"
            && diagnostic.message == "terminal.emoji_width must be wide or narrow"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.cursor_blink_interval_ms"
            && diagnostic.message == "terminal.cursor_blink_interval_ms must be a positive integer"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.resize_debounce_ms"
            && diagnostic.message == "terminal.resize_debounce_ms must be a positive integer"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.clipboard_read_timeout_ms"
            && diagnostic.message == "terminal.clipboard_read_timeout_ms must be a positive integer"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.clipboard_read_max_bytes"
            && diagnostic.message == "terminal.clipboard_read_max_bytes must be a positive integer"
    }));
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "terminal.render_rate_limit_fps"
            && diagnostic.message == "terminal.render_rate_limit_fps must be a non-negative integer"
    }));
}

/// Verifies the xterm-compatible default profile accepts xterm terminfo.
///
/// The pane TERM is user-configurable, so accepting the standard xterm name
/// keeps explicit configuration consistent with the default profile.
#[test]
fn accepts_xterm_terminal_identity_in_default_profile() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[terminal]\nterm = \"xterm-256color\"\n",
        ConfigScope::Primary,
    );

    assert!(validation.valid, "{:?}", validation.diagnostics);
}

/// Verifies that the root auto-sizing routing policy accepts stable policy
/// names and rejects values that cannot select a defined execution path.
#[test]
fn validates_root_auto_sizing_routing_policy() {
    let valid = validate_config_text(
        ConfigFormat::Toml,
        "[agents.auto_sizing]\nroot_routing_policy = \"in-place\"\n",
        ConfigScope::Primary,
    );
    assert!(valid.valid, "{:?}", valid.diagnostics);

    let invalid = validate_config_text(
        ConfigFormat::Toml,
        "[agents.auto_sizing]\nroot_routing_policy = \"unknown\"\n",
        ConfigScope::Primary,
    );
    assert!(!invalid.valid);
    assert!(invalid.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "agents.auto_sizing.root_routing_policy"
            && diagnostic.message == "unsupported root routing policy; use subagent or in-place"
    }));
}

/// Verifies Bubblewrap accepts only a complete printable Git identity pair so
/// validation cannot admit a partial or empty author projection.
#[test]
fn validates_paired_sanitized_bubblewrap_git_identity() {
    let valid = validate_config_text(
        ConfigFormat::Toml,
        "version = 25\n[permissions]\nsandbox = \"bubblewrap\"\n[permissions.bubblewrap]\ngit_user_name = \"Sandbox Author\"\ngit_user_email = \"sandbox@example.invalid\"\n",
        ConfigScope::Primary,
    );
    assert!(valid.valid, "{:?}", valid.diagnostics);

    let incomplete = validate_config_text(
        ConfigFormat::Toml,
        "version = 25\n[permissions]\nsandbox = \"bubblewrap\"\n[permissions.bubblewrap]\ngit_user_name = \"Sandbox Author\"\n",
        ConfigScope::Primary,
    );
    assert!(incomplete.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "permissions.bubblewrap"
            && diagnostic.message.contains("must be configured together")
    }));

    let blank = validate_config_text(
        ConfigFormat::Toml,
        "version = 25\n[permissions]\nsandbox = \"bubblewrap\"\n[permissions.bubblewrap]\ngit_user_name = \"   \"\ngit_user_email = \"sandbox@example.invalid\"\n",
        ConfigScope::Primary,
    );
    assert!(blank.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "permissions.bubblewrap.git_user_name"
            && diagnostic.message == "Bubblewrap Git identity must be non-empty printable text"
    }));
}

/// Verifies schema v74 accepts only Seatbelt's fixed fail-closed fields and
/// applies the shared Git and environment validation contracts.
#[test]
fn validates_explicit_seatbelt_configuration() {
    let valid = format!(
        "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[permissions]\nsandbox = \"seatbelt\"\nenv_whitelist = [\"PATH\", \"CI\"]\n[permissions.seatbelt]\nexecutable = \"/usr/bin/sandbox-exec\"\nunavailable = \"fail\"\nnetwork = \"isolated\"\nenvironment = \"minimal\"\ngit_user_name = \"Sandbox Author\"\ngit_user_email = \"sandbox@example.invalid\"\n"
    );
    let primary = validate_config_text(ConfigFormat::Toml, &valid, ConfigScope::Primary);
    assert!(primary.valid, "{:?}", primary.diagnostics);

    let overlay = validate_config_text(ConfigFormat::Toml, &valid, ConfigScope::ProjectOverlay);
    assert!(overlay.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "permissions.seatbelt.executable"
            && diagnostic
                .message
                .starts_with("primary_user_only_execution_authority:")
    }));

    for (field, value) in [
        ("executable", "\"relative\""),
        ("executable", "\"/tmp/sandbox-exec\""),
        ("unavailable", "\"policy-only\""),
        ("network", "\"connected\""),
        ("environment", "\"inherit\""),
        ("unknown", "\"value\""),
    ] {
        let text = format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[permissions]\nsandbox = \"seatbelt\"\n[permissions.seatbelt]\n{field} = {value}\n"
        );
        let validation = validate_config_text(ConfigFormat::Toml, &text, ConfigScope::Primary);
        assert!(!validation.valid, "accepted permissions.seatbelt.{field}");
    }

    let incomplete = format!(
        "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[permissions]\nsandbox = \"seatbelt\"\n[permissions.seatbelt]\ngit_user_name = \"Sandbox Author\"\n"
    );
    let validation = validate_config_text(ConfigFormat::Toml, &incomplete, ConfigScope::Primary);
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "permissions.seatbelt"
            && diagnostic.message.contains("must be configured together")
    }));

    let bad_env = format!(
        "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[permissions]\nsandbox = \"seatbelt\"\nenv_whitelist = [\"BAD-NAME\"]\n"
    );
    let validation = validate_config_text(ConfigFormat::Toml, &bad_env, ConfigScope::Primary);
    assert!(
        validation
            .diagnostics
            .iter()
            .any(|diagnostic| { diagnostic.path == "permissions.env_whitelist" })
    );
}

/// Verifies the current schema rejects removed built-in and custom toolchain
/// keys in both primary configuration and project overlays.
#[test]
fn rejects_removed_toolchain_configuration() {
    for scope in [ConfigScope::Primary, ConfigScope::ProjectOverlay] {
        for (key, value) in [
            ("toolchains", "[\"rust\"]"),
            (
                "custom_toolchains",
                "{ acme = { roots = [\"/opt/acme\"] } }",
            ),
        ] {
            let text = format!(
                "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[permissions]\nsandbox = \"bubblewrap\"\n[permissions.bubblewrap]\n{key} = {value}\n"
            );
            let validation = validate_config_text(ConfigFormat::Toml, &text, scope);
            let path = format!("permissions.bubblewrap.{key}");
            assert!(!validation.valid, "{scope:?} accepted {path}");
            assert!(
                validation.diagnostics.iter().any(|diagnostic| {
                    diagnostic.path == path && diagnostic.message.contains("unknown")
                }),
                "missing removed-key diagnostic for {path}: {:?}",
                validation.diagnostics
            );
        }
    }
}

/// Verifies schema v48 accepts a bounded primary exact group list and rejects
/// malformed or project-supplied host group authority before NSS resolution.
#[test]
fn group_whitelist_are_structurally_validated_and_primary_only() {
    let valid = format!(
        "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[permissions]\nsandbox = \"bubblewrap\"\n[permissions.bubblewrap]\ngroup_whitelist = [\"sudo\", \"docker\"]\n"
    );
    let primary = validate_config_text(ConfigFormat::Toml, &valid, ConfigScope::Primary);
    assert!(primary.valid, "{:?}", primary.diagnostics);

    let overlay = validate_config_text(ConfigFormat::Toml, &valid, ConfigScope::ProjectOverlay);
    assert!(overlay.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "permissions.bubblewrap.group_whitelist"
            && diagnostic
                .message
                .starts_with("primary_user_only_execution_authority:")
    }));

    for value in ["[\"\"]", "[\"27\"]", "[\"sudo\", \"sudo\"]", "[1]"] {
        let invalid = format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[permissions]\nsandbox = \"bubblewrap\"\n[permissions.bubblewrap]\ngroup_whitelist = {value}\n"
        );
        let validation = validate_config_text(ConfigFormat::Toml, &invalid, ConfigScope::Primary);
        assert!(
            validation
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.path == "permissions.bubblewrap.group_whitelist"),
            "missing diagnostic for {value}: {:?}",
            validation.diagnostics
        );
    }
}

/// Verifies schema v50 accepts only bounded portable environment names and
/// keeps environment forwarding primary-user-only.
#[test]
fn env_whitelist_is_structurally_validated_and_primary_only() {
    let valid = format!(
        "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[permissions]\nsandbox = \"bubblewrap\"\nenv_whitelist = [\"TERM_PROGRAM\", \"CI\"]\n"
    );
    let primary = validate_config_text(ConfigFormat::Toml, &valid, ConfigScope::Primary);
    assert!(primary.valid, "{:?}", primary.diagnostics);
    let overlay = validate_config_text(ConfigFormat::Toml, &valid, ConfigScope::ProjectOverlay);
    assert!(overlay.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "permissions.env_whitelist"
            && diagnostic
                .message
                .starts_with("primary_user_only_execution_authority:")
    }));
    for value in ["[\"\"]", "[\"BAD-NAME\"]", "[\"CI\", \"CI\"]", "[1]"] {
        let invalid = format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[permissions]\nsandbox = \"bubblewrap\"\nenv_whitelist = {value}\n"
        );
        let validation = validate_config_text(ConfigFormat::Toml, &invalid, ConfigScope::Primary);
        assert!(
            validation
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.path == "permissions.env_whitelist"),
            "{value}: {:?}",
            validation.diagnostics
        );
    }
}

/// Verifies schema-v70 Iroh policy is conservative, coherent, and primary-only.
#[test]
fn iroh_transport_policy_is_validated_and_primary_only() {
    let primary = validate_config_text(
        ConfigFormat::Toml,
        DEFAULT_CONFIG_TOML,
        ConfigScope::Primary,
    );
    assert!(primary.valid, "{:?}", primary.diagnostics);

    let overlay = validate_config_text(
        ConfigFormat::Toml,
        &format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[transport.iroh]\nenabled = true\n"),
        ConfigScope::ProjectOverlay,
    );
    assert!(overlay.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "transport.iroh.enabled"
            && diagnostic
                .message
                .starts_with("primary_user_only_execution_authority:")
    }));

    for (body, path) in [
        ("identity = \"shared\"", "transport.iroh.identity"),
        (
            "relay_mode = \"custom\"\nrelay_urls = []",
            "transport.iroh.relay_urls",
        ),
        (
            "relay_mode = \"disabled\"\nrelay_urls = [\"https://relay.example\"]",
            "transport.iroh.relay_urls",
        ),
        (
            "relay_mode = \"custom\"\nrelay_urls = [\"http://relay.example\"]",
            "transport.iroh.relay_urls",
        ),
        (
            "address_lookup = \"custom_dns\"\naddress_lookup_domain = \"\"",
            "transport.iroh.address_lookup_domain",
        ),
        (
            "relay_mode = \"disabled\"\ndirect_connections = false",
            "transport.iroh.direct_connections",
        ),
        ("max_connections = 0", "transport.iroh.max_connections"),
        (
            "max_streams_per_connection = 2",
            "transport.iroh.max_streams_per_connection",
        ),
        (
            "outbound_enabled = \"yes\"",
            "transport.iroh.outbound_enabled",
        ),
        ("bind_port = 65536", "transport.iroh.bind_port"),
        (
            "compression_codecs = []",
            "transport.iroh.compression_codecs",
        ),
        (
            "compression_codecs = [\"zstd\", \"zstd\"]",
            "transport.iroh.compression_codecs",
        ),
        (
            "compression_codecs = [\"brotli\"]",
            "transport.iroh.compression_codecs",
        ),
        (
            "compression_min_bytes = -1",
            "transport.iroh.compression_min_bytes",
        ),
        (
            "compression_zstd_level = 23",
            "transport.iroh.compression_zstd_level",
        ),
        ("x11 = true", "transport.iroh.x11"),
        (
            "[transport.iroh.x11]\nenabled = \"yes\"",
            "transport.iroh.x11.enabled",
        ),
        (
            "[transport.iroh.x11]\nmax_connections_per_route = 0",
            "transport.iroh.x11.max_connections_per_route",
        ),
        (
            "[transport.iroh.x11]\nsetup_timeout_ms = 99",
            "transport.iroh.x11.setup_timeout_ms",
        ),
    ] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[transport.iroh]\n{body}\n"),
            ConfigScope::Primary,
        );
        assert!(
            validation
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.path == path),
            "{body}: {:?}",
            validation.diagnostics
        );
    }
}

/// Persistent-host lifecycle and lease quotas are primary-user policy, so a
/// project overlay must not enable or retarget that host authority.
#[test]
fn persistent_host_policy_is_validated_and_primary_only() {
    let primary = validate_config_text(
        ConfigFormat::Toml,
        DEFAULT_CONFIG_TOML,
        ConfigScope::Primary,
    );
    assert!(primary.valid, "{:?}", primary.diagnostics);

    let overlay = validate_config_text(
        ConfigFormat::Toml,
        &format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[host]\nenabled = true\nmax_sessions = 4\n"
        ),
        ConfigScope::ProjectOverlay,
    );
    assert!(overlay.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "host.enabled"
            && diagnostic
                .message
                .starts_with("primary_user_only_execution_authority:")
    }));

    for (body, path) in [
        ("max_sessions = 0", "host.max_sessions"),
        (
            "default_session_policy = \"create\"",
            "host.default_session_policy",
        ),
        ("leases = \"invalid\"", "host.leases"),
    ] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[host]\n{body}\n"),
            ConfigScope::Primary,
        );
        assert!(
            validation
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.path == path),
            "{path}: {:?}",
            validation.diagnostics
        );
    }
}

/// Verifies pane status rails and named built-in pills accept only the typed
/// foundation vocabulary, including finite conditions and bounded metadata.
#[test]
fn validates_typed_pane_status_configuration() {
    let valid = validate_config_text(
        ConfigFormat::Toml,
        &format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.pane]\nleft_status = \"#{{pane.progress}}\"\nright_status = \"#{{pill.model}} #{{history.position}}\"\noverflow = \"compact\"\ntitle_min_width = 12\n[frames.pane.pills.model]\nfield = \"agent.model\"\nlabel = \"Model\"\nformat = \"short\"\ncompact_format = \"short\"\nwhen = [\"agent-view\", \"supported\", \"nonempty\"]\nmin_width = 4\nmax_width = 24\npriority = 80\nstyle = \"agent-model\"\nforeground = \"primary_text\"\nbackground = \"primary\"\non_click = \"builtin\"\n"
        ),
        ConfigScope::Primary,
    );
    assert!(valid.valid, "{:?}", valid.diagnostics);

    let provider = validate_config_text(
        ConfigFormat::Toml,
        &format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.pane]\nright_status = \"#{{pill.branch}}\"\n[frames.pane.pills.branch]\ncommand = \"git branch --show-current\"\ncwd = \"pane\"\nlabel = \"Branch\"\ninterval_seconds = 10\ntimeout_ms = 1000\ninitial = \"checking\"\nmax_output_chars = 80\nempty_behavior = \"hide\"\nerror_behavior = \"show_error\"\nstyle = \"pane-pwd\"\non_click = \"terminal:copy-mode -t {{pane}}\"\n"
        ),
        ConfigScope::Primary,
    );
    assert!(provider.valid, "{:?}", provider.diagnostics);

    let agent_action = validate_config_text(
        ConfigFormat::Toml,
        &format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.pane]\nright_status = \"#{{pill.stop}}\"\n[frames.pane.pills.stop]\nfield = \"agent.status\"\non_click = \"agent:/stop\"\n"
        ),
        ConfigScope::Primary,
    );
    assert!(agent_action.valid, "{:?}", agent_action.diagnostics);

    for preset in ["standard", "minimal", "agent-focused", "full-controls"] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!(
                "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.pane]\nstatus_preset = \"{preset}\"\n"
            ),
            ConfigScope::Primary,
        );
        assert!(validation.valid, "{preset}: {:?}", validation.diagnostics);
    }

    let invalid_preset = validate_config_text(
        ConfigFormat::Toml,
        &format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.pane]\nstatus_preset = \"dense\"\n"
        ),
        ConfigScope::Primary,
    );
    assert!(!invalid_preset.valid);
    assert!(
        invalid_preset
            .diagnostics
            .iter()
            .any(|diagnostic| { diagnostic.message.contains("frames.pane.status_preset") })
    );

    for (body, expected) in [
        (
            "field = \"agent.model\"\ncommand = \"git status\"",
            "exactly one",
        ),
        ("command = \"pwd\"", "cwd"),
        ("command = \"pwd\"\ncwd = \"daemon\"", "cwd"),
        (
            "command = \"pwd\"\ncwd = \"pane\"\ninterval_seconds = 0",
            "interval_seconds",
        ),
        (
            "command = \"pwd\"\ncwd = \"pane\"\ntimeout_ms = 0",
            "timeout_ms",
        ),
        (
            "command = \"pwd\"\ncwd = \"pane\"\ntimeout_ms = 60001",
            "must not exceed 60000",
        ),
        (
            "command = \"pwd\"\ncwd = \"pane\"\nmax_output_chars = 0",
            "max_output_chars",
        ),
        (
            "command = \"pwd\"\ncwd = \"pane\"\nformat = \"percent\"",
            "format",
        ),
        (
            "command = \"pwd\"\ncwd = \"pane\"\non_click = \"terminal:new-window\"",
            "not a supported pane-targeted action",
        ),
        (
            "field = \"agent.status\"\non_click = \"terminal:pipe-pane -t {pane} -o /tmp/status.log\"",
            "not a supported pane-targeted action",
        ),
        (
            "field = \"agent.status\"\non_click = \"terminal:export-history -t {pane} /tmp/history.txt\"",
            "not a supported pane-targeted action",
        ),
        (
            "field = \"agent.status\"\non_click = \"terminal:set-option -t {pane} terminal.zen_mode true\"",
            "not a supported pane-targeted action",
        ),
        (
            "field = \"agent.status\"\non_click = \"terminal:source-file -t {pane} ./project.toml\"",
            "not a supported pane-targeted action",
        ),
        (
            "field = \"agent.status\"\non_click = \"terminal:resize-pane -t {pane} -Z\"",
            "not a supported pane-targeted action",
        ),
        (
            "field = \"agent.status\"\non_click = \"terminal:resizep --zoom -t {pane}\"",
            "not a supported pane-targeted action",
        ),
        (
            "field = \"agent.status\"\non_click = \"agent:stop\"",
            "agent:/",
        ),
        (
            "field = \"agent.status\"\non_click = \"agent:/sandbox disable --global\"",
            "only /plan and /stop",
        ),
        (
            "field = \"agent.status\"\non_click = \"agent:/approval full-access\"",
            "only /plan and /stop",
        ),
        (
            "field = \"agent.model\"\nwhen = [\"agent-view\", \"shell-view\"]",
            "contradictory",
        ),
        ("field = \"agent.model\"\nformat = \"percent\"", "format"),
        (
            "field = \"agent.model\"\nmin_width = 12\nmax_width = 4",
            "min_width",
        ),
        ("field = \"agent.model\"\npriority = 101", "priority"),
        (
            "field = \"agent.model\"\non_click = \"shell:pwd\"",
            "on_click",
        ),
    ] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!(
                "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.pane]\nright_status = \"#{{pill.item}}\"\n[frames.pane.pills.item]\n{body}\n"
            ),
            ConfigScope::Primary,
        );
        assert!(
            !validation.valid
                && validation
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.message.contains(expected)),
            "{body}: {:?}",
            validation.diagnostics
        );
    }

    for (setting, expected) in [
        ("overflow = \"truncate\"", "overflow"),
        ("title_min_width = 0", "title_min_width"),
        ("title_min_width = 4097", "title_min_width"),
    ] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.pane]\n{setting}\n"),
            ConfigScope::Primary,
        );
        assert!(
            !validation.valid
                && validation
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.message.contains(expected)),
            "{setting}: {:?}",
            validation.diagnostics
        );
    }
}

/// Named pane and window pill colors accept palette identifiers but reject
/// raw colors, malformed names, empty names, and non-string values at the
/// exact authored leaf.
#[test]
fn validates_status_pill_palette_name_leaves() {
    let valid = validate_config_text(
        ConfigFormat::Toml,
        &format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.window.pills.build]\ncommand = \"printf ok\"\ninterval_seconds = 10\nforeground = \"primary_text\"\nbackground = \"primary\"\n[frames.pane.pills.branch]\ncommand = \"pwd\"\ncwd = \"pane\"\nforeground = \"container_muted_foreground\"\nbackground = \"container\"\n"
        ),
        ConfigScope::Primary,
    );
    assert!(valid.valid, "{:?}", valid.diagnostics);

    for (surface, leaf, value) in [
        ("window", "foreground", "\"#abcdef\""),
        ("window", "background", "\"bad name\""),
        ("pane", "foreground", "\"\""),
        ("pane", "background", "7"),
    ] {
        let source = if surface == "window" {
            format!(
                "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.window.pills.item]\ncommand = \"printf ok\"\ninterval_seconds = 10\n{leaf} = {value}\n"
            )
        } else {
            format!(
                "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.pane.pills.item]\nfield = \"agent.model\"\n{leaf} = {value}\n"
            )
        };
        let validation = validate_config_text(ConfigFormat::Toml, &source, ConfigScope::Primary);
        let path = format!("frames.{surface}.pills.item.{leaf}");
        assert!(
            validation
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.path == path),
            "{path}: {:?}",
            validation.diagnostics
        );
    }
}

/// Window status pills reject the removed inert style leaf while pane pills
/// retain their documented semantic style selector.
#[test]
fn rejects_window_status_pill_style_but_accepts_pane_pill_style() {
    let validation = validate_config_text(
        ConfigFormat::Toml,
        &format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[frames.window.pills.build]\ncommand = \"printf ok\"\ninterval_seconds = 10\nstyle = \"default\"\n[frames.pane.pills.model]\nfield = \"agent.model\"\nstyle = \"agent-model\"\n"
        ),
        ConfigScope::Primary,
    );

    assert!(!validation.valid);
    assert!(validation.diagnostics.iter().any(|diagnostic| {
        diagnostic.path == "frames.window.pills.build.style"
            && diagnostic.message == "pane or window status pill setting is not supported"
    }));
    assert!(
        validation
            .diagnostics
            .iter()
            .all(|diagnostic| { diagnostic.path != "frames.pane.pills.model.style" })
    );
}

/// Vocabulary validation constrains capability tags and per-provider
/// reasoning levels while keeping unknown adapters permissive.
#[test]
fn provider_model_metadata_vocabulary_validation() {
    let deepseek_invalid = validate_config_text(
        ConfigFormat::Toml,
        "[providers.deepseek]\nkind = \"deepseek\"\napi = \"deepseek-chat-completions\"\n[providers.deepseek.models.flash]\nid = \"deepseek-flash\"\nreasoning_levels = [\"minimal\"]\ncapabilities = [\"bogus\"]\n",
        ConfigScope::Primary,
    );
    assert!(!deepseek_invalid.valid);
    assert!(
        deepseek_invalid
            .diagnostics
            .iter()
            .any(|d| d.path == "providers.deepseek.models.flash.reasoning_levels")
    );
    assert!(
        deepseek_invalid
            .diagnostics
            .iter()
            .any(|d| d.path == "providers.deepseek.models.flash.capabilities")
    );

    let deepseek_valid = validate_config_text(
        ConfigFormat::Toml,
        "[providers.deepseek]\nkind = \"deepseek\"\napi = \"deepseek-chat-completions\"\n[providers.deepseek.models.flash]\nid = \"deepseek-flash\"\nreasoning_levels = [\"low\", \"high\", \"max\"]\ncapabilities = [\"tool_use\", \"vision\"]\n",
        ConfigScope::Primary,
    );
    assert!(deepseek_valid.valid, "{:?}", deepseek_valid.diagnostics);

    let deepseek_gpt6_id_invalid = validate_config_text(
        ConfigFormat::Toml,
        "[providers.deepseek]\nkind = \"deepseek\"\napi = \"deepseek-chat-completions\"\n[providers.deepseek.models.sol]\nid = \"gpt-6-sol\"\nreasoning_levels = [\"none\"]\n",
        ConfigScope::Primary,
    );
    assert!(!deepseek_gpt6_id_invalid.valid);

    let openai_gpt6_valid = validate_config_text(
        ConfigFormat::Toml,
        "[providers.openai]\nkind = \"openai\"\napi = \"openai-responses\"\n[providers.openai.models.astra]\nid = \"gpt-6-astra\"\nreasoning_levels = [\"low\", \"medium\", \"high\", \"xhigh\", \"max\"]\n[providers.openai.models.sol]\nid = \"gpt-6-sol\"\nreasoning_levels = [\"none\", \"low\", \"medium\", \"high\", \"xhigh\", \"max\"]\n[providers.openai.models.luna]\nid = \"gpt-6-luna\"\nreasoning_levels = [\"none\", \"low\", \"medium\", \"high\", \"xhigh\", \"max\"]\n",
        ConfigScope::Primary,
    );
    assert!(
        openai_gpt6_valid.valid,
        "{:?}",
        openai_gpt6_valid.diagnostics
    );

    for level in ["none", "max"] {
        let openai_legacy_level_invalid = validate_config_text(
            ConfigFormat::Toml,
            &format!(
                "[providers.openai]\nkind = \"openai\"\napi = \"openai-responses\"\n[providers.openai.models.legacy]\nid = \"gpt-5.6-terra\"\nreasoning_levels = [\"{level}\"]\n"
            ),
            ConfigScope::Primary,
        );
        assert!(!openai_legacy_level_invalid.valid, "{level}");
    }

    let permissive = validate_config_text(
        ConfigFormat::Toml,
        "[providers.custom]\nkind = \"openai-compatible\"\n[providers.custom.models.m]\nid = \"m\"\nreasoning_levels = [\"custom-level\"]\n",
        ConfigScope::Primary,
    );
    assert!(permissive.valid, "{:?}", permissive.diagnostics);

    let conflicting_cache_generations = validate_config_text(
        ConfigFormat::Toml,
        "[providers.openai]\nkind = \"openai\"\napi = \"openai-responses\"\n[providers.openai.models.custom]\nid = \"custom-responses-model\"\ncapabilities = [\"openai_prompt_cache_gpt55\", \"openai_prompt_cache_gpt56\"]\n",
        ConfigScope::Primary,
    );
    assert!(!conflicting_cache_generations.valid);
    assert!(
        conflicting_cache_generations
            .diagnostics
            .iter()
            .any(|diagnostic| {
                diagnostic.path == "providers.openai.models.custom.capabilities"
                    && diagnostic
                        .message
                        .contains("at most one OpenAI prompt-cache generation")
            })
    );

    let explicit_cache_mode = validate_config_text(
        ConfigFormat::Toml,
        "[providers.openai]\nkind = \"openai\"\napi = \"openai-responses\"\n[providers.openai.models.gpt56]\nid = \"gpt-5.6\"\ncapabilities = [\"openai_prompt_cache_gpt56\", \"openai_prompt_cache_explicit\"]\n",
        ConfigScope::Primary,
    );
    assert!(
        explicit_cache_mode.valid,
        "{:?}",
        explicit_cache_mode.diagnostics
    );

    let incompatible_explicit_cache_mode = validate_config_text(
        ConfigFormat::Toml,
        "[providers.openai]\nkind = \"openai\"\napi = \"openai-responses\"\n[providers.openai.models.gpt55]\nid = \"gpt-5.5\"\ncapabilities = [\"openai_prompt_cache_gpt55\", \"openai_prompt_cache_explicit\"]\n",
        ConfigScope::Primary,
    );
    assert!(!incompatible_explicit_cache_mode.valid);
    assert!(
        incompatible_explicit_cache_mode
            .diagnostics
            .iter()
            .any(|diagnostic| {
                diagnostic.path == "providers.openai.models.gpt55.capabilities"
                    && diagnostic.message.contains("requires GPT-5.6-or-newer")
            })
    );

    let unqualified_explicit_cache_mode = validate_config_text(
        ConfigFormat::Toml,
        "[providers.openai]\nkind = \"openai\"\napi = \"openai-responses\"\n[providers.openai.models.custom]\nid = \"custom-responses-model\"\ncapabilities = [\"openai_prompt_cache_explicit\"]\n",
        ConfigScope::Primary,
    );
    assert!(!unqualified_explicit_cache_mode.valid);
    assert!(
        unqualified_explicit_cache_mode
            .diagnostics
            .iter()
            .any(|diagnostic| {
                diagnostic.path == "providers.openai.models.custom.capabilities"
                    && diagnostic.message.contains("requires GPT-5.6-or-newer")
            })
    );
}

/// Reasoning selections are validated against resolvable model metadata at
/// config-load time instead of failing later at materialization.
#[test]
fn reasoning_profile_validated_against_model_metadata() {
    let missing_metadata = validate_config_text(
        ConfigFormat::Toml,
        "[providers.deepseek]\nkind = \"deepseek\"\napi = \"deepseek-chat-completions\"\n[providers.deepseek.models.flash]\nid = \"deepseek-flash\"\n[model_profiles.work]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\nreasoning_profile = \"high\"\n",
        ConfigScope::Primary,
    );
    assert!(!missing_metadata.valid);
    assert!(missing_metadata.diagnostics.iter().any(|d| {
        d.path == "model_profiles.work.reasoning_profile"
            && d.message.contains("requires explicit reasoning_levels")
    }));

    let declared = validate_config_text(
        ConfigFormat::Toml,
        "[providers.deepseek]\nkind = \"deepseek\"\napi = \"deepseek-chat-completions\"\n[providers.deepseek.models.flash]\nid = \"deepseek-flash\"\nreasoning_levels = [\"high\", \"max\"]\n[model_profiles.work]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\nreasoning_profile = \"high\"\n",
        ConfigScope::Primary,
    );
    assert!(declared.valid, "{:?}", declared.diagnostics);

    let api_default = validate_config_text(
        ConfigFormat::Toml,
        "[providers.deepseek]\nkind = \"deepseek\"\napi = \"deepseek-chat-completions\"\nunknown_model_policy = \"api-default\"\n[providers.deepseek.models.flash]\nid = \"deepseek-flash\"\n[model_profiles.work]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\nreasoning_profile = \"high\"\n",
        ConfigScope::Primary,
    );
    assert!(api_default.valid, "{:?}", api_default.diagnostics);

    let profile_levels_override = validate_config_text(
        ConfigFormat::Toml,
        "[providers.deepseek]\nkind = \"deepseek\"\napi = \"deepseek-chat-completions\"\n[providers.deepseek.models.flash]\nid = \"deepseek-flash\"\nreasoning_levels = [\"high\"]\n[model_profiles.work]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\nreasoning_profile = \"xhigh\"\nreasoning_levels = [\"xhigh\"]\n",
        ConfigScope::Primary,
    );
    assert!(
        profile_levels_override.valid,
        "{:?}",
        profile_levels_override.diagnostics
    );
}
