//! Defaults, validation and presence-preserving migrations for log timestamps.

use super::*;
use crate::config::parse_config_json_value;

/// Every encoding preserves authored true/false, format bytes and unrelated
/// fields during version-only migration, even when current validation rejects
/// an authored format. Migration is not a normalization or opt-in mechanism.
#[test]
fn log_timestamp_format_migration_keeps_true_neighbors_and_invalid_authored_values() {
    for enabled in [false, true] {
        for source in ["%H:%M", "[%S-%M-%H]", "%%", "%Y"] {
            for format in [ConfigFormat::Toml, ConfigFormat::Yaml, ConfigFormat::Json] {
                let original = serde_json::json!({"version":102, "terminal":{
                    "agent_log_timestamps":enabled, "agent_log_timestamp_format":source,
                    "agent_wrap_column_cap":80, "cursor_blink":true
                }, "history":{"lines":321}});
                let text = match format {
                    ConfigFormat::Toml => format!(
                        "version = 102\nterminal = {{ agent_log_timestamps = {enabled}, agent_log_timestamp_format = '{}', agent_wrap_column_cap = 80, cursor_blink = true }}\n[history]\nlines = 321\n",
                        source
                    ),
                    ConfigFormat::Yaml => serde_norway::to_string(&original).unwrap(),
                    ConfigFormat::Json => serde_json::to_string(&original).unwrap(),
                };
                let plan = migrate_config_text(format, &text).unwrap();
                let mut expected = original;
                expected["version"] = serde_json::json!(CURRENT_CONFIG_SCHEMA_VERSION);
                expected["search"] = serde_json::json!({"default_profile": "duckduckgo"});
                assert_eq!(
                    parse_config_json_value(format, &plan.text).unwrap(),
                    expected
                );
                assert_eq!(
                    validate_config_text(format, &plan.text, ConfigScope::Primary).valid,
                    source != "%Y"
                );
                let repeated = migrate_config_text(format, &plan.text).unwrap();
                assert!(!repeated.changed);
                assert_eq!(repeated.text, plan.text);
            }
        }
    }
}

/// Validation retains structured types instead of accepting their flattened
/// printable representation as literal formats. This applies to every config
/// encoding and rejects malformed grammar even while timestamps are disabled.
#[test]
fn log_timestamp_format_all_encodings_reject_wrong_types_and_controls() {
    for value in [
        serde_json::json!(true),
        serde_json::json!(17),
        serde_json::json!([]),
        serde_json::json!({}),
        serde_json::Value::Null,
        serde_json::json!(""),
        serde_json::json!("%Y"),
        serde_json::json!("\n"),
        serde_json::json!("\t"),
        serde_json::json!("\x1b"),
        serde_json::json!("é"),
    ] {
        let root = serde_json::json!({"terminal":{"agent_log_timestamps":false,"agent_log_timestamp_format":value}});
        for format in [ConfigFormat::Yaml, ConfigFormat::Json] {
            let text = match format {
                ConfigFormat::Yaml => serde_norway::to_string(&root).unwrap(),
                ConfigFormat::Json => serde_json::to_string(&root).unwrap(),
                ConfigFormat::Toml => unreachable!(),
            };
            let validation = validate_config_text(format, &text, ConfigScope::Primary);
            assert!(!validation.valid);
            assert!(
                validation
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.path == "terminal.agent_log_timestamp_format")
            );
        }
    }
    for value in ["true", "17", "[]", "{}", "''"] {
        let validation = validate_config_text(
            ConfigFormat::Toml,
            &format!("[terminal]\nagent_log_timestamp_format = {value}\n"),
            ConfigScope::Primary,
        );
        assert!(!validation.valid);
        assert!(
            validation
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.path == "terminal.agent_log_timestamp_format")
        );
    }
}

/// Generated defaults enable the eight-cell UTC clock.
#[test]
fn log_timestamp_generated_defaults_enable_eight_cell_clock() {
    let defaults = extract_config_values(ConfigFormat::Toml, DEFAULT_CONFIG_TOML);
    assert_eq!(
        defaults.get("terminal.agent_log_timestamp_format"),
        Some(&"%H:%M:%S".to_string())
    );
    assert_eq!(
        defaults.get("terminal.agent_log_timestamps"),
        Some(&"true".to_string())
    );
}

/// Format selection alone preserves both the generated enabled setting and
/// an explicitly disabled setting, through the ordinary mutation planner.
#[test]
fn log_timestamp_format_custom_mutation_preserves_enablement() {
    for (source, enabled) in [
        (DEFAULT_CONFIG_TOML, true),
        ("[terminal]\nagent_log_timestamps = false\n", false),
    ] {
        for value in ["%H:%M", "[%S-%M-%H]", "%%", "UTC %H%M%S", "literal"] {
            let plan = plan_config_mutation(
                ConfigFormat::Toml,
                source,
                ConfigScope::Primary,
                set_string("terminal.agent_log_timestamp_format", value),
            )
            .unwrap();
            assert!(plan.validation.valid, "{:?}", plan.validation.diagnostics);
            let values = extract_config_values(ConfigFormat::Toml, &plan.text);
            assert_eq!(
                values.get("terminal.agent_log_timestamp_format"),
                Some(&value.to_string())
            );
            assert_eq!(
                values.get("terminal.agent_log_timestamps"),
                Some(&enabled.to_string())
            );
        }
    }
    assert!(
        crate::config::config_change_setting_path_description()
            .contains("agent_log_timestamp_format")
    );
}

/// Unsafe or variable-width formats fail with a path-specific diagnostic and
/// cannot yield a persistence plan. The immutable input document stays byte
/// identical, including authored neighboring policy and timestamp-looking text.
#[test]
fn log_timestamp_format_invalid_values_fail_before_mutation() {
    let source = "[terminal]\nagent_log_timestamps = false\nagent_wrap_column_cap = 80\n";
    for value in [
        "",
        "%",
        "%Y",
        "%f",
        "%T",
        "%c",
        "%_H",
        "%-H",
        "%3H",
        "%:z",
        "\n",
        "\t",
        "\x1b",
        "\x7f",
        "é",
        "🙂",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%%",
    ] {
        let encoded = if value == "\x7f" {
            "\"\\u007f\"".to_string()
        } else {
            serde_json::to_string(value).unwrap()
        };
        let text = format!("[terminal]\nagent_log_timestamp_format = {}\n", encoded);
        let parsed = parse_config_json_value(ConfigFormat::Toml, &text).unwrap();
        assert_eq!(
            parsed
                .pointer("/terminal/agent_log_timestamp_format")
                .and_then(serde_json::Value::as_str),
            Some(value)
        );
        let validation = validate_config_text(ConfigFormat::Toml, &text, ConfigScope::Primary);
        assert!(!validation.valid, "invalid format was accepted");
        assert!(
            validation
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.path == "terminal.agent_log_timestamp_format")
        );
        assert!(
            plan_config_mutation(
                ConfigFormat::Toml,
                source,
                ConfigScope::Primary,
                set_string("terminal.agent_log_timestamp_format", value)
            )
            .is_err()
        );
    }
    for value in ["a".repeat(31), "a".repeat(32), "%%".repeat(32)] {
        assert!(
            plan_config_mutation(
                ConfigFormat::Toml,
                source,
                ConfigScope::Primary,
                set_string("terminal.agent_log_timestamp_format", &value)
            )
            .unwrap()
            .validation
            .valid
        );
    }
}

/// The next sequential migration is version-only: every serialized format
/// preserves authored custom formats and absence, never materializing an opt-in.
/// Repeating migration must be inert even with an inline terminal table.
#[test]
fn log_timestamp_format_migration_preserves_all_authored_formats() {
    for (format, source, expected) in [
        (
            ConfigFormat::Toml,
            "version = 102\nterminal = { agent_log_timestamp_format = '%H:%M', agent_log_timestamps = false }\n",
            Some("%H:%M"),
        ),
        (
            ConfigFormat::Toml,
            "version = 102\n[terminal]\nagent_log_timestamp_format = '[%S-%M-%H]'\nagent_log_timestamps = false\n",
            Some("[%S-%M-%H]"),
        ),
        (
            ConfigFormat::Toml,
            "version = 102\n[terminal]\nagent_log_timestamps = false\n",
            None,
        ),
        (
            ConfigFormat::Json,
            r#"{"version":102,"terminal":{"agent_log_timestamp_format":"%H:%M","agent_log_timestamps":false}}"#,
            Some("%H:%M"),
        ),
        (
            ConfigFormat::Json,
            r#"{"version":102,"terminal":{"agent_log_timestamps":false}}"#,
            None,
        ),
        (
            ConfigFormat::Yaml,
            "version: 102\nterminal:\n  agent_log_timestamp_format: '%H:%M'\n  agent_log_timestamps: false\n",
            Some("%H:%M"),
        ),
        (
            ConfigFormat::Yaml,
            "version: 102\nterminal:\n  agent_log_timestamps: false\n",
            None,
        ),
    ] {
        let plan = migrate_config_text(format, source).unwrap();
        assert_eq!(plan.from_version, 102);
        assert_eq!(plan.to_version, CURRENT_CONFIG_SCHEMA_VERSION);
        let root = parse_config_json_value(format, &plan.text).unwrap();
        assert_eq!(
            root.pointer("/terminal/agent_log_timestamp_format")
                .and_then(serde_json::Value::as_str),
            expected
        );
        assert_eq!(
            root.pointer("/terminal/agent_log_timestamps")
                .and_then(serde_json::Value::as_bool),
            Some(false)
        );
        let repeated = migrate_config_text(format, &plan.text).unwrap();
        assert!(!repeated.changed);
        assert_eq!(repeated.text, plan.text);
    }
}

/// The setting is a supported boolean mutation path with a generated true
/// default. Invalid types fail validation before persistence; annotations expose
/// the same path so model-selected configuration actions cannot guess a knob.
#[test]
fn log_timestamps_boolean_schema_and_mutation_path_are_supported() {
    assert_eq!(
        extract_config_values(ConfigFormat::Toml, DEFAULT_CONFIG_TOML)
            .get("terminal.agent_log_timestamps"),
        Some(&"true".to_string())
    );
    for value in [false, true] {
        let plan = plan_config_mutation(
            ConfigFormat::Toml,
            DEFAULT_CONFIG_TOML,
            ConfigScope::Primary,
            set_boolean("terminal.agent_log_timestamps", value),
        )
        .unwrap();
        assert!(plan.validation.valid, "{:?}", plan.validation.diagnostics);
        assert_eq!(
            extract_config_values(ConfigFormat::Toml, &plan.text)
                .get("terminal.agent_log_timestamps"),
            Some(&value.to_string())
        );
    }
    let validation = validate_config_text(
        ConfigFormat::Toml,
        "[terminal]\nagent_log_timestamps = \"sometimes\"\n",
        ConfigScope::Primary,
    );
    assert!(!validation.valid);
    assert!(
        validation
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.path == "terminal.agent_log_timestamps")
    );
    assert!(
        crate::config::config_change_setting_path_description().contains("agent_log_timestamps")
    );
}

/// Schema 101 upgrades without inventing an opt-in or overwriting an authored
/// false/true value. TOML inline tables, ordinary tables, YAML and JSON preserve
/// adjacent terminal policy; repeated current-schema migration is inert.
#[test]
fn log_timestamps_migration_preserves_authored_choices_in_all_formats() {
    for (format, source, expected) in [
        (
            ConfigFormat::Toml,
            "version = 101\nterminal = { agent_log_timestamps = false, agent_wrap_column_cap = 80 }\n",
            Some(false),
        ),
        (
            ConfigFormat::Toml,
            "version = 101\n[terminal]\nagent_log_timestamps = true\nagent_wrap_column_cap = 80\n",
            Some(true),
        ),
        (
            ConfigFormat::Toml,
            "version = 101\n[terminal]\nagent_wrap_column_cap = 80\n",
            None,
        ),
        (
            ConfigFormat::Json,
            r#"{"version":101,"terminal":{"agent_log_timestamps":false,"agent_wrap_column_cap":80}}"#,
            Some(false),
        ),
        (
            ConfigFormat::Json,
            r#"{"version":101,"terminal":{"agent_log_timestamps":true,"agent_wrap_column_cap":80}}"#,
            Some(true),
        ),
        (
            ConfigFormat::Json,
            r#"{"version":101,"terminal":{"agent_wrap_column_cap":80}}"#,
            None,
        ),
        (
            ConfigFormat::Yaml,
            "version: 101\nterminal:\n  agent_log_timestamps: false\n  agent_wrap_column_cap: 80\n",
            Some(false),
        ),
        (
            ConfigFormat::Yaml,
            "version: 101\nterminal:\n  agent_log_timestamps: true\n  agent_wrap_column_cap: 80\n",
            Some(true),
        ),
        (
            ConfigFormat::Yaml,
            "version: 101\nterminal:\n  agent_wrap_column_cap: 80\n",
            None,
        ),
    ] {
        let plan = migrate_config_text(format, source).unwrap();
        assert_eq!(plan.from_version, 101);
        assert_eq!(plan.to_version, CURRENT_CONFIG_SCHEMA_VERSION);
        let root = parse_config_json_value(format, &plan.text).unwrap();
        assert_eq!(
            root.pointer("/terminal/agent_log_timestamps")
                .and_then(serde_json::Value::as_bool),
            expected
        );
        assert_eq!(
            root.pointer("/terminal/agent_wrap_column_cap")
                .and_then(serde_json::Value::as_u64),
            Some(80)
        );
        let repeated = migrate_config_text(format, &plan.text).unwrap();
        assert!(!repeated.changed);
        assert_eq!(repeated.text, plan.text);
    }
}

/// The v107 default changes how omissions resolve, not what the migration
/// writes. An old generated false is indistinguishable from an explicit opt-out.
#[test]
fn log_timestamps_default_change_migration_preserves_presence_in_all_formats() {
    for enabled in [None, Some(false), Some(true)] {
        for format in [ConfigFormat::Toml, ConfigFormat::Yaml, ConfigFormat::Json] {
            let mut original = serde_json::json!({"version": 106, "terminal": {
                "agent_log_timestamp_format": "%H:%M", "agent_wrap_column_cap": 80
            }, "history": {"lines": 321}});
            if let Some(value) = enabled {
                original["terminal"]["agent_log_timestamps"] = serde_json::json!(value);
            }
            let text = match format {
                ConfigFormat::Toml => format!(
                    "version = 106\nterminal = {{ agent_log_timestamp_format = '%H:%M', agent_wrap_column_cap = 80{} }}\n[history]\nlines = 321\n",
                    enabled
                        .map(|value| format!(", agent_log_timestamps = {value}"))
                        .unwrap_or_default()
                ),
                ConfigFormat::Yaml => serde_norway::to_string(&original).unwrap(),
                ConfigFormat::Json => serde_json::to_string(&original).unwrap(),
            };
            let plan = migrate_config_text(format, &text).unwrap();
            assert_eq!(plan.from_version, 106);
            assert!(plan.changed);
            original["version"] = serde_json::json!(CURRENT_CONFIG_SCHEMA_VERSION);
            original["search"] = serde_json::json!({"default_profile": "duckduckgo"});
            assert_eq!(
                parse_config_json_value(format, &plan.text).unwrap(),
                original
            );
            let repeated = migrate_config_text(format, &plan.text).unwrap();
            assert!(!repeated.changed);
            assert_eq!(repeated.text, plan.text);
        }
    }
}
