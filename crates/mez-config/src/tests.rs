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
fn yaml_blank_document_is_distinct_from_authored_null() {
    use crate::validation_values::validate_config_syntax;
    use crate::{ConfigFormat, parsers::parse_config_json_value};

    for source in ["", "  \n# a blank layer\n"] {
        assert!(validate_config_syntax(ConfigFormat::Yaml, source).is_empty());
        assert_eq!(
            parse_config_json_value(ConfigFormat::Yaml, source).unwrap(),
            serde_json::json!({})
        );
    }
    for source in ["null\n", "# comment\n~\n"] {
        assert!(!validate_config_syntax(ConfigFormat::Yaml, source).is_empty());
        assert!(
            parse_config_json_value(ConfigFormat::Yaml, source)
                .unwrap()
                .is_null()
        );
    }
}

/// Only an omitted selector is materialized; authored or malformed values
/// remain for ordinary validation and repeat migration is inert.
#[test]
fn search_migration_preserves_authored_values_in_all_formats() {
    use crate::{ConfigFormat, migration::migrate_config_text, parsers::parse_config_json_value};
    use serde_json::json;

    for (format, styles) in [
        (
            ConfigFormat::Toml,
            [
                "version=107\n[history]\nlines=33",
                "version=107\nsearch={default_profile='work',profiles={work={backend='brave',credential_ref='search-auth:work'}}}\n[history]\nlines=33",
                "version=107\nsearch=false\n[history]\nlines=33",
            ],
        ),
        (
            ConfigFormat::Yaml,
            [
                "version: 107\nhistory: {lines: 33}",
                "version: 107\nsearch: {default_profile: work, profiles: {work: {backend: brave, credential_ref: 'search-auth:work'}}}\nhistory: {lines: 33}",
                "version: 107\nsearch: false\nhistory: {lines: 33}",
            ],
        ),
        (
            ConfigFormat::Json,
            [
                r#"{"version":107,"history":{"lines":33}}"#,
                r#"{"version":107,"search":{"default_profile":"work","profiles":{"work":{"backend":"brave","credential_ref":"search-auth:work"}}},"history":{"lines":33}}"#,
                r#"{"version":107,"search":false,"history":{"lines":33}}"#,
            ],
        ),
    ] {
        for (index, source) in styles.into_iter().enumerate() {
            let mut expected = parse_config_json_value(format, source).unwrap();
            expected["version"] = json!(108);
            if index == 0 {
                expected["search"] = json!({"default_profile":"duckduckgo"});
            }
            let plan = migrate_config_text(format, source, 600).unwrap();
            assert_eq!((plan.from_version, plan.to_version), (107, 108));
            assert_eq!(
                parse_config_json_value(format, &plan.text).unwrap(),
                expected
            );
            assert!(
                !migrate_config_text(format, &plan.text, 600)
                    .unwrap()
                    .changed
            );
        }
    }
}

/// Blank YAML and legacy inline TOML reach the current search schema without
/// treating an empty layer as null or overwriting an authored profile.
#[test]
fn search_migration_accepts_blank_yaml_and_legacy_inline_toml() {
    use crate::{ConfigFormat, migration::migrate_config_text, parsers::parse_config_json_value};
    use serde_json::json;

    for source in [" \n", "\n# blank configuration\n"] {
        let blank = migrate_config_text(ConfigFormat::Yaml, source, 600).unwrap();
        let blank = parse_config_json_value(ConfigFormat::Yaml, &blank.text).unwrap();
        assert_eq!(blank["version"], json!(108));
        assert_eq!(blank["search"]["default_profile"], json!("duckduckgo"));
    }
    assert!(migrate_config_text(ConfigFormat::Yaml, "null\n", 600).is_err());

    for prefix in ["", "version = 1\n"] {
        let source = format!(
            "{prefix}search = {{ profiles = {{ work = {{ backend = 'brave', credential_ref = 'search-auth:work' }} }} }}\n"
        );
        let plan = migrate_config_text(ConfigFormat::Toml, &source, 600).unwrap();
        let current = parse_config_json_value(ConfigFormat::Toml, &plan.text).unwrap();
        assert_eq!(current["version"], json!(108));
        assert_eq!(current["search"]["default_profile"], json!("duckduckgo"));
        assert_eq!(
            current["search"]["profiles"]["work"]["backend"],
            json!("brave")
        );
        assert_eq!(
            current["search"]["profiles"]["work"]["credential_ref"],
            json!("search-auth:work")
        );
    }
}

/// Check whole containers so empty or dotted keys cannot evade a leaf-only fence.
#[test]
fn search_authority_rejects_empty_nonprimary_containers_and_generic_unsets() {
    use crate::document::{plan_config_mutation, validate_config_text};
    use crate::{ConfigFormat, ConfigMutation, ConfigScope};

    for (format, nested, literal) in [
        (
            ConfigFormat::Toml,
            "version=108\n[search.profiles]\n",
            "version=108\n\"search.profiles\" = {}\n",
        ),
        (
            ConfigFormat::Yaml,
            "version: 108\nsearch: {}\n",
            "version: 108\nsearch.profiles: {}\n",
        ),
        (
            ConfigFormat::Json,
            r#"{"version":108,"search":{}}"#,
            r#"{"version":108,"search.profiles":{}}"#,
        ),
    ] {
        assert!(validate_config_text(format, nested, ConfigScope::Primary, |_| true).valid);
        for scope in [ConfigScope::ProjectOverlay, ConfigScope::LiveOverride] {
            let validation = validate_config_text(format, nested, scope, |_| true);
            assert!(
                validation
                    .diagnostics
                    .iter()
                    .any(|d| d.message.contains("primary_user_only_search"))
            );
        }
        assert!(!validate_config_text(format, literal, ConfigScope::Primary, |_| true).valid);
        assert!(
            plan_config_mutation(
                format,
                nested,
                ConfigScope::Primary,
                ConfigMutation {
                    path: "search".into(),
                    operation: ConfigMutationOperation::Unset,
                },
                |_| true
            )
            .is_err()
        );
    }
}

/// Validate real profile documents in every supported format, including
/// backend-specific options and the reserved built-in selector.
#[test]
fn search_profile_documents_enforce_the_same_rules_in_all_formats() {
    use crate::document::validate_config_text;
    use crate::{ConfigFormat, ConfigScope};

    for (format, source) in [
        (
            ConfigFormat::Toml,
            "version=108\n[search]\ndefault_profile='work'\n[search.profiles.work]\nbackend='brave'\ncredential_ref='search-auth:work'\n[search.profiles.work.options]\nmode='web'\n",
        ),
        (
            ConfigFormat::Yaml,
            "version: 108\nsearch: {default_profile: work, profiles: {work: {backend: brave, credential_ref: 'search-auth:work', options: {mode: web}}}}\n",
        ),
        (
            ConfigFormat::Json,
            r#"{"version":108,"search":{"default_profile":"work","profiles":{"work":{"backend":"brave","credential_ref":"search-auth:work","options":{"mode":"web"}}}}}"#,
        ),
    ] {
        let validate =
            |text: &str| validate_config_text(format, text, ConfigScope::Primary, |_| true);
        let valid = validate(source);
        assert!(valid.valid, "{format:?}: {:?}", valid.diagnostics);

        for (from, to) in [
            ("web", "unsupported"),
            ("search-auth:work", "plaintext"),
            ("work", "duckduckgo"),
        ] {
            let invalid = source.replace(from, to);
            assert_ne!(invalid, source);
            assert!(!validate(&invalid).valid, "{format:?}: accepted {to}");
        }
    }
}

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
            + "\n[search]\ndefault_profile = \"duckduckgo\"\n"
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
