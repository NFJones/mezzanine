//! Openai Provider tests for compatible chat behavior.
//!
//! This bounded leaf owns the named behavioral scenarios.

use super::*;

#[test]
/// Verifies Chat Completions-compatible providers can list models without
/// stored auth metadata.
///
/// OpenAI-compatible and DeepSeek-compatible local backends share the same
/// optional-auth contract: no configured credential means no bearer header,
/// not an early authentication failure.
fn chat_completions_compatible_providers_omit_auth_when_metadata_is_absent() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-no-auth-chat-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let openai_transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: r#"{"data":[{"id":"local-chat"}]}"#.to_string(),
        },
    };
    let deepseek_transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: r#"{"data":[{"id":"local-deepseek"}]}"#.to_string(),
        },
    };

    let openai_provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "local-openai-chat",
        Some("http://localhost:1234/v1"),
        &std::collections::BTreeMap::new(),
        120_000,
        openai_transport,
    )
    .unwrap();
    let deepseek_provider =
        deepseek_chat_completions_provider_from_auth_store_with_provider_options(
            &auth_store,
            "local-deepseek-chat",
            Some("http://localhost:4321/v1"),
            120_000,
            deepseek_transport,
        )
        .unwrap();

    let openai_catalog = openai_provider.list_models().unwrap();
    let deepseek_catalog = deepseek_provider.list_models().unwrap();

    assert_eq!(openai_catalog.models[0].id, "local-chat");
    assert_eq!(deepseek_catalog.models[0].id, "local-deepseek");
    let openai_sent = openai_provider.transport.requests.borrow();
    let deepseek_sent = deepseek_provider.transport.requests.borrow();
    assert_eq!(openai_sent[0].url, "http://localhost:1234/v1/models");
    assert_eq!(deepseek_sent[0].url, "http://localhost:4321/v1/models");
    assert_eq!(openai_sent[0].headers.get("Authorization"), None);
    assert_eq!(deepseek_sent[0].headers.get("Authorization"), None);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies the built-in OpenAI Chat Completions provider uses direct API
/// routing, API-key headers, and the modern completion-token field by default.
///
/// Generic compatible providers must retain their local endpoint and
/// `max_tokens` defaults, while the built-in OpenAI brand requires the direct
/// REST endpoint and routing metadata for a configured API key.
#[test]
fn direct_openai_chat_completions_uses_api_key_routing_and_completion_budget() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-direct-openai-chat-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let credential_store = auth_store.file_credential_store("openai").unwrap();
    auth_store
        .login_openai_api_key("default", "sk-direct-chat", &credential_store)
        .unwrap();
    let mut request = assemble_model_request(
        &ModelProfile {
            provider: "openai".to_string(),
            model: "gpt-test".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
            safety_tier: None,
        },
        &turn(),
        &AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".to_string(),
            content: "reply with one action".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    request.max_output_tokens = Some(64);
    let arguments = serde_json::json!({
        "rationale": "reply directly",
        "actions": [{
            "type": "say",
            "status": "final",
            "content_type": "text/plain; charset=utf-8",
            "text": "ok"
        }]
    })
    .to_string();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: serde_json::json!({
                "model": "gpt-test",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": "call_direct_openai",
                            "type": "function",
                            "function": {
                                "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
                                "arguments": arguments
                            }
                        }]
                    }
                }]
            })
            .to_string(),
        },
    };
    let options = std::collections::BTreeMap::from([
        ("organization".to_string(), "org_direct".to_string()),
        ("project".to_string(), "proj_direct".to_string()),
    ]);
    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "openai",
        None,
        &options,
        120_000,
        transport,
    )
    .unwrap();

    let _ = provider.send_request(&request).unwrap();

    let sent = provider.transport.requests.borrow();
    assert_eq!(sent[0].url, "https://api.openai.com/v1/chat/completions");
    assert_eq!(
        sent[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-direct-chat")
    );
    assert_eq!(
        sent[0]
            .headers
            .get("OpenAI-Organization")
            .map(String::as_str),
        Some("org_direct")
    );
    assert_eq!(
        sent[0].headers.get("OpenAI-Project").map(String::as_str),
        Some("proj_direct")
    );
    let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
    assert!(body.get("max_tokens").is_none());
    assert_eq!(body["max_completion_tokens"], 64);
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies direct OpenAI Chat Completions model discovery uses the direct API
/// catalog endpoint and preserves configured organization routing metadata.
///
/// Chat Completions and Responses share OpenAI's `/models` catalog, so a
/// brand-aware Chat Completions factory must not retain the generic local URL
/// or drop non-secret direct-API routing headers during catalog refresh.
#[test]
fn direct_openai_chat_completions_lists_models_with_direct_routing_headers() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-direct-openai-chat-catalog-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let credential_store = auth_store.file_credential_store("openai").unwrap();
    auth_store
        .login_openai_api_key("default", "sk-direct-catalog", &credential_store)
        .unwrap();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: r#"{"data":[{"id":"gpt-direct-catalog"}]}"#.to_string(),
        },
    };
    let options = std::collections::BTreeMap::from([
        ("organization".to_string(), "org_catalog".to_string()),
        ("project".to_string(), "proj_catalog".to_string()),
    ]);
    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "openai",
        None,
        &options,
        120_000,
        transport,
    )
    .unwrap();

    let catalog = provider.list_models().unwrap();

    assert_eq!(catalog.models[0].id, "gpt-direct-catalog");
    let sent = provider.transport.requests.borrow();
    assert_eq!(sent[0].url, OPENAI_MODELS_ENDPOINT);
    assert_eq!(
        sent[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-direct-catalog")
    );
    assert_eq!(
        sent[0]
            .headers
            .get("OpenAI-Organization")
            .map(String::as_str),
        Some("org_catalog")
    );
    assert_eq!(
        sent[0].headers.get("OpenAI-Project").map(String::as_str),
        Some("proj_catalog")
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies direct OpenAI Chat Completions rejects browser credentials rather
/// than forwarding a ChatGPT access token as a direct REST API key.
///
/// ChatGPT authentication remains supported by the Responses backend. This
/// factory must fail before dispatch because Chat Completions only accepts a
/// direct OpenAI API-key credential in the built-in provider configuration.
#[test]
fn direct_openai_chat_completions_rejects_chatgpt_credentials() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-direct-openai-chat-chatgpt-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let credential_store = auth_store.file_credential_store("openai").unwrap();
    auth_store
        .login_openai_provider_credential(
            "default",
            OpenAiProviderCredential {
                api_key: "chatgpt-access-token".to_string(),
                refresh_token: Some("refresh-token".to_string()),
                account_id: Some("acct_direct".to_string()),
                organization_id: None,
                token_expires_at: None,
            },
            &credential_store,
        )
        .unwrap();
    let error = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "openai",
        None,
        &std::collections::BTreeMap::new(),
        120_000,
        FakeProviderHttpTransport {
            requests: RefCell::new(Vec::new()),
            response: ProviderHttpResponse {
                status_code: 200,
                headers: Default::default(),
                body: String::new(),
            },
        },
    )
    .unwrap_err();

    assert!(error.message().contains("requires API-key credentials"));
    assert!(error.message().contains("ChatGPT browser credentials"));
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies direct OpenAI Chat Completions rejects missing credentials while
/// generic compatible providers retain their unauthenticated local contract.
///
/// The direct OpenAI endpoint cannot safely infer whether an absent credential
/// is intentional, whereas local compatible servers commonly permit it.
#[test]
fn direct_openai_chat_completions_requires_api_key_credentials() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-direct-openai-chat-no-auth-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let error = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "openai",
        None,
        &std::collections::BTreeMap::new(),
        120_000,
        FakeProviderHttpTransport {
            requests: RefCell::new(Vec::new()),
            response: ProviderHttpResponse {
                status_code: 200,
                headers: Default::default(),
                body: String::new(),
            },
        },
    )
    .unwrap_err();

    assert!(
        error
            .message()
            .contains("requires authenticated API-key credentials")
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
/// Verifies duplicate OpenAI-compatible MAAP tool calls surface as malformed output.
///
/// Duplicate MAAP function calls are a provider-output packaging error, not a
/// plain runtime invalid-state failure. The error must retain the raw tool-call
/// payload so the existing malformed-MAAP repair flow can ask the model for one
/// corrected action batch.
fn openai_compatible_chat_completions_duplicate_maap_tool_calls_are_malformed_output() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-generic-chat-duplicate-tools-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let mut request = assemble_model_request(
        &ModelProfile {
            provider: "local-openai-chat".to_string(),
            model: "local-chat-model".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
            safety_tier: None,
        },
        &turn(),
        &AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".to_string(),
            content: "say hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    request.interaction_kind = mez_agent::ModelInteractionKind::ActionExecution;
    request.allowed_actions =
        mez_agent::AllowedActionSet::for_capability(mez_agent::AgentCapability::RespondOnly);
    let arguments = serde_json::json!({
        "rationale": "duplicate tool call payload",
        "actions": [
            {
                "type": "say",
                "status": "final",
                "content_type": "text/plain; charset=utf-8",
                "text": "hello"
            }
        ]
    })
    .to_string();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: serde_json::json!({
                "model": "local-chat-model",
                "choices": [
                    {
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [
                                {
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
                                        "arguments": arguments
                                    }
                                },
                                {
                                    "id": "call_2",
                                    "type": "function",
                                    "function": {
                                        "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
                                        "arguments": arguments
                                    }
                                }
                            ]
                        }
                    }
                ]
            })
            .to_string(),
        },
    };
    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "local-openai-chat",
        Some("http://localhost:1234/v1"),
        &std::collections::BTreeMap::new(),
        120_000,
        transport,
    )
    .unwrap();

    let error = provider.send_request(&request).unwrap_err();

    assert!(
        error
            .message()
            .contains("provider MAAP output is malformed"),
        "{}",
        error.message()
    );
    assert!(
        error.message().contains("multiple MAAP tool calls"),
        "{}",
        error.message()
    );
    let raw_text = error.provider_raw_text().expect("raw provider tool calls");
    assert!(raw_text.contains("call_1"), "{raw_text}");
    assert!(raw_text.contains("call_2"), "{raw_text}");
    assert!(
        raw_text.contains(OPENAI_MAAP_FUNCTION_TOOL_NAME),
        "{raw_text}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
/// Verifies OpenAI-compatible length finish reasons use output-limit recovery.
///
/// A Chat Completions backend can stop in the middle of MAAP JSON when the
/// response exhausts its output-token budget. This must surface as an
/// output-limit error so the runtime can use the dedicated max-output-token
/// recovery path instead of treating the partial MAAP payload as ordinary
/// malformed provider output.
fn openai_compatible_chat_completions_length_finish_reason_is_output_limit_error() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-generic-chat-length-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let mut request = assemble_model_request(
        &ModelProfile {
            provider: "local-openai-chat".to_string(),
            model: "local-chat-model".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
            safety_tier: None,
        },
        &turn(),
        &AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".to_string(),
            content: "say hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    request.interaction_kind = mez_agent::ModelInteractionKind::ActionExecution;
    request.allowed_actions =
        mez_agent::AllowedActionSet::for_capability(mez_agent::AgentCapability::RespondOnly);
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: serde_json::json!({
                "model": "local-chat-model",
                "choices": [
                    {
                        "finish_reason": "length",
                        "message": {
                            "role": "assistant",
                            "content": "{"
                        }
                    }
                ]
            })
            .to_string(),
        },
    };
    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "local-openai-chat",
        Some("http://localhost:1234/v1"),
        &std::collections::BTreeMap::new(),
        120_000,
        transport,
    )
    .unwrap();

    let error = provider.send_request(&request).unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::InvalidState);
    assert!(
        error.message().contains("max_output_tokens"),
        "{}",
        error.message()
    );
    assert_eq!(
        crate::integrations::agent::provider::provider_error_retry_class(&error),
        mez_agent::ProviderErrorRetryClass::OutputLimit
    );
    assert!(
        error.provider_output_limit_state().is_some(),
        "truncated reply must keep continuation state for output-limit recovery"
    );
    let failure_json: serde_json::Value =
        serde_json::from_str(error.provider_failure_json().unwrap()).unwrap();
    assert_eq!(failure_json["finish_reason"], "length");
    assert_eq!(
        failure_json["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    assert_eq!(error.provider_raw_text(), Some("{"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
/// Verifies generic OpenAI-compatible Chat Completions tool descriptions list
/// the callable MCP tools in plain language.
///
/// Some local OpenAI-compatible models choose actions from the function
/// description before inspecting nested JSON Schema variants. The selected
/// tool wrapper therefore needs to name MCP server/tool routes directly instead
/// of relying only on the `mcp_call` schema branch.
fn openai_compatible_chat_completions_provider_describes_callable_mcp_tools() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-generic-chat-mcp-description-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let mut request = assemble_model_request(
        &ModelProfile {
            provider: "local-openai-chat".to_string(),
            model: "local-chat-model".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: Some("high".to_string()),
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
            safety_tier: None,
        },
        &turn(),
        &AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".to_string(),
            content: "use GitLab issue operations".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    request.interaction_kind = mez_agent::ModelInteractionKind::ActionExecution;
    request.allowed_actions.extend([
        mez_agent::AllowedAction::McpCall,
        mez_agent::AllowedAction::MemorySearch,
        mez_agent::AllowedAction::MemoryStore,
    ]);
    request.available_mcp_tools = vec![mez_agent::McpPromptTool {
        server_id: "gitlab".to_string(),
        tool_name: "get_issue".to_string(),
        description: "Read one GitLab issue".to_string(),
        approval_required: false,
        input_schema_json: r#"{"type":"object","properties":{"iid":{"type":"integer"}}}"#
            .to_string(),
    }];
    let arguments = serde_json::json!({
        "rationale": "generic compatible provider called MCP",
        "actions": [
            {
                "type": "mcp_call",
                "server": "gitlab",
                "tool": "get_issue",
                "arguments": {"iid": 7}
            }
        ]
    })
    .to_string();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: serde_json::json!({
                "model": "local-chat-model",
                "choices": [
                    {
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [
                                {
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
                                        "arguments": arguments
                                    }
                                }
                            ]
                        }
                    }
                ]
            })
            .to_string(),
        },
    };

    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "local-openai-chat",
        Some("http://localhost:1234/v1"),
        &std::collections::BTreeMap::new(),
        120_000,
        transport,
    )
    .unwrap();
    let response = provider.send_request(&request).unwrap();

    assert_eq!(response.provider_transcript_events.len(), 1);
    assert!(matches!(
        &response.provider_transcript_events[0],
        mez_agent::ProviderTranscriptEvent::OpenAiChatCompletionsAssistantToolCall {
            provider_id,
            tool_calls,
            ..
        } if provider_id == "local-openai-chat" && tool_calls[0]["id"] == "call_1"
    ));
    assert_eq!(
        response.action_batch.unwrap().rationale,
        "generic compatible provider called MCP"
    );
    let sent = provider.transport.requests.borrow();
    let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
    let description = body["tools"][0]["function"]["description"]
        .as_str()
        .unwrap();
    assert!(
        description.contains("runtime validation remains authoritative for configured actions"),
        "{description}"
    );
    assert!(
        description.contains("The function call is only the transport envelope"),
        "{description}"
    );
    assert!(
        description.contains("required-function-call compliance"),
        "{description}"
    );
    assert!(
        description.contains("put that action in this function call now"),
        "{description}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
/// Verifies generic OpenAI-compatible Chat Completions provider options tune
/// MAAP request shape without importing DeepSeek shims.
///
/// LM Studio-class backends vary in their `tool_choice`, parallel-tool, and
/// output-token field support. This regression proves the provider-level
/// compatibility options are wired into request construction while preserving
/// the single canonical `submit_maap_action_batch` tool.
fn openai_compatible_chat_completions_provider_honors_generic_maap_options() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-generic-chat-options-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let mut profile_options = std::collections::BTreeMap::new();
    profile_options.insert("max_output_tokens".to_string(), "64".to_string());
    let mut request = assemble_model_request(
        &ModelProfile {
            provider: "local-openai-chat".to_string(),
            model: "local-chat-model".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: profile_options,
            safety_tier: None,
        },
        &turn(),
        &AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".to_string(),
            content: "say hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    request.interaction_kind = mez_agent::ModelInteractionKind::ActionExecution;
    request.allowed_actions =
        mez_agent::AllowedActionSet::for_capability(mez_agent::AgentCapability::RespondOnly);
    let arguments = serde_json::json!({
        "rationale": "generic options returned structured output",
        "actions": [
            {
                "type": "say",
                "status": "final",
                "content_type": "text/plain; charset=utf-8",
                "text": "hello"
            }
        ]
    })
    .to_string();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: serde_json::json!({
                "model": "local-chat-model",
                "choices": [
                    {
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [
                                {
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
                                        "arguments": arguments
                                    }
                                }
                            ]
                        }
                    }
                ]
            })
            .to_string(),
        },
    };
    let mut provider_options = std::collections::BTreeMap::new();
    provider_options.insert("tool_choice".to_string(), "required".to_string());
    provider_options.insert("parallel_tool_calls".to_string(), "enabled".to_string());
    provider_options.insert(
        "output_token_field".to_string(),
        "max_completion_tokens".to_string(),
    );

    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "local-openai-chat",
        Some("http://localhost:1234/v1"),
        &provider_options,
        120_000,
        transport,
    )
    .unwrap();
    let response = provider.send_request(&request).unwrap();

    assert_eq!(
        response.action_batch.unwrap().rationale,
        "generic options returned structured output"
    );
    let sent = provider.transport.requests.borrow();
    let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
    let body_text = sent[0].body.as_str();
    assert_eq!(body["tool_choice"], "required");
    assert_eq!(body["parallel_tool_calls"], true);
    assert_eq!(body["max_completion_tokens"], 64);
    assert!(body.get("max_tokens").is_none());
    assert_eq!(
        body["tools"][0]["function"]["name"],
        OPENAI_MAAP_FUNCTION_TOOL_NAME
    );
    assert!(!body_text.contains(DEEPSEEK_CAPABILITY_MAAP_FUNCTION_TOOL_NAME));
    assert!(!body_text.contains(DEEPSEEK_RESPOND_MAAP_FUNCTION_TOOL_NAME));
    assert!(!body_text.contains(DEEPSEEK_ACTIONS_MAAP_FUNCTION_TOOL_NAME));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
/// Verifies that generic OpenAI-compatible Chat Completions can recover a
/// structured MAAP batch when an LM Studio-class backend serializes the JSON in
/// `reasoning_content` instead of `message.content` or native `tool_calls`.
///
/// Some local Qwen-backed integrations emit an empty assistant `content`
/// string, leave `tool_calls` empty, and place the valid MAAP batch JSON in a
/// provider-specific reasoning field. This regression keeps the compatibility
/// fallback narrowly scoped to empty visible-content responses.
fn openai_compatible_chat_completions_provider_recovers_structured_maap_from_reasoning_content() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-generic-chat-reasoning-structured-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let mut request = assemble_model_request(
        &ModelProfile {
            provider: "local-openai-chat".to_string(),
            model: "local-chat-model".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
            safety_tier: None,
        },
        &turn(),
        &AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".to_string(),
            content: "say hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    request.interaction_kind = mez_agent::ModelInteractionKind::ActionExecution;
    request.allowed_actions =
        mez_agent::AllowedActionSet::for_capability(mez_agent::AgentCapability::RespondOnly);
    let reasoning_content = serde_json::json!({
        "rationale": "generic compatible provider returned structured JSON in reasoning_content",
        "actions": [
            {
                "type": "say",
                "status": "final",
                "content_type": "text/plain; charset=utf-8",
                "text": "hello"
            }
        ]
    })
    .to_string();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: serde_json::json!({
                "model": "local-chat-model",
                "choices": [
                    {
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "reasoning_content": reasoning_content,
                            "tool_calls": []
                        }
                    }
                ]
            })
            .to_string(),
        },
    };
    let mut provider_options = std::collections::BTreeMap::new();
    provider_options.insert("maap_output".to_string(), "structured_json".to_string());
    provider_options.insert("structured_output".to_string(), "json_schema".to_string());

    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "local-openai-chat",
        Some("http://localhost:1234/v1"),
        &provider_options,
        120_000,
        transport,
    )
    .unwrap();
    let response = provider.send_request(&request).unwrap();

    assert!(response.provider_transcript_events.is_empty());
    assert_eq!(
        response.action_batch.unwrap().rationale,
        "generic compatible provider returned structured JSON in reasoning_content"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
/// Verifies that generic OpenAI-compatible Chat Completions can encode MAAP as
/// a structured JSON response instead of a native tool call.
///
/// LM Studio-compatible local models can obey `response_format.json_schema`
/// while failing to return real OpenAI `tool_calls`. This regression proves the
/// opt-in mode omits tool request fields, sends the active MAAP schema through
/// structured output, and parses the assistant content as the same MAAP action
/// batch payload used by native tools.
fn openai_compatible_chat_completions_provider_supports_structured_maap_output() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-generic-chat-structured-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let mut request = assemble_model_request(
        &ModelProfile {
            provider: "local-openai-chat".to_string(),
            model: "local-chat-model".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
            safety_tier: None,
        },
        &turn(),
        &AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".to_string(),
            content: "say hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    request.interaction_kind = mez_agent::ModelInteractionKind::ActionExecution;
    request.allowed_actions =
        mez_agent::AllowedActionSet::for_capability(mez_agent::AgentCapability::RespondOnly);
    let content = serde_json::json!({
        "rationale": "generic compatible provider returned structured JSON",
        "actions": [
            {
                "type": "say",
                "status": "final",
                "content_type": "text/plain; charset=utf-8",
                "text": "hello"
            }
        ]
    })
    .to_string();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: serde_json::json!({
                "model": "local-chat-model",
                "choices": [
                    {
                        "message": {
                            "role": "assistant",
                            "content": content,
                            "tool_calls": []
                        }
                    }
                ]
            })
            .to_string(),
        },
    };
    let mut provider_options = std::collections::BTreeMap::new();
    provider_options.insert("maap_output".to_string(), "structured_json".to_string());
    provider_options.insert("structured_output".to_string(), "json_schema".to_string());

    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "local-openai-chat",
        Some("http://localhost:1234/v1"),
        &provider_options,
        120_000,
        transport,
    )
    .unwrap();
    let response = provider.send_request(&request).unwrap();

    assert!(response.provider_transcript_events.is_empty());
    assert_eq!(
        response.action_batch.unwrap().rationale,
        "generic compatible provider returned structured JSON"
    );
    let sent = provider.transport.requests.borrow();
    let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
    let body_text = sent[0].body.as_str();
    assert!(body.get("tools").is_none());
    assert!(body.get("tool_choice").is_none());
    assert!(body.get("parallel_tool_calls").is_none());
    assert_eq!(body["response_format"]["type"], "json_schema");
    assert_eq!(
        body["response_format"]["json_schema"]["name"],
        OPENAI_MAAP_FUNCTION_TOOL_NAME
    );
    assert_eq!(body["response_format"]["json_schema"]["strict"], true);
    assert_eq!(
        body["response_format"]["json_schema"]["schema"]["properties"]["actions"]["items"]["anyOf"]
            [0]["properties"]["type"]["enum"][0],
        "say"
    );
    assert!(body.get("thinking").is_none());
    assert!(body.get("reasoning_effort").is_none());
    assert!(!body_text.contains(DEEPSEEK_CAPABILITY_MAAP_FUNCTION_TOOL_NAME));
    assert!(!body_text.contains(DEEPSEEK_RESPOND_MAAP_FUNCTION_TOOL_NAME));
    assert!(!body_text.contains(DEEPSEEK_ACTIONS_MAAP_FUNCTION_TOOL_NAME));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn compatible_chat_turn_repairs_repeated_missing_action_type() {
    // No credentials are required by the local compatible provider.
    let root = std::env::temp_dir().join(format!(
        "mez-missing-type-repair-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let reply = |status, text| {
        serde_json::json!({
            "type": "say",
            "status": status,
            "content_type": "text/plain; charset=utf-8",
            "text": text,
        })
    };
    let response = |actions| ProviderHttpResponse {
        status_code: 200,
        headers: Default::default(),
        body: serde_json::json!({
            "model": "local-chat-model",
            "choices": [{"message": {"role": "assistant", "content": serde_json::json!({
                "rationale": "Reply to the user",
                "objective": null,
                "actions": actions,
            }).to_string()}}],
        })
        .to_string(),
    };
    let shell = serde_json::json!({
        "type": "shell_command",
        "summary": "Record the observation once",
        "command": "printf 'observed\\n'",
    });
    let malformed = |index| {
        let mut missing_type = reply("final", "Rejected incomplete reply");
        missing_type.as_object_mut().unwrap().remove("type");
        if index == 0 {
            response(vec![missing_type, shell.clone()])
        } else {
            response(vec![shell.clone(), missing_type])
        }
    };
    let options = std::collections::BTreeMap::from([
        ("maap_output".to_string(), "structured_json".to_string()),
        ("structured_output".to_string(), "json_schema".to_string()),
    ]);
    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "local-openai-chat",
        Some("http://localhost:1234/v1"),
        &options,
        120_000,
        SequencedFakeProviderHttpTransport::new(vec![
            response(vec![shell.clone()]),
            malformed(1),
            malformed(1),
            malformed(0),
            response(vec![reply("final", "Accepted replacement")]),
            response(vec![reply("final", "Accepted actor replacement")]),
        ]),
    )
    .unwrap();
    let policy =
        PermissionPolicy::default().with_approval_policy(mez_agent::ApprovalPolicy::FullAccess);
    let approvals = SessionApprovalStore::default();
    let runner = AgentTurnRunner {
        provider: &provider,
        model_profile: ModelProfile {
            provider: "local-openai-chat".to_string(),
            model: "local-chat-model".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: options,
            safety_tier: None,
        },
        permissions: &crate::security::permissions::ProductPermissionPlanning::new(
            &policy, &approvals, None,
        ),
        subagent_scope: None,
        subagent_scope_enforcement: &mez_agent::DEFAULT_SUBAGENT_SCOPE_ENFORCEMENT,
        available_mcp_servers: Vec::new(),
        available_mcp_tools: &[],
        memory_actions_enabled: false,
        issue_actions_enabled: true,
    };
    let mut executor = FakePaneShellExecutor {
        output: Some(ShellExecutionOutput {
            exit_code: Some(0),
            signal: None,
            stdout: framed_shell_output("observed\n"),
            stderr: String::new(),
            timed_out: false,
            interrupted: false,
            transport_diagnostics: Default::default(),
        }),
        ..Default::default()
    };
    let user = ContextBlock {
        source: ContextSourceKind::UserInstruction,
        placement: mez_agent::ContextPlacement::ConversationAppend,
        label: "user".to_string(),
        content: "Record the observation, then reply".to_string(),
    };
    let settled = runner
        .run_turn_with_shell_executor(
            &mut AgentTurnLedger::new(false),
            turn(),
            AgentContext::new(vec![user.clone()]).unwrap(),
            Path::new("/bin/sh"),
            &mut executor,
            |_| Ok(marker()),
        )
        .unwrap();
    assert_eq!(executor.requests.len(), 1);
    assert_eq!(settled.action_results.len(), 1);
    assert_eq!(settled.action_results[0].status, ActionStatus::Succeeded);
    let settled_evidence = action_result_context_content(&settled.action_results[0]);
    assert!(settled_evidence.contains("observed"));

    let execution = runner
        .run_turn_with_shell_executor(
            &mut AgentTurnLedger::new(false),
            turn(),
            AgentContext::new(vec![
                user,
                ContextBlock {
                    source: ContextSourceKind::ActionResult,
                    placement: mez_agent::ContextPlacement::ConversationAppend,
                    label: "settled observation".to_string(),
                    content: settled_evidence.clone(),
                },
            ])
            .unwrap(),
            Path::new("/bin/sh"),
            &mut executor,
            |_| Ok(marker()),
        )
        .unwrap();

    assert_eq!(execution.terminal_state, AgentTurnState::Completed);
    assert_eq!(
        executor.requests.len(),
        1,
        "the settled command must not replay"
    );
    assert_eq!(execution.action_results.len(), 1);
    assert_eq!(execution.action_results[0].status, ActionStatus::Succeeded);
    let actions = execution.response.action_batch.unwrap().actions;
    assert!(matches!(&actions[..], [action] if matches!(
        &action.payload, AgentActionPayload::Say { text, .. } if text == "Accepted replacement"
    )));

    // Project the controller reference events used by actor redispatch through
    // normal context assembly. The actor can withhold the rejected payload.
    let mut actor_context = AgentContext::new(vec![ContextBlock {
        source: ContextSourceKind::UserInstruction,
        placement: mez_agent::ContextPlacement::ConversationAppend,
        label: "user".into(),
        content: "Reply to the user".into(),
    }])
    .unwrap();
    for attempt in 1..=2 {
        actor_context
            .append_reference_event(
                ContextSourceKind::RuntimeHint,
                "MAAP repair scheduled",
                format!(
                    "[MAAP repair state]\nattempt={attempt}\nvalidation_error=provider MAAP output is malformed: actions[0].type is required\nprevious_response_excerpt:\n"
                ),
            )
            .unwrap();
    }
    let actor_execution = runner
        .run_turn_ref_with_allowed_actions(
            &mut AgentTurnLedger::new(false),
            turn(),
            &actor_context,
            Some(mez_agent::AllowedActionSet::say_only()),
            Some(mez_agent::ModelInteractionKind::MaapRepair),
            Default::default(),
        )
        .unwrap();
    assert_eq!(actor_execution.terminal_state, AgentTurnState::Completed);
    assert!(
        actor_execution.request.messages.iter().all(|message| {
            !message
                .content
                .starts_with("[MAAP missing-type correction]\n")
        }),
        "derived correction must not be retained in the execution request"
    );

    let requests = provider.transport.requests.borrow();
    assert_eq!(requests.len(), 6);
    for ((index, has_example), request) in [(1, false), (1, true), (0, false)]
        .into_iter()
        .zip(&requests[2..5])
    {
        let wire: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert!(
            wire["messages"].as_array().unwrap().iter().any(|message| {
                message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains(&settled_evidence))
            }),
            "repair must retain the settled action result"
        );
        let mut corrections = wire["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|message| message["content"].as_str())
            .filter_map(|content| content.strip_prefix("[Mezzanine context; not user-authored]\n"))
            .filter(|content| content.starts_with("[MAAP missing-type correction]\n"));
        let correction = corrections
            .next()
            .expect("the concrete correction must reach the provider");
        assert!(
            corrections.next().is_none(),
            "only the current correction may be sent"
        );
        assert!(correction.contains(&format!("Set `actions[{index}].type`")));
        assert_eq!(
            request.body.matches("example_batch=").count(),
            usize::from(has_example)
        );
        let example = correction
            .lines()
            .find_map(|line| line.strip_prefix("example_batch="));
        assert_eq!(example.is_some(), has_example, "{correction}");
        if let Some(example) = example {
            let example: serde_json::Value = serde_json::from_str(example).unwrap();
            let schema = &wire["response_format"]["json_schema"]["schema"];
            let say = schema["properties"]["actions"]["items"]["anyOf"]
                .as_array()
                .unwrap()
                .iter()
                .find(|branch| branch["properties"]["type"]["enum"][0] == "say")
                .unwrap();
            assert_eq!(example["actions"][0]["type"], "say");
            for (value, branch) in [(&example, schema), (&example["actions"][0], say)] {
                for name in branch["required"].as_array().unwrap() {
                    assert!(value.get(name.as_str().unwrap()).is_some(), "{name}");
                }
            }
        }
    }
    let actor_wire = &requests[5].body;
    assert!(actor_wire.contains("Set `actions[0].type`"));
    assert_eq!(actor_wire.matches("example_batch=").count(), 1);
    assert!(!actor_wire.contains("shell_command: summary, command"));
}

#[test]
/// Verifies generic OpenAI-compatible Chat Completions providers do not inherit
/// DeepSeek-only request fields or shim tool names.
///
/// The compatible adapter must expose the standard OpenAI-style function tool
/// surface so local OpenAI-compatible servers are not forced through DeepSeek's
/// thinking-mode, `reasoning_content`, or three-shim MAAP contract. This
/// regression sends a normal action request through the configured compatible
/// provider and checks both the outgoing request body and parsed tool-call
/// response.
fn openai_compatible_chat_completions_provider_uses_generic_tool_surface() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-generic-chat-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let mut request = assemble_model_request(
        &ModelProfile {
            provider: "local-openai-chat".to_string(),
            model: "local-chat-model".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: Some("high".to_string()),
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
            safety_tier: None,
        },
        &turn(),
        &AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".to_string(),
            content: "say hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    request.messages.push(ModelMessage {
        role: ModelMessageRole::Assistant,
        source: ContextSourceKind::TranscriptAssistant,
        placement: mez_agent::ContextPlacement::ConversationAppend,
        content: "PRIOR_ASSISTANT_MARKER".to_string(),
    });
    request.messages.push(ModelMessage {
        role: ModelMessageRole::Tool,
        source: ContextSourceKind::ActionResult,
        placement: mez_agent::ContextPlacement::ConversationAppend,
        content: "PRIOR_ACTION_RESULT_MARKER".to_string(),
    });
    request.interaction_kind = mez_agent::ModelInteractionKind::ActionExecution;
    request.allowed_actions =
        mez_agent::AllowedActionSet::for_capability(mez_agent::AgentCapability::RespondOnly);
    let arguments = serde_json::json!({
        "rationale": "generic compatible provider returned structured output",
        "actions": [
            {
                "type": "say",
                "status": "final",
                "content_type": "text/plain; charset=utf-8",
                "text": "hello"
            }
        ]
    })
    .to_string();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: serde_json::json!({
                "model": "local-chat-model",
                "choices": [
                    {
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [
                                {
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
                                        "arguments": arguments
                                    }
                                }
                            ]
                        }
                    }
                ],
                "usage": {
                    "prompt_tokens": 7,
                    "completion_tokens": 3,
                    "prompt_tokens_details": {
                        "cached_tokens": 2
                    }
                }
            })
            .to_string(),
        },
    };

    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "local-openai-chat",
        Some("http://localhost:1234/v1"),
        &std::collections::BTreeMap::new(),
        120_000,
        transport,
    )
    .unwrap()
    .with_stream(true);
    let response = provider.send_request(&request).unwrap();

    assert_eq!(response.provider, "local-openai-chat");
    assert_eq!(response.usage.input_tokens, 7);
    assert_eq!(response.usage.output_tokens, 3);
    assert_eq!(response.usage.cached_input_tokens, Some(2));
    assert_eq!(
        response.action_batch.unwrap().rationale,
        "generic compatible provider returned structured output"
    );
    let sent = provider.transport.requests.borrow();
    assert_eq!(sent[0].url, "http://localhost:1234/v1/chat/completions");
    assert_eq!(sent[0].headers.get("Authorization"), None);
    assert_eq!(
        sent[0].headers.get("Accept").map(String::as_str),
        Some("application/json")
    );
    let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
    assert_eq!(body["stream"], false);
    let body_text = sent[0].body.as_str();
    assert_eq!(body["tool_choice"], "required");
    assert_eq!(
        body["tools"][0]["function"]["name"],
        OPENAI_MAAP_FUNCTION_TOOL_NAME
    );
    let messages = body["messages"].as_array().unwrap();
    assert!(messages.iter().all(|message| {
        message["role"] != "tool"
            || message["tool_call_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
    }));
    let evidence = messages
        .iter()
        .filter(|message| {
            message["content"]
                .as_str()
                .is_some_and(|content| content.contains("PRIOR_ACTION_RESULT_MARKER"))
        })
        .collect::<Vec<_>>();
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0]["role"], "system");
    assert!(
        evidence[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("[Mezzanine context; not user-authored]\n")
    );
    assert_eq!(body["parallel_tool_calls"], false);
    assert!(body.get("thinking").is_none());
    assert!(body.get("reasoning_effort").is_none());
    assert!(!body_text.contains(DEEPSEEK_CAPABILITY_MAAP_FUNCTION_TOOL_NAME));
    assert!(!body_text.contains(DEEPSEEK_RESPOND_MAAP_FUNCTION_TOOL_NAME));
    assert!(!body_text.contains(DEEPSEEK_ACTIONS_MAAP_FUNCTION_TOOL_NAME));
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies a requested stream that negotiates unary transport returns a
/// validated batch even when the caller supplies an optional progress channel.
/// No synthetic preview may be emitted for the complete JSON response.
#[tokio::test]
async fn compatible_unary_completion_does_not_require_provider_progress() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-generic-chat-unary-progress-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let mut request = assemble_model_request(
        &ModelProfile {
            provider: "local-openai-chat".to_string(),
            model: "local-chat-model".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: Default::default(),
            safety_tier: None,
        },
        &turn(),
        &AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".to_string(),
            content: "say hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    request.interaction_kind = mez_agent::ModelInteractionKind::ActionExecution;
    request.allowed_actions =
        mez_agent::AllowedActionSet::for_capability(mez_agent::AgentCapability::RespondOnly);
    let arguments = serde_json::json!({
        "rationale": "complete unary answer",
        "actions": [{
            "type": "say",
            "status": "final",
            "content_type": "text/plain; charset=utf-8",
            "text": "hello"
        }]
    })
    .to_string();
    let transport = AsyncFakeProviderHttpTransport {
        requests: std::sync::Mutex::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: serde_json::json!({
                "model": "local-chat-model",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
                                "arguments": arguments
                            }
                        }]
                    }
                }]
            })
            .to_string(),
        },
    };
    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "local-openai-chat",
        Some("http://localhost:1234/v1"),
        &std::collections::BTreeMap::new(),
        120_000,
        transport,
    )
    .unwrap()
    .with_stream(true);
    assert!(!provider.streams_request(&request));
    let (sender, mut receiver) = tokio::sync::mpsc::channel(32);
    let response = provider
        .send_request_async_with_progress(&request, Some(sender))
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    let batch = response.action_batch.unwrap();
    assert_eq!(batch.rationale, "complete unary answer");
    assert!(matches!(
        &batch.actions[0].payload,
        AgentActionPayload::Say { text, .. } if text == "hello"
    ));
    let sent = provider.transport.requests.lock().unwrap();
    assert_eq!(
        sent[0].headers.get("Accept").map(String::as_str),
        Some("application/json")
    );
    let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
    assert_eq!(body["stream"], false);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
/// Verifies a generic compatible backend can explicitly opt in to standard
/// OpenAI Chat Completions SSE without changing the default unary behavior.
///
/// The streamed function name and arguments arrive in fragments and must only
/// become a validated MAAP batch after the terminal event has been observed.
async fn openai_compatible_chat_completions_provider_supports_opt_in_streaming() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-generic-chat-streaming-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let mut request = assemble_model_request(
        &ModelProfile {
            provider: "local-openai-chat".to_string(),
            model: "local-chat-model".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
            safety_tier: None,
        },
        &turn(),
        &AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".to_string(),
            content: "say hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    request.interaction_kind = mez_agent::ModelInteractionKind::ActionExecution;
    request.allowed_actions =
        mez_agent::AllowedActionSet::for_capability(mez_agent::AgentCapability::RespondOnly);
    let arguments = serde_json::json!({
        "rationale": "generic compatible streaming completed",
        "actions": [{
            "type": "say",
            "status": "final",
            "content_type": "text/plain; charset=utf-8",
            "text": "hello"
        }]
    })
    .to_string();
    let split = arguments.len() / 2;
    let stream_body = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "model": "local-chat-model",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "submit_maap_",
                        "arguments": &arguments[..split]
                    }
                }]},
                "finish_reason": null
            }]
        }),
        serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "function": {
                        "name": "action_batch",
                        "arguments": &arguments[split..]
                    }
                }]},
                "finish_reason": "tool_calls"
            }]
        }),
        serde_json::json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 13,
                "completion_tokens": 8,
                "prompt_tokens_details": {"cached_tokens": 3}
            }
        })
    );
    let transport = AsyncFakeProviderHttpTransport {
        requests: std::sync::Mutex::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: stream_body,
        },
    };
    let provider_options =
        std::collections::BTreeMap::from([("streaming".to_string(), "enabled".to_string())]);

    let provider = openai_compatible_provider_from_auth_store_with_provider_options(
        &auth_store,
        "local-openai-chat",
        Some("http://localhost:1234/v1"),
        &provider_options,
        120_000,
        transport,
    )
    .unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(32);
    let response = provider
        .send_request_async_with_progress(&request, Some(sender))
        .await
        .unwrap();
    let events = std::iter::from_fn(|| receiver.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        events.iter().any(|event| matches!(
            event,
            mez_agent::StreamingSayEvent::TextDelta { action_index: 0, text }
                if text.contains("hello")
        )),
        "events={events:?}"
    );

    assert_eq!(response.usage.input_tokens, 13);
    assert_eq!(response.usage.output_tokens, 8);
    assert_eq!(response.usage.cached_input_tokens, Some(3));
    assert_eq!(
        response.action_batch.unwrap().rationale,
        "generic compatible streaming completed"
    );
    let sent = provider.transport.requests.lock().unwrap();
    assert_eq!(
        sent[0].headers.get("Accept").map(String::as_str),
        Some("text/event-stream")
    );
    let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
    assert_eq!(body["stream"], true);
    assert!(body.get("stream_options").is_none());
    let _ = std::fs::remove_dir_all(root);
}
