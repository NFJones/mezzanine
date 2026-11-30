//! Integration tests for MCP stdio and HTTP transports plus audit wrappers.

use super::{
    McpToolAuditCallContext, call_stdio_mcp_tool_with_audit, call_streamable_http_mcp_tool,
    call_streamable_http_mcp_tool_with_audit, combine_mcp_discovery_retirement_error,
    discover_stdio_mcp_server, discover_stdio_mcp_server_into_registry,
    discover_streamable_http_mcp_server_into_registry, execute_streamable_http_exchange,
    initialize_streamable_http_mcp_server, read_bounded_protocol_line, spawn_stdio_mcp_connection,
};
use crate::security::auth::MCP_TEST_LONG_ACCESS_TOKEN;
use mez_agent::mcp::{
    McpRegistry, McpServerConfig, McpServerStatus, McpToolCallPlan, McpToolCallRequest,
    McpToolEffects, build_mcp_default_initialize_request,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Builds one bounded schema generation fixture for MCP transport tests.
fn mcp_schema_generation() -> String {
    mez_agent::McpSchemaGeneration::derive("http", "echo", r#"{"type":"object"}"#).into_string()
}

/// Verifies stdio discovery initializes server and discovers tools.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test]
async fn stdio_discovery_initializes_server_and_discovers_tools() {
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::stdio(
            "fixture",
            "fixture",
            "/bin/sh",
            vec![
                "-c".to_string(),
                stdio_fixture_script(false, false).to_string(),
            ],
        ))
        .unwrap();
    let plan = registry
        .startup_plan("fixture", &BTreeMap::new(), 1)
        .unwrap();

    let discovery = discover_stdio_mcp_server(&plan, &BTreeMap::new(), "mez", "test")
        .await
        .unwrap();

    assert_eq!(discovery.initialize.server_name, "fixture");
    assert_eq!(discovery.tools.len(), 1);
    assert_eq!(discovery.tools[0].name, "echo");
    registry
        .mark_available_from_discovered_tools("fixture", discovery.tools, 1)
        .unwrap();
    let tools = registry.available_tools();
    assert_eq!(tools.len(), 1);
    assert!(tools[0].permission_required);
    assert!(tools[0].input_schema_json.contains(r#""message""#));
}

/// Verifies stdio connection calls permission gated tool.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test]
async fn stdio_connection_calls_permission_gated_tool() {
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::stdio(
            "fixture",
            "fixture",
            "/bin/sh",
            vec![
                "-c".to_string(),
                stdio_fixture_script(false, false).to_string(),
            ],
        ))
        .unwrap();
    let plan = registry
        .startup_plan("fixture", &BTreeMap::new(), 1)
        .unwrap();
    let mut connection = spawn_stdio_mcp_connection(&plan, &BTreeMap::new())
        .await
        .unwrap();
    connection
        .initialize("mez", "test", plan.timeout_ms)
        .await
        .unwrap();
    connection.send_initialized_notification().await.unwrap();
    let tools = connection.list_tools(None, plan.timeout_ms).await.unwrap();
    registry
        .mark_available_from_discovered_tools("fixture", tools.tools, 1)
        .unwrap();
    let call = registry
        .plan_tool_call(&McpToolCallRequest {
            server_id: "fixture".to_string(),
            tool_name: "echo".to_string(),
            arguments_json: r#"{"message":"hello"}"#.to_string(),
            timeout_ms: Some(1000),
            approval_bypass: true,
        })
        .unwrap();

    let response = connection.call_tool(&call).await.unwrap();

    assert!(!response.is_error);
    assert!(response.content_json.contains("hello"));
}

/// Verifies stdio connection times out waiting for response.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test]
async fn stdio_connection_times_out_waiting_for_response() {
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::stdio(
            "fixture",
            "fixture",
            "/bin/sh",
            vec![
                "-c".to_string(),
                stdio_fixture_script(true, false).to_string(),
            ],
        ))
        .unwrap();
    let plan = registry
        .startup_plan("fixture", &BTreeMap::new(), 1)
        .unwrap();
    let mut connection = spawn_stdio_mcp_connection(&plan, &BTreeMap::new())
        .await
        .unwrap();

    let error = connection
        .send_request(
            &build_mcp_default_initialize_request(1, "mez", "test"),
            1,
            1,
        )
        .await
        .unwrap_err();

    assert_eq!(
        error.kind(),
        mez_mcp_transport::McpTransportErrorKind::InvalidState
    );
    assert!(error.message().contains("timed out"));
}

/// Verifies stdio reader rejects oversized protocol messages.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn stdio_reader_rejects_oversized_protocol_messages() {
    let data = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
    let error = read_bounded_protocol_line(&mut &data[..], 4).unwrap_err();

    assert_eq!(
        error.kind(),
        mez_mcp_transport::McpTransportErrorKind::InvalidState
    );
    assert!(error.message().contains("larger than the configured limit"));
}

/// Verifies a combined discovery/retirement failure preserves the primary error
/// kind and message while explicitly naming cleanup uncertainty.
///
/// Discovery diagnostics must stay authoritative even when bounded retirement
/// also fails, so an operator can still identify the handshake, protocol or
/// schema cause instead of receiving only local cleanup detail.
#[test]
fn stdio_combined_discovery_retirement_error_preserves_primary_failure() {
    let primary = crate::error::MezError::new(
        crate::error::MezErrorKind::InvalidState,
        "handshake refused",
    );
    let retirement = crate::error::MezError::new(
        crate::error::MezErrorKind::Io,
        "stdout reader did not settle",
    );

    let combined = combine_mcp_discovery_retirement_error(primary, retirement);

    assert_eq!(combined.kind(), crate::error::MezErrorKind::InvalidState);
    assert!(combined.message().contains("handshake refused"));
    assert!(combined.message().contains("stdout reader did not settle"));
    assert!(combined.message().contains("cleanup uncertainty"));
}

/// Verifies `Drop` closes reader descriptors while a descendant keeps the
/// inherited stdout writer open and emits no complete protocol message.
///
/// This is the deterministic regression witness for detached stdio reader
/// tasks. The synthetic server's descendant probes its inherited stdout with
/// non-newline bytes, so the protocol reader never produces a message that
/// could notice a dropped receiver. The descendant records reader-end closure
/// only after the client destroys the reader, which proves descriptor cleanup
/// without depending on descendant EOF or signalling any process.
#[tokio::test]
async fn stdio_drop_closes_readers_while_descendant_holds_pipe() {
    let fixture = StdioInheritedPipeFixture::new("drop");
    let plan = fixture.plan(stdio_inherited_pipe_script());
    let connection = spawn_stdio_mcp_connection(&plan, &BTreeMap::new())
        .await
        .unwrap();
    fixture.wait_for_descendants().await;
    assert!(
        !fixture.has_stdout_closure() && !fixture.has_stderr_closure(),
        "fixture observed reader closure before the connection retired"
    );

    drop(connection);

    fixture.wait_for_reader_closure().await;
    fixture.cleanup();
}

/// Verifies explicit retirement cancels readers and settles within a bounded
/// budget even though inherited writers remain open and produce no EOF.
///
/// The retirement call must observe reader-task destruction itself instead of
/// waiting for the descendant to exit.
#[tokio::test]
async fn stdio_retire_cancels_readers_without_descendant_eof() {
    let fixture = StdioInheritedPipeFixture::new("retire");
    let plan = fixture.plan(stdio_inherited_pipe_script());
    let connection = spawn_stdio_mcp_connection(&plan, &BTreeMap::new())
        .await
        .unwrap();
    fixture.wait_for_descendants().await;

    let retirement = tokio::time::timeout(Duration::from_secs(5), connection.retire()).await;
    match retirement {
        Ok(result) => result.unwrap(),
        Err(_) => panic!("MCP stdio retirement hung while a descendant held the writers"),
    }

    fixture.wait_for_reader_closure().await;
    fixture.cleanup();
}

/// Verifies repeated connect/retire cycles release each cycle's reader
/// descriptors instead of accumulating detached reader tasks.
#[tokio::test]
async fn stdio_repeated_retire_cycles_close_every_reader() {
    let fixture = StdioInheritedPipeFixture::new("cycles");
    for cycle in 0..4 {
        fixture.reset_gates();
        let plan = fixture.plan(stdio_inherited_pipe_script());
        let connection = spawn_stdio_mcp_connection(&plan, &BTreeMap::new())
            .await
            .unwrap();
        fixture.wait_for_descendants().await;
        tokio::time::timeout(Duration::from_secs(5), connection.retire())
            .await
            .unwrap_or_else(|_| panic!("MCP stdio retirement hung during cycle {cycle}"))
            .unwrap();
        fixture.wait_for_reader_closure().await;
    }
    fixture.cleanup();
}

/// Verifies a failed handshake retires the connection and cancels both readers
/// while a descendant still holds the inherited stdout/stderr writers.
///
/// This is the partial-startup-failure control: discovery reports the server's
/// own handshake error, and cleanup must not depend on the descendant exiting.
#[tokio::test]
async fn stdio_handshake_failure_retires_readers_with_inherited_writers() {
    let fixture = StdioInheritedPipeFixture::new("handshake");
    let plan = fixture.plan(stdio_inherited_pipe_handshake_script());
    let error = discover_stdio_mcp_server(&plan, &BTreeMap::new(), "mez", "test")
        .await
        .unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::InvalidState);
    assert!(error.message().contains("handshake refused"));

    fixture.wait_for_reader_closure().await;
    fixture.cleanup();
}

/// Verifies a healthy connection still initializes, discovers tools, and
/// retires cleanly, so reader ownership does not disturb normal transport use.
#[tokio::test]
async fn stdio_retire_after_successful_exchange_is_clean() {
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::stdio(
            "fixture",
            "fixture",
            "/bin/sh",
            vec![
                "-c".to_string(),
                stdio_fixture_script(false, false).to_string(),
            ],
        ))
        .unwrap();
    let plan = registry
        .startup_plan("fixture", &BTreeMap::new(), 1)
        .unwrap();
    let mut connection = spawn_stdio_mcp_connection(&plan, &BTreeMap::new())
        .await
        .unwrap();
    connection
        .initialize("mez", "test", plan.timeout_ms)
        .await
        .unwrap();
    connection.send_initialized_notification().await.unwrap();
    let tools = connection.list_tools(None, plan.timeout_ms).await.unwrap();

    assert_eq!(tools.tools.len(), 1);
    tokio::time::timeout(Duration::from_secs(5), connection.retire())
        .await
        .expect("healthy MCP stdio retirement stayed bounded")
        .unwrap();
}

/// Dropping a pending observation must not drop a reader's join handle or
/// leave the connection writable. The same connection must finish retirement.
#[tokio::test]
async fn stdio_retirement_observation_survives_cancellation() {
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::stdio(
            "fixture",
            "fixture",
            "/bin/sh",
            vec!["-c".into(), "while IFS= read -r line; do :; done".into()],
        ))
        .unwrap();
    let plan = registry
        .startup_plan("fixture", &BTreeMap::new(), 1)
        .unwrap();
    let mut connection = spawn_stdio_mcp_connection(&plan, &BTreeMap::new())
        .await
        .unwrap();

    // Current-thread runtime: no pump can process its abort between this
    // first poll and dropping the observer. No sleep or detached cleanup.
    {
        let mut observation = Box::pin(connection.observe_retirement());
        assert!(futures_util::poll!(&mut observation).is_pending());
    }
    let notification = connection.send_notification("{}").await;
    let retired = connection.observe_retirement().await;
    assert!(notification.unwrap_err().message().contains("retiring"));
    retired.expect("the original reader handles and child must still be observable");
}

/// Verifies stdio spawn passes only declared environment.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test]
async fn stdio_spawn_passes_only_declared_environment() {
    let mut registry = McpRegistry::default();
    let mut config = McpServerConfig::stdio(
        "fixture",
        "fixture",
        "/bin/sh",
        vec![
            "-c".to_string(),
            stdio_fixture_script(false, true).to_string(),
        ],
    );
    config.env_vars.push("MCP_TOKEN".to_string());
    registry.add_server(config).unwrap();
    let mut environment = BTreeMap::new();
    environment.insert("MCP_TOKEN".to_string(), "ok".to_string());
    environment.insert("SHOULD_NOT_PASS".to_string(), "leaked".to_string());
    let plan = registry.startup_plan("fixture", &environment, 1).unwrap();
    let mut connection = spawn_stdio_mcp_connection(&plan, &environment)
        .await
        .unwrap();

    let response = connection
        .initialize("mez", "test", plan.timeout_ms)
        .await
        .unwrap();

    assert_eq!(response.server_name, "fixture");
}

/// Verifies stdio spawn forwards a usable `PATH` for command lookup while
/// preserving the rest of the explicit environment boundary.
///
/// Many MCP configurations use a command name such as `everything` rather than
/// an absolute path. Clearing the child environment must not make those servers
/// unspawnable when the runtime already has a valid `PATH`.
#[tokio::test]
async fn stdio_spawn_uses_runtime_path_for_command_lookup() {
    let root = std::env::temp_dir().join(format!(
        "mez-mcp-path-{}-{}",
        std::process::id(),
        "command-lookup"
    ));
    fs::create_dir_all(&root).unwrap();
    let executable = root.join("fixture-mcp");
    fs::write(
        &executable,
        format!("#!/bin/sh\n{}\n", stdio_fixture_script(false, false)),
    )
    .unwrap();
    let mut permissions = fs::metadata(&executable).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&executable, permissions).unwrap();
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::stdio(
            "fixture",
            "fixture",
            "fixture-mcp",
            Vec::new(),
        ))
        .unwrap();
    let mut environment = BTreeMap::new();
    environment.insert("PATH".to_string(), root.to_string_lossy().to_string());
    environment.insert("SHOULD_NOT_PASS".to_string(), "leaked".to_string());
    let plan = registry.startup_plan("fixture", &environment, 1).unwrap();

    let mut connection = spawn_stdio_mcp_connection(&plan, &environment)
        .await
        .unwrap();
    let response = connection
        .initialize("mez", "test", plan.timeout_ms)
        .await
        .unwrap();

    assert_eq!(response.server_name, "fixture");
    let _ = fs::remove_dir_all(root);
}

/// Verifies stdio discovery into registry blacklists failed server.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test]
async fn stdio_discovery_into_registry_blacklists_failed_server() {
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::stdio(
            "fixture",
            "fixture",
            "/bin/sh",
            vec!["-c".to_string(), stdio_error_script().to_string()],
        ))
        .unwrap();

    let error = discover_stdio_mcp_server_into_registry(
        &mut registry,
        "fixture",
        &BTreeMap::new(),
        "mez",
        "test",
    )
    .await
    .unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::InvalidState);
    assert_eq!(
        registry.list_servers()[0].status,
        McpServerStatus::Blacklisted
    );
    assert!(
        registry.list_servers()[0]
            .blacklist_reason
            .as_deref()
            .unwrap_or_default()
            .contains("startup refused")
    );
}

/// Verifies stdio discovery rejects repeated tool-list cursors.
///
/// This exercises the live discovery loop rather than only the pagination
/// helper. A server that keeps returning the same cursor must fail quickly so
/// runtime-owned MCP startup cannot monopolize the session actor.
#[tokio::test]
async fn stdio_discovery_rejects_repeated_tool_list_cursor() {
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::stdio(
            "fixture",
            "fixture",
            "/bin/sh",
            vec!["-c".to_string(), stdio_repeated_cursor_script().to_string()],
        ))
        .unwrap();
    let plan = registry
        .startup_plan("fixture", &BTreeMap::new(), 1)
        .unwrap();

    let error = discover_stdio_mcp_server(&plan, &BTreeMap::new(), "mez", "test")
        .await
        .unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::InvalidState);
    assert!(error.message().contains("repeated tools/list cursor"));
}

/// Verifies stdio tool call writes start and completion audit records.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test]
async fn stdio_tool_call_writes_start_and_completion_audit_records() {
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::stdio(
            "fixture",
            "fixture",
            "/bin/sh",
            vec![
                "-c".to_string(),
                stdio_fixture_script(false, false).to_string(),
            ],
        ))
        .unwrap();
    let plan = registry
        .startup_plan("fixture", &BTreeMap::new(), 1)
        .unwrap();
    let mut connection = spawn_stdio_mcp_connection(&plan, &BTreeMap::new())
        .await
        .unwrap();
    connection
        .initialize("mez", "test", plan.timeout_ms)
        .await
        .unwrap();
    connection.send_initialized_notification().await.unwrap();
    let tools = connection.list_tools(None, plan.timeout_ms).await.unwrap();
    registry
        .mark_available_from_discovered_tools("fixture", tools.tools, 1)
        .unwrap();
    let call = registry
        .plan_tool_call(&McpToolCallRequest {
            server_id: "fixture".to_string(),
            tool_name: "echo".to_string(),
            arguments_json: r#"{"message":"hello"}"#.to_string(),
            timeout_ms: Some(1000),
            approval_bypass: true,
        })
        .unwrap();
    let audit_dir =
        std::env::temp_dir().join(format!("mez-mcp-audit-{}-stdio", std::process::id()));
    let _ = std::fs::remove_dir_all(&audit_dir);
    let path = audit_dir.join("audit.jsonl");
    let mut audit_log =
        crate::security::audit::AuditLog::new(crate::security::audit::AuditConfig {
            enabled: true,
            path: path.clone(),
            hash_chain: false,
            required: true,
        });

    let response = call_stdio_mcp_tool_with_audit(
        &mut connection,
        &call,
        &mut audit_log,
        "$1",
        crate::security::audit::AuditActor {
            kind: "agent".to_string(),
            id: "agent-1".to_string(),
        },
        "call-1",
    )
    .await
    .unwrap();

    assert!(!response.is_error);
    let audit = std::fs::read_to_string(&path).unwrap();
    assert!(audit.contains(r#""outcome":"started""#));
    assert!(audit.contains(r#""outcome":"succeeded""#));
    assert!(audit.contains(r#""server_id":"fixture""#));
    assert!(audit.contains(r#""arguments_json":"{\"message\":\"hello\"}""#));
    let _ = std::fs::remove_dir_all(audit_dir);
}

/// Verifies streamable http initialize posts standard headers.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test]
async fn streamable_http_initialize_posts_standard_headers() {
    let body = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"http-fixture","version":"1.0.0"}}}"#;
    let (url, request) = spawn_http_fixture("application/json", body, Some("session-1"));
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::streamable_http(
            "http",
            "http-fixture",
            url,
        ))
        .unwrap();
    let plan = registry.startup_plan("http", &BTreeMap::new(), 1).unwrap();

    let (initialize, session_id) =
        initialize_streamable_http_mcp_server(&plan, &BTreeMap::new(), "mez", "test")
            .await
            .unwrap();
    let request = request.join().unwrap();

    assert_eq!(initialize.server_name, "http-fixture");
    assert_eq!(session_id.as_deref(), Some("session-1"));
    assert!(fixture_request_has_header(
        &request,
        "Mcp-Method",
        "initialize"
    ));
    assert!(fixture_request_has_header(
        &request,
        "Accept",
        "application/json, text/event-stream"
    ));
    assert!(request.contains(r#""method":"initialize""#));
}

/// Verifies streamable http tool call posts name bearer and session headers.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test]
async fn streamable_http_tool_call_posts_name_bearer_and_session_headers() {
    let body = r#"{"jsonrpc":"2.0","id":9,"result":{"content":[{"type":"text","text":"ok"}],"isError":false}}"#;
    let (url, request) = spawn_http_fixture("application/json", body, None);
    let mut registry = McpRegistry::default();
    let mut config = McpServerConfig::streamable_http("http", "http-fixture", url);
    config.bearer_token_env = Some("MCP_TOKEN".to_string());
    registry.add_server(config).unwrap();
    let mut environment = BTreeMap::new();
    environment.insert("MCP_TOKEN".to_string(), "secret".to_string());
    let plan = registry.startup_plan("http", &environment, 1).unwrap();
    let call = McpToolCallPlan {
        server_id: "http".to_string(),
        tool_name: "echo".to_string(),
        arguments_json: r#"{"message":"hello"}"#.to_string(),
        timeout_ms: 1000,
        approval_required: false,
        audit_event_class: "external_integration",
        effects: McpToolEffects::none(),
        schema_generation: mcp_schema_generation(),
    };

    let response = call_streamable_http_mcp_tool(&plan, &environment, &call, 9, Some("session-1"))
        .await
        .unwrap();
    let request = request.join().unwrap();

    assert!(!response.is_error);
    assert!(fixture_request_has_header(
        &request,
        "Authorization",
        "Bearer secret"
    ));
    assert!(fixture_request_has_header(&request, "Mcp-Name", "echo"));
    assert!(fixture_request_has_header(
        &request,
        "MCP-Session-Id",
        "session-1"
    ));
}

/// Verifies stored bearer token fallback is used only when env bearer auth is
/// absent.
///
/// Runtime passes stored MCP auth-store bearer tokens into the streamable HTTP
/// transport only when `bearer_token_env` is not configured. This regression
/// keeps the transport precedence explicit: env bearer auth wins over the
/// stored-token argument, while the stored token is still sent for servers that
/// rely on auth-store credentials.
#[tokio::test]
async fn streamable_http_exchange_prefers_env_bearer_over_stored_token() {
    let body = r#"{"jsonrpc":"2.0","id":9,"result":{"content":[{"type":"text","text":"ok"}],"isError":false}}"#;
    let (url, stored_request) = spawn_http_fixture("application/json", body, None);
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::streamable_http(
            "http",
            "http-fixture",
            url,
        ))
        .unwrap();
    let environment = BTreeMap::new();
    let plan = registry.startup_plan("http", &environment, 1).unwrap();

    execute_streamable_http_exchange(
        &plan,
        &environment,
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"echo","arguments":{}}}"#,
        Some(9),
        1000,
        None,
        Some("stored-secret"),
    )
    .await
    .unwrap();
    let stored_request = stored_request.join().unwrap();

    assert!(fixture_request_has_header(
        &stored_request,
        "Authorization",
        "Bearer stored-secret"
    ));

    let (url, env_request) = spawn_http_fixture("application/json", body, None);
    let mut registry = McpRegistry::default();
    let mut config = McpServerConfig::streamable_http("http", "http-fixture", url);
    config.bearer_token_env = Some("MCP_TOKEN".to_string());
    registry.add_server(config).unwrap();
    let mut environment = BTreeMap::new();
    environment.insert("MCP_TOKEN".to_string(), "env-secret".to_string());
    let plan = registry.startup_plan("http", &environment, 1).unwrap();

    execute_streamable_http_exchange(
        &plan,
        &environment,
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"echo","arguments":{}}}"#,
        Some(9),
        1000,
        None,
        Some("stored-secret"),
    )
    .await
    .unwrap();
    let env_request = env_request.join().unwrap();

    assert!(fixture_request_has_header(
        &env_request,
        "Authorization",
        "Bearer env-secret"
    ));
    assert!(!env_request.contains("stored-secret"));
}

/// Verifies a long stored OAuth token reaches the HTTP header unchanged.
///
/// The transport may add the required `Bearer ` scheme but must not truncate,
/// escape, decode, or normalize any character in the opaque credential value.
#[tokio::test]
async fn streamable_http_exchange_preserves_long_oauth_bearer_value_exactly() {
    let body = r#"{"jsonrpc":"2.0","id":9,"result":{"content":[],"isError":false}}"#;
    let (url, request) = spawn_http_fixture("application/json", body, None);
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::streamable_http(
            "http",
            "http-fixture",
            url,
        ))
        .unwrap();
    let environment = BTreeMap::new();
    let plan = registry.startup_plan("http", &environment, 1).unwrap();

    execute_streamable_http_exchange(
        &plan,
        &environment,
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"echo","arguments":{}}}"#,
        Some(9),
        1000,
        None,
        Some(MCP_TEST_LONG_ACCESS_TOKEN),
    )
    .await
    .unwrap();
    let request = request.join().unwrap();

    assert!(fixture_request_has_header(
        &request,
        "Authorization",
        &format!("Bearer {MCP_TEST_LONG_ACCESS_TOKEN}")
    ));
}

/// Verifies streamable http discovery into registry blacklists failed server.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test]
async fn streamable_http_discovery_into_registry_blacklists_failed_server() {
    let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"startup refused"}}"#;
    let (url, _request) = spawn_http_fixture("application/json", body, None);
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::streamable_http(
            "http",
            "http-fixture",
            url,
        ))
        .unwrap();

    let error = discover_streamable_http_mcp_server_into_registry(
        &mut registry,
        "http",
        &BTreeMap::new(),
        "mez",
        "test",
    )
    .await
    .unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::InvalidState);
    assert_eq!(
        registry.list_servers()[0].status,
        McpServerStatus::Blacklisted
    );
    assert!(
        registry.list_servers()[0]
            .blacklist_reason
            .as_deref()
            .unwrap_or_default()
            .contains("startup refused")
    );
}

/// Verifies streamable http tool call writes start and completion audit records.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test]
async fn streamable_http_tool_call_writes_start_and_completion_audit_records() {
    let body = r#"{"jsonrpc":"2.0","id":9,"result":{"content":[{"type":"text","text":"ok"}],"isError":false}}"#;
    let (url, _request) = spawn_http_fixture("application/json", body, None);
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::streamable_http(
            "http",
            "http-fixture",
            url,
        ))
        .unwrap();
    let plan = registry.startup_plan("http", &BTreeMap::new(), 1).unwrap();
    let call = McpToolCallPlan {
        server_id: "http".to_string(),
        tool_name: "echo".to_string(),
        arguments_json: r#"{"message":"hello"}"#.to_string(),
        timeout_ms: 1000,
        approval_required: false,
        audit_event_class: "external_integration",
        effects: McpToolEffects::none(),
        schema_generation: mcp_schema_generation(),
    };
    let audit_dir = std::env::temp_dir().join(format!("mez-mcp-audit-{}-http", std::process::id()));
    let _ = std::fs::remove_dir_all(&audit_dir);
    let path = audit_dir.join("audit.jsonl");
    let mut audit_log =
        crate::security::audit::AuditLog::new(crate::security::audit::AuditConfig {
            enabled: true,
            path: path.clone(),
            hash_chain: false,
            required: true,
        });

    let response = call_streamable_http_mcp_tool_with_audit(
        &plan,
        &BTreeMap::new(),
        &call,
        9,
        Some("session-1"),
        McpToolAuditCallContext {
            audit_log: &mut audit_log,
            mezzanine_session_id: "$1",
            actor: crate::security::audit::AuditActor {
                kind: "agent".to_string(),
                id: "agent-1".to_string(),
            },
            call_id: "call-1",
        },
    )
    .await
    .unwrap();

    assert!(!response.is_error);
    let audit = std::fs::read_to_string(&path).unwrap();
    assert!(audit.contains(r#""outcome":"started""#));
    assert!(audit.contains(r#""outcome":"succeeded""#));
    assert!(audit.contains(r#""server_id":"http""#));
    assert!(audit.contains(r#""arguments_json":"{\"message\":\"hello\"}""#));
    let _ = std::fs::remove_dir_all(audit_dir);
}

/// Verifies streamable http extracts sse json rpc response.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test]
async fn streamable_http_extracts_sse_json_rpc_response() {
    let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"sse\",\"version\":\"1.0.0\"}}}\n\n";
    let (url, _request) = spawn_http_fixture("text/event-stream", body, None);
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::streamable_http("http", "sse", url))
        .unwrap();
    let plan = registry.startup_plan("http", &BTreeMap::new(), 1).unwrap();

    let (initialize, _session_id) =
        initialize_streamable_http_mcp_server(&plan, &BTreeMap::new(), "mez", "test")
            .await
            .unwrap();

    assert_eq!(initialize.server_name, "sse");
}

/// Verifies a complete matching SSE JSON-RPC result settles before HTTP EOF.
///
/// Streamable HTTP servers may keep a chunked response open for notifications
/// after returning the request's authoritative result. The client must release
/// that complete atomic result immediately instead of waiting for connection
/// closure, while unrelated events remain non-authoritative.
#[tokio::test]
async fn streamable_http_matching_sse_result_settles_before_eof() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let read = stream.read(&mut buffer).await.unwrap();
            request.extend_from_slice(&buffer[..read]);
            if fixture_http_request_complete(&request) {
                break;
            }
        }
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n",
            )
            .await
            .unwrap();
        let event = concat!(
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":8,\"result\":{\"content\":[]}}\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":9,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"early\"}],\"isError\":false}}\n\n",
        );
        stream
            .write_all(format!("{:x}\r\n{}\r\n", event.len(), event).as_bytes())
            .await
            .unwrap();
        stream.flush().await.unwrap();
        let _ = release_rx.await;
        let _ = stream.write_all(b"0\r\n\r\n").await;
    });
    let mut registry = McpRegistry::default();
    registry
        .add_server(McpServerConfig::streamable_http(
            "http",
            "held-open-sse",
            format!("http://{address}/mcp"),
        ))
        .unwrap();
    let plan = registry.startup_plan("http", &BTreeMap::new(), 1).unwrap();
    let call = McpToolCallPlan {
        server_id: "http".to_string(),
        tool_name: "echo".to_string(),
        arguments_json: "{}".to_string(),
        timeout_ms: 1_000,
        approval_required: false,
        audit_event_class: "external_integration",
        effects: McpToolEffects::none(),
        schema_generation: mcp_schema_generation(),
    };
    let mut client = tokio::spawn(async move {
        call_streamable_http_mcp_tool(&plan, &BTreeMap::new(), &call, 9, None).await
    });

    let early = tokio::time::timeout(std::time::Duration::from_millis(250), &mut client).await;
    let _ = release_tx.send(());
    if early.is_err() {
        let _ = client.await;
        let _ = server.await;
        panic!("matching SSE result waited for HTTP EOF");
    }
    let response = early.unwrap().unwrap().unwrap();
    server.await.unwrap();

    assert!(!response.is_error);
    assert!(response.content_json.contains("early"));
}

/// Synthetic stdio server whose descendants keep inherited pipe writers open.
///
/// The direct child stays alive and emits no protocol output of its own. Two
/// descendants inherit the stdout and stderr writers independently and probe
/// their own descriptor with single non-newline bytes, so the protocol reader
/// accumulates an incomplete message and never emits one. When the client
/// destroys a reader, that descendant's probe fails with `EPIPE` (the
/// descendant ignores `SIGPIPE`) and it records the closure in its own marker
/// file. Each marker is therefore an independent witness for one reader
/// descriptor, without descendant EOF or process signalling.
struct StdioInheritedPipeFixture {
    root: PathBuf,
    stdout_closed: PathBuf,
    stderr_closed: PathBuf,
    stdout_ready: PathBuf,
    stderr_ready: PathBuf,
    response_sent: PathBuf,
}

impl StdioInheritedPipeFixture {
    /// Creates one isolated fixture directory with its observation gates.
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "mez-mcp-stdio-lifetime-{}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self {
            stdout_closed: root.join("stdout-closed"),
            stderr_closed: root.join("stderr-closed"),
            stdout_ready: root.join("stdout-ready"),
            stderr_ready: root.join("stderr-ready"),
            response_sent: root.join("response-sent"),
            root,
        }
    }

    /// Builds a startup plan for the probe-only or handshake-refusal script.
    fn plan(&self, script: &'static str) -> mez_agent::mcp::McpStartupPlan {
        let args = vec![
            "-c".to_string(),
            script.to_string(),
            "fixture".to_string(),
            self.root.to_string_lossy().into_owned(),
        ];
        let mut registry = McpRegistry::default();
        registry
            .add_server(McpServerConfig::stdio(
                "fixture", "fixture", "/bin/sh", args,
            ))
            .unwrap();
        registry
            .startup_plan("fixture", &BTreeMap::new(), 1)
            .unwrap()
    }

    /// Removes per-cycle observation gates before a new connection starts.
    fn reset_gates(&self) {
        for path in [
            &self.stdout_closed,
            &self.stderr_closed,
            &self.stdout_ready,
            &self.stderr_ready,
            &self.response_sent,
        ] {
            let _ = fs::remove_file(path);
        }
    }

    /// Returns whether a descendant has observed stdout reader closure.
    fn has_stdout_closure(&self) -> bool {
        self.stdout_closed.exists()
    }

    /// Returns whether a descendant has observed stderr reader closure.
    fn has_stderr_closure(&self) -> bool {
        self.stderr_closed.exists()
    }

    /// Waits until both descendants confirm they inherited their writers.
    async fn wait_for_descendants(&self) {
        self.wait_for(
            &self.stdout_ready,
            "the stdout inherited-pipe descendant never reported readiness",
        )
        .await;
        self.wait_for(
            &self.stderr_ready,
            "the stderr inherited-pipe descendant never reported readiness",
        )
        .await;
    }

    /// Waits until both readers are independently observed as destroyed.
    async fn wait_for_reader_closure(&self) {
        self.wait_for(
            &self.stdout_closed,
            "MCP stdio stdout reader descriptor stayed open while a descendant held the writer",
        )
        .await;
        self.wait_for(
            &self.stderr_closed,
            "MCP stdio stderr reader descriptor stayed open while a descendant held the writer",
        )
        .await;
    }

    /// Polls one observation gate under a bounded deadline.
    async fn wait_for(&self, path: &Path, failure: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            if path.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{failure}");
    }

    /// Removes the fixture directory; the descendant exits after observing EPIPE.
    fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Probe-only synthetic server whose descendants hold inherited writers open.
///
/// Argument: `$1` fixture root directory. Both probe loops are bounded so a
/// failed test cannot leave an unbounded sleeping orphan.
fn stdio_inherited_pipe_script() -> &'static str {
    r#"root=$1
trap '' PIPE
(
  trap '' PIPE
  : > "$root/stdout-ready"
  i=0
  while [ "$i" -lt 2000 ]; do
    if ! printf ' '; then
      : > "$root/stdout-closed"
      exit 0
    fi
    i=$((i+1))
    sleep 0.02
  done
) &
(
  trap '' PIPE
  : > "$root/stderr-ready"
  i=0
  while [ "$i" -lt 2000 ]; do
    if ! printf ' ' >&2; then
      : > "$root/stderr-closed"
      exit 0
    fi
    i=$((i+1))
    sleep 0.02
  done
) &
while IFS= read -r line; do
  :
done"#
}

/// Synthetic server that refuses the handshake while descendants hold the
/// inherited writers open.
///
/// Argument: `$1` fixture root directory. The refusal is published as an
/// unterminated JSON object, then the response-sent gate, then the terminating
/// newline. The client can therefore retire and kill the direct child only
/// after every descendant gate is already published, and any stdout probe bytes
/// are only trailing whitespace for the valid response.
fn stdio_inherited_pipe_handshake_script() -> &'static str {
    r#"root=$1
trap '' PIPE
(
  trap '' PIPE
  : > "$root/stdout-ready"
  i=0
  while [ ! -e "$root/response-sent" ] && [ "$i" -lt 500 ]; do
    i=$((i+1))
    sleep 0.02
  done
  i=0
  while [ "$i" -lt 2000 ]; do
    if ! printf ' '; then
      : > "$root/stdout-closed"
      exit 0
    fi
    i=$((i+1))
    sleep 0.02
  done
) &
(
  trap '' PIPE
  : > "$root/stderr-ready"
  i=0
  while [ "$i" -lt 2000 ]; do
    if ! printf ' ' >&2; then
      : > "$root/stderr-closed"
      exit 0
    fi
    i=$((i+1))
    sleep 0.02
  done
) &
while IFS= read -r line; do
  case "$line" in
    *initialize*)
      printf '%s' '{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"handshake refused"}}'
      : > "$root/response-sent"
      printf '\n'
      ;;
  esac
done"#
}

/// Runs the stdio fixture script operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn stdio_fixture_script(sleep_forever: bool, assert_environment: bool) -> &'static str {
    if sleep_forever {
        return "while IFS= read -r line; do sleep 1; done";
    }
    if assert_environment {
        return r#"while IFS= read -r line; do
case "$line" in
  *initialize*)
if [ "${MCP_TOKEN:-}" = "ok" ] && [ -z "${SHOULD_NOT_PASS:-}" ]; then
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1.0.0"}}}'
else
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"bad environment"}}'
fi
;;
esac
done"#;
    }
    r#"while IFS= read -r line; do
case "$line" in
  *initialize*)
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1.0.0"},"instructions":"fixture server"}}'
;;
  *notifications/initialized*)
;;
  *tools/list*)
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","description":"Echo a message","inputSchema":{"type":"object","properties":{"message":{"type":"string"}}}}]}}'
;;
  *tools/call*)
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"hello"}],"isError":false}}'
;;
esac
done"#
}

/// Runs the stdio error script operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn stdio_error_script() -> &'static str {
    r#"while IFS= read -r line; do
case "$line" in
  *initialize*)
printf '%s\n' '{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"startup refused"}}'
;;
esac
done"#
}

/// Runs the stdio repeated cursor script operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn stdio_repeated_cursor_script() -> &'static str {
    r#"while IFS= read -r line; do
case "$line" in
  *initialize*)
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1.0.0"}}}'
;;
  *notifications/initialized*)
;;
  *tools/list*)
id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[],"nextCursor":"again"}}\n' "$id"
;;
esac
done"#
}

/// Runs the spawn http fixture operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn spawn_http_fixture(
    content_type: &'static str,
    body: &'static str,
    session_id: Option<&'static str>,
) -> (String, std::thread::JoinHandle<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_fixture_http_request(&mut stream);
        let session = session_id
            .map(|value| format!("MCP-Session-Id: {value}\r\n"))
            .unwrap_or_default();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n{session}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
        request
    });
    (url, handle)
}

/// Runs the read fixture http request operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn read_fixture_http_request(stream: &mut std::net::TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        let read = stream.read(&mut buffer).unwrap();
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
        if fixture_http_request_complete(&bytes) {
            break;
        }
    }
    String::from_utf8(bytes).unwrap()
}

/// Runs the fixture http request complete operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn fixture_http_request_complete(bytes: &[u8]) -> bool {
    let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let header_text = String::from_utf8_lossy(&bytes[..header_end]);
    let content_length = header_text
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    bytes.len() >= header_end + 4 + content_length
}

/// Runs the fixture request has header operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn fixture_request_has_header(request: &str, name: &str, expected_value: &str) -> bool {
    request.lines().any(|line| {
        let Some((header_name, value)) = line.split_once(':') else {
            return false;
        };
        header_name.eq_ignore_ascii_case(name) && value.trim() == expected_value
    })
}
