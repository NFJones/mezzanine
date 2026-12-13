//! Leaf regressions for the moved pure document rules.
//!
//! These run without the product harness: they assert the same observable
//! text and diagnostic contracts the product suite asserts through its file
//! and reload entry points.

use crate::mutation::{mutate_toml_text, parse_mutation_path};
use crate::types::{ConfigMutationOperation, ConfigMutationValue};
use crate::validators::{
    validate_agent_timeout_config, validate_external_editor_config, validate_frame_value,
    validate_provider_retry_config, validate_terminal_value,
};

#[test]
fn hook_identifier_limit_counts_decoded_utf8_bytes_in_all_formats() {
    use crate::document::validate_config_text;
    use crate::{ConfigFormat, ConfigScope};

    for id in [
        "a".repeat(255),
        "é".repeat(128),
        format!("{}x", "é".repeat(128)),
    ] {
        let key = serde_json::to_string(&id).unwrap();
        for (format, text) in [
            (
                ConfigFormat::Toml,
                format!("[hooks.{key}]\nevent = 'client_attach'\nprogram = 'true'\n"),
            ),
            (
                ConfigFormat::Yaml,
                format!("hooks:\n  {key}:\n    event: client_attach\n    program: 'true'\n"),
            ),
            (
                ConfigFormat::Json,
                format!(r#"{{"hooks":{{{key}:{{"event":"client_attach","program":"true"}}}}}}"#),
            ),
        ] {
            let validation = validate_config_text(format, &text, ConfigScope::Primary, |_| true);
            assert_eq!(
                validation.valid,
                id.len() <= 256,
                "{:?}",
                validation.diagnostics
            );
            if !validation.valid {
                assert!(
                    validation
                        .diagnostics
                        .iter()
                        .any(|diagnostic| diagnostic.message.contains("256 UTF-8 bytes"))
                );
            }
        }
    }
}

#[test]
fn access_support_validates_provider_and_non_secret_string_entries() {
    use crate::{ConfigFormat, ConfigScope, document::validate_config_text};
    for (settings, valid) in [
        ("access_support = {}", true),
        ("access_support = { alpha = 'one', beta = 'two' }", true),
        ("access_support = 'one'", false),
        ("access_support = { alpha = false }", false),
        ("access_support = { alpha = '  ' }", false),
        ("access_support = { ' ' = 'one' }", false),
        ("access_support = { api_key = 'one' }", false),
        ("access_support = { alpha = { nested = 'one' } }", false),
        (
            "api = 'openai-chat-completions'\naccess_support.alpha = 'one'",
            false,
        ),
    ] {
        let text = format!("[providers.work]\nkind = 'openai'\n{settings}\n");
        let result =
            validate_config_text(ConfigFormat::Toml, &text, ConfigScope::Primary, |_| true);
        assert_eq!(result.valid, valid, "{text}: {:?}", result.diagnostics);
    }
    let result = validate_config_text(
        ConfigFormat::Toml,
        "[providers.anthropic.access_support]\nalpha = 'one'\n",
        ConfigScope::Primary,
        |_| true,
    );
    assert!(!result.valid);
}

#[test]
fn access_support_migration_keeps_authored_entries_and_omissions() {
    let text = "version = 105\n[providers.openai.access_support]\nalpha = 'one'\n[providers.other]\nkind = 'openai'\n";
    let migrated =
        crate::migration::migrate_config_text(crate::ConfigFormat::Toml, text, 600).unwrap();
    assert_eq!(migrated.from_version, 105);
    assert_eq!(
        migrated.text,
        text.replacen("105", &crate::CURRENT_CONFIG_SCHEMA_VERSION.to_string(), 1)
    );
}

/// A v104 document migrates to the current schema inside the leaf, and a
/// second run is a no-op that reports no change.
#[test]
fn versioned_text_migration_reaches_current_schema_and_is_idempotent() {
    let text = "version = 104\n";
    let migrated = crate::migration::migrate_config_text(crate::ConfigFormat::Toml, text, 600)
        .expect("v104 document should migrate");

    assert_eq!(migrated.from_version, 104);
    assert_eq!(migrated.to_version, crate::CURRENT_CONFIG_SCHEMA_VERSION);
    assert!(migrated.changed);
    assert!(migrated.text.contains(&format!(
        "version = {}",
        crate::CURRENT_CONFIG_SCHEMA_VERSION
    )));

    let repeat =
        crate::migration::migrate_config_text(crate::ConfigFormat::Toml, &migrated.text, 600)
            .expect("current document should migrate cleanly");
    assert!(!repeat.changed);
    assert_eq!(repeat.text, migrated.text);
}

/// R1 equivalent: one TOML scalar set produces the mutated document text.
///
/// The product case additionally plans validation and reload; the leaf owns
/// only the text mutation, so the assertion here is the exact resulting text.
#[test]
fn config_mutation_sets_toml_scalar() {
    let segments = parse_mutation_path("history.lines").unwrap();
    let text = mutate_toml_text(
        "[history]\nlines = 10000\n",
        &segments,
        &ConfigMutationOperation::Set(ConfigMutationValue::Integer(2000)),
    )
    .unwrap();

    assert_eq!(text, "[history]\nlines = 2000\n");
}

/// A moved validator reports the documented path and message for one bad value.
#[test]
fn agent_timeout_validator_reports_zero_as_invalid() {
    let root = serde_json::json!({ "agents": { "turn_timeout_ms": 0 } });
    let diagnostics = validate_agent_timeout_config(&root);

    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].path, "agents.turn_timeout_ms");
    assert_eq!(
        diagnostics[0].message,
        "agents.turn_timeout_ms must be a positive integer"
    );
}

/// The MAAP repair allowance keeps its inclusive upper bound.
#[test]
fn provider_retry_validator_accepts_the_maximum_repair_allowance() {
    let max = mez_agent::DEFAULT_AGENT_TURN_INTERACTION_LIMIT - 1;
    let accepted = serde_json::json!({ "agents": { "maap_repair_attempt_limit": max } });
    assert!(validate_provider_retry_config(&accepted).is_empty());

    let rejected = serde_json::json!({ "agents": { "maap_repair_attempt_limit": max + 1 } });
    let diagnostics = validate_provider_retry_config(&rejected);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].path, "agents.maap_repair_attempt_limit");
}

/// The editor candidate limit and control-character refusal stay enforced.
#[test]
fn external_editor_validator_bounds_candidates_and_control_bytes() {
    let over_limit = serde_json::json!({
        "external_editor": {
            "command": ["vi"],
            "fallback": vec![vec!["vi"]; mez_settings::EXTERNAL_EDITOR_MAX_CANDIDATES]
        }
    });
    let diagnostics = validate_external_editor_config(&over_limit);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].path, "external_editor.fallback");

    let control = serde_json::json!({ "external_editor": { "command": ["vi\u{7}"] } });
    let diagnostics = validate_external_editor_config(&control);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].path, "external_editor.command");
}

/// Terminal and frame value rules keep their documented accepted sets.
#[test]
fn terminal_and_frame_value_rules_keep_their_bounds() {
    assert!(validate_terminal_value("terminal.zen_focus_label_duration_ms", "60000").is_none());
    assert!(validate_terminal_value("terminal.zen_focus_label_duration_ms", "60001").is_some());
    assert!(validate_frame_value("frames.pane.overflow", "menu").is_none());
    assert!(validate_frame_value("frames.pane.overflow", "wrap").is_some());
}
