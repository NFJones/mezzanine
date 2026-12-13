//! Openai Provider tests for catalog auth behavior.
//!
//! This bounded leaf owns the named behavioral scenarios.

use super::*;

#[test]
/// Verifies openai provider can be constructed from auth store secret reference.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
fn openai_provider_can_be_constructed_from_auth_store_secret_reference() {
    let root = std::env::temp_dir().join(format!("mez-agent-provider-auth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let credential_store = auth_store.file_credential_store("openai").unwrap();
    auth_store
        .login_openai_api_key("default", "sk-provider-test", &credential_store)
        .unwrap();
    let request = assemble_model_request(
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
            content: "hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: r#"{"model":"gpt-test","output_text":"ok"}"#.to_string(),
        },
    };

    let provider = openai_provider_from_auth_store_with_transport(&auth_store, transport).unwrap();
    let response = provider.send_request(&request).unwrap();

    assert_eq!(response.raw_text, "ok");
    let sent = provider.transport.requests.borrow();
    let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
    assert!(body.get("access_programs").is_none());
    assert_eq!(
        sent[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-provider-test")
    );
    let metadata = std::fs::read_to_string(auth_store.paths().auth_file()).unwrap();
    assert!(!metadata.contains("sk-provider-test"));
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies an explicitly shared auth profile supplies the credential while
/// the configured provider identity remains the provider-facing owner.
#[test]
fn openai_provider_uses_explicit_shared_auth_profile() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-auth-profile-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let reference = auth_store
        .write_file_secret("shared-auth", "sk-shared-profile")
        .unwrap();
    let mut metadata = AuthMetadata::new("shared-auth", "default");
    metadata.credential_store_ref = Some(reference);
    auth_store.write_metadata(&metadata).unwrap();
    let credential_source = AuthProfileCredentialSource::new(&auth_store, "shared-auth");
    let request = assemble_model_request(
        &ModelProfile {
            provider: "echo".to_string(),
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
            content: "hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: r#"{"model":"gpt-test","output_text":"ok"}"#.to_string(),
        },
    };

    let config = mez_config::parse_config_json_value(
        mez_config::ConfigFormat::Toml,
        r#"[providers.echo]
kind = "openai"
[providers.echo.access_support]
cyber = "daybreak_blue"
other = "custom"
[providers.second]
kind = "openai"
access_support = {}"#,
    )
    .unwrap();
    let echo =
        crate::runtime::runtime_provider_config_from_config("echo", &config["providers"]["echo"])
            .unwrap();
    let provider = openai_responses_provider_from_auth_store_with_provider_options(
        &credential_source,
        &echo.provider_id,
        None,
        &echo.options,
        &echo.access_support,
        120_000,
        transport,
    )
    .unwrap();
    let response = provider.send_request(&request).unwrap();

    assert_eq!(response.provider, "echo");
    let sent = provider.transport.requests.borrow();
    let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
    assert_eq!(
        body["access_programs"],
        serde_json::json!({"cyber":"daybreak_blue", "other":"custom"})
    );
    assert!(body.get("access_support").is_none());
    assert!(
        !sent[0]
            .headers
            .values()
            .any(|value| value.contains("daybreak_blue"))
    );
    assert_eq!(
        sent[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-shared-profile")
    );
    drop(sent);

    // Reusing the credential source must not share program selections.
    let second = crate::runtime::runtime_provider_config_from_config(
        "second",
        &config["providers"]["second"],
    )
    .unwrap();
    let provider = openai_responses_provider_from_auth_store_with_provider_options(
        &credential_source,
        &second.provider_id,
        None,
        &second.options,
        &second.access_support,
        120_000,
        provider.transport,
    )
    .unwrap();
    let mut request = request;
    request.provider = second.provider_id;
    provider.send_request(&request).unwrap();
    let sent = provider.transport.requests.borrow();
    let body: serde_json::Value = serde_json::from_str(&sent[1].body).unwrap();
    assert!(body.get("access_programs").is_none());
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies a named Responses provider retains its provider identity while a
/// shared auth profile supplies ChatGPT streaming credentials and account routing.
#[test]
fn openai_provider_uses_shared_chatgpt_auth_profile() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-chatgpt-profile-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let reference = auth_store
        .write_file_secret("shared-chatgpt", "chatgpt-shared-token")
        .unwrap();
    let mut metadata = AuthMetadata::new("shared-chatgpt", "default");
    metadata.credential_kind = AuthCredentialKind::ChatGpt;
    metadata.account_id = Some("acct_shared".to_string());
    metadata.credential_store_ref = Some(reference);
    auth_store.write_metadata(&metadata).unwrap();
    let credential_source = AuthProfileCredentialSource::new(&auth_store, "shared-chatgpt");
    let request = assemble_model_request(
        &ModelProfile {
            provider: "echo".to_string(),
            model: "gpt-5.6-sol".to_string(),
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
            content: "hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: format!(
                "event: response.output_item.done\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
                serde_json::json!({
                    "type": "response.output_item.done",
                    "item": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "ok"}]
                    }
                }),
                serde_json::json!({
                    "type": "response.completed",
                    "response": {"id": "resp_1", "model": "gpt-5.6-sol"}
                })
            ),
        },
    };

    let provider = openai_responses_provider_from_auth_store_with_provider_options(
        &credential_source,
        "echo",
        None,
        &std::collections::BTreeMap::new(),
        &std::collections::BTreeMap::from([("stream_test".into(), "selection".into())]),
        120_000,
        transport,
    )
    .unwrap();
    let response = provider.send_request(&request).unwrap();

    assert_eq!(response.provider, "echo");
    let sent = provider.transport.requests.borrow();
    assert_eq!(sent[0].url, CHATGPT_RESPONSES_ENDPOINT);
    let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
    assert_eq!(body["stream"], true);
    assert_eq!(body["access_programs"]["stream_test"], "selection");
    assert_eq!(
        sent[0]
            .headers
            .get(CHATGPT_ACCOUNT_ID_HEADER)
            .map(String::as_str),
        Some("acct_shared")
    );
    assert_eq!(
        sent[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer chatgpt-shared-token")
    );

    let _ = std::fs::remove_dir_all(root);
}

#[test]
/// Verifies that an API-key provider built from configuration expands
/// `base_url` before issuing requests. Without this regression coverage, a
/// configured value such as `https://api.openai.com/v1` can be treated as a
/// literal Responses endpoint, breaking normal requests while model listing
/// appears superficially valid.
fn openai_provider_from_auth_store_expands_configured_base_url() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-auth-base-url-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let credential_store = auth_store.file_credential_store("openai").unwrap();
    auth_store
        .login_openai_api_key("default", "sk-provider-test", &credential_store)
        .unwrap();
    let request = assemble_model_request(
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
            content: "hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: r#"{"model":"gpt-test","output_text":"ok"}"#.to_string(),
        },
    };

    let provider = openai_provider_from_auth_store_with_options(
        &auth_store,
        Some("https://api.openai.com/v1"),
        120_000,
        transport,
    )
    .unwrap();
    let response = provider.send_request(&request).unwrap();

    assert_eq!(response.raw_text, "ok");
    let sent = provider.transport.requests.borrow();
    assert_eq!(sent[0].url, OPENAI_RESPONSES_ENDPOINT);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
/// Verifies that a ChatGPT browser/device login is not treated as a direct API
/// key. ChatGPT credentials must go to the ChatGPT Codex backend and include
/// the account-id header that selects the authenticated account.
fn openai_provider_from_auth_store_routes_chatgpt_credentials_to_codex_backend() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-chatgpt-auth-{}",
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
                account_id: Some("acct_123".to_string()),
                organization_id: None,
                token_expires_at: Some("12345".to_string()),
            },
            &credential_store,
        )
        .unwrap();
    let request = assemble_model_request(
        &ModelProfile {
            provider: "openai".to_string(),
            model: "gpt-5.6-sol".to_string(),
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
            content: "hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: format!(
                "event: response.output_item.done\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
                serde_json::json!({
                    "type": "response.output_item.done",
                    "item": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "ok"}]
                    }
                }),
                serde_json::json!({
                    "type": "response.completed",
                    "response": {"id": "resp_1", "model": "gpt-test"}
                })
            ),
        },
    };

    let provider = openai_provider_from_auth_store_with_transport(&auth_store, transport).unwrap();
    let response = provider.send_request(&request).unwrap();
    let retry_response = provider.send_request(&request).unwrap();
    let mut separate_session_request = request.clone();
    separate_session_request.prompt_cache_session_id = Some("session-other".to_string());
    let separate_session_response = provider.send_request(&separate_session_request).unwrap();

    assert_eq!(response.raw_text, "ok");
    assert_eq!(retry_response.raw_text, "ok");
    assert_eq!(separate_session_response.raw_text, "ok");
    let sent = provider.transport.requests.borrow();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0].url, CHATGPT_RESPONSES_ENDPOINT);
    assert_eq!(
        sent[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer chatgpt-access-token")
    );
    assert_eq!(
        sent[0].headers.get("Accept").map(String::as_str),
        Some("text/event-stream")
    );
    assert_eq!(
        sent[0]
            .headers
            .get(CHATGPT_ACCOUNT_ID_HEADER)
            .map(String::as_str),
        Some("acct_123")
    );
    assert!(sent[0].headers.contains_key(CHATGPT_SESSION_ID_HEADER));
    assert!(
        sent[0]
            .headers
            .get(CHATGPT_SESSION_ID_HEADER)
            .is_some_and(|value| value.starts_with("mez-"))
    );
    assert_eq!(
        sent[0].headers.get(CHATGPT_SESSION_ID_HEADER),
        sent[1].headers.get(CHATGPT_SESSION_ID_HEADER)
    );
    assert_ne!(
        sent[0].headers.get(CHATGPT_SESSION_ID_HEADER),
        sent[2].headers.get(CHATGPT_SESSION_ID_HEADER)
    );
    let request_body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
    assert_eq!(request_body["stream"], true);
    assert!(request_body.get("prompt_cache_options").is_none());
    assert!(request_body.get("prompt_cache_key").is_some());
    let metadata = std::fs::read_to_string(auth_store.paths().auth_file()).unwrap();
    assert!(metadata.contains("credential_kind = \"chatgpt\""));
    assert!(!metadata.contains("chatgpt-access-token"));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
/// Verifies observed ChatGPT requests retain only the final wire shape and
/// digests of routing headers, never the credentials, prompt, or turn token.
async fn observed_chatgpt_provider_reports_redacted_final_wire_shape() {
    use sha2::{Digest, Sha256};

    let request = assemble_model_request(
        &ModelProfile {
            provider: "openai".to_string(),
            model: "gpt-test".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: Some("high".to_string()),
            latency_preference: Some("fast".to_string()),
            multimodal_required: false,
            provider_options: std::collections::BTreeMap::new(),
            safety_tier: None,
        },
        &turn(),
        &AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".to_string(),
            content: "PRIVATE_CHATGPT_PROMPT_MARKER".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    let response = |turn_state: Option<&str>| ProviderHttpResponse {
        status_code: 200,
        headers: turn_state
            .map(|value| {
                std::collections::BTreeMap::from([(
                    CHATGPT_TURN_STATE_HEADER.to_string(),
                    value.to_string(),
                )])
            })
            .unwrap_or_default(),
        body: r#"{"model":"gpt-test","output_text":"ok"}"#.to_string(),
    };
    let provider = OpenAiResponsesProvider::with_endpoint_headers_and_stream(
        "chatgpt-access-token",
        CHATGPT_RESPONSES_ENDPOINT,
        10,
        std::collections::BTreeMap::from([(
            CHATGPT_ACCOUNT_ID_HEADER.to_string(),
            "account-1".to_string(),
        )]),
        false,
        AsyncSequencedFakeProviderHttpTransport::new(vec![
            response(Some("PRIVATE_TURN_STATE")),
            response(None),
        ]),
    )
    .unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
    let observer = crate::integrations::agent::provider::ProviderWireRequestObserver::new(
        "conversation-chatgpt-wire",
        "%chatgpt-wire",
        sender,
    );
    let observed = crate::integrations::agent::provider::ObservedAsyncModelProvider::new(
        &provider,
        &observer,
        crate::integrations::agent::provider::ProviderRequestPurpose::Execution,
    );

    observed.send_request_async(&request).await.unwrap();
    let first = receiver.recv().await.unwrap();
    observed.send_request_async(&request).await.unwrap();
    let second = receiver.recv().await.unwrap();

    assert!(first.elapsed_ms.is_some());
    assert!(second.elapsed_ms.is_some());
    let first_wire = first.final_wire_diagnostics.unwrap();
    let second_wire = second.final_wire_diagnostics.unwrap();
    assert!(!first_wire.prompt_cache_options_present);
    assert_eq!(first_wire.input_items, Some(1));
    assert_eq!(first_wire.body_sha256.len(), 64);
    assert_eq!(
        first_wire.requested_reasoning_effort.as_deref(),
        Some("high")
    );
    assert_eq!(
        first_wire.requested_service_tier.as_deref(),
        Some("priority")
    );
    assert_eq!(
        first_wire
            .chatgpt_session_id_sha256
            .as_deref()
            .map(str::len),
        Some(64)
    );
    assert_eq!(first_wire.chatgpt_turn_state_sha256, None);
    assert_eq!(
        second_wire
            .chatgpt_turn_state_sha256
            .as_deref()
            .map(str::len),
        Some(64)
    );
    let sent = provider.transport.requests.lock().unwrap();
    let sha256_hex = |value: &str| {
        Sha256::digest(value.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    for (wire, request) in [&first_wire, &second_wire].into_iter().zip(sent.iter()) {
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        let input = serde_json::to_string(&body["input"]).unwrap();
        assert_eq!(wire.body_bytes, request.body.len());
        assert_eq!(wire.body_sha256, sha256_hex(&request.body));
        assert_eq!(wire.input_bytes, Some(input.len()));
        assert_eq!(wire.input_items, body["input"].as_array().map(Vec::len));
        assert_eq!(
            wire.input_sha256.as_deref(),
            Some(sha256_hex(&input).as_str())
        );
        assert_eq!(
            wire.chatgpt_session_id_sha256.as_deref(),
            request
                .headers
                .get(CHATGPT_SESSION_ID_HEADER)
                .map(|value| sha256_hex(value))
                .as_deref()
        );
        assert_eq!(
            wire.chatgpt_turn_state_sha256.as_deref(),
            request
                .headers
                .get(CHATGPT_TURN_STATE_HEADER)
                .map(|value| sha256_hex(value))
                .as_deref()
        );
    }
    let rendered = format!("{first_wire:?} {second_wire:?}");
    assert!(!rendered.contains("chatgpt-access-token"));
    assert!(!rendered.contains("account-1"));
    assert!(!rendered.contains("PRIVATE_CHATGPT_PROMPT_MARKER"));
    assert!(!rendered.contains("PRIVATE_TURN_STATE"));
}

#[tokio::test]
/// Verifies a completed 2xx Responses reply keeps redacted routing metadata
/// when downstream response parsing rejects its malformed body.
async fn observed_openai_provider_retains_response_metadata_after_parse_failure() {
    let request = assemble_model_request(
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
            content: "parse failure diagnostics".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    let provider = OpenAiResponsesProvider::with_endpoint_headers_and_stream(
        "chatgpt-access-token",
        CHATGPT_RESPONSES_ENDPOINT,
        10,
        std::collections::BTreeMap::from([(
            CHATGPT_ACCOUNT_ID_HEADER.to_string(),
            "account-1".to_string(),
        )]),
        false,
        AsyncSequencedFakeProviderHttpTransport::new(vec![ProviderHttpResponse {
            status_code: 200,
            headers: std::collections::BTreeMap::from([
                ("x-request-id".to_string(), "PRIVATE_REQUEST_ID".to_string()),
                (
                    CHATGPT_TURN_STATE_HEADER.to_string(),
                    "PRIVATE_TURN_STATE".to_string(),
                ),
            ]),
            body: r#"{"id":"PRIVATE_RESPONSE_ID","service_tier":"priority"}"#.to_string(),
        }]),
    )
    .unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    let observer = crate::integrations::agent::provider::ProviderWireRequestObserver::new(
        "conversation-parse-failure",
        "%parse-failure",
        sender,
    );
    let observed = crate::integrations::agent::provider::ObservedAsyncModelProvider::new(
        &provider,
        &observer,
        crate::integrations::agent::provider::ProviderRequestPurpose::Execution,
    );

    assert!(observed.send_request_async(&request).await.is_err());
    let observation = receiver.recv().await.unwrap();
    let diagnostics = observation.response_diagnostics.unwrap();
    assert_eq!(
        diagnostics.effective_service_tier.as_deref(),
        Some("priority")
    );
    assert_eq!(
        diagnostics.response_id_sha256.as_deref().map(str::len),
        Some(64)
    );
    assert_eq!(
        diagnostics
            .server_request_id_sha256
            .as_deref()
            .map(str::len),
        Some(64)
    );
    assert_eq!(
        diagnostics
            .chatgpt_turn_state_sha256
            .as_deref()
            .map(str::len),
        Some(64)
    );
    let rendered = format!("{diagnostics:?}");
    assert!(!rendered.contains("PRIVATE_RESPONSE_ID"));
    assert!(!rendered.contains("PRIVATE_REQUEST_ID"));
    assert!(!rendered.contains("PRIVATE_TURN_STATE"));
}

#[test]
/// Verifies ChatGPT turn routing state is captured once, replayed for retries,
/// and cleared when the logical turn changes.
fn openai_provider_replays_chatgpt_turn_state_only_within_its_turn() {
    let request = assemble_model_request(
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
            content: "hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    let response = |token: Option<&str>| ProviderHttpResponse {
        status_code: 200,
        headers: token
            .map(|token| {
                std::collections::BTreeMap::from([(
                    CHATGPT_TURN_STATE_HEADER.to_string(),
                    token.to_string(),
                )])
            })
            .unwrap_or_default(),
        body: format!(
            "event: response.output_item.done\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
            serde_json::json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "ok"}]
                }
            }),
            serde_json::json!({
                "type": "response.completed",
                "response": {"id": "resp_1", "model": "gpt-test"}
            })
        ),
    };
    let transport = SequencedFakeProviderHttpTransport::new(vec![
        response(Some("turn-state-first")),
        response(Some("turn-state-replacement")),
        response(None),
        response(None),
    ]);
    let provider = OpenAiResponsesProvider::with_endpoint_headers_and_stream(
        "chatgpt-access-token",
        CHATGPT_RESPONSES_ENDPOINT,
        10,
        std::collections::BTreeMap::from([(
            CHATGPT_ACCOUNT_ID_HEADER.to_string(),
            "account-1".to_string(),
        )]),
        true,
        transport,
    )
    .unwrap();

    provider.send_request(&request).unwrap();
    provider.send_request(&request).unwrap();
    provider.send_request(&request).unwrap();
    let mut next_turn = request.clone();
    next_turn.turn_id = "turn-2".to_string();
    provider.send_request(&next_turn).unwrap();

    let sent = provider.transport.requests.borrow();
    assert!(!sent[0].headers.contains_key(CHATGPT_TURN_STATE_HEADER));
    assert_eq!(
        sent[1]
            .headers
            .get(CHATGPT_TURN_STATE_HEADER)
            .map(String::as_str),
        Some("turn-state-first")
    );
    assert_eq!(
        sent[2]
            .headers
            .get(CHATGPT_TURN_STATE_HEADER)
            .map(String::as_str),
        Some("turn-state-first")
    );
    assert!(!sent[3].headers.contains_key(CHATGPT_TURN_STATE_HEADER));
}

#[test]
/// Verifies a reconstructed ChatGPT provider replays the opaque routing token
/// retained by the runtime-owned state for the same logical turn.
fn openai_provider_replays_chatgpt_turn_state_across_reconstruction() {
    let request = assemble_model_request(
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
            content: "hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    let headers = std::collections::BTreeMap::from([(
        CHATGPT_ACCOUNT_ID_HEADER.to_string(),
        "account-1".to_string(),
    )]);
    let state = OpenAiChatGptTurnState::default();
    let response = |turn_state: Option<&str>| ProviderHttpResponse {
        status_code: 200,
        headers: turn_state
            .map(|value| {
                std::collections::BTreeMap::from([(
                    CHATGPT_TURN_STATE_HEADER.to_string(),
                    value.to_string(),
                )])
            })
            .unwrap_or_default(),
        body: r#"{"model":"gpt-test","output_text":"ok"}"#.to_string(),
    };
    let first = OpenAiResponsesProvider::with_endpoint_headers_and_stream(
        "chatgpt-access-token",
        CHATGPT_RESPONSES_ENDPOINT,
        10,
        headers.clone(),
        false,
        FakeProviderHttpTransport {
            requests: RefCell::new(Vec::new()),
            response: ProviderHttpResponse {
                status_code: 200,
                headers: std::collections::BTreeMap::from([(
                    CHATGPT_TURN_STATE_HEADER.to_string(),
                    "turn-state-first".to_string(),
                )]),
                body: "malformed Responses body".to_string(),
            },
        },
    )
    .unwrap()
    .with_chatgpt_turn_state(state.clone());
    assert!(first.send_request(&request).is_err());
    let second = OpenAiResponsesProvider::with_endpoint_headers_and_stream(
        "chatgpt-access-token",
        CHATGPT_RESPONSES_ENDPOINT,
        10,
        headers,
        false,
        FakeProviderHttpTransport {
            requests: RefCell::new(Vec::new()),
            response: response(None),
        },
    )
    .unwrap()
    .with_chatgpt_turn_state(state.clone());

    second.send_request(&request).unwrap();

    let third = OpenAiResponsesProvider::with_endpoint_headers_and_stream(
        "chatgpt-access-token",
        CHATGPT_RESPONSES_ENDPOINT,
        10,
        std::collections::BTreeMap::from([(
            CHATGPT_ACCOUNT_ID_HEADER.to_string(),
            "account-2".to_string(),
        )]),
        false,
        FakeProviderHttpTransport {
            requests: RefCell::new(Vec::new()),
            response: response(None),
        },
    )
    .unwrap()
    .with_chatgpt_turn_state(state);
    third.send_request(&request).unwrap();

    let sent = second.transport.requests.borrow();
    assert_eq!(
        sent[0]
            .headers
            .get(CHATGPT_TURN_STATE_HEADER)
            .map(String::as_str),
        Some("turn-state-first")
    );
    assert!(
        !third.transport.requests.borrow()[0]
            .headers
            .contains_key(CHATGPT_TURN_STATE_HEADER)
    );
}

#[tokio::test]
/// Verifies that `AsyncModelProvider::list_models_async` issues an authenticated
/// GET request and normalizes the response into a model catalog with any
/// provider-reported quota usage. This is the provider-backed path consumed by
/// the agent `/model list` runtime command.
async fn openai_provider_lists_models_through_authenticated_catalog_request() {
    let transport = AsyncFakeProviderHttpTransport {
        requests: std::sync::Mutex::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: std::collections::BTreeMap::from([
                ("x-ratelimit-limit-requests".to_string(), "40".to_string()),
                (
                    "x-ratelimit-remaining-requests".to_string(),
                    "30".to_string(),
                ),
            ]),
            body: r#"{"data":[{"id":"gpt-5.5"}]}"#.to_string(),
        },
    };
    let provider = OpenAiResponsesProvider::new("sk-model-list", transport).unwrap();

    let catalog = provider.list_models_async().await.unwrap();

    assert_eq!(catalog.provider, "openai");
    assert_eq!(catalog.source, "provider");
    assert_eq!(catalog.models[0].id, "gpt-5.5");
    assert!(catalog.reasoning_levels.is_empty());
    assert_eq!(catalog.models[0].reasoning_levels, None);
    assert_eq!(catalog.quota_usage.len(), 1);
    assert_eq!(catalog.quota_usage[0].name, "requests");
    assert_eq!(catalog.quota_usage[0].used_percent_display(), "25.00%");
    let sent = provider.transport.requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, "GET");
    assert_eq!(sent[0].url, OPENAI_MODELS_ENDPOINT);
    assert_eq!(
        sent[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-model-list")
    );
}

#[test]
/// Verifies that OpenAI model catalog requests include the documented
/// organization and project routing headers when configured. Multi-org and
/// project-scoped API keys depend on these headers for accurate model access,
/// usage accounting, and provider-reported rate-limit measurements.
fn openai_provider_model_catalog_uses_documented_accounting_headers() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-openai-routing-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let credential_store = auth_store.file_credential_store("openai").unwrap();
    auth_store
        .login_openai_api_key("default", "sk-routed", &credential_store)
        .unwrap();
    let mut provider_options = std::collections::BTreeMap::new();
    provider_options.insert("organization_id".to_string(), "org_configured".to_string());
    provider_options.insert("project_id".to_string(), "proj_configured".to_string());
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: r#"{"object":"list","data":[{"id":"gpt-routed","object":"model","created":1686935002,"owned_by":"openai"}]}"#
                .to_string(),
        },
    };
    let provider = openai_responses_provider_from_auth_store_with_provider_options(
        &auth_store,
        "openai",
        Some("https://api.openai.com/v1"),
        &provider_options,
        &std::collections::BTreeMap::from([("test".into(), "post_only".into())]),
        120_000,
        transport,
    )
    .unwrap();

    let catalog = provider.list_models().unwrap();

    assert_eq!(catalog.models[0].id, "gpt-routed");
    let sent = provider.transport.requests.borrow();
    assert_eq!(sent[0].url, OPENAI_MODELS_ENDPOINT);
    assert!(sent[0].body.is_empty());
    assert!(
        !sent[0]
            .headers
            .values()
            .any(|value| value.contains("post_only"))
    );
    assert_eq!(
        sent[0]
            .headers
            .get("OpenAI-Organization")
            .map(String::as_str),
        Some("org_configured")
    );
    assert_eq!(
        sent[0].headers.get("OpenAI-Project").map(String::as_str),
        Some("proj_configured")
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
/// Verifies OpenAI rate-limit headers are normalized into stable percentage
/// measurements even when numeric header values contain common visual
/// separators. Provider headers are the documented live rate-limit source for
/// ordinary API-key requests.
fn openai_rate_limit_headers_allow_grouped_numeric_values() {
    let quotas = provider_quota_usage_from_headers(&std::collections::BTreeMap::from([
        (
            "X-RateLimit-Limit-Requests".to_string(),
            "1,000".to_string(),
        ),
        (
            "X-RateLimit-Remaining-Requests".to_string(),
            "750".to_string(),
        ),
        ("X-RateLimit-Reset-Requests".to_string(), "1s".to_string()),
    ]));

    assert_eq!(quotas.len(), 1);
    assert_eq!(quotas[0].name, "requests");
    assert_eq!(quotas[0].limit, 1000);
    assert_eq!(quotas[0].remaining, 750);
    assert_eq!(quotas[0].used_percent_display(), "25.00%");
    assert_eq!(quotas[0].reset.as_deref(), Some("1s"));
}

#[test]
/// Verifies configured OpenAI Responses-compatible providers can run without
/// stored auth metadata.
///
/// Local API servers such as LM Studio commonly accept unauthenticated
/// OpenAI-compatible requests. Missing metadata must therefore build a provider
/// that omits `Authorization` instead of failing before the HTTP request.
fn openai_responses_compatible_provider_omits_auth_when_metadata_is_absent() {
    let root = std::env::temp_dir().join(format!(
        "mez-agent-provider-no-auth-responses-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let request = assemble_model_request(
        &ModelProfile {
            provider: "lmstudio".to_string(),
            model: "local-model".to_string(),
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
            content: "hello".to_string(),
        }])
        .unwrap(),
    )
    .unwrap();
    let transport = FakeProviderHttpTransport {
        requests: RefCell::new(Vec::new()),
        response: ProviderHttpResponse {
            status_code: 200,
            headers: Default::default(),
            body: r#"{"model":"local-model","output_text":"ok"}"#.to_string(),
        },
    };

    let provider = openai_responses_provider_from_auth_store_with_provider_options(
        &auth_store,
        "lmstudio",
        Some("http://localhost:1234/v1"),
        &std::collections::BTreeMap::new(),
        &std::collections::BTreeMap::new(),
        120_000,
        transport,
    )
    .unwrap();
    let response = provider.send_request(&request).unwrap();

    assert_eq!(response.provider, "lmstudio");
    assert_eq!(response.raw_text, "ok");
    let sent = provider.transport.requests.borrow();
    assert_eq!(sent[0].url, "http://localhost:1234/v1/responses");
    assert_eq!(sent[0].headers.get("Authorization"), None);
    let _ = std::fs::remove_dir_all(root);
}

/// Exercises an unauthenticated Responses backend that accepts a string tool
/// choice but still returns native MAAP function calls.
#[test]
fn openai_responses_compatible_provider_sends_required_tool_choice() {
    let root = std::env::temp_dir().join(format!(
        "mez-responses-required-tool-choice-{}",
        std::process::id()
    ));
    assert!(!root.exists());
    let auth_store = AuthStore::new(crate::security::auth::AuthPaths::under_config_root(&root));
    let mut profile = ModelProfile {
        provider: "lmstudio".to_string(),
        model: "local-model".to_string(),
        model_capabilities: Default::default(),
        reasoning_profile: None,
        latency_preference: None,
        multimodal_required: false,
        provider_options: Default::default(),
        safety_tier: None,
    };
    let turn = turn();
    let context = AgentContext::new(vec![ContextBlock {
        source: ContextSourceKind::UserInstruction,
        placement: mez_agent::ContextPlacement::ConversationAppend,
        label: "user".to_string(),
        content: "hello".to_string(),
    }])
    .unwrap();
    let assemble = |profile: &ModelProfile| {
        crate::integrations::agent::context::assemble_model_request(
            profile,
            mez_agent::ProviderApiCompatibility::OpenAiResponses,
            &turn,
            &context,
        )
    };
    let named = assemble(&profile).unwrap();
    profile
        .provider_options
        .insert("tool_choice".into(), "auto".into());
    assert!(
        assemble(&profile)
            .unwrap_err()
            .to_string()
            .contains("must be named or required")
    );
    profile
        .provider_options
        .insert("tool_choice".into(), "required".into());
    let request = assemble(&profile).unwrap();
    let arguments = serde_json::json!({
        "rationale": "Answer the greeting",
        "objective": null,
        "actions": [{"type":"say", "status":"final", "content_type":"text/plain; charset=utf-8", "text":"Hello"}]
    });
    let provider = openai_responses_provider_from_auth_store_with_provider_options(
        &auth_store,
        "lmstudio",
        Some("http://localhost:1234/v1"),
        &profile.provider_options,
        &std::collections::BTreeMap::new(),
        120_000,
        FakeProviderHttpTransport {
            requests: RefCell::new(Vec::new()),
            response: ProviderHttpResponse {
                status_code: 200,
                headers: Default::default(),
                body: serde_json::json!({"model":"local-model", "output":[{
                    "type":"function_call", "id":"fc_1", "call_id":"call_1",
                    "name":"submit_maap_action_batch", "arguments":arguments.to_string()
                }]})
                .to_string(),
            },
        },
    )
    .unwrap();

    assert!(
        provider
            .send_request(&request)
            .unwrap()
            .action_batch
            .is_some()
    );
    let sent = provider.transport.requests.borrow();
    assert_eq!(sent[0].url, "http://localhost:1234/v1/responses");
    let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
    let default: serde_json::Value =
        serde_json::from_str(&mez_agent::openai_responses_request_body(&named).unwrap()).unwrap();
    assert_eq!(default["tool_choice"]["name"], "submit_maap_action_batch");
    assert_eq!(body["tool_choice"], "required");
    assert_eq!(body["tools"], default["tools"]);
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    let diagnostics = mez_agent::openai_prompt_cache_diagnostics_for_request(&request).unwrap();
    assert_eq!(
        diagnostics.tool_choice_bytes,
        body["tool_choice"].to_string().len()
    );
    assert!(!root.exists());
}

#[test]
/// Verifies that configured OpenAI provider URLs are interpreted as API base
/// URLs, not as literal request endpoints. This protects the config contract:
/// `https://api.openai.com/v1` must drive model requests through `/models` and
/// normal generation requests through `/responses`.
fn openai_responses_endpoint_derives_from_configured_base_url() {
    assert_eq!(
        openai_responses_endpoint_for_base_url("https://api.openai.com/v1").unwrap(),
        OPENAI_RESPONSES_ENDPOINT
    );
    assert_eq!(
        openai_responses_endpoint_for_base_url("https://api.openai.com/v1/").unwrap(),
        OPENAI_RESPONSES_ENDPOINT
    );
    assert_eq!(
        openai_responses_endpoint_for_base_url(OPENAI_RESPONSES_ENDPOINT).unwrap(),
        OPENAI_RESPONSES_ENDPOINT
    );
    assert_eq!(
        openai_responses_endpoint_for_base_url(OPENAI_MODELS_ENDPOINT).unwrap(),
        OPENAI_RESPONSES_ENDPOINT
    );
}
