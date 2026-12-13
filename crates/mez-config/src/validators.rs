//! Pure semantic validators for one already-parsed configuration document.
//!
//! Each rule reads the normalized JSON document and returns bounded
//! diagnostics. File discovery, I/O, schema-version policy, validator
//! orchestration order and the pane-status materialization that needs product
//! host types stay with the product.

use crate::types::ConfigDiagnostic;
use mez_mux::theme::valid_color_alias_name;

/// Validates typed pane-status rails and named built-in definitions as one
/// atomic runtime configuration value.
pub fn validate_pane_status_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    crate::frames::runtime_pane_status_config_from_config(root)
        .err()
        .map(|error| {
            vec![ConfigDiagnostic {
                path: "frames.pane".to_string(),
                message: error.message().to_string(),
            }]
        })
        .unwrap_or_default()
}

pub fn validate_agent_enabled_actions_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(value) = root
        .get("agents")
        .and_then(serde_json::Value::as_object)
        .and_then(|agents| agents.get("enabled_actions"))
    else {
        return Vec::new();
    };
    let Some(values) = value.as_array() else {
        return vec![ConfigDiagnostic {
            path: "agents.enabled_actions".to_string(),
            message: "agents.enabled_actions must be a non-empty string array".to_string(),
        }];
    };
    if values.is_empty() {
        return vec![ConfigDiagnostic {
            path: "agents.enabled_actions".to_string(),
            message: "agents.enabled_actions must contain at least one action".to_string(),
        }];
    }
    let (_, issues) = crate::action_lists::classify_action_list(
        values.iter().map(serde_json::Value::as_str),
        true,
    );
    issues
        .into_iter()
        .map(|issue| {
            use crate::action_lists::ActionListIssue;
            let message = match issue {
                ActionListIssue::NonString => {
                    "agents.enabled_actions must contain only action names".to_string()
                }
                ActionListIssue::Unknown(name) => {
                    format!("agents.enabled_actions contains unknown action `{name}`")
                }
                ActionListIssue::ControllerOnly(name) => {
                    format!("agents.enabled_actions cannot enable controller-only action `{name}`")
                }
                ActionListIssue::Duplicate(name) => {
                    format!("agents.enabled_actions contains duplicate action `{name}`")
                }
            };
            ConfigDiagnostic {
                path: "agents.enabled_actions".to_string(),
                message,
            }
        })
        .collect()
}

/// Validates optional per-profile child action restrictions before runtime
/// profile materialization. A profile restriction may only narrow the normal
/// provider-visible action catalog and must retain at least one action.
pub fn validate_subagent_allowed_actions_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(profiles) = root.get("subagents").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    for (profile_id, profile) in profiles {
        let Some(value) = profile
            .as_object()
            .and_then(|profile| profile.get("allowed_actions"))
        else {
            continue;
        };
        let path = format!("subagents.{profile_id}.allowed_actions");
        let Some(values) = value.as_array() else {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "subagent allowed_actions must be a non-empty string array".to_string(),
            });
            continue;
        };
        if values.is_empty() {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "subagent allowed_actions must contain at least one action".to_string(),
            });
            continue;
        }
        let (_, issues) = crate::action_lists::classify_action_list(
            values.iter().map(serde_json::Value::as_str),
            true,
        );
        for issue in issues {
            use crate::action_lists::ActionListIssue;
            let message = match issue {
                ActionListIssue::NonString => {
                    "subagent allowed_actions must contain only action names".to_string()
                }
                ActionListIssue::Unknown(name) => {
                    format!("subagent allowed_actions contains unknown action `{name}`")
                }
                ActionListIssue::ControllerOnly(name) => format!(
                    "subagent allowed_actions cannot enable controller-only action `{name}`"
                ),
                ActionListIssue::Duplicate(name) => {
                    format!("subagent allowed_actions contains duplicate action `{name}`")
                }
            };
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message,
            });
        }
    }
    diagnostics
}

/// Validates structured external-editor argv candidates without interpreting
/// any value as shell syntax.
pub fn validate_external_editor_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(editor) = root
        .get("external_editor")
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    let fallback_count = editor
        .get("fallback")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len);
    if fallback_count.saturating_add(1) > mez_settings::EXTERNAL_EDITOR_MAX_CANDIDATES {
        diagnostics.push(ConfigDiagnostic {
            path: "external_editor.fallback".to_string(),
            message: format!(
                "external_editor supports at most {} command and fallback candidates",
                mez_settings::EXTERNAL_EDITOR_MAX_CANDIDATES
            ),
        });
    }
    if let Some(command) = editor.get("command") {
        validate_external_editor_argv(command, "external_editor.command", &mut diagnostics);
    }
    if let Some(fallback) = editor.get("fallback") {
        let Some(candidates) = fallback.as_array() else {
            diagnostics.push(ConfigDiagnostic {
                path: "external_editor.fallback".to_string(),
                message: "external_editor.fallback must be an array of argv string arrays"
                    .to_string(),
            });
            return diagnostics;
        };
        for (index, candidate) in candidates.iter().enumerate() {
            validate_external_editor_argv(
                candidate,
                &format!("external_editor.fallback[{index}]"),
                &mut diagnostics,
            );
        }
    }
    diagnostics
}

/// Validates one editor candidate as a non-empty argv array with at most one
/// supported draft placeholder.
pub fn validate_external_editor_argv(
    value: &serde_json::Value,
    path: &str,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    let Some(argv) = value.as_array().filter(|argv| !argv.is_empty()) else {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: format!("{path} must be a non-empty argv string array"),
        });
        return;
    };
    let Some(arguments) = argv
        .iter()
        .map(serde_json::Value::as_str)
        .collect::<Option<Vec<_>>>()
    else {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: format!("{path} must be a non-empty argv string array"),
        });
        return;
    };
    if arguments[0].trim().is_empty() {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: format!("{path} executable must not be empty"),
        });
    }
    if arguments
        .iter()
        .any(|argument| mez_settings::external_editor_argument_contains_ascii_control(argument))
    {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: format!("{path} arguments must not contain ASCII control bytes"),
        });
    }
    let placeholder_count = arguments
        .iter()
        .map(|argument| argument.matches("{file}").count())
        .sum::<usize>();
    if placeholder_count > 1 {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: format!("{path} must contain at most one {{file}} placeholder"),
        });
    }
    if arguments.iter().any(|argument| {
        let without_file = argument.replace("{file}", "");
        without_file.contains('{') || without_file.contains('}')
    }) {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: format!("{path} contains unsupported interpolation"),
        });
    }
}

/// Read provider-scoped, non-secret program names without interpreting their
/// values or allowing them to override unrelated request fields.
pub fn provider_access_support(
    provider_id: &str,
    provider: &serde_json::Map<String, serde_json::Value>,
) -> Result<std::collections::BTreeMap<String, String>, ConfigDiagnostic> {
    let Some(value) = provider.get("access_support") else {
        return Ok(Default::default());
    };
    let path = format!("providers.{provider_id}.access_support");
    let kind = provider
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(provider_id);
    let api = provider.get("api").and_then(serde_json::Value::as_str);
    if kind != "openai"
        || !matches!(
            mez_agent::resolve_provider_api(kind, api),
            Ok(mez_agent::ProviderApiCompatibility::OpenAiResponses)
        )
    {
        return Err(ConfigDiagnostic {
            path,
            message: "access_support requires an OpenAI Responses provider".into(),
        });
    }
    let entries = value.as_object().ok_or_else(|| ConfigDiagnostic {
        path: path.clone(),
        message: "access_support must be a table".into(),
    })?;
    let mut programs = std::collections::BTreeMap::new();
    for (name, selection) in entries {
        if !valid_provider_model_text(name) || provider_model_option_key_is_secret(name) {
            return Err(ConfigDiagnostic {
                path,
                message: "access program names must be non-empty, printable and non-secret".into(),
            });
        }
        let Some(selection) = selection.as_str().filter(|s| valid_provider_model_text(s)) else {
            return Err(ConfigDiagnostic {
                path: format!("{path}.{name}"),
                message: "access program selections must be non-empty printable strings".into(),
            });
        };
        programs.insert(name.clone(), selection.to_owned());
    }
    Ok(programs)
}

/// Validates provider settings and reusable provider-model metadata with value
/// types and provider-local identity relationships intact.
pub fn validate_provider_models_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let schema_version = root
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1);
    let Some(providers) = root.get("providers").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    for (provider_id, provider) in providers {
        let Some(provider) = provider.as_object() else {
            continue;
        };
        if let Err(diagnostic) = provider_access_support(provider_id, provider) {
            diagnostics.push(diagnostic);
        }
        if provider.get("unknown_model_policy").is_some_and(|value| {
            value
                .as_str()
                .is_none_or(|policy| !matches!(policy, "conservative" | "api-default"))
        }) {
            diagnostics.push(ConfigDiagnostic {
                path: format!("providers.{provider_id}.unknown_model_policy"),
                message: "provider unknown_model_policy must be conservative or api-default"
                    .to_string(),
            });
        }
        let Some(models_value) = provider.get("models") else {
            continue;
        };
        let models_path = format!("providers.{provider_id}.models");
        if models_value.is_array() {
            if schema_version >= 77 {
                diagnostics.push(ConfigDiagnostic {
                    path: models_path,
                    message: "provider models must be a table of model records".to_string(),
                });
            }
            continue;
        }
        let Some(models) = models_value.as_object() else {
            diagnostics.push(ConfigDiagnostic {
                path: models_path,
                message: "provider models must be a table of model records".to_string(),
            });
            continue;
        };

        let mut identities = std::collections::BTreeMap::<String, String>::new();
        for (entry_id, model_value) in models {
            let entry_path = format!("providers.{provider_id}.models.{entry_id}");
            let Some(model) = model_value.as_object() else {
                diagnostics.push(ConfigDiagnostic {
                    path: entry_path,
                    message: "provider model record must be a table".to_string(),
                });
                continue;
            };
            let id_path = format!("{entry_path}.id");
            let model_id = model.get("id").and_then(serde_json::Value::as_str);
            match model_id {
                Some(model_id) if valid_provider_model_text(model_id) => {
                    if identities
                        .insert(model_id.trim().to_string(), id_path.clone())
                        .is_some()
                    {
                        diagnostics.push(ConfigDiagnostic {
                            path: id_path.clone(),
                            message: "provider model id collides with another id or alias"
                                .to_string(),
                        });
                    }
                }
                _ => diagnostics.push(ConfigDiagnostic {
                    path: id_path.clone(),
                    message: "provider model id must be non-empty printable text".to_string(),
                }),
            }

            if model.get("display_name").is_some_and(|value| {
                value
                    .as_str()
                    .is_none_or(|name| !valid_provider_model_text(name))
            }) {
                diagnostics.push(ConfigDiagnostic {
                    path: format!("{entry_path}.display_name"),
                    message: "provider model display_name must be non-empty printable text"
                        .to_string(),
                });
            }

            for key in ["aliases", "reasoning_levels", "capabilities"] {
                if let Some(values) = model.get(key) {
                    validate_provider_model_string_list(
                        values,
                        &format!("{entry_path}.{key}"),
                        &mut diagnostics,
                    );
                }
            }

            if let Some(levels) = model
                .get("reasoning_levels")
                .and_then(serde_json::Value::as_array)
                && let Some(vocabulary) = provider_reasoning_level_vocabulary(provider_id, provider)
            {
                let provider_kind = provider
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(provider_id);
                let openai_responses = provider_kind == "openai"
                    && mez_agent::resolve_provider_api(
                        provider_kind,
                        provider.get("api").and_then(serde_json::Value::as_str),
                    )
                    .is_ok_and(|api| api == mez_agent::ProviderApiCompatibility::OpenAiResponses);
                let gpt6_model = matches!(
                    model_id.map(str::trim),
                    Some("gpt-6-astra" | "gpt-6-sol" | "gpt-6-luna")
                ) && openai_responses;
                for level in levels.iter().filter_map(serde_json::Value::as_str) {
                    let supported = vocabulary.contains(&level)
                        || (vocabulary.contains(&"max") && level == "xhigh")
                        || (gpt6_model && matches!(level, "none" | "max"));
                    if !supported {
                        diagnostics.push(ConfigDiagnostic {
                            path: format!("{entry_path}.reasoning_levels"),
                            message: format!(
                                "provider model reasoning level `{level}` is not supported by this provider"
                            ),
                        });
                    }
                }
            }

            if let Some(tags) = model
                .get("capabilities")
                .and_then(serde_json::Value::as_array)
            {
                for tag in tags.iter().filter_map(serde_json::Value::as_str) {
                    if !is_supported_capability_tag(tag) {
                        diagnostics.push(ConfigDiagnostic {
                            path: format!("{entry_path}.capabilities"),
                            message: format!(
                                "provider model capability tag `{tag}` is not recognized"
                            ),
                        });
                    }
                }
                let cache_generations = tags
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .filter(|tag| {
                        matches!(
                            tag.trim(),
                            "openai_prompt_cache_gpt45"
                                | "openai_prompt_cache_earlier"
                                | "openai_prompt_cache_gpt55"
                                | "openai_prompt_cache_gpt56"
                        )
                    })
                    .count();
                if cache_generations > 1 {
                    diagnostics.push(ConfigDiagnostic {
                        path: format!("{entry_path}.capabilities"),
                        message:
                            "provider model may declare at most one OpenAI prompt-cache generation"
                                .to_string(),
                    });
                }
                let explicit_cache_mode = tags
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .any(|tag| tag.trim() == "openai_prompt_cache_explicit");
                let incompatible_explicit_generation = tags
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .any(|tag| {
                        matches!(
                            tag.trim(),
                            "openai_prompt_cache_gpt45"
                                | "openai_prompt_cache_earlier"
                                | "openai_prompt_cache_gpt55"
                        )
                    });
                if explicit_cache_mode && incompatible_explicit_generation {
                    diagnostics.push(ConfigDiagnostic {
                        path: format!("{entry_path}.capabilities"),
                        message:
                            "OpenAI explicit prompt-cache mode requires GPT-5.6-or-newer generation metadata"
                                .to_string(),
                    });
                }
                let gpt56_generation = tags
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .any(|tag| tag.trim() == "openai_prompt_cache_gpt56");
                if explicit_cache_mode && !gpt56_generation {
                    diagnostics.push(ConfigDiagnostic {
                        path: format!("{entry_path}.capabilities"),
                        message:
                            "OpenAI explicit prompt-cache mode requires GPT-5.6-or-newer generation metadata"
                                .to_string(),
                    });
                }
            }

            if let Some(aliases) = model.get("aliases").and_then(serde_json::Value::as_array) {
                for alias in aliases.iter().filter_map(serde_json::Value::as_str) {
                    if !valid_provider_model_text(alias) {
                        continue;
                    }
                    let alias = alias.trim().to_string();
                    if identities
                        .insert(alias, format!("{entry_path}.aliases"))
                        .is_some()
                    {
                        diagnostics.push(ConfigDiagnostic {
                            path: format!("{entry_path}.aliases"),
                            message: "provider model alias collides with another id or alias"
                                .to_string(),
                        });
                    }
                }
            }

            for key in [
                "context_window_tokens",
                "max_input_tokens",
                "max_output_tokens",
            ] {
                if let Some(value) = model.get(key) {
                    let path = format!("{entry_path}.{key}");
                    match value
                        .as_u64()
                        .filter(|value| *value > 0)
                        .and_then(|value| usize::try_from(value).ok())
                    {
                        Some(_) => {}
                        None => diagnostics.push(ConfigDiagnostic {
                            path,
                            message: "provider model token limit must be a positive integer"
                                .to_string(),
                        }),
                    }
                }
            }
            if let Some(options) = model.get("provider_options") {
                let options_path = format!("{entry_path}.provider_options");
                match options.as_object() {
                    Some(options) => {
                        for (key, value) in options {
                            if provider_model_option_key_is_secret(key) {
                                diagnostics.push(ConfigDiagnostic {
                                    path: format!("{options_path}.{key}"),
                                    message: "provider model options must not contain credential material"
                                        .to_string(),
                                });
                            } else if !value.is_string() {
                                diagnostics.push(ConfigDiagnostic {
                                    path: format!("{options_path}.{key}"),
                                    message: "provider model options must be strings".to_string(),
                                });
                            }
                        }
                    }
                    None => diagnostics.push(ConfigDiagnostic {
                        path: options_path,
                        message: "provider model provider_options must be a table".to_string(),
                    }),
                }
            }
        }
    }
    diagnostics
}

/// Returns the per-provider reasoning-level vocabulary for configured model
/// records, keyed by provider kind and resolved API compatibility.
///
/// Unknown or permissive adapters return `None` so their level lists stay
/// unconstrained.
pub fn provider_reasoning_level_vocabulary(
    provider_id: &str,
    provider: &serde_json::Map<String, serde_json::Value>,
) -> Option<&'static [&'static str]> {
    let kind = provider
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(provider_id);
    let api = mez_agent::resolve_provider_api(
        kind,
        provider.get("api").and_then(serde_json::Value::as_str),
    )
    .ok()?;
    match (kind, api) {
        ("deepseek", mez_agent::ProviderApiCompatibility::DeepSeekChatCompletions) => {
            Some(&["low", "high", "max"])
        }
        ("openai", mez_agent::ProviderApiCompatibility::OpenAiResponses) => {
            Some(&["low", "medium", "high", "xhigh"])
        }
        ("anthropic", mez_agent::ProviderApiCompatibility::AnthropicMessages) => {
            Some(&["low", "medium", "high", "xhigh", "max"])
        }
        _ => None,
    }
}

/// Reports whether a configured capability tag is part of the
/// provider-neutral functional vocabulary or a tolerated informational tag.
pub fn is_supported_capability_tag(tag: &str) -> bool {
    matches!(
        tag.trim(),
        "native_thinking"
            | "function_tools"
            | "function_calling"
            | "tool_use"
            | "tools"
            | "forced_tool_choice"
            | "streaming"
            | "max_output_tokens"
            | "max_output_token_control"
            | "openai_prompt_cache_gpt45"
            | "openai_prompt_cache_earlier"
            | "openai_prompt_cache_gpt55"
            | "openai_prompt_cache_gpt56"
            | "openai_prompt_cache_explicit"
            | "vision"
    )
}

/// Rejects a session-title model-profile override that names no profile.
///
/// The optional override exists so title generation can run on a cheaper
/// model. An unknown profile name is a configuration error rather than a
/// silent fallback to the conversation profile, because silently ignoring the
/// override would spend the profile the operator explicitly redirected.
pub fn validate_session_title_model_profile_config(
    root: &serde_json::Value,
) -> Vec<ConfigDiagnostic> {
    let Some(profile_name) = root
        .pointer("/agents/session_title_model_profile")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Vec::new();
    };
    if root
        .get("model_profiles")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|profiles| profiles.contains_key(profile_name))
    {
        return Vec::new();
    }
    vec![ConfigDiagnostic {
        path: "agents.session_title_model_profile".to_string(),
        message: format!(
            "agents.session_title_model_profile `{profile_name}` is not configured in model_profiles"
        ),
    }]
}

/// DeepSeek profiles with a reasoning selection and no declared metadata are
/// flagged because conservative unknown-model policy would reject them at
/// materialization.
pub fn validate_model_profile_reasoning_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(providers) = root.get("providers").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let Some(profiles) = root
        .get("model_profiles")
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    for (profile_name, profile) in profiles {
        let Some(profile) = profile.as_object() else {
            continue;
        };
        let Some(reasoning) = profile
            .get("reasoning_profile")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                profile
                    .get("reasoning_effort")
                    .and_then(serde_json::Value::as_str)
            })
        else {
            continue;
        };
        let Some(provider_id) = profile.get("provider").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(model_name) = profile.get("model").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let path = format!("model_profiles.{profile_name}.reasoning_profile");
        let profile_levels = profile
            .get("reasoning_levels")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            });
        let provider = providers
            .get(provider_id)
            .and_then(serde_json::Value::as_object);
        let record_levels = provider
            .and_then(|provider| provider.get("models"))
            .and_then(serde_json::Value::as_object)
            .and_then(|models| {
                models.values().find_map(|value| {
                    let record = value.as_object()?;
                    let id = record.get("id")?.as_str()?;
                    let aliases = record
                        .get("aliases")
                        .and_then(serde_json::Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(serde_json::Value::as_str)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    if id != model_name && !aliases.contains(&model_name) {
                        return None;
                    }
                    Some(
                        record
                            .get("reasoning_levels")
                            .and_then(serde_json::Value::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(serde_json::Value::as_str)
                                    .map(str::to_string)
                                    .collect::<Vec<_>>()
                            }),
                    )
                })
            })
            .flatten();
        let levels = profile_levels.or(record_levels);
        if let Some(levels) = levels {
            let supported = levels.iter().any(|level| {
                level == reasoning
                    || (level == "max" && reasoning == "xhigh")
                    || (level == "xhigh" && reasoning == "max")
            });
            if !supported {
                diagnostics.push(ConfigDiagnostic {
                    path,
                    message: format!(
                        "model profile reasoning effort `{reasoning}` is not supported by model `{model_name}`"
                    ),
                });
            }
        } else if provider.is_some_and(|provider| {
            provider.get("kind").and_then(serde_json::Value::as_str) == Some("deepseek")
                && provider
                    .get("unknown_model_policy")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("conservative")
                    != "api-default"
        }) {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: format!(
                    "model profile reasoning effort `{reasoning}` requires explicit reasoning_levels metadata for model `{model_name}`"
                ),
            });
        }
    }
    diagnostics
}

/// Reports whether a model-level option key appears to contain a credential.
pub fn provider_model_option_key_is_secret(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    matches!(
        key.as_str(),
        "token" | "api_key" | "secret" | "password" | "access_token" | "refresh_token"
    ) || key.contains("authorization")
        || key.contains("credential")
        || key.ends_with("_token")
        || key.ends_with("_secret")
        || key.ends_with("_password")
}

/// Reports whether one configured model identity/list value is safe text.
pub fn valid_provider_model_text(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

/// Validates one optional replacement list while preserving explicit emptiness.
pub fn validate_provider_model_string_list(
    value: &serde_json::Value,
    path: &str,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    let Some(values) = value.as_array() else {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: "provider model metadata must be a string array".to_string(),
        });
        return;
    };
    let mut seen = std::collections::BTreeSet::new();
    for value in values {
        let Some(value) = value
            .as_str()
            .filter(|value| valid_provider_model_text(value))
        else {
            diagnostics.push(ConfigDiagnostic {
                path: path.to_string(),
                message: "provider model metadata must contain non-empty strings".to_string(),
            });
            continue;
        };
        if !seen.insert(value.trim()) {
            diagnostics.push(ConfigDiagnostic {
                path: path.to_string(),
                message: "provider model metadata must not contain duplicates".to_string(),
            });
        }
    }
}

/// Validates schema-v73 persistent-host policy with structured value types.
pub fn validate_host_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(host) = root.get("host").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    for key in ["enabled", "auto_start_local"] {
        if host.get(key).is_some_and(|value| !value.is_boolean()) {
            diagnostics.push(ConfigDiagnostic {
                path: format!("host.{key}"),
                message: "host flag must be true or false".to_string(),
            });
        }
    }
    for key in [
        "max_sessions",
        "max_live_sessions",
        "shutdown_timeout_ms",
        "checkpoint_interval_seconds",
    ] {
        if host
            .get(key)
            .is_some_and(|value| value.as_u64().is_none_or(|value| value == 0))
        {
            diagnostics.push(ConfigDiagnostic {
                path: format!("host.{key}"),
                message: "host limit must be a positive integer".to_string(),
            });
        }
    }
    if host
        .get("default_session_policy")
        .is_some_and(|value| !matches!(value.as_str(), Some("most_recent_attachable" | "none")))
    {
        diagnostics.push(ConfigDiagnostic {
            path: "host.default_session_policy".to_string(),
            message: "host default session policy must be most_recent_attachable or none"
                .to_string(),
        });
    }
    if let Some(leases) = host.get("leases").and_then(serde_json::Value::as_object) {
        for key in [
            "default_ttl_seconds",
            "failed_retention_seconds",
            "released_retention_seconds",
        ] {
            if leases
                .get(key)
                .is_some_and(|value| value.as_u64().is_none())
            {
                diagnostics.push(ConfigDiagnostic {
                    path: format!("host.leases.{key}"),
                    message: "host lease duration must be a non-negative integer".to_string(),
                });
            }
        }
        if leases
            .get("max_per_remote_client")
            .is_some_and(|value| value.as_u64().is_none_or(|value| value == 0))
        {
            diagnostics.push(ConfigDiagnostic {
                path: "host.leases.max_per_remote_client".to_string(),
                message: "host lease limit must be a positive integer".to_string(),
            });
        }
    } else if host.get("leases").is_some() {
        diagnostics.push(ConfigDiagnostic {
            path: "host.leases".to_string(),
            message: "host leases must be a table".to_string(),
        });
    }
    diagnostics
}

/// Validates schema-v73 Iroh transport policy with structured value types.
pub fn validate_iroh_transport_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(iroh) = root
        .get("transport")
        .and_then(serde_json::Value::as_object)
        .and_then(|transport| transport.get("iroh"))
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    let mut reject = |path: &str, message: &str| {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: message.to_string(),
        });
    };

    for key in [
        "enabled",
        "outbound_enabled",
        "direct_connections",
        "port_mapping",
        "proxy_from_env",
        "system_ca_store",
    ] {
        if iroh.get(key).is_some_and(|value| !value.is_boolean()) {
            reject(
                &format!("transport.iroh.{key}"),
                "Iroh transport flag must be true or false",
            );
        }
    }
    let x11 = match iroh.get("x11") {
        None => None,
        Some(value) => match value.as_object() {
            Some(x11) => Some(x11),
            None => {
                reject("transport.iroh.x11", "transport.iroh.x11 must be a table");
                None
            }
        },
    };
    if let Some(x11) = x11 {
        for key in ["enabled", "allow_trusted"] {
            if x11.get(key).is_some_and(|value| !value.is_boolean()) {
                reject(
                    &format!("transport.iroh.x11.{key}"),
                    "X11 forwarding flag must be true or false",
                );
            }
        }
        for (key, minimum, maximum) in [
            ("max_connections_per_route", 1, 1_024),
            ("setup_timeout_ms", 100, 120_000),
        ] {
            if let Some(value) = x11.get(key) {
                match value.as_u64() {
                    Some(value) if (minimum..=maximum).contains(&value) => {}
                    _ => reject(
                        &format!("transport.iroh.x11.{key}"),
                        &format!(
                            "transport.iroh.x11.{key} must be an integer from {minimum} to {maximum}"
                        ),
                    ),
                }
            }
        }
    }
    if iroh
        .get("identity")
        .is_some_and(|value| !matches!(value.as_str(), Some("per_session" | "host")))
    {
        reject(
            "transport.iroh.identity",
            "transport.iroh.identity must be per_session or host",
        );
    }
    let address_lookup = iroh
        .get("address_lookup")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("disabled");
    if !matches!(
        address_lookup,
        "disabled" | "n0_dns" | "custom_dns" | "local"
    ) {
        reject(
            "transport.iroh.address_lookup",
            "unsupported Iroh address lookup policy",
        );
    }
    let lookup_domain = iroh
        .get("address_lookup_domain")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if iroh
        .get("address_lookup_domain")
        .is_some_and(|value| !value.is_string())
    {
        reject(
            "transport.iroh.address_lookup_domain",
            "Iroh lookup domain must be a string",
        );
    } else if address_lookup == "custom_dns"
        && (lookup_domain.is_empty()
            || !lookup_domain
                .chars()
                .all(|character| !character.is_control() && !character.is_whitespace()))
    {
        reject(
            "transport.iroh.address_lookup_domain",
            "custom DNS lookup requires a printable domain",
        );
    } else if address_lookup != "custom_dns" && !lookup_domain.is_empty() {
        reject(
            "transport.iroh.address_lookup_domain",
            "lookup domain is valid only with custom_dns",
        );
    }

    let relay_mode = iroh
        .get("relay_mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("disabled");
    if !matches!(relay_mode, "disabled" | "public" | "custom") {
        reject("transport.iroh.relay_mode", "unsupported Iroh relay mode");
    }
    let mut relay_urls = Vec::new();
    if let Some(value) = iroh.get("relay_urls") {
        if let Some(urls) = value.as_array() {
            for url in urls {
                match url.as_str() {
                    Some(url) => relay_urls.push(url),
                    None => reject(
                        "transport.iroh.relay_urls",
                        "relay_urls must contain only strings",
                    ),
                }
            }
        } else {
            reject(
                "transport.iroh.relay_urls",
                "relay_urls must be a string array",
            );
        }
    }
    if relay_urls.len() > 8 {
        reject(
            "transport.iroh.relay_urls",
            "relay_urls must contain at most eight URLs",
        );
    }
    if relay_urls.iter().any(|url| {
        !url.starts_with("https://")
            || url.len() <= "https://".len()
            || url.chars().any(char::is_control)
    }) {
        reject(
            "transport.iroh.relay_urls",
            "custom relay URLs must be printable HTTPS URLs",
        );
    }
    if relay_mode == "custom" && relay_urls.is_empty() {
        reject(
            "transport.iroh.relay_urls",
            "custom relay mode requires at least one relay URL",
        );
    } else if relay_mode != "custom" && !relay_urls.is_empty() {
        reject(
            "transport.iroh.relay_urls",
            "relay URLs are valid only with custom relay mode",
        );
    }
    if iroh
        .get("direct_connections")
        .and_then(serde_json::Value::as_bool)
        == Some(false)
        && relay_mode == "disabled"
    {
        reject(
            "transport.iroh.direct_connections",
            "disabling direct connections requires a relay mode",
        );
    }

    for (key, minimum, maximum) in [
        ("bind_port", 0, 65_535),
        ("invitation_ttl_seconds", 30, 86_400),
        ("max_connections", 1, 1_024),
        ("max_streams_per_connection", 1, 1),
        ("setup_timeout_ms", 100, 120_000),
        ("idle_timeout_ms", 1_000, 86_400_000),
    ] {
        if let Some(value) = iroh.get(key) {
            match value.as_u64() {
                Some(value) if (minimum..=maximum).contains(&value) => {}
                _ => reject(
                    &format!("transport.iroh.{key}"),
                    &format!("transport.iroh.{key} must be an integer from {minimum} to {maximum}"),
                ),
            }
        }
    }
    if let Some(value) = iroh.get("compression_codecs") {
        match value.as_array() {
            Some(codecs) if (1..=5).contains(&codecs.len()) => {
                let mut names = std::collections::BTreeSet::new();
                for codec in codecs {
                    match codec.as_str() {
                        Some(name)
                            if matches!(
                                name,
                                "zstd-stream" | "lz4-stream" | "zstd" | "lz4" | "none"
                            ) =>
                        {
                            if !names.insert(name) {
                                reject(
                                    "transport.iroh.compression_codecs",
                                    "compression_codecs must not contain duplicates",
                                );
                            }
                        }
                        Some(_) => reject(
                            "transport.iroh.compression_codecs",
                            "compression_codecs supports only zstd-stream, lz4-stream, zstd, lz4, and none",
                        ),
                        None => reject(
                            "transport.iroh.compression_codecs",
                            "compression_codecs must contain only strings",
                        ),
                    }
                }
            }
            Some(_) => reject(
                "transport.iroh.compression_codecs",
                "compression_codecs must contain one through five codecs",
            ),
            None => reject(
                "transport.iroh.compression_codecs",
                "compression_codecs must be a string array",
            ),
        }
    }
    if let Some(value) = iroh.get("compression_min_bytes")
        && value.as_u64().is_none_or(|value| value > 1024 * 1024)
    {
        reject(
            "transport.iroh.compression_min_bytes",
            "compression_min_bytes must be an integer from 0 to 1048576",
        );
    }
    if let Some(value) = iroh.get("compression_zstd_level")
        && !value
            .as_i64()
            .is_some_and(|value| (-5..=22).contains(&value))
    {
        reject(
            "transport.iroh.compression_zstd_level",
            "compression_zstd_level must be an integer from -5 to 22",
        );
    }
    diagnostics
}

/// Validates agent timeout settings with their structured scalar types intact.
pub fn validate_agent_timeout_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(agents) = root.get("agents").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    if let Some(value) = agents.get("turn_timeout_ms")
        && value.as_u64().is_none_or(|timeout_ms| timeout_ms == 0)
    {
        diagnostics.push(ConfigDiagnostic {
            path: "agents.turn_timeout_ms".to_string(),
            message: "agents.turn_timeout_ms must be a positive integer".to_string(),
        });
    }
    if let Some(value) = agents.get("native_shell_timeout_ms")
        && !value.as_u64().is_some_and(|timeout_ms| {
            (1..=mez_agent::MAX_NATIVE_SHELL_TIMEOUT_MS).contains(&timeout_ms)
        })
    {
        diagnostics.push(ConfigDiagnostic {
            path: "agents.native_shell_timeout_ms".to_string(),
            message: "agents.native_shell_timeout_ms must be an integer from 1 to 86400000"
                .to_string(),
        });
    }
    diagnostics
}

/// Validates provider retry count and unlimited mode with scalar types intact.
pub fn validate_provider_retry_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(agents) = root.get("agents").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    if let Some(value) = agents.get("maap_repair_attempt_limit")
        && let Err(error) = crate::parsers::parse_maap_repair_attempt_limit(value)
    {
        diagnostics.push(ConfigDiagnostic {
            path: "agents.maap_repair_attempt_limit".to_string(),
            message: error.message().to_string(),
        });
    }
    if let Some(value) = agents.get("provider_error_retry_limit")
        && value
            .as_u64()
            .is_none_or(|limit| u32::try_from(limit).is_err())
    {
        diagnostics.push(ConfigDiagnostic {
            path: "agents.provider_error_retry_limit".to_string(),
            message:
                "agents.provider_error_retry_limit must be a non-negative integer no greater than 4294967295"
                    .to_string(),
        });
    }
    if let Some(value) = agents.get("provider_error_retry_unlimited")
        && value.as_bool().is_none()
    {
        diagnostics.push(ConfigDiagnostic {
            path: "agents.provider_error_retry_unlimited".to_string(),
            message: "agents.provider_error_retry_unlimited must be true or false".to_string(),
        });
    }
    diagnostics
}

/// Validates schema-v49 group whitelist names without consulting NSS.
pub fn validate_group_whitelist_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(value) = root
        .get("permissions")
        .and_then(serde_json::Value::as_object)
        .and_then(|permissions| permissions.get("bubblewrap"))
        .and_then(serde_json::Value::as_object)
        .and_then(|bubblewrap| bubblewrap.get("group_whitelist"))
    else {
        return Vec::new();
    };
    let path = "permissions.bubblewrap.group_whitelist";
    let Some(groups) = value.as_array() else {
        return vec![ConfigDiagnostic {
            path: path.to_string(),
            message: "group_whitelist must be a string array".to_string(),
        }];
    };
    if groups.len() > 64 {
        return vec![ConfigDiagnostic {
            path: path.to_string(),
            message: "group_whitelist must contain at most 64 names".to_string(),
        }];
    }
    let mut diagnostics = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut encoded_bytes = 0usize;
    for group in groups {
        let Some(name) = group.as_str() else {
            diagnostics.push(ConfigDiagnostic {
                path: path.to_string(),
                message: "group_whitelist must contain only strings".to_string(),
            });
            continue;
        };
        encoded_bytes = encoded_bytes.saturating_add(name.len());
        if name.is_empty() || name.chars().any(char::is_control) {
            diagnostics.push(ConfigDiagnostic {
                path: path.to_string(),
                message: "supplementary group names must be non-empty printable text".to_string(),
            });
        } else if name.bytes().all(|byte| byte.is_ascii_digit()) {
            diagnostics.push(ConfigDiagnostic {
                path: path.to_string(),
                message: "supplementary group names must not be numeric GIDs".to_string(),
            });
        } else if !seen.insert(name) {
            diagnostics.push(ConfigDiagnostic {
                path: path.to_string(),
                message: "supplementary group names must not contain duplicates".to_string(),
            });
        }
    }
    if encoded_bytes > 8 * 1024 {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: "group_whitelist exceeds the 8 KiB input limit".to_string(),
        });
    }
    diagnostics
}

/// Validates schema-v50 environment whitelist names without reading any environment.
pub fn validate_env_whitelist_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(permissions) = root
        .get("permissions")
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    permissions
        .get("env_whitelist")
        .map(|value| validate_env_whitelist_value("permissions", value))
        .unwrap_or_default()
}

/// Validates one shared bounded portable environment-name list.
pub fn validate_env_whitelist_value(
    backend: &str,
    value: &serde_json::Value,
) -> Vec<ConfigDiagnostic> {
    let path = format!("{backend}.env_whitelist");
    let Some(names) = value.as_array() else {
        return vec![ConfigDiagnostic {
            path,
            message: "env_whitelist must be a string array".to_string(),
        }];
    };
    if names.len() > 128 {
        return vec![ConfigDiagnostic {
            path,
            message: "env_whitelist must contain at most 128 names".to_string(),
        }];
    }
    let mut diagnostics = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut encoded_bytes = 0usize;
    for value in names {
        let Some(name) = value.as_str() else {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message: "env_whitelist must contain only strings".to_string(),
            });
            continue;
        };
        encoded_bytes = encoded_bytes.saturating_add(name.len());
        let mut bytes = name.bytes();
        let valid = bytes
            .next()
            .is_some_and(|byte| byte == b'_' || byte.is_ascii_alphabetic())
            && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric());
        if !valid {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message: "environment names must match [A-Za-z_][A-Za-z0-9_]*".to_string(),
            });
        } else if !seen.insert(name) {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message: "environment names must not contain duplicates".to_string(),
            });
        }
    }
    if encoded_bytes > 16 * 1024 {
        diagnostics.push(ConfigDiagnostic {
            path,
            message: "env_whitelist exceeds the 16 KiB name limit".to_string(),
        });
    }
    diagnostics
}

/// Runs the validate terminal value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn validate_terminal_value(path: &str, value: &str) -> Option<String> {
    match path {
        "terminal.term" => {
            if value.trim().is_empty() || value.bytes().any(|byte| byte.is_ascii_control()) {
                Some("terminal.term must be a non-empty printable string".to_string())
            } else {
                None
            }
        }
        "terminal.profile" => {
            if matches!(value, "xterm-compatible" | "dumb") {
                None
            } else {
                Some("unsupported terminal profile".to_string())
            }
        }
        "terminal.pane_spawn_directory" => {
            if matches!(value, "home" | "same-directory") {
                None
            } else {
                Some("terminal.pane_spawn_directory must be home or same-directory".to_string())
            }
        }
        "terminal.pane_spawn_view" => {
            if matches!(value, "shell" | "agent") {
                None
            } else {
                Some("terminal.pane_spawn_view must be shell or agent".to_string())
            }
        }
        "terminal.cursor_style" => {
            if matches!(value, "block" | "underline" | "bar") {
                None
            } else {
                Some("terminal.cursor_style must be block, underline, or bar".to_string())
            }
        }
        "terminal.emoji_width" => {
            if matches!(value, "wide" | "narrow") {
                None
            } else {
                Some("terminal.emoji_width must be wide or narrow".to_string())
            }
        }
        "terminal.cursor_blink"
        | "terminal.zen_mode"
        | "terminal.reduced_motion"
        | "terminal.streaming_output"
        | "terminal.agent_log_timestamps"
        | "terminal.enhanced_keyboard_reporting"
        | "terminal.completion_attention_flashing" => {
            if matches!(value, "true" | "false") {
                None
            } else {
                Some(format!("{path} must be true or false"))
            }
        }
        "terminal.cursor_blink_interval_ms"
        | "terminal.resize_debounce_ms"
        | "terminal.clipboard_read_timeout_ms"
        | "terminal.clipboard_read_max_bytes"
        | "terminal.shell_output_preview_lines"
        | "terminal.agent_wrap_column_cap" => match value.parse::<u64>() {
            Ok(interval) if interval > 0 => None,
            _ => Some(format!("{path} must be a positive integer")),
        },
        "terminal.zen_focus_label_duration_ms" => match value.parse::<u64>() {
            Ok(duration) if duration <= 60000 => None,
            _ => Some(format!("{path} must be an integer from 0 through 60000")),
        },
        "terminal.render_rate_limit_fps" => match value.parse::<u64>() {
            Ok(_) => None,
            _ => Some(format!("{path} must be a non-negative integer")),
        },
        _ => None,
    }
}

/// Runs the validate frame value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn validate_frame_value(path: &str, value: &str) -> Option<String> {
    let segments = path.split('.').collect::<Vec<_>>();
    if matches!(
        segments.as_slice(),
        [
            "frames",
            "window" | "pane",
            "pills",
            _,
            "foreground" | "background"
        ]
    ) {
        return (!valid_color_alias_name(value)).then(|| {
            format!(
                "{path} must be a palette name using ASCII letters, digits, underscores, or hyphens"
            )
        });
    }
    match path {
        "frames.window.enabled" | "frames.pane.enabled" => {
            if matches!(value, "true" | "false") {
                None
            } else {
                Some(format!("{path} must be true or false"))
            }
        }
        "frames.window.position" | "frames.pane.position" => {
            if matches!(value, "top" | "bottom" | "border") {
                None
            } else {
                Some(format!("{path} must be top, bottom, or border"))
            }
        }
        "frames.window.style" | "frames.pane.style" => {
            if matches!(
                value,
                "default" | "bold" | "underline" | "inverse" | "reverse"
            ) {
                None
            } else {
                Some(format!(
                    "{path} must be default, bold, underline, inverse, or reverse"
                ))
            }
        }
        "frames.pane.overflow" => {
            if matches!(value, "compact" | "hide" | "menu") {
                None
            } else {
                Some("frames.pane.overflow must be compact, hide, or menu".to_string())
            }
        }
        "frames.pane.title_min_width" => match value.parse::<u64>() {
            Ok(width) if (1..=4096).contains(&width) => None,
            _ => Some("frames.pane.title_min_width must be an integer from 1 to 4096".to_string()),
        },
        _ => None,
    }
}
