//! Runtime tests for config permissions behavior.

use super::*;
use crate::runtime::config::{
    NetworkPolicy, SandboxConfig, runtime_configured_permissions_from_config,
    runtime_configured_permissions_from_config_for_platform, sandbox_applies_to_policy,
};
use mez_agent::permissions::EffectCompleteness;

/// Verifies schema v21 materializes bounded Bubblewrap authority and retains
/// stable rule identities plus declared effects for later policy compilation.
#[test]
fn runtime_materializes_typed_sandbox_permissions() {
    let root = serde_json::json!({
        "permissions": {
            "sandbox": "bubblewrap",
            "read_scopes": ["."],
            "write_scopes": ["target"],
            "network_policy": "deny",
            "bubblewrap": {
                "executable": "/usr/bin/bwrap",
                "unavailable": "fail",
                "network": "isolated",
                "environment": "minimal"
            },
            "command_rules": [{
                "id": "cargo-test",
                "pattern": ["cargo", "test"],
                "decision": "allow",
                "effects": {
                    "completeness": "complete",
                    "read_scopes": ["."],
                    "write_scopes": ["target"],
                    "network": false,
                    "credentials": false,
                    "process_control": false
                }
            }]
        }
    });

    let configured = runtime_configured_permissions_from_config(&root).unwrap();

    assert_eq!(configured.resources.read_scopes, vec!["."]);
    assert_eq!(configured.resources.write_scopes, vec!["target"]);
    assert_eq!(configured.resources.network_policy, NetworkPolicy::Deny);
    assert!(matches!(configured.sandbox, SandboxConfig::Bubblewrap(_)));
    let rule = configured.authorization.rules().last().unwrap();
    assert_eq!(rule.id.as_deref(), Some("cargo-test"));
    assert_eq!(
        rule.declared_effects.as_ref().unwrap().completeness,
        EffectCompleteness::Complete
    );
}

/// Verifies Bubblewrap Git identity is accepted only as one complete,
/// printable pair and remains separate from every other Git configuration.
#[test]
fn runtime_materializes_only_paired_sanitized_git_identity() {
    let configured = runtime_configured_permissions_from_config(&serde_json::json!({
        "permissions": {
            "sandbox": "bubblewrap",
            "bubblewrap": {
                "git_user_name": "Sandbox Author",
                "git_user_email": "sandbox@example.invalid"
            }
        }
    }))
    .unwrap();
    let SandboxConfig::Bubblewrap(bubblewrap) = configured.sandbox else {
        panic!("expected Bubblewrap configuration");
    };

    assert_eq!(bubblewrap.git_user_name.as_deref(), Some("Sandbox Author"));
    assert_eq!(
        bubblewrap.git_user_email.as_deref(),
        Some("sandbox@example.invalid")
    );

    let error = runtime_configured_permissions_from_config(&serde_json::json!({
        "permissions": {
            "sandbox": "bubblewrap",
            "bubblewrap": {"git_user_name": "Incomplete Author"}
        }
    }))
    .unwrap_err();
    assert!(error.message().contains("must be configured together"));
}

/// Verifies explicit Seatbelt configuration materializes only the fixed
/// fail-closed surface and does not require generated-default enablement.
#[test]
fn runtime_materializes_explicit_seatbelt_configuration() {
    let configured = runtime_configured_permissions_from_config(&serde_json::json!({
        "permissions": {
            "sandbox": "seatbelt",
            "env_whitelist": ["PATH", "CI"],
            "seatbelt": {
                "executable": "/usr/bin/sandbox-exec",
                "unavailable": "fail",
                "network": "isolated",
                "environment": "minimal",
                "git_user_name": "Sandbox Author",
                "git_user_email": "sandbox@example.invalid"
            }
        }
    }))
    .unwrap();
    let SandboxConfig::Seatbelt(seatbelt) = configured.sandbox else {
        panic!("expected Seatbelt configuration");
    };

    assert_eq!(seatbelt.executable, "/usr/bin/sandbox-exec");
    assert_eq!(configured.env_whitelist.requested_names, ["PATH", "CI"]);
    assert_eq!(seatbelt.env_whitelist.requested_names, ["PATH", "CI"]);
    assert_eq!(seatbelt.git_user_name.as_deref(), Some("Sandbox Author"));
    assert_eq!(
        seatbelt.git_user_email.as_deref(),
        Some("sandbox@example.invalid")
    );
}

/// Verifies an arbitrary executable cannot be materialized as the fixed
/// Seatbelt launcher from runtime configuration.
#[test]
fn runtime_rejects_noncanonical_seatbelt_executable() {
    let error = runtime_configured_permissions_from_config(&serde_json::json!({
        "permissions": {
            "sandbox": "seatbelt",
            "seatbelt": {"executable": "/tmp/sandbox-exec"}
        }
    }))
    .unwrap_err();

    assert_eq!(
        error.message(),
        "permissions.seatbelt.executable must be /usr/bin/sandbox-exec"
    );
}

/// Verifies configured Bubblewrap remains active for full access but becomes
/// ineffective only while the primary-user host-access policy is selected.
#[test]
fn runtime_effective_bubblewrap_tracks_approval_policy_without_mutating_config() {
    let configured = runtime_configured_permissions_from_config(&serde_json::json!({
        "permissions": {"sandbox": "bubblewrap"}
    }))
    .unwrap();
    let mut policy = configured.authorization.clone();

    policy.approval_policy = ApprovalPolicy::FullAccess;
    assert!(sandbox_applies_to_policy(&configured.sandbox, &policy));

    policy.approval_policy = ApprovalPolicy::HostAccess;
    assert!(!sandbox_applies_to_policy(&configured.sandbox, &policy));
    assert!(matches!(configured.sandbox, SandboxConfig::Bubblewrap(_)));
}

/// Verifies Bubblewrap configuration permits omitted explicit scopes so a
/// trusted project root can supply bounded runtime authority for its pane.
#[test]
fn runtime_allows_bubblewrap_without_explicit_scopes() {
    let root = serde_json::json!({"permissions": {"sandbox": "bubblewrap"}});

    let configured = runtime_configured_permissions_from_config(&root).unwrap();

    assert!(configured.resources.read_scopes.is_empty());
    assert!(configured.resources.write_scopes.is_empty());
    assert!(matches!(configured.sandbox, SandboxConfig::Bubblewrap(_)));
}

/// Verifies omitted permission defaults use the complete platform/presence
/// matrix while explicit policy-only configuration remains authoritative.
#[test]
fn runtime_uses_platform_sandbox_default_when_omitted() {
    let cases = [
        (
            crate::security::sandbox::SandboxPlatformAvailability::Linux {
                bubblewrap_available: true,
            },
            "bubblewrap",
            mez_agent::ApprovalPolicy::FullAccess,
        ),
        (
            crate::security::sandbox::SandboxPlatformAvailability::Linux {
                bubblewrap_available: false,
            },
            "policy-only",
            mez_agent::ApprovalPolicy::AutoAllow,
        ),
        (
            crate::security::sandbox::SandboxPlatformAvailability::MacOs {
                seatbelt_available: true,
            },
            "seatbelt",
            mez_agent::ApprovalPolicy::FullAccess,
        ),
        (
            crate::security::sandbox::SandboxPlatformAvailability::MacOs {
                seatbelt_available: false,
            },
            "policy-only",
            mez_agent::ApprovalPolicy::AutoAllow,
        ),
        (
            crate::security::sandbox::SandboxPlatformAvailability::Other,
            "policy-only",
            mez_agent::ApprovalPolicy::Ask,
        ),
    ];
    for (platform, expected_sandbox, expected_approval) in cases {
        let configured = runtime_configured_permissions_from_config_for_platform(
            &serde_json::json!({}),
            platform,
        )
        .unwrap();
        assert_eq!(configured.sandbox.as_str(), expected_sandbox);
        assert_eq!(configured.authorization.approval_policy, expected_approval);
    }

    let explicit = runtime_configured_permissions_from_config_for_platform(
        &serde_json::json!({
            "permissions": {
                "sandbox": "policy-only",
                "approval_policy": "ask"
            }
        }),
        crate::security::sandbox::SandboxPlatformAvailability::MacOs {
            seatbelt_available: true,
        },
    )
    .unwrap();
    assert!(matches!(explicit.sandbox, SandboxConfig::PolicyOnly));
    assert_eq!(
        explicit.authorization.approval_policy,
        mez_agent::ApprovalPolicy::Ask
    );
}

/// Verifies explicit backends fail closed when their OS confinement mechanism
/// is unavailable on the injected host platform rather than entering an
/// incompatible runtime dispatch path.
#[test]
fn runtime_rejects_explicit_backends_on_incompatible_platforms() {
    for (platform, backend, expected) in [
        (
            crate::security::sandbox::SandboxPlatformAvailability::Linux {
                bubblewrap_available: true,
            },
            "seatbelt",
            "unsupported on this platform",
        ),
        (
            crate::security::sandbox::SandboxPlatformAvailability::MacOs {
                seatbelt_available: true,
            },
            "bubblewrap",
            "unsupported on this platform",
        ),
    ] {
        let error = runtime_configured_permissions_from_config_for_platform(
            &serde_json::json!({"permissions": {"sandbox": backend}}),
            platform,
        )
        .unwrap_err();

        assert!(error.message().contains(expected), "{error:?}");
    }
}

/// Verifies live config application adds user skill and macro directories to
/// sandbox authority without replacing explicitly configured resource scopes.
#[test]
fn runtime_adds_user_authoring_directories_to_sandbox_scopes() {
    let mut service = test_runtime_service();
    let config_root = temp_root("runtime-user-authoring-sandbox-scopes");
    service.set_config_root(config_root.clone());

    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[permissions]\nread_scopes = [\"src\"]\nwrite_scopes = [\"target\"]\n"
                .to_string(),
        }])
        .unwrap();

    let configured = service.configured_permissions();
    let skills = config_root
        .join(crate::integrations::skills::SKILLS_DIRECTORY_NAME)
        .to_string_lossy()
        .into_owned();
    let macros = config_root
        .join(crate::integrations::macros::MACROS_DIRECTORY_NAME)
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        configured.resources.read_scopes,
        vec!["src".to_string(), skills.clone(), macros.clone()]
    );
    assert_eq!(
        configured.resources.write_scopes,
        vec!["target".to_string(), skills, macros]
    );
}

/// Existing macOS toolchain roots extend active Seatbelt reads only. They
/// never replace explicit filesystem authority or become write scopes, and
/// switching to policy-only removes the backend-owned reads.
#[cfg(target_os = "macos")]
#[test]
fn runtime_seatbelt_toolchain_reads_are_additive_and_backend_scoped() {
    let socket = std::env::current_dir()
        .unwrap()
        .join("target/mez-seatbelt-toolchain-scopes/control.sock");
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new()
        .control_socket(socket)
        .build();
    let seatbelt = runtime_configured_permissions_from_config(&serde_json::json!({
        "permissions": {
            "sandbox": "seatbelt",
            "read_scopes": ["src"],
            "write_scopes": ["target"]
        }
    }))
    .unwrap();
    service.integration.replace_configured_permissions(seatbelt);
    let status = service.primary_path_scope_status("%1");
    let roots = crate::security::sandbox::seatbelt::macos_toolchain_read_subpaths();
    assert_eq!(status.provenance, "explicit");
    assert_eq!(status.read_scopes.first().map(String::as_str), Some("src"));
    for root in roots {
        assert!(status.read_scopes.iter().any(|scope| scope == root));
    }
    assert_eq!(status.write_scopes, vec!["target"]);

    let policy_only = runtime_configured_permissions_from_config(&serde_json::json!({
        "permissions": {
            "sandbox": "policy-only",
            "read_scopes": ["src"],
            "write_scopes": ["target"]
        }
    }))
    .unwrap();
    service
        .integration
        .replace_configured_permissions(policy_only);
    let status = service.primary_path_scope_status("%1");
    assert_eq!(status.read_scopes, vec!["src"]);
    assert_eq!(status.write_scopes, vec!["target"]);
}

/// Seatbelt toolchain reads do not displace the deepest trusted project root
/// or grant write authority outside that root.
#[cfg(target_os = "macos")]
#[test]
fn runtime_seatbelt_toolchain_reads_preserve_trusted_project_fallback() {
    let project = std::env::current_dir().unwrap().join(format!(
        "target/mez-toolchain-trust-{}",
        rand::random::<u64>()
    ));
    fs::create_dir_all(&project).unwrap();
    let project = fs::canonicalize(&project).unwrap();
    let socket = project.join("control.sock");
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new()
        .control_socket(socket)
        .build();
    let seatbelt = runtime_configured_permissions_from_config(&serde_json::json!({
        "permissions": {"sandbox": "seatbelt"}
    }))
    .unwrap();
    service.integration.replace_configured_permissions(seatbelt);
    let mut trust = ProjectTrustStore::default();
    trust
        .decide_at(project.clone(), TrustDecision::Trusted, None, 1)
        .unwrap();
    service.set_project_trust_store(trust, None);
    service.set_pane_current_working_directory("%1".to_string(), project.clone());

    let status = service.primary_path_scope_status("%1");
    let expected = project.to_string_lossy().into_owned();
    assert_eq!(status.provenance, "trusted-project");
    assert_eq!(
        status.trusted_project_root.as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(status.write_scopes, vec![expected.clone()]);
    assert_eq!(status.read_scopes.first(), Some(&expected));
    for root in crate::security::sandbox::seatbelt::macos_toolchain_read_subpaths() {
        assert!(status.read_scopes.iter().any(|scope| scope == root));
        assert!(!status.write_scopes.iter().any(|scope| scope == root));
    }
    fs::remove_dir_all(project).unwrap();
}

/// Verifies configured absolute read scopes accept ordinary files and Unix
/// sockets while write scopes continue to reject socket endpoints.
#[cfg(unix)]
#[test]
fn runtime_allows_unix_sockets_in_configured_read_scopes() {
    use std::os::unix::net::UnixListener;

    let root = std::path::PathBuf::from("/tmp").join(format!("mez-scope-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let regular_file = root.join("allowed.txt");
    let socket = root.join("daemon.sock");
    fs::write(&regular_file, "allowed").unwrap();
    let _listener = UnixListener::bind(&socket).unwrap();

    let configured = runtime_configured_permissions_from_config(&serde_json::json!({
        "permissions": {
            "read_scopes": [regular_file, socket],
            "write_scopes": [root]
        }
    }));
    assert!(configured.is_ok(), "{configured:?}");

    let error = runtime_configured_permissions_from_config(&serde_json::json!({
        "permissions": {"write_scopes": [socket]}
    }))
    .unwrap_err();
    assert!(
        error
            .message()
            .contains("must reference a regular file or directory"),
        "{error}"
    );

    drop(_listener);
    fs::remove_dir_all(root).unwrap();
}

/// Verifies permission status distinguishes explicit Bubblewrap scopes from
/// their effective active-pane authority without inventing a trusted root.
#[test]
fn runtime_permission_status_reports_explicit_scope_provenance() {
    let mut service = test_runtime_service();
    let configured = runtime_configured_permissions_from_config(&serde_json::json!({
        "permissions": {
            "sandbox": "bubblewrap",
            "read_scopes": ["src"],
            "write_scopes": ["target"]
        }
    }))
    .unwrap();
    service
        .integration
        .replace_configured_permissions(configured);

    let status = service.primary_path_scope_status("%1");
    let display =
        crate::runtime::commands_support::runtime_permission_policy_display(&service, "%1");

    assert_eq!(status.provenance, "explicit");
    assert_eq!(status.read_scopes, vec!["src"]);
    assert_eq!(status.write_scopes, vec!["target"]);
    assert!(status.trusted_project_root.is_none());
    assert!(
        display.contains("effective_scope_provenance=explicit"),
        "{display}"
    );
    assert!(display.contains("trusted_project_root=none"), "{display}");
    let executable_available = crate::security::sandbox::sandbox_executable_available(
        std::path::Path::new("/usr/bin/bwrap"),
    );
    assert!(
        display.contains(if executable_available {
            "sandbox_effective=bubblewrap"
        } else {
            "sandbox_effective=unavailable"
        }),
        "{display}"
    );
    assert!(display.contains("sandbox_enforcement=none"), "{display}");
    assert!(display.contains("network_mode=unknown"), "{display}");
    assert!(
        display.contains(if executable_available {
            "sandbox_reason=not-probed"
        } else {
            "sandbox_reason=backend-unavailable"
        }),
        "{display}"
    );
    for restriction in crate::security::sandbox::BUBBLEWRAP_RESTRICTION_IDS {
        assert!(display.contains(restriction), "{display}");
    }
}

/// Verifies a trusted-project default reports the selected deepest root and
/// the same effective read/write authority surfaced to Bubblewrap.
#[test]
fn runtime_permission_status_reports_trusted_project_scope_provenance() {
    let root = temp_root("runtime-permission-status-trusted-project");
    let project_root = root.join("project");
    let nested = project_root.join("src");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(&nested).unwrap();
    let mut service = test_runtime_service();
    let configured = runtime_configured_permissions_from_config(&serde_json::json!({
        "permissions": {"sandbox": "bubblewrap"}
    }))
    .unwrap();
    service
        .integration
        .replace_configured_permissions(configured);
    let mut trust_store = ProjectTrustStore::default();
    trust_store
        .decide_at(
            project_root.clone(),
            TrustDecision::Trusted,
            Some(project_root.join(".git")),
            1,
        )
        .unwrap();
    service.set_project_trust_store(trust_store, None);
    service.set_pane_current_working_directory("%1".to_string(), nested);

    let status = service.primary_path_scope_status("%1");
    let display =
        crate::runtime::commands_support::runtime_permission_policy_display(&service, "%1");
    let expected = project_root.to_string_lossy().into_owned();

    assert_eq!(status.provenance, "trusted-project");
    assert_eq!(status.read_scopes, vec![expected.clone()]);
    assert_eq!(status.write_scopes, vec![expected.clone()]);
    assert_eq!(
        status.trusted_project_root.as_deref(),
        Some(expected.as_str())
    );
    assert!(
        display.contains("effective_scope_provenance=trusted-project"),
        "{display}"
    );
    assert!(
        display.contains(&format!("trusted_project_root={expected}")),
        "{display}"
    );
    fs::remove_dir_all(root).unwrap();
}

/// Verifies ensure private socket directory rejects group permissions.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn ensure_private_socket_directory_rejects_group_permissions() {
    let root = std::env::temp_dir().join(format!("mez-runtime-test-mode-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

    let error = ensure_private_socket_directory(&root, effective_uid()).unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::Forbidden);

    let _ = fs::remove_dir_all(&root);
}

/// Verifies runtime control approval methods use runtime owned queue.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn runtime_control_approval_methods_use_runtime_owned_queue() {
    let mut service = test_runtime_service();
    let audit_root = temp_root("runtime-approval-audit");
    let audit_path = audit_root.join("audit.jsonl");
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: true,
        path: audit_path.clone(),
        hash_chain: false,
        required: true,
    }));
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let approval_id = service
        .queue_blocked_approval(BlockedApprovalRequest {
            id: String::new(),
            requesting_agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            parent_agent_chain: vec!["agent-%1".to_string()],
            action_kind: "shell_command".to_string(),
            action_summary: "cargo test".to_string(),
            declared_effects: vec!["process_control".to_string()],
            matched_rules: vec!["default.prompt".to_string()],
            read_scopes: vec![".".to_string()],
            write_scopes: Vec::new(),
            cooperation_mode: None,
            created_at_unix_seconds: None,
            decided_at_unix_seconds: None,
            decided_by_client_id: None,
            state: mez_agent::permissions::BlockedApprovalState::Approved,
            decision: Some(mez_agent::permissions::ApprovalDecision::Disapprove),
            redirect_instruction: Some("ignored by create".to_string()),
        })
        .unwrap();

    let mut connection = ControlConnectionState::trusted_existing_client(primary.clone());
    let list = encode_control_body(
        r#"{"jsonrpc":"2.0","id":"list","method":"approval/list","params":{}}"#,
    );
    let (list_output, _) = service
        .handle_control_input_for_connection(&list, 4096, &mut connection)
        .unwrap();
    let (list_body, _) = decode_control_frame(&list_output, 4096).unwrap();
    assert!(list_body.contains(&format!(r#""approval_id":"{}""#, approval_id)));
    assert!(list_body.contains(r#""state":"pending""#), "{list_body}");
    assert!(list_body.contains(r#""created_at":""#), "{list_body}");
    assert!(list_body.contains(r#""decided_at":null"#), "{list_body}");

    let decide = encode_control_body(&format!(
        r#"{{"jsonrpc":"2.0","id":"decide","method":"approval/decide","params":{{"approval_id":"{}","decision":"approve","scope":{{"persistence":"session","command_prefix":["cargo","test"]}},"idempotency_key":"approval-decision"}}}}"#,
        approval_id
    ));
    let (decide_output, _) = service
        .handle_control_input_for_connection(&decide, 4096, &mut connection)
        .unwrap();
    let (decide_body, _) = decode_control_frame(&decide_output, 4096).unwrap();
    assert!(
        decide_body.contains(r#""state":"approved""#),
        "{decide_body}"
    );
    assert!(decide_body.contains(r#""decided_at":""#), "{decide_body}");
    assert!(
        decide_body.contains(&format!(r#""decided_by_client_id":"{}""#, primary)),
        "{decide_body}"
    );
    assert_eq!(
        service.blocked_approvals().get(&approval_id).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Approved
    );
    assert_eq!(
        service
            .permission_policy()
            .evaluate_shell_command("cargo test"),
        RuleDecision::Allow
    );
    assert!(
        service.permission_policy().rules().iter().any(|rule| {
            rule.scope == CommandRuleScope::Session
                && matches!(rule.rule_match, RuleMatch::ExactSha256 { .. })
                && rule.decision == RuleDecision::Allow
        }),
        "approval/decide scope should control persisted exact command rules"
    );

    let approved_list = encode_control_body(
        r#"{"jsonrpc":"2.0","id":"approved-list","method":"approval/list","params":{"state":"approved"}}"#,
    );
    let (approved_output, _) = service
        .handle_control_input_for_connection(&approved_list, 4096, &mut connection)
        .unwrap();
    let (approved_body, _) = decode_control_frame(&approved_output, 4096).unwrap();
    assert!(
        approved_body.contains(&format!(r#""approval_id":"{}""#, approval_id)),
        "{approved_body}"
    );

    let pending_list = encode_control_body(
        r#"{"jsonrpc":"2.0","id":"pending-list","method":"approval/list","params":{"state":"pending"}}"#,
    );
    let (pending_output, _) = service
        .handle_control_input_for_connection(&pending_list, 4096, &mut connection)
        .unwrap();
    let (pending_body, _) = decode_control_frame(&pending_output, 4096).unwrap();
    assert!(pending_body.contains(r#""approvals":[]"#), "{pending_body}");

    let (repeated_output, _) = service
        .handle_control_input_for_connection(&decide, 4096, &mut connection)
        .unwrap();
    let (repeated_body, _) = decode_control_frame(&repeated_output, 4096).unwrap();
    assert_eq!(repeated_body, decide_body);

    let primary_events = service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(
        primary_events.iter().any(|event| {
            event.kind == EventKind::ApprovalChanged
                && event
                    .payload
                    .contains(&format!(r#""approval_id":"{}""#, approval_id))
        }),
        "{primary_events:?}"
    );
    let audit = fs::read_to_string(&audit_path).unwrap();
    assert!(audit.contains(r#""event_type":"approval""#), "{audit}");
    assert!(audit.contains(r#""action":"prompt""#), "{audit}");
    assert!(audit.contains(r#""outcome":"prompted""#), "{audit}");
    assert!(audit.contains(r#""outcome":"started""#), "{audit}");
    assert!(audit.contains(r#""outcome":"applied""#), "{audit}");
    assert!(
        audit.contains(&format!(r#""approval_id":"{approval_id}""#)),
        "{audit}"
    );
    let _ = fs::remove_dir_all(audit_root);
}

/// Verifies that project-persistent approval choices create and update the
/// project-local Mezzanine config with exact command rules for the command
/// arguments the user actually reviewed. This keeps the prompt workflow
/// config-driven: allow-forever writes an allow rule, deny writes a deny rule,
/// and future decisions are evaluated from the project overlay rather than a
/// hard-coded command blocklist.
///
/// Project persistence must fail closed before deciding the approval when no
/// explicit trust store and trusted record bind the captured project root.
#[test]
fn runtime_control_project_approval_requires_explicit_trust_before_deciding() {
    let root = temp_root("runtime-project-approval-requires-trust");
    fs::create_dir_all(root.join(".git")).unwrap();
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let descriptor = service.initial_pane_descriptor().unwrap();
    service
        .start_pane_process_with_start_directory(descriptor, Some("cat"), Some(&root))
        .unwrap();
    let approval_id = service
        .queue_blocked_approval(BlockedApprovalRequest {
            id: String::new(),
            requesting_agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            parent_agent_chain: vec!["agent-%1".to_string()],
            action_kind: "shell_command".to_string(),
            action_summary: "mez-test-command --flag".to_string(),
            declared_effects: vec!["unknown command effects".to_string()],
            matched_rules: vec!["default.prompt".to_string()],
            read_scopes: Vec::new(),
            write_scopes: Vec::new(),
            cooperation_mode: None,
            created_at_unix_seconds: None,
            decided_at_unix_seconds: None,
            decided_by_client_id: None,
            state: mez_agent::permissions::BlockedApprovalState::Pending,
            decision: None,
            redirect_instruction: None,
        })
        .unwrap();

    let response = service.dispatch_runtime_control_body(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"requires-trust","method":"approval/decide","params":{{"approval_id":"{}","decision":"approve","scope":{{"persistence":"project"}},"idempotency_key":"requires-trust"}}}}"#,
            approval_id
        ),
        &primary,
    );

    assert!(
        response.contains("project approval persistence requires a project trust store"),
        "{response}"
    );
    assert_eq!(
        service.blocked_approvals().get(&approval_id).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Pending
    );
    assert!(!root.join(".mezzanine/config.toml").exists());

    service.terminate_all_pane_processes().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// Verifies a client cannot redirect project approval persistence by asserting
/// a project root different from the runtime-captured approval root.
#[test]
fn runtime_control_project_approval_rejects_mismatched_project_root_assertion() {
    let root = temp_root("runtime-project-approval-root-assertion");
    let other_root = temp_root("runtime-project-approval-other-root");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(other_root.join(".git")).unwrap();
    let mut trust_store = ProjectTrustStore::default();
    trust_store
        .decide_at(
            root.clone(),
            TrustDecision::Trusted,
            Some(root.join(".git")),
            1,
        )
        .unwrap();
    let mut service = test_runtime_service();
    service.set_project_trust_store(trust_store, None);
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let descriptor = service.initial_pane_descriptor().unwrap();
    service
        .start_pane_process_with_start_directory(descriptor, Some("sleep 30"), Some(&root))
        .unwrap();
    let approval_id = service
        .queue_blocked_approval(BlockedApprovalRequest {
            id: String::new(),
            requesting_agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            parent_agent_chain: vec!["agent-%1".to_string()],
            action_kind: "shell_command".to_string(),
            action_summary: "mez-test-command --flag".to_string(),
            declared_effects: vec!["unknown command effects".to_string()],
            matched_rules: vec!["default.prompt".to_string()],
            read_scopes: Vec::new(),
            write_scopes: Vec::new(),
            cooperation_mode: None,
            created_at_unix_seconds: None,
            decided_at_unix_seconds: None,
            decided_by_client_id: None,
            state: mez_agent::permissions::BlockedApprovalState::Pending,
            decision: None,
            redirect_instruction: None,
        })
        .unwrap();

    let response = service.dispatch_runtime_control_body(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"mismatched-root","method":"approval/decide","params":{{"approval_id":"{}","decision":"approve","scope":{{"persistence":"project","project_root":"{}"}},"idempotency_key":"mismatched-root"}}}}"#,
            approval_id,
            json_escape(&other_root.to_string_lossy())
        ),
        &primary,
    );

    assert!(
        response.contains("does not match the captured project root"),
        "{response}"
    );
    let working_directory_response = service.dispatch_runtime_control_body(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"mismatched-working-directory","method":"approval/decide","params":{{"approval_id":"{}","decision":"approve","scope":{{"persistence":"project","project_root":"{}","working_directory":"{}"}},"idempotency_key":"mismatched-working-directory"}}}}"#,
            approval_id,
            json_escape(&root.to_string_lossy()),
            json_escape(&other_root.to_string_lossy())
        ),
        &primary,
    );
    assert!(
        working_directory_response.contains("does not match the captured working directory"),
        "{working_directory_response}"
    );
    let digest_response = service.dispatch_runtime_control_body(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"mismatched-digest","method":"approval/decide","params":{{"approval_id":"{}","decision":"approve","scope":{{"persistence":"project","project_root":"{}","working_directory":"{}","exact_sha256":"0000000000000000000000000000000000000000000000000000000000000000"}},"idempotency_key":"mismatched-digest"}}}}"#,
            approval_id,
            json_escape(&root.to_string_lossy()),
            json_escape(&root.to_string_lossy())
        ),
        &primary,
    );
    assert!(
        digest_response.contains("does not match the captured command"),
        "{digest_response}"
    );
    assert_eq!(
        service.blocked_approvals().get(&approval_id).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Pending
    );
    assert!(!root.join(".mezzanine/config.toml").exists());
    assert!(!other_root.join(".mezzanine/config.toml").exists());

    service.terminate_all_pane_processes().unwrap();
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(other_root);
}

/// Verifies that project-persistent approval choices create and update the
/// project-local Mezzanine config with exact command rules for the command
/// arguments the user actually reviewed. This keeps the prompt workflow
/// config-driven: allow-forever writes an allow rule, deny writes a deny rule,
/// and future decisions are evaluated from the project overlay rather than a
/// hard-coded command blocklist.
#[test]
fn runtime_control_project_approval_decisions_persist_exact_command_rules() {
    let root = temp_root("runtime-project-approval-rules");
    fs::create_dir_all(root.join(".git")).unwrap();
    let mut trust_store = ProjectTrustStore::default();
    trust_store
        .decide_at(
            root.clone(),
            TrustDecision::Trusted,
            Some(root.join(".git")),
            1,
        )
        .unwrap();
    let mut service = test_runtime_service();
    service.set_project_trust_store(trust_store, None);
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    service.set_pane_current_working_directory("%1".to_string(), root.clone());

    let allow_id = service
        .queue_blocked_approval(BlockedApprovalRequest {
            id: String::new(),
            requesting_agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            parent_agent_chain: vec!["agent-%1".to_string()],
            action_kind: "shell_command".to_string(),
            action_summary: "mez-test-command --flag".to_string(),
            declared_effects: vec!["unknown command effects".to_string()],
            matched_rules: vec!["default.prompt".to_string()],
            read_scopes: Vec::new(),
            write_scopes: Vec::new(),
            cooperation_mode: None,
            created_at_unix_seconds: None,
            decided_at_unix_seconds: None,
            decided_by_client_id: None,
            state: mez_agent::permissions::BlockedApprovalState::Pending,
            decision: None,
            redirect_instruction: None,
        })
        .unwrap();
    let deny_id = service
        .queue_blocked_approval(BlockedApprovalRequest {
            id: String::new(),
            requesting_agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            parent_agent_chain: vec!["agent-%1".to_string()],
            action_kind: "shell_command".to_string(),
            action_summary: "mez-test-command --delete".to_string(),
            declared_effects: vec!["unknown command effects".to_string()],
            matched_rules: vec!["default.prompt".to_string()],
            read_scopes: Vec::new(),
            write_scopes: Vec::new(),
            cooperation_mode: None,
            created_at_unix_seconds: None,
            decided_at_unix_seconds: None,
            decided_by_client_id: None,
            state: mez_agent::permissions::BlockedApprovalState::Pending,
            decision: None,
            redirect_instruction: None,
        })
        .unwrap();

    let changed_directory = temp_root("runtime-project-approval-directory-change");
    fs::create_dir_all(changed_directory.join(".git")).unwrap();
    service.set_pane_current_working_directory("%1".to_string(), changed_directory.clone());

    let allow = service.dispatch_runtime_control_body(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"allow-project","method":"approval/decide","params":{{"approval_id":"{}","decision":"approve","scope":{{"persistence":"project"}},"idempotency_key":"allow-project"}}}}"#,
            allow_id
        ),
        &primary,
    );
    assert!(allow.contains(r#""state":"approved""#), "{allow}");

    let deny = service.dispatch_runtime_control_body(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"deny-project","method":"approval/decide","params":{{"approval_id":"{}","decision":"disapprove","scope":{{"persistence":"project"}},"idempotency_key":"deny-project"}}}}"#,
            deny_id
        ),
        &primary,
    );
    assert!(deny.contains(r#""state":"disapproved""#), "{deny}");

    let project_config = root.join(".mezzanine/config.toml");
    assert!(!changed_directory.join(".mezzanine/config.toml").exists());
    let config_text = fs::read_to_string(&project_config).unwrap();
    assert!(
        config_text.contains(r#"match = "exact_sha256""#),
        "{config_text}"
    );
    assert!(
        config_text.contains(r#"decision = "allow""#),
        "{config_text}"
    );
    assert!(
        config_text.contains(r#"decision = "deny""#),
        "{config_text}"
    );
    assert_eq!(
        service
            .permission_policy()
            .evaluate_shell_command("mez-test-command --flag"),
        RuleDecision::Allow
    );
    assert_eq!(
        service
            .permission_policy()
            .evaluate_shell_command("mez-test-command --delete"),
        RuleDecision::Forbid
    );
    assert_eq!(
        service
            .permission_policy()
            .evaluate_shell_command("mez-test-command --flag extra"),
        RuleDecision::Prompt
    );
    assert_eq!(
        service
            .permission_policy()
            .evaluate_shell_command("mez-test-command --delete --dry-run"),
        RuleDecision::Prompt
    );
    assert!(
        service.permission_policy().rules().iter().any(|rule| {
            rule.scope == CommandRuleScope::Project
                && matches!(rule.rule_match, RuleMatch::ExactSha256 { .. })
                && rule.decision == RuleDecision::Allow
        }),
        "project approval should load an exact allow rule into the runtime policy"
    );
    assert!(
        service.permission_policy().rules().iter().any(|rule| {
            rule.scope == CommandRuleScope::Project
                && matches!(rule.rule_match, RuleMatch::ExactSha256 { .. })
                && rule.decision == RuleDecision::Forbid
        }),
        "project approval should load an exact deny rule into the runtime policy"
    );

    service.terminate_all_pane_processes().unwrap();
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(changed_directory);
}

/// A trusted project may share the user's config directory, but its approval
/// must not replace or reclassify the primary document.
#[test]
fn runtime_project_approval_refuses_active_primary_overlap() {
    let root = temp_root("runtime-project-approval-overlap");
    fs::create_dir_all(root.join(".git")).unwrap();
    let project_config = root.join(".mezzanine/config.toml");
    fs::create_dir_all(project_config.parent().unwrap()).unwrap();
    let mut trust = ProjectTrustStore::default();
    trust
        .decide_at(
            root.clone(),
            TrustDecision::Trusted,
            Some(root.join(".git")),
            1,
        )
        .unwrap();
    let mut service = test_runtime_service();
    service.set_project_trust_store(trust, None);
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".into(),
            path: Some(project_config.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[history]\nlines=10\n".into(),
        }])
        .unwrap();
    let newer = "[search]\ndefault_profile='duckduckgo'\n";
    fs::write(&project_config, newer).unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    service.set_pane_current_working_directory("%1".to_string(), root.clone());
    let approval = service
        .queue_blocked_approval(BlockedApprovalRequest {
            id: String::new(),
            requesting_agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            parent_agent_chain: vec!["agent-%1".into()],
            action_kind: "shell_command".into(),
            action_summary: "mez-test-command --flag".into(),
            declared_effects: vec![],
            matched_rules: vec![],
            read_scopes: vec![],
            write_scopes: vec![],
            cooperation_mode: None,
            created_at_unix_seconds: None,
            decided_at_unix_seconds: None,
            decided_by_client_id: None,
            state: mez_agent::permissions::BlockedApprovalState::Pending,
            decision: None,
            redirect_instruction: None,
        })
        .unwrap();
    let refusal = service.dispatch_runtime_control_body(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"overlap","method":"approval/decide","params":{{"approval_id":"{approval}","decision":"approve","scope":{{"persistence":"project"}},"idempotency_key":"overlap"}}}}"#
        ),
        &primary,
    );
    assert!(
        refusal.contains("cannot target the active primary file"),
        "{refusal}"
    );
    assert_eq!(
        service.blocked_approvals().get(&approval).unwrap().state,
        mez_agent::permissions::BlockedApprovalState::Pending
    );
    assert_eq!(service.config_layers()[0].scope, ConfigScope::Primary);
    assert_eq!(fs::read_to_string(&project_config).unwrap(), newer);
    assert!(
        service
            .drain_config_persistence_transition()
            .side_effects
            .is_empty()
    );
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies runtime approval disapproval focuses blocked agent pane.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn runtime_approval_disapproval_focuses_blocked_agent_pane() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let blocked_pane = service
        .session
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    service.session.select_pane(&primary, "%1").unwrap();
    service
        .agent_shell_store_mut()
        .ensure_session(blocked_pane.as_str())
        .unwrap();
    let approval_id = service
        .queue_blocked_approval(BlockedApprovalRequest {
            id: String::new(),
            requesting_agent_id: format!("agent-{blocked_pane}"),
            pane_id: blocked_pane.to_string(),
            parent_agent_chain: vec![format!("agent-{blocked_pane}")],
            action_kind: "shell_command".to_string(),
            action_summary: "env".to_string(),
            declared_effects: vec!["approval required".to_string()],
            matched_rules: vec!["runtime.agent_action_blocked".to_string()],
            read_scopes: Vec::new(),
            write_scopes: Vec::new(),
            cooperation_mode: None,
            created_at_unix_seconds: None,
            decided_at_unix_seconds: None,
            decided_by_client_id: None,
            state: mez_agent::permissions::BlockedApprovalState::Pending,
            decision: None,
            redirect_instruction: None,
        })
        .unwrap();

    let response = service.dispatch_runtime_control_body(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"deny","method":"approval/decide","params":{{"approval_id":"{}","decision":"disapprove","idempotency_key":"deny-blocked-agent"}}}}"#,
            approval_id
        ),
        &primary,
    );

    assert!(response.contains(r#""state":"disapproved""#), "{response}");
    assert_eq!(
        service
            .session()
            .active_window()
            .unwrap()
            .active_pane()
            .id
            .as_str(),
        blocked_pane.as_str()
    );
    assert_eq!(
        service
            .agent_shell_store()
            .get(blocked_pane.as_str())
            .map(|session| session.visibility),
        Some(AgentShellVisibility::Visible)
    );
}

/// Verifies that runtime config application fails closed when a layer attempts
/// to enter approval bypass directly. Bypass activation must stay tied to the
/// explicit primary-authorized command path rather than a passive config load
/// or live config reload.
#[test]
fn runtime_rejects_config_enabled_approval_bypass_mode() {
    let mut service = test_runtime_service();
    let error = service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[permissions]\nbypass_mode = true\n".to_string(),
        }])
        .unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::Config);
    assert!(
        error
            .message()
            .contains("permissions.bypass_mode cannot be enabled from configuration"),
        "{}",
        error.message()
    );
    assert!(!service.permission_policy().approval_bypass());
}

/// Verifies that unknown project-trust method names do not enter the runtime's
/// project-trust dispatcher. Unsupported names must remain ordinary JSON-RPC
/// method-not-found errors rather than reporting a project-trust implementation
/// placeholder, because only the advertised project trust methods are valid.
#[test]
fn runtime_unknown_project_trust_method_uses_generic_method_not_found() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();

    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"unknown","method":"project/trust/archive","params":{}}"#,
        &primary,
    );

    assert!(
        response.contains(r#""mezzanine_code":"method_not_found""#),
        "{response}"
    );
    assert!(
        response.contains("unknown control method `project/trust/archive`"),
        "{response}"
    );
    assert!(!response.contains("project trust method"), "{response}");
}

/// Deferred configuration consumes the worker's provider list, but only for
/// the original installed store. Neither a second read nor matching paths
/// can substitute for that observation.
#[test]
fn runtime_prompt_overlay_uses_observed_provider_metadata() {
    use crate::security::auth::{AuthMetadata, AuthPaths, AuthStore};
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    for replace_store in [false, true] {
        let mut service = test_runtime_service();
        let root = temp_root("prompt-overlay-provider-metadata");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join(".mezzanine")).unwrap();
        fs::write(
            root.join(".mezzanine/config.toml"),
            format!(
                "version = {}\n[history]\nlines = 7\n",
                crate::config::CURRENT_CONFIG_SCHEMA_VERSION
            ),
        )
        .unwrap();
        let mut trust = ProjectTrustStore::default();
        trust
            .decide(root.clone(), TrustDecision::Trusted, None)
            .unwrap();
        service.set_project_trust_store(trust, None);
        service.set_pane_current_working_directory("%1".to_string(), root.clone());
        let auth_root = root.join("user");
        let auth = AuthStore::new(AuthPaths::under_config_root(&auth_root));
        let metadata = auth
            .write_metadata(&AuthMetadata::new("anthropic", "default"))
            .unwrap();
        service.set_auth_store(auth);
        let before = service.config_layers().to_vec();
        let observation = service
            .capture_prompt_overlay_work("%1")
            .execute()
            .unwrap()
            .observe_for_adoption();
        assert!(observation.admits_prompt());

        fs::remove_file(metadata).unwrap();
        if replace_store {
            service.set_auth_store(AuthStore::new(AuthPaths::under_config_root(&auth_root)));
        }
        let result = service.adopt_prompt_overlay("%1", Ok(observation), true);
        fs::remove_dir_all(root).unwrap();

        if replace_store {
            assert!(result.is_err());
            assert_eq!(service.config_layers(), before);
        } else {
            result.unwrap();
            assert_ne!(service.config_layers(), before);
            assert!(service.provider_registry().provider("anthropic").is_some());
        }
    }
}

/// Deferred refresh keeps live overrides above the root-to-leaf project group.
#[test]
fn runtime_prompt_overlay_preserves_live_override_across_parent_insertion() {
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("prompt-overlay-live-precedence");
    let child = root.join("child");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(child.join(".mezzanine")).unwrap();
    let write_overlay = |dir: &Path, lines| {
        fs::write(
            dir.join(".mezzanine/config.toml"),
            format!(
                "version = {}\n[history]\nlines = {lines}\n",
                crate::config::CURRENT_CONFIG_SCHEMA_VERSION
            ),
        )
        .unwrap();
    };
    write_overlay(&child, 7);
    let mut trust = ProjectTrustStore::default();
    trust
        .decide(root.clone(), TrustDecision::Trusted, None)
        .unwrap();
    trust
        .decide(child.clone(), TrustDecision::Trusted, None)
        .unwrap();
    service.set_project_trust_store(trust, None);
    service.set_pane_current_working_directory("%1", child.clone());
    let refresh = |service: &mut RuntimeSessionService| {
        let observed = service
            .capture_prompt_overlay_work("%1")
            .execute()
            .unwrap()
            .observe_for_adoption();
        assert!(observed.admits_prompt());
        service
            .adopt_prompt_overlay("%1", Ok(observed), true)
            .unwrap();
    };
    refresh(&mut service);
    assert_eq!(service.terminal_history_limit(), 7);
    let reply = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"set","method":"config/set","params":{"path":"history.lines","value":5,"persist":{"scope":"live"},"idempotency_key":"overlay-live-set"}}"#,
        &primary,
    );
    assert!(reply.contains(r#""applied":true"#), "{reply}");
    let generation = service.session.config_generation;
    assert_eq!(service.terminal_history_limit(), 5);
    refresh(&mut service);
    assert_eq!(service.terminal_history_limit(), 5);
    assert_eq!(service.session.config_generation, generation);

    fs::create_dir_all(root.join(".mezzanine")).unwrap();
    write_overlay(&root, 9);
    refresh(&mut service);
    assert_eq!(service.terminal_history_limit(), 5);
    let project_paths: Vec<_> = service
        .config_layers()
        .iter()
        .filter(|layer| layer.scope == ConfigScope::ProjectOverlay)
        .map(|layer| layer.path.clone().unwrap())
        .collect();
    assert_eq!(
        project_paths,
        [
            root.join(".mezzanine/config.toml"),
            child.join(".mezzanine/config.toml")
        ]
    );
    let reply = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"unset","method":"config/unset","params":{"path":"history.lines","persist":{"scope":"live"},"idempotency_key":"overlay-live-unset"}}"#,
        &primary,
    );
    assert!(reply.contains(r#""applied":true"#), "{reply}");
    assert_eq!(service.terminal_history_limit(), 7);
    fs::remove_dir_all(root).unwrap();
}

/// Only an overlay that can change the full action catalog needs to bind an
/// otherwise unbound conversation to the outgoing catalog.
#[test]
fn runtime_prompt_overlay_freezes_only_changed_static_catalog() {
    for changes_catalog in [false, true] {
        let mut service = test_runtime_service();
        let root = temp_root("prompt-overlay-static-catalog");
        fs::create_dir(root.join(".git")).unwrap();
        let overlay_dir = root.join(".mezzanine");
        fs::create_dir(&overlay_dir).unwrap();
        let actions = if changes_catalog {
            r#"["say"]"#
        } else {
            r#"["say", "shell_command"]"#
        };
        fs::write(
            overlay_dir.join("config.toml"),
            format!(
                "version = {}\n[history]\nlines = 7\n[agents]\nenabled_actions = {actions}\n",
                crate::config::CURRENT_CONFIG_SCHEMA_VERSION
            ),
        )
        .unwrap();
        let mut trust = ProjectTrustStore::default();
        trust
            .decide(root.clone(), TrustDecision::Trusted, None)
            .unwrap();
        service.set_project_trust_store(trust, None);
        service.set_pane_current_working_directory("%1".to_string(), root.clone());
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "primary".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: "[agents]\nenabled_actions = [\"say\", \"shell_command\"]\n".into(),
            }])
            .unwrap();
        let outgoing = service.agent_enabled_actions().clone();
        let store_root = root.join("transcripts");
        let store = AgentTranscriptStore::new(store_root.clone());
        service.set_agent_transcript_store(store.clone());
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        let conversation = service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .session_id
            .clone();
        let before = service.config_layers().to_vec();
        let prepare = |service: &RuntimeSessionService| {
            service
                .capture_prompt_overlay_work("%1")
                .execute()
                .unwrap()
                .observe_for_adoption()
        };
        if changes_catalog {
            let stale = prepare(&service);
            assert!(stale.admits_prompt());
            let replacement = AgentTranscriptStore::new(store_root);
            service.set_agent_transcript_store(replacement.clone());
            let error = service
                .adopt_prompt_overlay("%1", Ok(stale), true)
                .unwrap_err();
            assert!(
                error.message().contains("catalog source changed"),
                "{error}"
            );
            assert_eq!(service.config_layers(), before);
            assert!(
                service
                    .agent_shell_store()
                    .get("%1")
                    .unwrap()
                    .allowed_actions
                    .is_none()
            );

            let refused = prepare(&service);
            assert!(refused.admits_prompt());
            replacement.fail_next_agent_session_metadata_write();
            assert!(
                service
                    .adopt_prompt_overlay("%1", Ok(refused), true)
                    .is_err()
            );
            assert_eq!(service.config_layers(), before);
            assert!(
                service
                    .agent_shell_store()
                    .get("%1")
                    .unwrap()
                    .allowed_actions
                    .is_none()
            );
            assert_eq!(
                replacement
                    .conversation_allowed_actions(&conversation)
                    .unwrap(),
                None
            );

            let observed_before_write = prepare(&service);
            assert!(observed_before_write.admits_prompt());
            let independently_written = mez_agent::AllowedActionSet::say_only();
            replacement
                .save_conversation_allowed_actions(
                    &conversation,
                    Some(independently_written.clone()),
                )
                .unwrap();
            let error = service
                .adopt_prompt_overlay("%1", Ok(observed_before_write), true)
                .unwrap_err();
            assert!(
                error.message().contains("catalog cannot be overwritten"),
                "{error}"
            );
            assert_eq!(service.config_layers(), before);
            assert!(
                service
                    .agent_shell_store()
                    .get("%1")
                    .unwrap()
                    .allowed_actions
                    .is_none()
            );
            assert_eq!(
                replacement
                    .conversation_allowed_actions(&conversation)
                    .unwrap(),
                Some(independently_written),
            );
            // Undo the fixture's independent write before testing a clean retry.
            replacement
                .restore_conversation_allowed_actions(&conversation, None)
                .unwrap();
        }
        let observation = prepare(&service);
        assert!(observation.admits_prompt());
        let result = service.adopt_prompt_overlay("%1", Ok(observation), true);
        result.unwrap();
        assert_eq!(
            store.conversation_allowed_actions(&conversation).unwrap(),
            changes_catalog.then(|| outgoing.clone()),
        );
        fs::remove_dir_all(root).unwrap();

        assert_eq!(service.terminal_history_limit(), 7);
        assert_eq!(
            service
                .agent_shell_store()
                .get("%1")
                .unwrap()
                .allowed_actions,
            changes_catalog.then_some(outgoing),
        );
    }
}

/// A deferred refusal contracts live trust immediately but leaves home
/// maintenance to the persistence worker, qualified by the adopted revision.
#[test]
fn runtime_prompt_overlay_queues_revision_bound_home_maintenance() {
    for (retrust, replace_root) in [(false, false), (true, false), (false, true)] {
        let mut service = test_runtime_service();
        let root = temp_root("prompt-trust-maintenance");
        let config_root = root.join("config");
        let project = root.join("project");
        fs::create_dir_all(project.join(".git")).unwrap();
        service.set_config_root(config_root.clone());
        service.set_pane_current_working_directory("%1", project.clone());
        let home =
            crate::security::sandbox::prepare_bubblewrap_managed_home(&config_root, &project)
                .unwrap();
        let database = config_root.join("project-trust.sqlite");
        let mut trust = ProjectTrustStore::default();
        trust
            .decide(project.clone(), TrustDecision::Trusted, None)
            .unwrap();
        trust.save_to_file(&database).unwrap();
        service.set_project_trust_store(trust.clone(), Some(database.clone()));

        let work = service.capture_prompt_overlay_work("%1").execute().unwrap();
        ProjectTrustStore::default()
            .save_to_file(&database)
            .unwrap();
        let observation = work.observe_for_adoption();
        assert!(!observation.admits_prompt());
        assert!(
            service
                .adopt_prompt_overlay("%1", Ok(observation), false)
                .is_err()
        );
        assert!(
            service
                .project_trust_store()
                .unwrap()
                .records()
                .next()
                .is_none()
        );
        assert!(home.host_path.exists(), "adoption must not run maintenance");

        let effects = service.drain_config_persistence_transition().side_effects;
        let [RuntimeSideEffect::MaintainRevokedHomes { work }] = effects.as_slice() else {
            panic!("expected one qualified maintenance effect: {effects:?}");
        };
        if retrust {
            trust.save_to_file(&database).unwrap();
        }
        if replace_root {
            service.set_config_root(root.join("replacement-config"));
        }
        work.clone().execute().unwrap();
        assert_eq!(home.host_path.exists(), retrust || replace_root);
        if !retrust && !replace_root {
            let replacement =
                crate::security::sandbox::prepare_bubblewrap_managed_home(&config_root, &project)
                    .unwrap();
            work.clone().execute().unwrap();
            assert!(
                replacement.host_path.exists(),
                "delivery does not replay maintenance"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }
}

/// Trust reapply announces the root selected on the worker, even if the
/// repository marker goes away after the observation cutoff.
#[test]
fn runtime_prompt_overlay_trust_reapply_uses_observed_notification_root() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("prompt-trust-reapply-notification");
    fs::create_dir(root.join(".git")).unwrap();
    let overlay_dir = root.join(".mezzanine");
    fs::create_dir(&overlay_dir).unwrap();
    let overlay = overlay_dir.join("config.toml");
    let text = format!(
        "version = {}\n[history]\nlines = 7\n",
        crate::config::CURRENT_CONFIG_SCHEMA_VERSION
    );
    fs::write(&overlay, &text).unwrap();
    let trust_path = root.join("trust.tsv");
    let mut trust = ProjectTrustStore::default();
    trust
        .decide(root.clone(), TrustDecision::Trusted, None)
        .unwrap();
    trust.save_to_file(&trust_path).unwrap();
    service.set_project_trust_store(trust, Some(trust_path.clone()));
    service.set_pane_current_working_directory("%1".to_string(), root.clone());
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "project".into(),
            path: Some(overlay),
            format: ConfigFormat::Toml,
            scope: ConfigScope::ProjectOverlay,
            trusted: true,
            text,
        }])
        .unwrap();
    assert_eq!(service.terminal_history_limit(), 7);

    let store = AgentTranscriptStore::new(root.join("transcripts"));
    service.set_agent_transcript_store(store.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let work = service.capture_prompt_overlay_work("%1").execute().unwrap();
    ProjectTrustStore::default()
        .save_to_file(&trust_path)
        .unwrap();
    let observation = work.observe_for_adoption();
    assert!(!observation.admits_prompt());
    store.fail_next_agent_session_metadata_write();
    assert!(
        service
            .adopt_prompt_overlay("%1", Ok(observation), false)
            .is_err()
    );
    assert!(
        service
            .project_trust_store()
            .unwrap()
            .records()
            .next()
            .is_none()
    );
    assert!(!service.config_layers()[0].trusted);
    assert!(service.integration.project_trust_config_apply_pending);
    assert_eq!(service.terminal_history_limit(), 7);

    // The unchanged database revision must still finish the pending apply.
    let before_retry = service.session.config_generation;
    let observation = service
        .capture_prompt_overlay_work("%1")
        .execute()
        .unwrap()
        .observe_for_adoption();
    assert!(!observation.admits_prompt());
    fs::remove_dir(root.join(".git")).unwrap();
    let result = service.adopt_prompt_overlay("%1", Ok(observation), false);
    fs::remove_dir_all(&root).unwrap();

    let error = result.unwrap_err();
    assert!(
        error
            .message()
            .contains("prompt overlay preparation is stale"),
        "{error}"
    );
    assert!(service.session.config_generation > before_retry);
    assert!(!service.integration.project_trust_config_apply_pending);
    assert_ne!(service.terminal_history_limit(), 7);
    let observed_root = format!(
        r#""project_root":"{}""#,
        json_escape(&root.to_string_lossy())
    );
    assert!(
        service
            .event_log()
            .unwrap()
            .replay_for(&EventAudience::AllPrimaries)
            .iter()
            .any(|event| event.kind == EventKind::ConfigChanged
                && event.payload.contains(r#""state":"pending""#)
                && event.payload.contains(&observed_root))
    );
}

/// A failed read of the newly selected overlay must not remove the previous
/// layer from the configuration that is still installed.
#[test]
fn runtime_project_overlay_read_failure_preserves_installed_layers() {
    let mut service = test_runtime_service();
    let root = temp_root("project-overlay-failed-read");
    let previous = root.join("previous");
    let next = root.join("next");
    for directory in [&previous, &next] {
        fs::create_dir_all(directory.join(".git")).unwrap();
        fs::create_dir_all(directory.join(".mezzanine")).unwrap();
    }
    let old_overlay = previous.join(".mezzanine/config.toml");
    let new_overlay = next.join(".mezzanine/config.toml");
    let old_text = format!(
        "version = {}\n[history]\nlines = 7\n",
        crate::config::CURRENT_CONFIG_SCHEMA_VERSION
    );
    fs::write(&old_overlay, &old_text).unwrap();
    // A regular file with invalid UTF-8 is selected but cannot be read as text.
    fs::write(&new_overlay, [0xff]).unwrap();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "project".into(),
            path: Some(old_overlay),
            format: ConfigFormat::Toml,
            scope: ConfigScope::ProjectOverlay,
            trusted: false,
            text: old_text,
        }])
        .unwrap();
    let expected = service.config_layers().to_vec();
    service.set_pane_current_working_directory("%1".to_string(), next);
    let result = service.refresh_project_config_layers_for_pane("%1");
    fs::remove_dir_all(root).unwrap();
    assert!(result.is_err(), "invalid UTF-8 must refuse refresh");
    assert_eq!(service.config_layers(), expected);
}

#[test]
fn runtime_project_overlay_audit_refusal_does_not_publish_and_is_not_shared_failure() {
    use crate::runtime::service::ProjectOverlayRefresh;
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let mut service = test_runtime_service();
    let root = temp_root("project-overlay-audit-refusal");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join(".mezzanine")).unwrap();
    let path = root.join(".mezzanine/config.toml");
    let mut trust = ProjectTrustStore::default();
    trust
        .decide(root.clone(), TrustDecision::Trusted, None)
        .unwrap();
    service.set_project_trust_store(trust, None);
    service.set_pane_current_working_directory("%1".to_string(), root.clone());
    let overlay = |format: &str| {
        format!(
            "version = {}\n[audit]\nformat = \"{format}\"\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        )
    };
    fs::write(&path, overlay("unsupported")).unwrap();
    let before = service.config_layers().to_vec();
    let generation = service.session.config_generation;
    let refusal = service.refresh_project_config_layers_for_admission("%1");
    assert!(matches!(refusal, Ok(ProjectOverlayRefresh::Refused(error))
        if error.message().contains("audit.format")));
    assert_eq!(service.config_layers(), before);
    assert_eq!(service.session.config_generation, generation);

    // A valid project setting masks the shared error until the overlay is removed.
    fs::write(&path, overlay("jsonl")).unwrap();
    service
        .replace_config_layers(vec![
            ConfigLayer {
                name: "primary".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: overlay("unsupported"),
            },
            ConfigLayer {
                name: "project".into(),
                path: Some(path.clone()),
                format: ConfigFormat::Toml,
                scope: ConfigScope::ProjectOverlay,
                trusted: true,
                text: overlay("jsonl"),
            },
        ])
        .unwrap();
    let before = service.config_layers().to_vec();
    let generation = service.session.config_generation;
    fs::remove_file(path).unwrap();
    let shared = service.refresh_project_config_layers_for_admission("%1");
    fs::remove_dir_all(root).unwrap();
    assert!(matches!(shared, Err(error) if error.message().contains("audit.format")));
    assert_eq!(service.config_layers(), before);
    assert_eq!(service.session.config_generation, generation);
}

/// A shared default can legitimately refer to a project profile. Removing
/// all project layers for diagnosis must not hide an invalid project override.
#[test]
fn runtime_project_overlay_personality_refusal_uses_the_failed_reference() {
    use crate::runtime::service::ProjectOverlayRefresh;
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let mut service = test_runtime_service();
    let root = temp_root("project-overlay-personality-refusal");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join(".mezzanine")).unwrap();
    let path = root.join(".mezzanine/config.toml");
    let mut trust = ProjectTrustStore::default();
    trust
        .decide(root.clone(), TrustDecision::Trusted, None)
        .unwrap();
    service.set_project_trust_store(trust, None);
    service.set_pane_current_working_directory("%1".to_string(), root.clone());
    let version = crate::config::CURRENT_CONFIG_SCHEMA_VERSION;
    let valid = format!("version = {version}\n[personalities.careful]\nname = \"Careful\"\n");
    fs::write(&path, &valid).unwrap();
    service
        .replace_config_layers(vec![
            ConfigLayer {
                name: "primary".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: "[agents]\ndefault_personality = \"careful\"\n".into(),
            },
            ConfigLayer {
                name: "project".into(),
                path: Some(path.clone()),
                format: ConfigFormat::Toml,
                scope: ConfigScope::ProjectOverlay,
                trusted: true,
                text: valid.clone(),
            },
        ])
        .unwrap();
    let before = service.config_layers().to_vec();
    let generation = service.session.config_generation;
    fs::write(
        &path,
        format!("{valid}\n[agents]\ndefault_personality = \"missing\"\n"),
    )
    .unwrap();
    let local = service.refresh_project_config_layers_for_admission("%1");
    fs::remove_file(path).unwrap();
    let shared = service.refresh_project_config_layers_for_admission("%1");
    fs::remove_dir_all(root).unwrap();
    assert!(matches!(&local, Ok(ProjectOverlayRefresh::Refused(error))
        if error.message().contains("`missing`")));
    assert!(matches!(shared, Err(error) if error.message().contains("`careful`")));
    assert_eq!(service.config_layers(), before);
    assert_eq!(service.session.config_generation, generation);
}

/// Unrelated hook options do not make an inherited invalid command local.
#[test]
fn runtime_project_overlay_hook_refusal_uses_the_failed_command() {
    for (primary, shared_edit, diagnostic) in [
        (
            "\ncommand = ' '",
            "timeout_ms = 500",
            "command must not be empty",
        ),
        ("", "args = ['example']", "command is required"),
    ] {
        qualify_project_overlay_hook_refusal(primary, shared_edit, diagnostic);
    }
}

fn qualify_project_overlay_hook_refusal(primary: &str, shared_edit: &str, diagnostic: &str) {
    use crate::runtime::service::ProjectOverlayRefresh;
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    let mut service = test_runtime_service();
    let root = temp_root("project-overlay-hook-refusal");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join(".mezzanine")).unwrap();
    let path = root.join(".mezzanine/config.toml");
    let mut trust = ProjectTrustStore::default();
    trust
        .decide(root.clone(), TrustDecision::Trusted, None)
        .unwrap();
    service.set_project_trust_store(trust, None);
    service.set_pane_current_working_directory("%1".to_string(), root.clone());
    let overlay = |body: &str| {
        format!(
            "version = {}\n[hooks.guard]\n{body}\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        )
    };
    let valid = overlay("command = ':'");
    fs::write(&path, &valid).unwrap();
    service
        .replace_config_layers(vec![
            ConfigLayer {
                name: "primary".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: overlay(&format!("event = 'user_prompt_submit'{primary}")),
            },
            ConfigLayer {
                name: "project".into(),
                path: Some(path.clone()),
                format: ConfigFormat::Toml,
                scope: ConfigScope::ProjectOverlay,
                trusted: true,
                text: valid,
            },
        ])
        .unwrap();
    let before = service.config_layers().to_vec();
    let generation = service.session.config_generation;
    fs::write(&path, overlay("command = '  '")).unwrap();
    let local = service.refresh_project_config_layers_for_admission("%1");
    fs::write(&path, overlay(shared_edit)).unwrap();
    let shared = service.refresh_project_config_layers_for_admission("%1");
    fs::remove_dir_all(root).unwrap();
    assert!(matches!(local, Ok(ProjectOverlayRefresh::Refused(error))
        if error.message().contains("command must not be empty")));
    match shared {
        Err(error) => assert!(error.message().contains(diagnostic), "{error}"),
        Ok(ProjectOverlayRefresh::Refused(error)) => panic!("unexpected local refusal: {error}"),
        Ok(ProjectOverlayRefresh::Ready(count)) => panic!("unexpected installation: {count}"),
    }
    assert_eq!(service.config_layers(), before);
    assert_eq!(service.session.config_generation, generation);
}

/// Repeated submissions must not mistake a previously rejected overlay for an
/// already installed one. Fixing the file should allow a fresh submission.
#[test]
fn runtime_project_overlay_parse_failure_refuses_each_prompt_until_repaired() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("project-overlay-failed-parse");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join(".mezzanine")).unwrap();
    let path = root.join(".mezzanine/config.toml");
    let valid = format!(
        "version = {}\n[history]\nlines = 7\n",
        crate::config::CURRENT_CONFIG_SCHEMA_VERSION
    );
    fs::write(&path, "[history\n").unwrap();
    service.set_pane_current_working_directory("%1".to_string(), root.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let before = service.config_layers().to_vec();
    let first = service.begin_agent_prompt_history_preparation(primary.clone(), "%1", "first");
    let second = service.begin_agent_prompt_history_preparation(primary.clone(), "%1", "second");
    let retained = service.config_layers().to_vec();
    let rejected_dispatches = service.take_pending_agent_prompt_history_for_tests();
    // Remove the malformed file before asserting, including on the old path.
    fs::write(&path, valid).unwrap();
    let refreshed = service.refresh_project_config_layers_for_pane("%1");
    fs::remove_dir_all(root).unwrap();

    assert!(
        first.is_err(),
        "invalid overlay must refuse the first prompt"
    );
    assert!(
        second.is_err(),
        "invalid overlay must also refuse unchanged retries"
    );
    assert_eq!(retained, before);
    assert!(rejected_dispatches.is_empty());
    assert!(refreshed.unwrap() > 0);
    assert!(
        service
            .config_layers()
            .iter()
            .any(|layer| layer.path.as_ref() == Some(&path))
    );
}

/// A lookup error is not evidence that an overlay has been removed. A
/// symlink loop gives a deterministic metadata error even when tests run as root.
#[test]
fn runtime_project_overlay_lookup_error_refuses_prompt_until_overlay_is_absent() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("project-overlay-failed-lookup");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join(".mezzanine")).unwrap();
    let path = root.join(".mezzanine/config.toml");
    let text = format!(
        "version = {}\n[history]\nlines = 7\n",
        crate::config::CURRENT_CONFIG_SCHEMA_VERSION
    );
    fs::write(&path, &text).unwrap();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "project".into(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::ProjectOverlay,
            trusted: false,
            text,
        }])
        .unwrap();
    let expected = service.config_layers().to_vec();
    service.set_pane_current_working_directory("%1".to_string(), root.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("config.toml", &path).unwrap();
    let refused = service.begin_agent_prompt_history_preparation(primary.clone(), "%1", "first");
    let retained = service.config_layers().to_vec();
    let rejected_dispatches = service.take_pending_agent_prompt_history_for_tests();
    fs::remove_file(&path).unwrap();
    let admitted = service.begin_agent_prompt_history_preparation(primary, "%1", "second");
    fs::remove_dir_all(root).unwrap();

    assert!(
        refused.is_err(),
        "lookup failure must refuse prompt admission"
    );
    assert_eq!(retained, expected);
    assert!(rejected_dispatches.is_empty());
    admitted.unwrap();
    assert!(service.config_layers().is_empty());
    assert_eq!(
        service.take_pending_agent_prompt_history_for_tests().len(),
        1
    );
}

/// Verifies runtime project trust decision applies and removes project overlays.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn runtime_project_trust_decision_applies_and_removes_project_overlays() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-project-trust");
    let audit_root = temp_root("runtime-project-trust-audit");
    let config_root = audit_root.join("config-root");
    let audit_path = audit_root.join("audit.jsonl");
    service.set_config_root(config_root.clone());
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: true,
        path: audit_path.clone(),
        hash_chain: false,
        required: true,
    }));
    fs::create_dir_all(root.join(".git")).unwrap();
    let overlay_dir = root.join(".mezzanine");
    fs::create_dir_all(&overlay_dir).unwrap();
    let overlay_path = overlay_dir.join("config.toml");
    fs::write(
        &overlay_path,
        format!(
            "version = {}\n[history]\nlines = 7\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    let trust_path = root.join("trust.tsv");
    service.set_project_trust_store(ProjectTrustStore::default(), Some(trust_path.clone()));
    let initial_report = service
        .replace_config_layers(vec![
            ConfigLayer {
                name: "primary".to_string(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: "[history]\nlines = 3\n".to_string(),
            },
            ConfigLayer {
                name: "project".to_string(),
                path: Some(overlay_path.clone()),
                format: ConfigFormat::Toml,
                scope: ConfigScope::ProjectOverlay,
                trusted: false,
                text: fs::read_to_string(&overlay_path).unwrap(),
            },
        ])
        .unwrap();
    assert_eq!(initial_report.project_trust_prompts_announced, 1);
    assert_eq!(service.terminal_history_limit(), 3);
    let primary_events = service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(primary_events.iter().any(|event| {
        event.kind == EventKind::ConfigChanged
            && event.payload.contains(r#""state":"pending""#)
            && event
                .payload
                .contains(r#""blocks_until_primary_decision":true"#)
            && event
                .payload
                .contains(&json_escape(&root.to_string_lossy()))
    }));
    assert_eq!(
        service
            .apply_runtime_config_layers()
            .unwrap()
            .project_trust_prompts_announced,
        0
    );
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let blocked_prompt = service
        .execute_agent_shell_command(&primary, "summarize this project")
        .unwrap();
    assert!(
        blocked_prompt.contains(r#""kind":"display""#)
            && blocked_prompt.contains("agent command error: project trust decision pending")
            && blocked_prompt.contains("(conflict)"),
        "{blocked_prompt}"
    );
    assert!(
        blocked_prompt.contains("project trust decision pending"),
        "{blocked_prompt}"
    );
    assert!(service.agent_turn_ledger().turns().is_empty());

    let trust = service.dispatch_runtime_control_body(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"trust","method":"project/trust/decide","params":{{"project_root":"{}","decision":"trust","idempotency_key":"trust-project"}}}}"#,
            json_escape(&root.to_string_lossy())
        ),
        &primary,
    );

    assert!(trust.contains(r#""state":"trusted""#), "{trust}");
    assert!(trust.contains(r#""trusted_at":""#), "{trust}");
    assert!(
        trust.contains(&format!(r#""decided_by_client_id":"{}""#, primary)),
        "{trust}"
    );
    assert!(!trust.contains(r#""trusted_at":"unix:"#), "{trust}");
    assert!(trust.contains(r#""changed_layers":["project"]"#), "{trust}");
    assert!(
        trust.contains(&json_escape(&overlay_path.to_string_lossy())),
        "{trust}"
    );
    assert!(
        trust.contains(&format!(
            r#""overlay_files":[{{"path":"{}","format":"toml","applied":true,"diagnostics":[]}}]"#,
            json_escape(&overlay_path.to_string_lossy())
        )),
        "{trust}"
    );
    assert!(
        trust.contains(r#""capability_expansion_summary":[]"#),
        "{trust}"
    );
    assert_eq!(service.terminal_history_limit(), 7);
    assert!(service.config_layers()[1].trusted);
    assert!(trust_path.exists());
    let managed_home =
        crate::security::sandbox::prepare_bubblewrap_managed_home(&config_root, &root).unwrap();
    fs::write(
        managed_home.host_path.join(".cache/revocation-marker"),
        "cache",
    )
    .unwrap();
    assert!(managed_home.host_path.exists());

    let trusted_list = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"trusted-list","method":"project/trust/list","params":{"state":"trusted"}}"#,
        &primary,
    );
    assert!(
        trusted_list.contains(&json_escape(&root.to_string_lossy())),
        "{trusted_list}"
    );

    let pending_list = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"pending-list","method":"project/trust/list","params":{"state":"pending"}}"#,
        &primary,
    );
    assert!(
        !pending_list.contains(&json_escape(&root.to_string_lossy())),
        "{pending_list}"
    );

    let invalid_list = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"invalid-list","method":"project/trust/list","params":{"state":"unknown"}}"#,
        &primary,
    );
    assert!(
        invalid_list.contains(r#""mezzanine_code":"invalid_params""#),
        "{invalid_list}"
    );

    let revoke = service.dispatch_runtime_control_body(
        &format!(
            r#"{{"jsonrpc":"2.0","id":"revoke","method":"project/trust/revoke","params":{{"project_root":"{}","idempotency_key":"revoke-project"}}}}"#,
            json_escape(&root.to_string_lossy())
        ),
        &primary,
    );

    assert!(revoke.contains(r#""state":"revoked""#), "{revoke}");
    assert!(
        revoke.contains(&format!(r#""decided_by_client_id":"{}""#, primary)),
        "{revoke}"
    );

    let revoked_list = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"revoked-list","method":"project/trust/list","params":{"state":"revoked"}}"#,
        &primary,
    );
    assert!(
        revoked_list.contains(&json_escape(&root.to_string_lossy())),
        "{revoked_list}"
    );

    assert_eq!(service.terminal_history_limit(), 3);
    assert!(!service.config_layers()[1].trusted);
    assert!(!managed_home.host_path.exists());

    let audit = fs::read_to_string(&audit_path).unwrap();
    assert!(audit.contains(r#""event_type":"configuration""#), "{audit}");
    assert!(audit.contains(r#""scope":"project_trust""#), "{audit}");
    assert!(audit.contains(r#""decision":"trusted""#), "{audit}");
    assert!(audit.contains(r#""decision":"revoked""#), "{audit}");
    assert!(audit.contains(r#""project_root""#), "{audit}");
    let _ = fs::remove_dir_all(audit_root);
    let _ = fs::remove_dir_all(root);
}

/// Verifies runtime agent trust command logs and persists project trust request.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn runtime_agent_trust_command_logs_and_persists_project_trust_request() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-agent-trust-command");
    let config_root = root.join("config-root");
    let trust_path = config_root.join("project-trust.sqlite");
    service.set_config_root(config_root.clone());
    fs::create_dir_all(root.join(".git")).unwrap();
    let overlay_dir = root.join(".mezzanine");
    fs::create_dir_all(&overlay_dir).unwrap();
    let overlay_path = overlay_dir.join("config.toml");
    fs::write(
        &overlay_path,
        format!(
            "version = {}\n[history]\nlines = 11\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    service.set_project_trust_store(ProjectTrustStore::default(), None);
    let initial_report = service
        .replace_config_layers(vec![
            ConfigLayer {
                name: "primary".to_string(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: "[history]\nlines = 3\n".to_string(),
            },
            ConfigLayer {
                name: "project".to_string(),
                path: Some(overlay_path.clone()),
                format: ConfigFormat::Toml,
                scope: ConfigScope::ProjectOverlay,
                trusted: false,
                text: fs::read_to_string(&overlay_path).unwrap(),
            },
        ])
        .unwrap();
    assert_eq!(initial_report.project_trust_prompts_announced, 1);
    let primary_events = service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::AllPrimaries);
    assert!(
        primary_events.iter().any(|event| {
            event.kind == EventKind::ConfigChanged
                && event
                    .payload
                    .contains(r#""trust_command":"/sandbox trust "#)
                && event
                    .payload
                    .contains(&json_escape(&root.to_string_lossy()))
        }),
        "{primary_events:?}"
    );
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let blocked_prompt = service
        .execute_agent_shell_command(&primary, "summarize this project")
        .unwrap();
    assert!(
        blocked_prompt.contains(r#""kind":"display""#)
            && blocked_prompt.contains("agent command error: project trust decision pending")
            && blocked_prompt.contains("(conflict)"),
        "{blocked_prompt}"
    );
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(pane_text.contains("project trust pending:"), "{pane_text}");
    let collapsed_agent_wraps = pane_text.replace("\n│ ", "");
    assert!(
        collapsed_agent_wraps.contains("/sandbox trust"),
        "{pane_text}"
    );

    let trust = service
        .execute_agent_shell_command(&primary, "/sandbox trust")
        .unwrap();

    assert!(trust.contains(r#""kind":"mutated""#), "{trust}");
    assert!(trust.contains(r#""command":"trust""#), "{trust}");
    assert!(trust.contains("project trust granted"), "{trust}");
    assert!(trust.contains("persisted=true"), "{trust}");
    assert_eq!(service.terminal_history_limit(), 11);
    assert!(service.config_layers()[1].trusted);
    assert!(trust_path.exists());
    let persisted = ProjectTrustStore::load_from_file(&trust_path).unwrap();
    assert_eq!(persisted.get(&root).unwrap().state, TrustDecision::Trusted);
    let _ = fs::remove_dir_all(root);
}

/// Verifies `/sandbox trust` accepts a relative nested file path for a project without
/// a pending overlay and persists trust for the canonical Git root.
///
/// This regression protects explicit project trust from regressing to the
/// pending-request-only behavior while ensuring relative paths use the active
/// pane directory rather than the Mez process working directory.
#[test]
fn runtime_agent_trust_command_trusts_explicit_relative_project_path() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-agent-explicit-trust-command");
    let nested = root.join("workspace/src");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("main.rs"), "fn main() {}\n").unwrap();
    let trust_path = root.join("trust.tsv");
    service.set_project_trust_store(ProjectTrustStore::default(), Some(trust_path.clone()));
    service.set_pane_current_working_directory("%1".to_string(), nested.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let trust = service
        .execute_agent_shell_command(&primary, "/sandbox trust main.rs")
        .unwrap();

    assert!(trust.contains(r#""kind":"mutated""#), "{trust}");
    assert!(trust.contains("project trust granted"), "{trust}");
    assert!(trust.contains("overlays=0"), "{trust}");
    assert_eq!(
        service
            .project_trust_store()
            .unwrap()
            .get(&root)
            .unwrap()
            .state,
        TrustDecision::Trusted
    );
    let persisted = ProjectTrustStore::load_from_file(&trust_path).unwrap();
    assert_eq!(persisted.get(&root).unwrap().state, TrustDecision::Trusted);
    let _ = fs::remove_dir_all(root);
}

/// Verifies that clickable pane-frame agent status pills cover live toggles
/// beyond model selection. Automatic reasoning should apply immediately like a
/// button, while approval policy should open the same selector flow used by
/// model and reasoning choices.
#[test]
fn runtime_pane_agent_status_selector_toggles_auto_and_selects_approval() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_agent_default_routing(false);

    let open_report = service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::HandleMouse(
                    MouseAction::OpenPaneAgentStatusSelector {
                        pane_index: 0,
                        field: PaneAgentStatusField::Routing,
                    },
                )],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    assert!(open_report.view_refresh_required);
    assert!(!open_report.full_redraw_required);
    assert!(service.pane_agent_status_selector().is_none());
    assert_eq!(service.agent_routing_override("%1"), Some(true));

    service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::HandleMouse(
                    MouseAction::OpenPaneAgentStatusSelector {
                        pane_index: 0,
                        field: PaneAgentStatusField::ApprovalPolicy,
                    },
                )],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    let full_access_index = service
        .pane_agent_status_selector()
        .and_then(|selector| {
            assert_eq!(selector.field, PaneAgentStatusField::ApprovalPolicy);
            selector.items.iter().position(|item| item == "full-access")
        })
        .expect("approval selector should include full-access");
    service
        .apply_attached_terminal_step_plan(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::HandleMouse(
                    MouseAction::SelectPaneAgentStatusSelector {
                        pane_index: 0,
                        field: PaneAgentStatusField::ApprovalPolicy,
                        item_index: full_access_index,
                    },
                )],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();

    assert!(service.pane_agent_status_selector().is_none());
    assert_eq!(
        service.permission_policy().approval_policy,
        ApprovalPolicy::Ask
    );
    assert_eq!(
        service.permission_policy_for_pane("%1").approval_policy,
        ApprovalPolicy::FullAccess
    );
    let config = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap();
    let view = service
        .render_client_view(ClientViewRole::Primary, Size::new(80, 24).unwrap(), &config)
        .unwrap()
        .unwrap();
    let rendered = view.lines.join("\n");
    assert!(rendered.contains("full-access"), "{rendered}");
    assert!(rendered.contains("route"), "{rendered}");
    assert!(rendered.contains("gpt"), "{rendered}");
}

/// Verifies legacy agent-session metadata cannot narrow a configured elevated
/// approval default during restore.
///
/// Older checkpoints recorded the effective policy even when it only came from
/// the default configuration. Restoring those rows must not silently preempt a
/// user's newer `permissions.approval_policy = "full-access"` configuration.
#[test]
fn runtime_agent_session_restore_does_not_narrow_configured_approval_default() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-approval-default"));
    let mut service = test_runtime_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[permissions]\napproval_policy = \"full-access\"\n".to_string(),
        }])
        .unwrap();
    let mezzanine_session_id = service.session().id.as_str().to_string();
    transcript_store
        .save_agent_session_metadata(
            &mezzanine_session_id,
            &[mez_agent::transcript::AgentSessionMetadata {
                mezzanine_session_id: mezzanine_session_id.clone(),
                pane_id: "%1".to_string(),
                conversation_id: "legacy-ask".to_string(),
                budget_reference: None,
                native_message_incarnation: None,
                persistent_subagent_owned: false,
                primary_display_name: None,
                steering_recovery: Vec::new(),
                prompt_cache_lineage_id: "lineage-legacy-ask".to_string(),
                visibility: "visible".to_string(),
                running_turn_id: None,
                running_turn_kind: None,
                transcript_entries: 0,
                log_level: "normal".to_string(),
                pane_model_profile: None,
                pane_model_profile_selection: None,
                planning_enabled: false,
                response_style: None,
                directive: None,
                routing_enabled: None,
                root_routing_policy: None,
                approval_policy: Some("ask".to_string()),
                pane_permission_preset_override: None,
                pane_approval_policy_override: None,
                working_directory: None,
                project_root: None,
                context_usage: None,
                context_usage_snapshot: None,
                latest_request_usage: None,
                allowed_actions: None,
                token_usage: Default::default(),
                token_usage_by_model: Default::default(),
                project_token_usage: Vec::new(),
            }],
        )
        .unwrap();
    service.set_agent_transcript_store(transcript_store.clone());

    let restored = service
        .restore_agent_sessions_from_transcript_store()
        .unwrap();

    assert_eq!(restored, 1);
    assert_eq!(
        service.permission_policy().approval_policy,
        ApprovalPolicy::FullAccess
    );
    let rewritten = transcript_store
        .load_agent_session_metadata(&mezzanine_session_id)
        .unwrap();
    assert_eq!(rewritten.len(), 1);
    assert_eq!(rewritten[0].approval_policy, None);
}
