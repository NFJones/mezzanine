//! Runtime tests for agent commands behavior.

use super::*;

/// Verifies recent message-log entries render as escaped Markdown table rows in
/// newest-first order.
///
/// The pager owns table layout and width adaptation. The command formatter must
/// preserve event ordering and prevent payload delimiters from creating extra
/// cells before the Markdown body reaches that renderer.
#[test]
fn runtime_show_messages_renders_ordered_escaped_table_rows() {
    let mut service = test_runtime_service_with_size(Size::new(48, 24).unwrap());
    service
        .append_runtime_diagnostic_event("older | diagnostic".to_string())
        .unwrap();
    service
        .append_runtime_diagnostic_event("newer diagnostic".to_string())
        .unwrap();

    let body = super::commands_support::runtime_show_messages_display(&service);

    assert!(
        body.starts_with("| kind | id | time | details |\n| --- | --- | --- | --- |"),
        "{body}"
    );
    assert!(
        body.contains("older \\| diagnostic"),
        "message table cells must escape delimiters: {body}"
    );
    assert!(
        body.find("newer diagnostic").unwrap() < body.find("older \\| diagnostic").unwrap(),
        "events must remain newest-first: {body}"
    );
}

/// Verifies runtime-wide metrics preserve provider token counters per model.
///
/// Aggregate token counts remain available for operational totals, but the
/// metrics display must also expose provider/model buckets so cost-oriented
/// readers do not have to infer mixed-model usage from one combined counter.
#[test]
fn runtime_show_metrics_reports_provider_tokens_by_model() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .integration
        .runtime_metrics_mut()
        .record_provider_token_usage(
            mez_agent::ModelTokenUsage {
                input_tokens: 120,
                output_tokens: 34,
                reasoning_tokens: 9,
                cached_input_tokens: Some(80),
                cache_write_input_tokens: Some(16),
            },
            mez_agent::ModelTokenUsage {
                input_tokens: 120,
                output_tokens: 34,
                reasoning_tokens: 9,
                cached_input_tokens: Some(80),
                cache_write_input_tokens: Some(16),
            },
            &mez_agent::ModelTokenUsageKey::new("openai", "gpt-fast"),
        );
    service
        .integration
        .runtime_metrics_mut()
        .record_provider_token_usage(
            mez_agent::ModelTokenUsage {
                input_tokens: 200,
                output_tokens: 50,
                reasoning_tokens: 20,
                cached_input_tokens: Some(100),
                cache_write_input_tokens: None,
            },
            mez_agent::ModelTokenUsage {
                input_tokens: 200,
                output_tokens: 50,
                reasoning_tokens: 20,
                cached_input_tokens: Some(100),
                cache_write_input_tokens: None,
            },
            &mez_agent::ModelTokenUsageKey::new("deepseek", "deepseek-chat"),
        );
    let mut request = runtime_model_request_fixture("turn-output-budget");
    request.max_output_tokens = Some(16_384);
    request.interaction_kind = mez_agent::ModelInteractionKind::OutputLimitRetry;
    service
        .integration
        .runtime_metrics_mut()
        .record_provider_wire_request_observation(
            &crate::integrations::agent::provider::ProviderWireRequestObservation {
                request_id: "wire-output-budget".to_string(),
                claim_generation: None,
                attempt_index: 1,
                retry_reason: None,
                conversation_id: "conversation-output-budget".to_string(),
                turn_id: request.turn_id.clone(),
                agent_id: request.agent_id.clone(),
                pane_id: "%1".to_string(),
                provider: request.provider.clone(),
                cache_namespace: request.provider.clone(),
                model: request.model.clone(),
                prompt_cache_lineage_id: request.prompt_cache_lineage_id.clone(),
                interaction_kind: request.interaction_kind.as_str().to_string(),
                allowed_actions: request.allowed_actions.action_type_names().join(","),
                schema_digest: mez_agent::provider_neutral_schema_digest(&request.allowed_actions),
                max_output_tokens: request.max_output_tokens,
                output_limit_retry_override_tokens: request.max_output_tokens,
                continuity_warning: None,
                purpose: crate::integrations::agent::provider::ProviderRequestPurpose::Execution,
                message_count: request.messages.len(),
                message_bytes: request
                    .messages
                    .iter()
                    .map(|message| message.content.len())
                    .sum(),
                mcp_directory_bytes: 0,
                mcp_search_result_bytes: 0,
                mcp_retrieved_contract_bytes: 0,
                mcp_action_result_bytes: 0,
                action_result_bytes: 0,
                final_wire_diagnostics: None,
                response_diagnostics: None,
                action_type_diagnostic: None,
                openai_diagnostics: None,
                diagnostics_failed: false,
                usage: None,
                usage_presence: None,
                succeeded: true,
                failure_kind: None,
                elapsed_ms: None,
            },
        );

    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"show-metrics","method":"terminal/command","params":{"idempotency_key":"show-metrics","input":"show-metrics"}}"#,
        &primary,
    );

    assert!(
        response.contains("provider_input_tokens = 320"),
        "{response}"
    );
    assert!(
        response.contains(
            "last_provider_output_token_budget_source = temporary_output_limit_retry_override"
        ),
        "{response}"
    );
    assert!(
        response.contains("last_provider_output_token_budget_tokens = 16384"),
        "{response}"
    );
    assert!(
        response.contains("last_provider_output_limit_retry_override_tokens = 16384"),
        "{response}"
    );
    assert!(
        response.contains("last_provider_input_tokens = 200"),
        "{response}"
    );
    assert!(
        response.contains("last_provider_cached_input_tokens = 100"),
        "{response}"
    );
    assert!(
        response.contains("last_provider_cached_input_hit_ratio = 50.00%"),
        "{response}"
    );
    assert!(
        response.contains(
            "provider_cached_input_hit_ratio_basis_points: observations=2 min=5625 max=6667 average=6146.00"
        ),
        "{response}"
    );
    assert!(
        response.contains("[runtime provider tokens by model]"),
        "{response}"
    );
    assert!(
        response.contains(
            "provider_model_tokens[gpt-fast via openai] = provider=openai model=gpt-fast input=40 cached_input=80 cache_write_input=16 output=34 reasoning=9 cumulative_cache_hit=66.67% total=154"
        ),
        "{response}"
    );
    assert!(
        response.contains(
            "provider_model_tokens[deepseek-chat via deepseek] = provider=deepseek model=deepseek-chat input=100 cached_input=100 cache_write_input=unknown output=50 reasoning=20 cumulative_cache_hit=50.00% total=250"
        ),
        "{response}"
    );
}

/// Verifies operator metrics expose only aggregate Iroh transport diagnostics.
#[test]
fn runtime_show_metrics_reports_privacy_safe_iroh_diagnostics() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let body = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"show-iroh-metrics","method":"terminal/command","params":{"idempotency_key":"show-iroh-metrics","input":"show-metrics"}}"#,
        &primary,
    );

    for expected in [
        "[iroh transport]",
        "listener_active = false",
        "active_connections = 0",
        "connections_accepted = 0",
        "connections_rejected = 0",
        "setup_latency_average_millis = 0",
        "last_connection_path = unknown",
        "[x11 forwarding]",
        "service_unavailable = false",
        "worker_failures = 0",
        "listener_failures = 0",
        "route_active = false",
        "authority_repair_pending = false",
        "active_streams = 0",
        "authority_publication_failures = 0",
        "streams_cancelled = 0",
        "streams_failed = 0",
        "last_failure_stage = none",
    ] {
        assert!(body.contains(expected), "missing {expected:?} in {body}");
    }
    for forbidden in [
        "endpoint_id",
        "endpoint_addr",
        "invitation",
        "credential",
        "peer_address",
    ] {
        assert!(
            !body.contains(forbidden),
            "unexpected {forbidden:?} in {body}"
        );
    }
}

/// Verifies `show-iroh-status` renders only the invoking client's redacted
/// selected-path measurements and reports local clients as unavailable.
#[test]
fn runtime_show_iroh_status_reports_connection_quality_without_topology() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();

    let unavailable = super::commands_support::runtime_show_iroh_status_display(&service, &primary);
    assert!(
        unavailable.contains("| State | unavailable |"),
        "{unavailable}"
    );
    assert!(
        unavailable.contains("| Quality | unknown |"),
        "{unavailable}"
    );
    assert!(
        unavailable.contains("| Codec | unavailable |"),
        "{unavailable}"
    );
    assert!(
        unavailable.contains("| Compression | unavailable |"),
        "{unavailable}"
    );
    assert!(
        unavailable.contains("| Render updates | unavailable |"),
        "{unavailable}"
    );

    let diagnostics = crate::runtime::RuntimeIrohDiagnostics::default();
    diagnostics.set_connection_quality_for_test(
        &primary,
        crate::runtime::RuntimeIrohConnectionQualitySnapshot::test_fixture("direct"),
    );
    service
        .integration
        .set_remote_iroh_diagnostics(Some(diagnostics));
    let body = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"show-iroh-status","method":"terminal/command","params":{"idempotency_key":"show-iroh-status","input":"show-iroh-status"}}"#,
        &primary,
    );

    for expected in [
        "# Iroh connection",
        "| Metric | Value | Detail |",
        "| State | connected |",
        "| Path | direct |",
        "| RTT | 42.0 ms | average 45.0 ms; jitter 6.0 ms |",
        "| Traffic | ↓ 3.2 KiB/s · ↑ 1.1 KiB/s |",
        "| Codec | zstd | negotiated application-frame codec |",
        "| Compression | 2.00× · 512 B saved |",
        "frames compressed 2 · identity 1",
        "| Render updates | snapshots 1 · deltas 1 · changed rows 25 |",
        "selected wire 176 B · decoded 608 B · snapshot candidates 1.0 KiB",
        "coalesced 4 · suppressed 1 · snapshot fallbacks 1",
        "max ready depth 5; write wait 250 µs total · 250 µs max",
        "| Loss | 0 packets |",
        "| Congestion | 0 events | cwnd 64.0 KiB; MTU 1200 |",
        "| Quality | good |",
    ] {
        assert!(body.contains(expected), "missing {expected:?} in {body}");
    }
    for forbidden in [
        "endpoint_id",
        "endpoint_addr",
        "relay_url",
        "credential",
        "peer_address",
    ] {
        assert!(
            !body.contains(forbidden),
            "unexpected {forbidden:?} in {body}"
        );
    }
}

/// Verifies a connection that has not yet carried a complete frame reports an
/// insufficient compression sample without inferring efficacy from transport data.
#[test]
fn runtime_show_iroh_status_labels_empty_connection_compression_sample() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let diagnostics = crate::runtime::RuntimeIrohDiagnostics::default();
    let mut snapshot = crate::runtime::RuntimeIrohConnectionQualitySnapshot::test_fixture("relay");
    snapshot.compression_codec = crate::runtime::RuntimeIrohCompressionCodec::Lz4;
    snapshot.compression_wire_bytes = 0;
    snapshot.compression_decoded_bytes = 0;
    snapshot.compression_compressed_frames = 0;
    snapshot.compression_identity_frames = 0;
    diagnostics.set_connection_quality_for_test(&primary, snapshot);
    service
        .integration
        .set_remote_iroh_diagnostics(Some(diagnostics));

    let body = super::commands_support::runtime_show_iroh_status_display(&service, &primary);

    assert!(body.contains("| Codec | lz4 |"), "{body}");
    assert!(
        body.contains("| Compression | insufficient sample |"),
        "{body}"
    );
    assert!(body.contains("| Quality | good |"), "{body}");
}

/// Verifies identity-envelope overhead is rendered as expansion while route
/// quality remains based solely on transport measurements.
#[test]
fn runtime_show_iroh_status_reports_expansion_without_changing_quality() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let diagnostics = crate::runtime::RuntimeIrohDiagnostics::default();
    let mut snapshot = crate::runtime::RuntimeIrohConnectionQualitySnapshot::test_fixture("direct");
    snapshot.compression_codec = crate::runtime::RuntimeIrohCompressionCodec::Lz4;
    snapshot.compression_wire_bytes = 162;
    snapshot.compression_decoded_bytes = 146;
    snapshot.compression_compressed_frames = 0;
    snapshot.compression_identity_frames = 1;
    diagnostics.set_connection_quality_for_test(&primary, snapshot);
    service
        .integration
        .set_remote_iroh_diagnostics(Some(diagnostics));

    let body = super::commands_support::runtime_show_iroh_status_display(&service, &primary);

    assert!(
        body.contains("| Compression | 0.90× · 16 B expansion |"),
        "{body}"
    );
    assert!(body.contains("| Quality | good |"), "{body}");
}

/// Verifies `/plan` changes only the issuing pane, supports idempotent modes,
/// and reports the resulting read-only state through the live command path.
#[test]
fn runtime_slash_command_plan_controls_pane_local_read_only_mode() {
    let mut service = test_runtime_service();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%2")
        .unwrap();

    let enabled = service
        .execute_agent_shell_plan_command("%1", "/plan on")
        .unwrap();
    let AgentShellCommandOutcome::Mutated { body, .. } = enabled else {
        panic!("expected plan mutation");
    };
    assert!(body.contains("enabled=true"), "{body}");
    assert!(service.agent_planning_enabled("%1"));
    assert!(!service.agent_planning_enabled("%2"));

    let status = service
        .execute_agent_shell_plan_command("%1", "/plan")
        .unwrap();
    let AgentShellCommandOutcome::Display { body, .. } = status else {
        panic!("expected plan status display");
    };
    assert!(body.contains("write_scopes=disabled"), "{body}");

    service
        .execute_agent_shell_plan_command("%1", "/plan toggle")
        .unwrap();
    assert!(!service.agent_planning_enabled("%1"));
    service
        .execute_agent_shell_plan_command("%1", "/plan off")
        .unwrap();
    assert!(!service.agent_planning_enabled("%1"));
}

/// Verifies that the /latency slash command displays the current setting when
/// called without args and applies a pane-local override when given a valid
/// value.
#[test]
fn runtime_slash_command_latency_displays_and_applies_override() {
    let mut service = test_runtime_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\ndefault_provider = \"openai\"\ndefault_model_profile = \"default\"\n\n[providers.openai]\nkind = \"openai\"\nmodels = [\"gpt-5.5\"]\ndefault_model = \"gpt-5.5\"\n\n[model_profiles.default]\nprovider = \"openai\"\nmodel = \"gpt-5.5\"\nreasoning_profile = \"high\"\nlatency_preference = \"default\"\n\n[model_profiles.default.provider_options]\nreasoning_effort = \"high\"\n"
                .to_string(),
        }])
        .unwrap();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.cache_provider_model_catalog_for_tests(
        "openai",
        vec![mez_agent::ProviderModelInfo {
            id: "gpt-5.5".to_string(),
            display_name: None,
            reasoning_levels: Some(vec!["high".to_string()]),
            context_window_tokens: Some(1_050_000),
            max_input_tokens: None,
            max_output_tokens: None,
            capabilities: None,
        }],
        vec!["high".to_string()],
    );

    let status_outcome = service
        .execute_agent_shell_latency_command("%1", "/latency")
        .unwrap();
    let status_text = match status_outcome {
        super::AgentShellCommandOutcome::Display { body, .. } => body,
        other => panic!("expected Display outcome for /latency without args, got {other:?}"),
    };
    assert!(
        status_text.contains("latency_preference=default"),
        "status should show default: {status_text}"
    );

    let apply_outcome = service
        .execute_agent_shell_latency_command("%1", "/latency slow")
        .unwrap();
    let apply_text = match apply_outcome {
        super::AgentShellCommandOutcome::Mutated { body, .. } => body,
        other => panic!("expected Mutated outcome for /latency slow, got {other:?}"),
    };
    assert!(
        apply_text.contains("latency_preference=slow"),
        "outcome should show slow: {apply_text}"
    );

    let (_name, profile) = service
        .active_model_profile_for_pane("%1", "agent-%1", None)
        .unwrap();
    assert_eq!(profile.latency_preference.as_deref(), Some("slow"));
}

/// Verifies that `/thinking` exposes DeepSeek's native thinking-mode toggle as
/// a pane-local model-profile override.
///
/// DeepSeek thinking and reasoning effort are separate provider controls: a
/// profile may retain its reasoning level while the operator disables thinking
/// to force strict MAAP tool calls. This test exercises the same control path
/// used by live agent-shell commands and confirms the resulting provider task
/// receives the generated profile.
#[test]
fn runtime_slash_command_thinking_displays_and_applies_deepseek_override() {
    let mut service = test_runtime_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\ndefault_provider = \"deepseek\"\ndefault_model_profile = \"default\"\n\n[providers.deepseek]\nkind = \"deepseek\"\ndefault_model = \"deepseek-v4-pro\"\n\n[providers.deepseek.models.deepseek-v4-pro]\nid = \"deepseek-v4-pro\"\nreasoning_levels = [\"low\", \"high\", \"max\"]\ncapabilities = [\"native_thinking\", \"function_tools\", \"forced_tool_choice\", \"streaming\", \"max_output_tokens\"]\n\n[model_profiles.default]\nprovider = \"deepseek\"\nmodel = \"deepseek-v4-pro\"\nreasoning_profile = \"high\"\n\n[model_profiles.default.provider_options]\nreasoning_effort = \"high\"\n"
                .to_string(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let status_outcome = service
        .execute_agent_shell_thinking_command("%1", "/thinking")
        .unwrap();
    let status_text = match status_outcome {
        super::AgentShellCommandOutcome::Display { body, .. } => body,
        other => panic!("expected Display outcome for /thinking without args, got {other:?}"),
    };
    assert!(status_text.contains("enabled=true"), "{status_text}");
    assert!(status_text.contains("explicit=false"), "{status_text}");

    let apply = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"thinking","method":"agent/shell/command","params":{"idempotency_key":"thinking","input":"/thinking off"}}"#,
        &primary,
    );
    assert!(apply.contains("source=runtime-thinking"), "{apply}");
    assert!(apply.contains("thinking=disabled"), "{apply}");
    assert!(apply.contains("changed=true"), "{apply}");

    let (_name, profile) = service
        .active_model_profile_for_pane("%1", "agent-%1", None)
        .unwrap();
    assert_eq!(profile.thinking_enabled(), Some(false));
    assert_eq!(profile.reasoning_profile.as_deref(), Some("high"));
    assert_eq!(
        service.model_profile_thinking_enabled(&profile),
        Some(false)
    );

    let config = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap();
    let pane_context = config.frame_context.panes.get("%1").unwrap();
    assert_eq!(pane_context.agent_thinking.as_deref(), Some("off"));

    let prompt = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"prompt","method":"agent/shell/command","params":{"idempotency_key":"prompt","input":"use the current DeepSeek thinking setting"}}"#,
        &primary,
    );
    assert!(prompt.contains(r#""state":"running""#), "{prompt}");
    let pending = service.pending_agent_provider_tasks();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].model_profile.thinking_enabled(), Some(false));
}

/// Verifies unsupported providers reject `/thinking` instead of mutating
/// provider-neutral model profiles.
///
/// The thinking toggle is intentionally a provider capability, not a universal
/// model-profile field. OpenAI remains unaffected by the DeepSeek adapter's
/// compatibility controls, so the command should fail fast before creating a
/// runtime-generated profile for an unsupported provider.
#[test]
fn runtime_slash_command_thinking_rejects_unsupported_provider() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let error = service
        .execute_agent_shell_thinking_command("%1", "/thinking off")
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("does not support a thinking-mode toggle"),
        "{error}"
    );
}

/// Verifies `/thinking` consults the selected model contract rather than only
/// the provider-wide DeepSeek API capability.
///
/// Unknown DeepSeek models use the conservative compatibility policy: MAAP
/// function tools and output-token control remain available, but native
/// thinking is not assumed. The pane-local command must reject the mutation
/// without replacing the active profile.
#[test]
fn runtime_slash_command_thinking_rejects_unknown_deepseek_model() {
    let mut service = test_runtime_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\ndefault_provider = \"deepseek\"\ndefault_model_profile = \"default\"\n\n[providers.deepseek]\nkind = \"deepseek\"\nmodels = [\"deepseek-experimental\"]\ndefault_model = \"deepseek-experimental\"\n\n[model_profiles.default]\nprovider = \"deepseek\"\nmodel = \"deepseek-experimental\"\n"
                .to_string(),
        }])
        .unwrap();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let (name_before, profile_before) = service
        .active_model_profile_for_pane("%1", "agent-%1", None)
        .unwrap();
    assert_eq!(
        profile_before.model_capabilities.metadata_policy,
        mez_agent::ModelCapabilityMetadataPolicy::ConservativeUnknown
    );
    assert!(!profile_before.model_capabilities.native_thinking);

    let error = service
        .execute_agent_shell_thinking_command("%1", "/thinking on")
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("does not support a thinking-mode toggle"),
        "{error}"
    );
    let (name_after, profile_after) = service
        .active_model_profile_for_pane("%1", "agent-%1", None)
        .unwrap();
    assert_eq!(name_after, name_before);
    assert_eq!(profile_after, profile_before);
}
