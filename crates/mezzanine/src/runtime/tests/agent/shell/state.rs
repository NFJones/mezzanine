//! Agent shell state tests.

use crate::runtime::processes::{
    ManagedShellSettlementRenderPolicy, RuntimeAgentSubshellCertificationRejection,
};

use super::*;

/// Configures Bubblewrap with an executable that exists on every test host.
///
/// The resolver checks executable availability, so tests that observe a live
/// backend boundary must not depend on a fixed host path.
fn configure_available_bubblewrap(service: &mut RuntimeSessionService) {
    let executable = std::env::current_exe()
        .expect("test executable path is available")
        .to_string_lossy()
        .into_owned();
    let configured =
        crate::runtime::config::runtime_configured_permissions_from_config(&serde_json::json!({
            "permissions": {
                "sandbox": "bubblewrap",
                "read_scopes": ["."],
                "write_scopes": ["."],
                "network_policy": "deny",
                "env_whitelist": [],
                "bubblewrap": {
                    "executable": executable,
                    "unavailable": "fail",
                    "network": "isolated",
                    "environment": "minimal"
                }
            }
        }))
        .unwrap();
    service
        .integration
        .replace_configured_permissions(configured);
}

/// Builds one concrete pane environment identity for path-resolution tests.
fn path_resolution_environment(working_directory: &Path) -> mez_agent::EnvironmentSignature {
    mez_agent::EnvironmentSignature::new(
        "linux",
        "x86_64",
        None,
        "test-host",
        "test-user",
        Some(working_directory.to_string_lossy().into_owned()),
        "/bin/sh",
        mez_agent::ShellClassification::PosixSh,
        None,
        Some("/usr/bin:/bin".to_string()),
        working_directory.to_string_lossy(),
        None,
        false,
        None,
        Vec::new(),
    )
    .unwrap()
    .with_process_identity(
        1000,
        1000,
        vec![mez_agent::EnvironmentGroup {
            id: 1000,
            name: "test-user".to_string(),
        }],
    )
    .unwrap()
}

/// Builds a Fish pane identity for Bubblewrap probe interpreter regressions.
fn path_resolution_fish_environment(working_directory: &Path) -> mez_agent::EnvironmentSignature {
    mez_agent::EnvironmentSignature::new(
        "linux",
        "x86_64",
        None,
        "test-host",
        "test-user",
        None,
        "/usr/bin/fish",
        mez_agent::ShellClassification::Fish,
        None,
        Some("/usr/bin:/bin".to_string()),
        working_directory.to_string_lossy(),
        None,
        false,
        None,
        Vec::new(),
    )
    .unwrap()
    .with_process_identity(
        1000,
        1000,
        vec![mez_agent::EnvironmentGroup {
            id: 1000,
            name: "test-user".to_string(),
        }],
    )
    .unwrap()
}

/// Builds a running turn identity for action-specific path-resolution tests.
fn path_resolution_turn() -> mez_agent::AgentTurnRecord {
    mez_agent::AgentTurnRecord {
        turn_id: "path-resolution-turn".to_string(),
        conversation_id: "conversation-1".to_string(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        trigger: mez_agent::AgentTurnTrigger::UserPrompt,
        started_at_unix_seconds: 200,
        deadline_at_unix_millis: 0,
        policy_profile: "default".to_string(),
        model_profile: "default".to_string(),
        parent_turn_id: None,
        state: mez_agent::AgentTurnState::Running,
        cooperation_mode: None,
        initial_capability: None,
    }
}

/// Builds one permission evaluation with caller-supplied filesystem effects.
fn path_resolution_evaluation(
    completeness: mez_agent::permissions::EffectCompleteness,
    effects: mez_agent::permissions::EffectiveCommandEffects,
) -> mez_agent::permissions::PermissionEvaluation {
    let confinement_effects = (completeness
        == mez_agent::permissions::EffectCompleteness::Complete)
        .then_some(effects.clone());
    mez_agent::permissions::PermissionEvaluation {
        decision: RuleDecision::Allow,
        search_plan: None,
        candidates: vec![mez_agent::permissions::CandidateEvaluation {
            command: "test command".to_string(),
            decision: RuleDecision::Allow,
            matched_rule_ids: vec!["test-rule".to_string()],
            effects: effects.clone(),
            confinement_effects: confinement_effects.clone(),
            completeness,
        }],
        matched_rule_ids: vec!["test-rule".to_string()],
        effects,
        confinement_effects,
        completeness,
    }
}

/// Builds empty non-filesystem effects for path-resolution tests.
fn path_resolution_effects() -> mez_agent::permissions::EffectiveCommandEffects {
    mez_agent::permissions::EffectiveCommandEffects {
        reads: Vec::new(),
        writes: Vec::new(),
        creates: Vec::new(),
        deletes: Vec::new(),
        touches: Vec::new(),
        network: false,
        credentials: false,
        process_control: false,
        destructive: false,
        privilege_change: false,
        unknown: false,
    }
}

/// Builds one shell action for focused audit-record tests.
fn sandbox_audit_action() -> mez_agent::AgentAction {
    mez_agent::AgentAction {
        id: "sandbox-audit-action".to_string(),

        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Inspect a protected fixture".to_string(),
            command: "cat /private/workspace/secret.txt".to_string(),
            interactive: false,
            stateful: false,
            timeout_ms: None,
        },
    }
}

/// Verifies runtime retention of one workload's activity lease does not block
/// managed-home preparation for another same-project workload.
///
/// The server owns activity locks in transaction state until settlement. A
/// second synchronous preparation must use the independent preparation mutex
/// rather than trying to upgrade the retained shared activity lock.
#[test]
fn runtime_managed_home_preparation_allows_overlapping_workloads() {
    let root = temp_root("managed-home-overlapping-workloads");
    let config_root = root.join("config");
    let project = root.join("project");
    fs::create_dir_all(&project).unwrap();
    let mut service = test_runtime_service();
    let (first, first_activity) =
        crate::security::sandbox::prepare_bubblewrap_managed_home_for_workload(
            &config_root,
            &project,
        )
        .unwrap();
    service.register_managed_home_activity_lock("first-workload", first_activity);

    let second_config_root = config_root.clone();
    let second_project = project.clone();
    let (completed_tx, completed_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = crate::security::sandbox::prepare_bubblewrap_managed_home_for_workload(
            &second_config_root,
            &second_project,
        );
        completed_tx.send(()).unwrap();
        result
    });

    if let Err(error) = completed_rx.recv_timeout(std::time::Duration::from_secs(2)) {
        service.clear_all_shell_transaction_state();
        let _ = worker.join();
        let _ = fs::remove_dir_all(&root);
        panic!("overlapping runtime managed-home preparation timed out: {error}");
    }
    let (second, second_activity) = worker.join().unwrap().unwrap();
    assert_eq!(second, first);
    assert!(
        crate::security::sandbox::inspect_bubblewrap_managed_home(&config_root, &project)
            .unwrap()
            .active
    );

    service.clear_all_shell_transaction_state();
    drop(second_activity);
    fs::remove_dir_all(root).unwrap();
}

/// Verifies policy-only shell audit records identify their backend without
/// inventing Bubblewrap plan metadata or retaining command content.
#[test]
fn runtime_policy_only_shell_audit_omits_plan_metadata() {
    let root = temp_root("runtime-policy-only-sandbox-audit");
    let audit_path = root.join("audit.jsonl");
    let mut service = test_runtime_service();
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: true,
        path: audit_path.clone(),
        hash_chain: false,
        required: true,
    }));
    let turn = path_resolution_turn();
    let action = sandbox_audit_action();

    service
        .append_agent_shell_command_audit(
            &turn,
            &action,
            "cat /private/workspace/secret.txt",
            None,
            None,
            "sent",
        )
        .unwrap();

    let record: serde_json::Value =
        serde_json::from_str(fs::read_to_string(&audit_path).unwrap().trim()).unwrap();
    let metadata = record["metadata"].as_object().unwrap();
    assert_eq!(metadata["sandbox_backend"], "policy-only");
    assert_eq!(metadata["sandbox_effective"], "policy-only");
    assert_eq!(metadata["sandbox_enforcement"], "none");
    assert_eq!(metadata["network_mode"], "unenforced");
    assert_eq!(metadata["sandbox_reason"], "policy-only");
    assert!(!metadata.contains_key("sandbox_plan_sha256"));
    assert!(!metadata.contains_key("sandbox_authority_source"));
    assert!(
        !fs::read_to_string(&audit_path)
            .unwrap()
            .contains("/private/workspace/secret.txt")
    );
    fs::remove_dir_all(root).unwrap();
}

/// Verifies persistent host access records the configured and effective
/// execution boundaries with a marker distinct from one-shot fallback approval.
#[test]
fn runtime_host_access_shell_audit_records_distinct_policy_bypass() {
    let root = temp_root("runtime-host-access-sandbox-audit");
    let audit_path = root.join("audit.jsonl");
    let mut service = test_runtime_service();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_approval_policy_override("%1", Some(ApprovalPolicy::HostAccess));
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: true,
        path: audit_path.clone(),
        hash_chain: false,
        required: true,
    }));
    let turn = path_resolution_turn();
    let action = sandbox_audit_action();

    service
        .append_agent_shell_command_audit(&turn, &action, "pwd", None, None, "sent")
        .unwrap();

    let record: serde_json::Value =
        serde_json::from_str(fs::read_to_string(&audit_path).unwrap().trim()).unwrap();
    assert_eq!(record["approval_state"], "host-policy-bypass");
    assert_eq!(record["metadata"]["sandbox_bypass"], "host-policy-bypass");
    assert_eq!(record["metadata"]["sandbox_configured"], "bubblewrap");
    assert_eq!(record["metadata"]["sandbox_effective"], "host-bypass");
    assert_eq!(record["metadata"]["sandbox_backend"], "host-bypass");
    assert_eq!(record["metadata"]["sandbox_enforcement"], "none");
    assert_eq!(record["metadata"]["network_mode"], "unenforced");
    assert_eq!(record["metadata"]["sandbox_reason"], "host-access-bypass");
    assert!(record["metadata"].get("sandbox_fallback").is_none());
    fs::remove_dir_all(root).unwrap();
}

/// Verifies Bubblewrap shell audit records retain only the compiler's redacted
/// profile identity, authority source, counts, and deterministic plan digest.
#[test]
fn runtime_bubblewrap_shell_audit_records_redacted_plan_metadata() {
    let root = temp_root("runtime-bubblewrap-sandbox-audit");
    let audit_path = root.join("audit.jsonl");
    let mut service = test_runtime_service();
    configure_path_resolution_bubblewrap(&mut service);
    configure_available_bubblewrap(&mut service);
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: true,
        path: audit_path.clone(),
        hash_chain: true,
        required: true,
    }));
    let turn = path_resolution_turn();
    let action = sandbox_audit_action();
    let plan_sha256 = "a".repeat(64);
    let summary = crate::security::sandbox::SandboxAuditSummary {
        backend: crate::runtime::SandboxBackend::Bubblewrap,
        runtime_profile_version: crate::security::sandbox::BUBBLEWRAP_RUNTIME_PROFILE_VERSION,
        authority_source: crate::security::sandbox::SandboxAuthoritySource::Narrowed,
        read_only_grant_count: 2,
        read_write_grant_count: 1,
        network: crate::runtime::SandboxNetworkMode::Isolated,
        plan_sha256: plan_sha256.clone(),
    };

    service
        .append_agent_shell_command_audit(
            &turn,
            &action,
            "cat /private/workspace/secret.txt",
            None,
            Some(&summary),
            "sent",
        )
        .unwrap();

    let serialized = fs::read_to_string(&audit_path).unwrap();
    let record: serde_json::Value = serde_json::from_str(serialized.trim()).unwrap();
    let metadata = record["metadata"].as_object().unwrap();
    assert_eq!(metadata["sandbox_backend"], "bubblewrap");
    assert_eq!(
        metadata["sandbox_profile_version"],
        crate::security::sandbox::BUBBLEWRAP_RUNTIME_PROFILE_VERSION
    );
    assert_eq!(metadata["sandbox_authority_source"], "narrowed");
    assert_eq!(metadata["sandbox_read_only_grant_count"], "2");
    assert_eq!(metadata["sandbox_read_write_grant_count"], "1");
    assert_eq!(metadata["sandbox_network"], "isolated");
    assert_eq!(metadata["sandbox_plan_sha256"], plan_sha256);
    assert_eq!(metadata["sandbox_effective"], "bubblewrap");
    assert_eq!(metadata["sandbox_enforcement"], "none");
    assert_eq!(metadata["network_mode"], "unknown");
    assert_eq!(metadata["sandbox_reason"], "not-probed");
    assert!(!serialized.contains("/private/workspace/secret.txt"));
    assert!(!serialized.contains("--ro-bind"));
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a configured backend without a compiled plan writes no backend
/// name and reports unproven enforcement instead of falling back to config.
#[test]
fn runtime_bubblewrap_audit_without_plan_omits_backend_name() {
    let root = temp_root("runtime-bubblewrap-audit-without-plan");
    let audit_path = root.join("audit.jsonl");
    let mut service = test_runtime_service();
    configure_available_bubblewrap(&mut service);
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: true,
        path: audit_path.clone(),
        hash_chain: false,
        required: true,
    }));
    let turn = path_resolution_turn();
    let action = sandbox_audit_action();

    service
        .append_agent_shell_command_audit(&turn, &action, "pwd", None, None, "sent")
        .unwrap();

    let record: serde_json::Value =
        serde_json::from_str(fs::read_to_string(&audit_path).unwrap().trim()).unwrap();
    let metadata = record["metadata"].as_object().unwrap();
    assert_eq!(metadata["sandbox_effective"], "bubblewrap");
    assert!(!metadata.contains_key("sandbox_backend"));
    assert_eq!(metadata["sandbox_enforcement"], "none");
    assert_eq!(metadata["network_mode"], "unknown");
    assert_eq!(metadata["sandbox_reason"], "not-probed");
    assert!(!metadata.contains_key("sandbox_plan_sha256"));
    fs::remove_dir_all(root).unwrap();
}

/// Verifies an unavailable backend executable reports unavailable and never
/// writes a backend name from configuration alone.
#[test]
fn runtime_missing_executable_audit_reports_unavailable() {
    let root = temp_root("runtime-missing-executable-audit");
    let audit_path = root.join("audit.jsonl");
    let mut service = test_runtime_service();
    let configured =
        crate::runtime::config::runtime_configured_permissions_from_config(&serde_json::json!({
            "permissions": {
                "sandbox": "bubblewrap",
                "network_policy": "deny",
                "env_whitelist": [],
                "bubblewrap": {
                    "executable": "/nonexistent/mez-audit-test-bwrap",
                    "unavailable": "fail",
                    "network": "isolated",
                    "environment": "minimal"
                }
            }
        }))
        .unwrap();
    service
        .integration
        .replace_configured_permissions(configured);
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: true,
        path: audit_path.clone(),
        hash_chain: false,
        required: true,
    }));
    let turn = path_resolution_turn();
    let action = sandbox_audit_action();

    service
        .append_agent_shell_command_audit(&turn, &action, "pwd", None, None, "sent")
        .unwrap();

    let record: serde_json::Value =
        serde_json::from_str(fs::read_to_string(&audit_path).unwrap().trim()).unwrap();
    let metadata = record["metadata"].as_object().unwrap();
    assert_eq!(metadata["sandbox_effective"], "unavailable");
    assert!(!metadata.contains_key("sandbox_backend"));
    assert_eq!(metadata["sandbox_enforcement"], "none");
    assert_eq!(metadata["network_mode"], "unknown");
    assert_eq!(metadata["sandbox_reason"], "backend-unavailable");
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a foreign pane reports remote-unattested in status and audit and
/// never inherits the configured Bubblewrap backend.
#[test]
fn runtime_foreign_pane_reports_remote_unattested() {
    let root = temp_root("runtime-foreign-pane-audit");
    let audit_path = root.join("audit.jsonl");
    let mut service = test_runtime_service();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    configure_available_bubblewrap(&mut service);
    let primary_pid = service.pane_processes().primary_pid("%1").unwrap();
    service
        .pane_processes_mut()
        .set_foreground_process_group_id_for_test("%1", None);
    service
        .apply_pane_foreground_process_event("%1", "ssh", primary_pid.saturating_add(1), None)
        .unwrap();
    assert!(service.begin_uncertified_foreign_shell_boundary_for_current_foreground("%1"));

    let state = service.effective_sandbox_state_for_pane("%1");
    assert_eq!(state.boundary_str(), "remote-unattested");
    assert_eq!(state.enforcement_str(), "none");
    assert_eq!(state.network_mode_str(), "unknown");
    assert_eq!(state.reason_str(), "remote-shell-unattested");

    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: true,
        path: audit_path.clone(),
        hash_chain: false,
        required: true,
    }));
    let turn = path_resolution_turn();
    let action = sandbox_audit_action();
    service
        .append_agent_shell_command_audit(&turn, &action, "pwd", None, None, "sent")
        .unwrap();
    let record: serde_json::Value =
        serde_json::from_str(fs::read_to_string(&audit_path).unwrap().trim()).unwrap();
    let metadata = record["metadata"].as_object().unwrap();
    assert_eq!(metadata["sandbox_effective"], "remote-unattested");
    assert!(!metadata.contains_key("sandbox_backend"));
    assert_eq!(metadata["sandbox_reason"], "remote-shell-unattested");
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies shell action results carry only the bounded resolver projection by
/// fixed keys and never expose argv, paths, or probe output.
#[test]
fn runtime_shell_result_carries_bounded_sandbox_effective_fields() {
    let mut service = test_runtime_service();
    configure_available_bubblewrap(&mut service);
    let turn = path_resolution_turn();
    let action = sandbox_audit_action();
    let plan = mez_agent::local_action_plan(&action).unwrap().unwrap();
    let mut result = mez_agent::ActionResult::succeeded(
        &turn,
        &action,
        vec!["ok".to_string()],
        Some(mez_agent::shell_action_structured_content_json(
            &action,
            &plan,
            Some("pane_shell"),
            true,
            serde_json::Value::Null,
            &[],
            serde_json::json!({"source": "test"}),
        )),
    );

    service.attach_effective_sandbox_to_shell_result(&turn, &action, None, None, &mut result);

    let structured = result.structured_content_json.as_deref().unwrap();
    let document: serde_json::Value = serde_json::from_str(structured).unwrap();
    let effective = document["sandbox_effective"].as_object().unwrap();
    assert_eq!(effective.len(), 4);
    assert_eq!(effective["execution_boundary"], "bubblewrap");
    assert_eq!(effective["enforcement"], "none");
    assert_eq!(effective["network_mode"], "unknown");
    assert_eq!(effective["reason"], "not-probed");
    for value in effective.values() {
        let value = value.as_str().unwrap();
        assert!(!value.contains('/'), "{value}");
        assert!(!value.contains(' '), "{value}");
    }

    let mut failed = mez_agent::ActionResult::failed(
        &turn,
        &action,
        ActionStatus::Failed,
        "test_failure",
        "failed",
    )
    .unwrap();
    failed.structured_content_json = Some(mez_agent::shell_action_structured_content_json(
        &action,
        &plan,
        Some("pane_shell"),
        true,
        serde_json::Value::Null,
        &[],
        serde_json::json!({"source": "test"}),
    ));
    service.attach_effective_sandbox_to_shell_result(&turn, &action, None, None, &mut failed);
    let failed_document: serde_json::Value =
        serde_json::from_str(failed.structured_content_json.as_deref().unwrap()).unwrap();
    assert_eq!(
        failed_document["sandbox_effective"]["execution_boundary"],
        "bubblewrap"
    );
    assert_eq!(failed_document["sandbox_effective"]["reason"], "not-probed");
}

/// Verifies the sandbox fallback approval discloses the configured intent, the
/// unenforced retry, and reachable host networking without changing binding.
#[test]
fn runtime_sandbox_fallback_approval_discloses_unenforced_host_networking() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_path_resolution_bubblewrap(&mut service);
    assert!(
        service
            .offer_sandbox_fallback_approval(
                "sandbox-disclosure-marker",
                &turn_id,
                &action_id,
                crate::runtime::RuntimeSandboxFallbackAudit {
                    backend: crate::runtime::SandboxBackend::Bubblewrap,
                    reason: "pre_payload_failure".to_string(),
                    proof: "trusted status closed without an exit-code event".to_string(),
                    partial_effect_warning: false,
                    approving_client_id: None,
                },
            )
            .unwrap()
    );

    let execution = service.agent_turn_executions().get(&turn_id).unwrap();
    let result = execution
        .action_results
        .iter()
        .find(|result| result.action_id == action_id)
        .unwrap();
    let disclosure = result
        .content
        .iter()
        .map(|block| block.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        disclosure.contains("the configured bubblewrap intent remains selected"),
        "{disclosure}"
    );
    assert!(disclosure.contains("runs unenforced"), "{disclosure}");
    assert!(
        disclosure.contains("can reach host networking"),
        "{disclosure}"
    );
    assert!(!service.sandbox_bypass_active_for_action(&turn_id, &action_id));
    service.terminate_all_pane_processes().unwrap();
}

/// Builds shell-dispatch and retry-result audit records for one approved
/// Bubblewrap fallback classification.
fn sandbox_fallback_audit_records(
    reason: &str,
    proof: &str,
    partial_effect_warning: bool,
) -> (Vec<serde_json::Value>, String) {
    let root = temp_root(&format!("runtime-sandbox-fallback-audit-{reason}"));
    let audit_path = root.join("audit.jsonl");
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: true,
        path: audit_path.clone(),
        hash_chain: false,
        required: true,
    }));
    assert!(
        service
            .offer_sandbox_fallback_approval(
                "sandbox-audit-marker",
                &turn_id,
                &action_id,
                crate::runtime::RuntimeSandboxFallbackAudit {
                    backend: crate::runtime::SandboxBackend::Bubblewrap,
                    reason: reason.to_string(),
                    proof: proof.to_string(),
                    partial_effect_warning,
                    approving_client_id: None,
                },
            )
            .unwrap()
    );
    service.grant_sandbox_bypass_after_approval(&turn_id, &action_id);
    assert!(service.activate_sandbox_bypass_after_approval(&turn_id, &action_id));
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();
    let execution = service.agent_turn_executions().get(&turn_id).unwrap();
    let action = execution
        .response
        .action_batch
        .as_ref()
        .unwrap()
        .actions
        .first()
        .unwrap()
        .clone();
    let evaluation = execution.action_results[0]
        .permission_evaluation
        .clone()
        .unwrap();

    service
        .append_agent_shell_command_audit(&turn, &action, "env", Some(&evaluation), None, "sent")
        .unwrap();
    service
        .append_sandbox_fallback_result_audit(&turn_id, &action_id, "succeeded")
        .unwrap();

    let serialized = fs::read_to_string(&audit_path).unwrap();
    let records = serialized
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    fs::remove_dir_all(root).unwrap();
    (records, serialized)
}

/// Verifies audit records distinguish proven and model-assessed fallbacks,
/// retain retry outcomes, and hash rather than disclose fallback proof text.
#[test]
fn runtime_sandbox_fallback_audit_distinguishes_classification_and_result() {
    let proven_proof = "trusted status closed without an exit-code event";
    let (proven, proven_serialized) =
        sandbox_fallback_audit_records("pre_payload_failure", proven_proof, false);
    let model_proof = "model confidence=0.930: minimal environment removed a variable";
    let (model, model_serialized) =
        sandbox_fallback_audit_records("model_assessed_sandbox_failure", model_proof, true);

    for (records, reason, partial_effect_warning) in [
        (&proven, "pre_payload_failure", "false"),
        (&model, "model_assessed_sandbox_failure", "true"),
    ] {
        let dispatch = records
            .iter()
            .find(|record| record["action"] == "send_to_pane")
            .expect("fallback dispatch audit should be present");
        let result = records
            .iter()
            .find(|record| record["action"] == "sandbox_fallback_result")
            .expect("fallback result audit should be present");
        assert_eq!(dispatch["metadata"]["sandbox_backend"], "policy-only");
        assert_eq!(dispatch["metadata"]["sandbox_fallback_reason"], reason);
        assert_eq!(
            dispatch["metadata"]["sandbox_fallback_partial_effect_warning"],
            partial_effect_warning
        );
        assert_eq!(dispatch["approval_state"], "approved_exact_sandbox_bypass");
        assert_eq!(result["outcome"], "succeeded");
        assert_eq!(result["metadata"]["sandbox_fallback_reason"], reason);
    }
    assert!(!proven_serialized.contains(proven_proof));
    assert!(!model_serialized.contains(model_proof));
    assert!(!proven_serialized.contains("\"env\""));
    assert!(!model_serialized.contains("\"env\""));
}

/// Configures Bubblewrap with one project root as maximum read/write authority.
fn configure_path_resolution_bubblewrap(service: &mut RuntimeSessionService) {
    let configured =
        crate::runtime::config::runtime_configured_permissions_from_config(&serde_json::json!({
            "permissions": {
                "sandbox": "bubblewrap",
                "read_scopes": ["."],
                "write_scopes": ["."],
                "network_policy": "deny",
                "env_whitelist": [],
                "bubblewrap": {
                    "executable": "/usr/bin/bwrap",
                    "unavailable": "fail",
                    "network": "isolated",
                    "environment": "minimal"
                }
            }
        }))
        .unwrap();
    service
        .integration
        .replace_configured_permissions(configured);
}

/// Configures the path-resolution fixture with one optional pane variable so
/// action-specific environment profile behavior can be tested.
fn configure_path_resolution_bubblewrap_with_environment(service: &mut RuntimeSessionService) {
    let configured =
        crate::runtime::config::runtime_configured_permissions_from_config(&serde_json::json!({
            "permissions": {
                "sandbox": "bubblewrap",
                "read_scopes": ["."],
                "write_scopes": ["."],
                "network_policy": "deny",
                "env_whitelist": ["CI"],
                "bubblewrap": {
                    "executable": "/usr/bin/bwrap",
                    "unavailable": "fail",
                    "network": "isolated",
                    "environment": "minimal"
                }
            }
        }))
        .unwrap();
    service
        .integration
        .replace_configured_permissions(configured);
}

/// Configures Bubblewrap without explicit scopes so project trust is the only
/// possible source of primary filesystem authority.
fn configure_trusted_project_bubblewrap(service: &mut RuntimeSessionService) {
    let configured =
        crate::runtime::config::runtime_configured_permissions_from_config(&serde_json::json!({
            "permissions": {
                "sandbox": "bubblewrap",
                "network_policy": "deny",
                "env_whitelist": [],
                "bubblewrap": {
                    "executable": "/usr/bin/bwrap",
                    "unavailable": "fail",
                    "network": "isolated",
                    "environment": "minimal"
                }
            }
        }))
        .unwrap();
    service
        .integration
        .replace_configured_permissions(configured);
}

/// Verifies an explicitly trusted project supplies bounded read-write primary
/// authority when Bubblewrap has no configured filesystem scopes.
#[test]
fn trusted_project_defaults_primary_authority_to_project_root() {
    let root = temp_root("runtime-trusted-project-primary-authority");
    let project_root = root.join("project");
    let nested_directory = project_root.join("src");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(&nested_directory).unwrap();
    let mut service = test_runtime_service();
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
    service.set_pane_current_working_directory("%1".to_string(), nested_directory);

    let (read_scopes, write_scopes) = service.primary_path_scope_paths("%1");
    let expected = project_root.to_string_lossy().into_owned();

    assert_eq!(read_scopes, vec![expected.clone()]);
    assert_eq!(write_scopes, vec![expected]);
    fs::remove_dir_all(root).unwrap();
}

/// Verifies configured write scopes remain the complete Bubblewrap write
/// authority even when the pane is inside a trusted project.
///
/// Project trust provides a read-write fallback only when neither configured
/// scope list is present. Semantic patch transactions must therefore retain
/// every configured writable root instead of silently narrowing to the trusted
/// project containing the pane.
#[test]
fn configured_write_scopes_override_trusted_project_fallback() {
    let root = temp_root("runtime-configured-write-scopes-override-trust");
    let project_root = root.join("project");
    let nested_directory = project_root.join("src");
    let first_write_scope = root.join("generated");
    let second_write_scope = root.join("artifacts");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(&nested_directory).unwrap();
    fs::create_dir_all(&first_write_scope).unwrap();
    fs::create_dir_all(&second_write_scope).unwrap();
    let configured =
        crate::runtime::config::runtime_configured_permissions_from_config(&serde_json::json!({
            "permissions": {
                "sandbox": "bubblewrap",
                "read_scopes": [project_root],
                "write_scopes": [first_write_scope, second_write_scope]
            }
        }))
        .unwrap();
    let mut service = test_runtime_service();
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
    service.set_pane_current_working_directory("%1".to_string(), nested_directory);

    let status = service.primary_path_scope_status("%1");

    assert_eq!(status.provenance, "explicit");
    assert_eq!(status.read_scopes, vec![project_root.to_string_lossy()]);
    assert_eq!(
        status.write_scopes,
        vec![
            first_write_scope.to_string_lossy(),
            second_write_scope.to_string_lossy(),
        ]
    );
    let request = service
        .primary_path_resolution_request("%1")
        .unwrap()
        .expect("configured authority should require pane-shell resolution");
    assert_eq!(request.read_scopes, vec![project_root.to_string_lossy()]);
    assert_eq!(
        request.write_scopes,
        vec![
            first_write_scope.to_string_lossy(),
            second_write_scope.to_string_lossy(),
        ]
    );

    service.set_agent_planning_enabled("%1", true);
    let plan_request = service
        .primary_path_resolution_request("%1")
        .unwrap()
        .expect("plan mode should retain read authority");
    assert_eq!(
        plan_request.read_scopes,
        vec![project_root.to_string_lossy()]
    );
    assert!(plan_request.write_scopes.is_empty());

    service.set_agent_planning_enabled("%1", false);
    let restored_request = service
        .primary_path_resolution_request("%1")
        .unwrap()
        .expect("disabling plan mode should restore normal authority");
    assert_eq!(
        restored_request.write_scopes,
        vec![
            first_write_scope.to_string_lossy(),
            second_write_scope.to_string_lossy(),
        ]
    );
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a pane without configured or trusted-project authority exposes no
/// `PathScopes` instead of manufacturing unresolved empty scopes. Bubblewrap
/// callers must resolve a real maximum authority or fail with the targeted
/// no-authority state before compilation.
#[test]
fn missing_primary_authority_does_not_fabricate_unresolved_scopes() {
    let root = temp_root("runtime-no-primary-authority");
    fs::create_dir_all(&root).unwrap();
    let mut service = test_runtime_service();
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));

    assert!(
        service
            .primary_path_resolution_request("%1")
            .unwrap()
            .is_none()
    );
    assert!(service.path_scopes_for_pane("%1").is_none());

    fs::remove_dir_all(root).unwrap();
}

/// Verifies Bubblewrap distinguishes a valid pane environment with no primary
/// filesystem authority from a missing pane environment signature.
#[test]
fn runtime_missing_primary_authority_reports_neutral_sandbox_error() {
    let root = temp_root("runtime-no-primary-authority-diagnostic");
    fs::create_dir_all(&root).unwrap();
    let mut service = test_runtime_service();
    configure_trusted_project_bubblewrap(&mut service);
    service.set_project_trust_store(ProjectTrustStore::default(), None);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    service.set_pane_current_working_directory("%1".to_string(), root.clone());
    let evaluation = path_resolution_evaluation(
        mez_agent::permissions::EffectCompleteness::Unknown,
        path_resolution_effects(),
    );

    let error = service
        .ensure_bubblewrap_path_resolution_for_action(
            &path_resolution_turn(),
            "action-1",
            Some(&evaluation),
        )
        .unwrap_err();

    assert_eq!(
        error.message(),
        "Sandbox filesystem authority is unavailable: configure permissions.read_scopes/write_scopes or review the project and run /sandbox trust <project-root>"
    );
    assert!(service.running_shell_transactions_for_tests().is_empty());
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a trust decision persisted after daemon initialization becomes
/// Bubblewrap authority at the next action preflight and invalidates caches.
#[test]
fn runtime_bubblewrap_preflight_refreshes_external_project_trust() {
    let root = temp_root("runtime-external-project-trust-refresh");
    let project_root = root.join("project");
    let working_directory = project_root.join("src");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let trust_path = root.join("project-trust.sqlite");
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    configure_trusted_project_bubblewrap(&mut service);
    service.set_project_trust_store(ProjectTrustStore::default(), Some(trust_path.clone()));
    service.set_pane_environment_signature_for_tests(
        "%1",
        path_resolution_environment(&working_directory),
    );
    service.set_pane_current_working_directory("%1".to_string(), working_directory);
    // This fixture tests trust reload, not the sink process's startup. Keep
    // its dialect stable across both path-resolution identity observations.
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    let initial_generation = service.session.config_generation;
    ProjectTrustStore::update_file(&trust_path, |store| {
        store.decide_at(
            project_root.clone(),
            TrustDecision::Trusted,
            Some(project_root.join(".git")),
            100,
        )
    })
    .unwrap();
    let evaluation = path_resolution_evaluation(
        mez_agent::permissions::EffectCompleteness::Unknown,
        path_resolution_effects(),
    );

    assert!(
        !service
            .ensure_bubblewrap_path_resolution_for_action(
                &path_resolution_turn(),
                "action-1",
                Some(&evaluation),
            )
            .unwrap()
    );
    assert_eq!(service.session.config_generation, initial_generation + 1);
    let transaction = service
        .running_shell_transactions_for_tests()
        .values()
        .find(|transaction| {
            matches!(
                &transaction.kind,
                RunningShellTransactionKind::PathResolution { waiters, .. }
                    if waiters.contains(&(
                        "path-resolution-turn".to_string(),
                        "action-1".to_string()
                    ))
            )
        })
        .unwrap();
    let RunningShellTransactionKind::PathResolution { cache_key, .. } = &transaction.kind else {
        unreachable!();
    };
    let expected = project_root.to_string_lossy().into_owned();
    assert_eq!(cache_key.request.read_scopes, vec![expected.clone()]);
    assert_eq!(cache_key.request.write_scopes, vec![expected]);

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies rereading an unchanged persisted trust revision preserves the
/// configuration generation and its generation-keyed sandbox evidence.
#[test]
fn runtime_unchanged_project_trust_revision_preserves_config_generation() {
    let root = temp_root("runtime-unchanged-project-trust-refresh");
    let project_root = root.join("project");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    let trust_path = root.join("project-trust.sqlite");
    let snapshot = ProjectTrustStore::update_file(&trust_path, |store| {
        store.decide_at(project_root, TrustDecision::Trusted, None, 100)
    })
    .unwrap();
    let mut service = test_runtime_service();
    service.set_project_trust_store(snapshot.store, Some(trust_path));
    let initial_generation = service.session.config_generation;

    assert!(
        !service
            .refresh_project_trust_store_from_disk_if_changed()
            .unwrap()
    );
    assert_eq!(service.session.config_generation, initial_generation);

    fs::remove_dir_all(root).unwrap();
}

/// Verifies malformed externally changed trust data removes stale authority
/// before reporting the reload failure to the trust-dependent caller.
#[test]
fn runtime_malformed_external_project_trust_fails_closed() {
    let root = temp_root("runtime-malformed-project-trust-refresh");
    let project_root = root.join("project");
    let working_directory = project_root.join("src");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let trust_path = root.join("project-trust.sqlite");
    let snapshot = ProjectTrustStore::update_file(&trust_path, |store| {
        store.decide_at(
            project_root.clone(),
            TrustDecision::Trusted,
            Some(project_root.join(".git")),
            100,
        )
    })
    .unwrap();
    let mut service = test_runtime_service();
    service.set_project_trust_store(snapshot.store, Some(trust_path.clone()));
    service.set_pane_current_working_directory("%1".to_string(), working_directory);
    assert_eq!(
        service.primary_path_scope_status("%1").provenance,
        "trusted-project"
    );
    let initial_generation = service.session.config_generation;
    fs::write(&trust_path, "malformed\ttrust\trecord\n").unwrap();

    let error = service
        .refresh_project_trust_store_from_disk_if_changed()
        .unwrap_err();

    assert!(
        error
            .message()
            .contains("failed to reload project trust database"),
        "{error}"
    );
    assert_eq!(service.session.config_generation, initial_generation + 1);
    assert_eq!(service.primary_path_scope_status("%1").provenance, "none");
    assert!(
        service
            .project_trust_store()
            .unwrap()
            .records()
            .next()
            .is_none()
    );

    fs::remove_dir_all(root).unwrap();
}

/// Verifies an external revocation contracts Bubblewrap authority, advances
/// the cache generation, and removes that project's managed sandbox home.
///
/// The effective projection must also name the revoked root as the withheld
/// decision instead of reporting the mere absence of any decision.
#[test]
fn runtime_external_project_trust_revocation_contracts_authority() {
    let root = temp_root("runtime-external-project-trust-revocation");
    let config_root = root.join("config");
    let project_root = root.join("project");
    let working_directory = project_root.join("src");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let trust_path = root.join("project-trust.sqlite");
    let snapshot = ProjectTrustStore::update_file(&trust_path, |store| {
        store.decide_at(
            project_root.clone(),
            TrustDecision::Trusted,
            Some(project_root.join(".git")),
            100,
        )
    })
    .unwrap();
    let managed_home =
        crate::security::sandbox::prepare_bubblewrap_managed_home(&config_root, &project_root)
            .unwrap();
    let mut service = test_runtime_service();
    service.set_config_root(config_root);
    service.set_project_trust_store(snapshot.store, Some(trust_path.clone()));
    service.set_pane_current_working_directory("%1".to_string(), working_directory);
    let initial_generation = service.session.config_generation;
    ProjectTrustStore::update_file(&trust_path, |store| {
        store.decide_at(project_root.clone(), TrustDecision::Revoked, None, 101)
    })
    .unwrap();

    assert!(
        service
            .refresh_project_trust_store_from_disk_if_changed()
            .unwrap()
    );
    assert_eq!(service.session.config_generation, initial_generation + 1);
    let status = service.primary_path_scope_status("%1");
    assert_eq!(status.provenance, "project-trust-revoked");
    assert_eq!(
        status.denied_project_root.as_deref(),
        Some(project_root.to_string_lossy().as_ref())
    );
    assert!(!managed_home.host_path.exists());

    fs::remove_dir_all(root).unwrap();
}

/// Verifies nested trusted projects default Bubblewrap authority to the
/// deepest matching root rather than a broader trusted ancestor.
///
/// Trust records are stored in path order, where the parent sorts before its
/// child. Selection must therefore compare every matching ancestor instead of
/// accepting the first record. A sibling record also proves unrelated trusted
/// roots do not affect the result.
#[test]
fn trusted_project_defaults_primary_authority_to_deepest_matching_root() {
    let root = temp_root("runtime-nested-trusted-project-primary-authority");
    let parent_root = root.join("project");
    let nested_root = parent_root.join("vendor/nested");
    let sibling_root = root.join("sibling");
    let working_directory = nested_root.join("src");
    for project_root in [&parent_root, &nested_root, &sibling_root] {
        fs::create_dir_all(project_root.join(".git")).unwrap();
    }
    fs::create_dir_all(&working_directory).unwrap();
    let mut service = test_runtime_service();
    let mut trust_store = ProjectTrustStore::default();
    for project_root in [&nested_root, &sibling_root, &parent_root] {
        trust_store
            .decide_at(
                project_root.clone(),
                TrustDecision::Trusted,
                Some(project_root.join(".git")),
                1,
            )
            .unwrap();
    }
    service.set_project_trust_store(trust_store, None);
    service.set_pane_current_working_directory("%1".to_string(), working_directory);

    let (read_scopes, write_scopes) = service.primary_path_scope_paths("%1");
    let expected = nested_root.to_string_lossy().into_owned();

    assert_eq!(read_scopes, vec![expected.clone()]);
    assert_eq!(write_scopes, vec![expected]);
    fs::remove_dir_all(root).unwrap();
}

/// Verifies the status projection reports the deepest stored trust decision for
/// every nested repository state instead of a broad trusted ancestor.
///
/// A pane inside a trusted parent with a deeper trusted root keeps implicit
/// authority, while a deeper rejected or revoked decision withholds it and is
/// reported distinctly from a mere absence of any decision. An unrecorded
/// nested repository keeps the recursive parent trust, and a sibling rejection
/// never affects an unrelated path.
#[test]
fn nested_project_trust_decisions_govern_pane_implicit_authority() {
    let root = temp_root("runtime-nested-trust-decisions");
    let parent_root = root.join("project");
    let trusted_root = parent_root.join("trusted");
    let rejected_root = parent_root.join("rejected");
    let revoked_root = parent_root.join("revoked");
    let unrecorded_root = parent_root.join("unrecorded");
    let sibling_root = root.join("sibling");
    for project_root in [
        &parent_root,
        &trusted_root,
        &rejected_root,
        &revoked_root,
        &unrecorded_root,
        &sibling_root,
    ] {
        fs::create_dir_all(project_root.join(".git")).unwrap();
    }
    let mut trust_store = ProjectTrustStore::default();
    for (project_root, state, decided_at) in [
        (&parent_root, TrustDecision::Trusted, 1),
        (&trusted_root, TrustDecision::Trusted, 2),
        (&rejected_root, TrustDecision::Rejected, 3),
        (&revoked_root, TrustDecision::Revoked, 4),
        (&sibling_root, TrustDecision::Rejected, 5),
    ] {
        trust_store
            .decide_at(project_root.clone(), state, None, decided_at)
            .unwrap();
    }
    let mut service = test_runtime_service();
    service.set_project_trust_store(trust_store, None);

    fn provenance_for(
        service: &mut RuntimeSessionService,
        directory: &Path,
    ) -> (String, Option<String>) {
        service.set_pane_current_working_directory("%1".to_string(), directory.to_path_buf());
        let status = service.primary_path_scope_status("%1");
        (
            status.provenance.to_string(),
            status.denied_project_root.clone(),
        )
    }

    assert_eq!(
        provenance_for(&mut service, &trusted_root.join("src")),
        ("trusted-project".to_string(), None)
    );
    assert_eq!(
        provenance_for(&mut service, &rejected_root.join("src")),
        (
            "project-trust-rejected".to_string(),
            Some(rejected_root.to_string_lossy().into_owned()),
        )
    );
    assert_eq!(
        provenance_for(&mut service, &revoked_root.join("src")),
        (
            "project-trust-revoked".to_string(),
            Some(revoked_root.to_string_lossy().into_owned()),
        )
    );
    assert_eq!(
        provenance_for(&mut service, &unrecorded_root.join("src")),
        ("trusted-project".to_string(), None)
    );
    assert_eq!(
        provenance_for(&mut service, &root.join("unrelated")),
        ("none".to_string(), None)
    );

    service.set_pane_current_working_directory("%1".to_string(), unrecorded_root.join("src"));
    let unrecorded_status = service.primary_path_scope_status("%1");
    assert_eq!(
        unrecorded_status.trusted_project_root.as_deref(),
        Some(parent_root.to_string_lossy().as_ref())
    );

    service.set_pane_current_working_directory("%1".to_string(), rejected_root.join("src"));
    let withheld_status = service.primary_path_scope_status("%1");
    assert!(withheld_status.read_scopes.is_empty());
    assert!(withheld_status.write_scopes.is_empty());
    assert!(withheld_status.trusted_project_root.is_none());
    assert!(service.primary_path_scope_paths("%1").0.is_empty());

    fs::remove_dir_all(root).unwrap();
}

/// Verifies a negative nested trust decision never subtracts explicit scopes.
///
/// Configured read and write scopes are an independent grant. A deeper rejected
/// project root withholds only the implicit trusted-project default, so the
/// effective projection keeps reporting the explicit scopes unchanged.
#[test]
fn negative_nested_trust_decision_preserves_explicit_scopes() {
    let root = temp_root("runtime-negative-trust-explicit-scopes");
    let project_root = root.join("project");
    let rejected_root = project_root.join("vendor/rejected");
    let configured_read = root.join("configured-read");
    let configured_write = root.join("configured-write");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(rejected_root.join(".git")).unwrap();
    fs::create_dir_all(&configured_read).unwrap();
    fs::create_dir_all(&configured_write).unwrap();
    let configured =
        crate::runtime::config::runtime_configured_permissions_from_config(&serde_json::json!({
            "permissions": {
                "sandbox": "bubblewrap",
                "read_scopes": [configured_read],
                "write_scopes": [configured_write]
            }
        }))
        .unwrap();
    let mut service = test_runtime_service();
    service
        .integration
        .replace_configured_permissions(configured);
    let mut trust_store = ProjectTrustStore::default();
    trust_store
        .decide_at(project_root.clone(), TrustDecision::Trusted, None, 1)
        .unwrap();
    trust_store
        .decide_at(rejected_root.clone(), TrustDecision::Rejected, None, 2)
        .unwrap();
    service.set_project_trust_store(trust_store, None);
    service.set_pane_current_working_directory("%1".to_string(), rejected_root.join("src"));

    let status = service.primary_path_scope_status("%1");

    assert_eq!(status.provenance, "explicit");
    assert_eq!(status.read_scopes, vec![configured_read.to_string_lossy()]);
    assert_eq!(
        status.write_scopes,
        vec![configured_write.to_string_lossy()]
    );
    assert!(status.denied_project_root.is_none());

    fs::remove_dir_all(root).unwrap();
}

/// Verifies admission after a nested negative trust decision executes no
/// payload and fails as a non-correctable policy denial.
///
/// A persistent rejected decision is a policy boundary, not a repaired action
/// argument, so the runtime must refuse before any pane dispatch or path
/// resolution transaction exists and must surface a `forbidden` code.
#[test]
fn nested_negative_trust_decision_denies_admission_without_dispatch() {
    let root = temp_root("runtime-nested-negative-admission");
    let project_root = root.join("project");
    let rejected_root = project_root.join("vendor/rejected");
    let working_directory = rejected_root.join("src");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(rejected_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let mut service = test_runtime_service();
    configure_trusted_project_bubblewrap(&mut service);
    let mut trust_store = ProjectTrustStore::default();
    trust_store
        .decide_at(project_root.clone(), TrustDecision::Trusted, None, 1)
        .unwrap();
    trust_store
        .decide_at(rejected_root.clone(), TrustDecision::Rejected, None, 2)
        .unwrap();
    service.set_project_trust_store(trust_store, None);
    service.set_pane_environment_signature_for_tests(
        "%1",
        path_resolution_environment(&working_directory),
    );
    service.set_pane_current_working_directory("%1".to_string(), working_directory);
    let evaluation = path_resolution_evaluation(
        mez_agent::permissions::EffectCompleteness::Unknown,
        path_resolution_effects(),
    );

    let error = service
        .ensure_bubblewrap_path_resolution_for_action(
            &path_resolution_turn(),
            "action-1",
            Some(&evaluation),
        )
        .unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::Forbidden);
    assert!(
        error
            .message()
            .contains(&rejected_root.to_string_lossy().into_owned()),
        "{error}"
    );
    assert!(mez_agent::outcome::runtime_error_code_is_non_correctable(
        crate::runtime::runtime_mezzanine_error_code(error.kind())
    ));
    assert!(service.running_shell_transactions_for_tests().is_empty());

    fs::remove_dir_all(root).unwrap();
}

/// Verifies an external revocation of a nested trust decision invalidates the
/// derived authority and denies the next admission.
///
/// The persisted nested decision is the only changed input. Reloading it must
/// advance the cache generation, replace the granted trusted-project authority
/// with the withheld provenance naming the revoked nested root, and reject the
/// next action before any dispatch.
#[test]
fn external_nested_trust_revocation_invalidates_authority_before_admission() {
    let root = temp_root("runtime-nested-external-revocation");
    let project_root = root.join("project");
    let nested_root = project_root.join("vendor/nested");
    let working_directory = nested_root.join("src");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(nested_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let trust_path = root.join("project-trust.sqlite");
    let snapshot = ProjectTrustStore::update_file(&trust_path, |store| {
        store.decide_at(project_root.clone(), TrustDecision::Trusted, None, 1)?;
        store.decide_at(nested_root.clone(), TrustDecision::Trusted, None, 2)
    })
    .unwrap();
    let mut service = test_runtime_service();
    configure_trusted_project_bubblewrap(&mut service);
    service.set_project_trust_store(snapshot.store, Some(trust_path.clone()));
    service.set_pane_environment_signature_for_tests(
        "%1",
        path_resolution_environment(&working_directory),
    );
    service.set_pane_current_working_directory("%1".to_string(), working_directory);
    assert_eq!(
        service.primary_path_scope_status("%1").provenance,
        "trusted-project"
    );
    let initial_generation = service.session.config_generation;
    ProjectTrustStore::update_file(&trust_path, |store| {
        store.decide_at(nested_root.clone(), TrustDecision::Revoked, None, 3)
    })
    .unwrap();

    assert!(
        service
            .refresh_project_trust_store_from_disk_if_changed()
            .unwrap()
    );
    assert_eq!(service.session.config_generation, initial_generation + 1);
    let status = service.primary_path_scope_status("%1");
    assert_eq!(status.provenance, "project-trust-revoked");
    assert_eq!(
        status.denied_project_root.as_deref(),
        Some(nested_root.to_string_lossy().as_ref())
    );
    let evaluation = path_resolution_evaluation(
        mez_agent::permissions::EffectCompleteness::Unknown,
        path_resolution_effects(),
    );

    let error = service
        .ensure_bubblewrap_path_resolution_for_action(
            &path_resolution_turn(),
            "action-1",
            Some(&evaluation),
        )
        .unwrap_err();

    assert_eq!(error.kind(), crate::error::MezErrorKind::Forbidden);
    assert!(service.running_shell_transactions_for_tests().is_empty());

    fs::remove_dir_all(root).unwrap();
}

/// Verifies a pending nested trust decision blocks admission, resumes the exact
/// action after an authenticated trust decision, and cannot auto-retry a
/// denial.
///
/// A pending decision is a blocking, non-correctable policy denial, so no
/// payload is dispatched and no shell transaction is opened. Once the primary
/// user records an authenticated trust decision for that exact root, the same
/// action proceeds to path resolution. A later revocation keeps the same
/// forbidden policy denial instead of turning into a correctable retry target.
#[test]
fn pending_nested_trust_decision_blocks_then_resumes_after_decision() {
    let root = temp_root("runtime-nested-pending-decision");
    let project_root = root.join("project");
    let nested_root = project_root.join("vendor/nested");
    let working_directory = nested_root.join("src");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(nested_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let trust_path = root.join("project-trust.sqlite");
    ProjectTrustStore::update_file(&trust_path, |store| {
        store.decide_at(project_root.clone(), TrustDecision::Trusted, None, 1)?;
        store.insert_record_for_tests(pending_nested_trust_record(&nested_root));
        Ok(())
    })
    .unwrap();
    let snapshot = ProjectTrustStore::load_snapshot_from_file(&trust_path).unwrap();
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    configure_trusted_project_bubblewrap(&mut service);
    service.set_project_trust_store(snapshot.store, Some(trust_path.clone()));
    service.set_pane_environment_signature_for_tests(
        "%1",
        path_resolution_environment(&working_directory),
    );
    service.set_pane_current_working_directory("%1".to_string(), working_directory);
    // The pane is a transport sink; this test does not qualify its executable.
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    let evaluation = path_resolution_evaluation(
        mez_agent::permissions::EffectCompleteness::Unknown,
        path_resolution_effects(),
    );

    let pending_status = service.primary_path_scope_status("%1");
    assert_eq!(pending_status.provenance, "project-trust-pending");
    assert_eq!(
        pending_status.denied_project_root.as_deref(),
        Some(nested_root.to_string_lossy().as_ref())
    );
    let blocked = service
        .ensure_bubblewrap_path_resolution_for_action(
            &path_resolution_turn(),
            "action-1",
            Some(&evaluation),
        )
        .unwrap_err();
    assert_eq!(blocked.kind(), crate::error::MezErrorKind::Forbidden);
    assert!(
        blocked
            .message()
            .contains("the deepest stored project-trust decision is pending"),
        "{}",
        blocked.message()
    );
    assert!(
        blocked
            .message()
            .contains(&nested_root.to_string_lossy().into_owned()),
        "{}",
        blocked.message()
    );
    assert!(mez_agent::outcome::runtime_error_code_is_non_correctable(
        crate::runtime::runtime_mezzanine_error_code(blocked.kind())
    ));
    assert!(service.running_shell_transactions_for_tests().is_empty());

    ProjectTrustStore::update_file(&trust_path, |store| {
        store.decide_at(nested_root.clone(), TrustDecision::Trusted, None, 2)
    })
    .unwrap();
    assert!(
        service
            .refresh_project_trust_store_from_disk_if_changed()
            .unwrap()
    );
    assert_eq!(
        service.primary_path_scope_status("%1").provenance,
        "trusted-project"
    );

    assert!(
        !service
            .ensure_bubblewrap_path_resolution_for_action(
                &path_resolution_turn(),
                "action-1",
                Some(&evaluation),
            )
            .unwrap()
    );
    let transaction = service
        .running_shell_transactions_for_tests()
        .values()
        .find(|transaction| {
            matches!(
                &transaction.kind,
                RunningShellTransactionKind::PathResolution { waiters, .. }
                    if waiters.contains(&(
                        "path-resolution-turn".to_string(),
                        "action-1".to_string()
                    ))
            )
        })
        .unwrap();
    let RunningShellTransactionKind::PathResolution { cache_key, .. } = &transaction.kind else {
        unreachable!();
    };
    let expected = nested_root.to_string_lossy().into_owned();
    assert_eq!(cache_key.request.read_scopes, vec![expected.clone()]);
    assert_eq!(cache_key.request.write_scopes, vec![expected]);

    ProjectTrustStore::update_file(&trust_path, |store| {
        store.decide_at(nested_root.clone(), TrustDecision::Revoked, None, 3)
    })
    .unwrap();
    assert!(
        service
            .refresh_project_trust_store_from_disk_if_changed()
            .unwrap()
    );
    let denied = service
        .ensure_bubblewrap_path_resolution_for_action(
            &path_resolution_turn(),
            "action-1",
            Some(&evaluation),
        )
        .unwrap_err();
    assert_eq!(denied.kind(), crate::error::MezErrorKind::Forbidden);

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies withheld implicit authority is reported for both sandbox-applicable
/// and policy-only configurations without claiming confinement.
///
/// The withheld provenance names the rejected nested root in both modes, while
/// the effective sandbox boundary stays `policy-only` for a policy-only
/// configuration so the status never claims operating-system confinement that
/// is not active.
#[test]
fn withheld_implicit_authority_reports_policy_only_without_confinement_claim() {
    let root = temp_root("runtime-withheld-authority-policy-only");
    let project_root = root.join("project");
    let rejected_root = project_root.join("vendor/rejected");
    let working_directory = rejected_root.join("src");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(rejected_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let policy_only =
        crate::runtime::config::runtime_configured_permissions_from_config(&serde_json::json!({
            "permissions": {
                "sandbox": "policy-only",
                "approval_policy": "ask",
                "network_policy": "prompt"
            }
        }))
        .unwrap();
    let mut service = test_runtime_service();
    service
        .integration
        .replace_configured_permissions(policy_only);
    let mut trust_store = ProjectTrustStore::default();
    trust_store
        .decide_at(project_root.clone(), TrustDecision::Trusted, None, 1)
        .unwrap();
    trust_store
        .decide_at(rejected_root.clone(), TrustDecision::Rejected, None, 2)
        .unwrap();
    service.set_project_trust_store(trust_store, None);
    service.set_pane_current_working_directory("%1".to_string(), working_directory);

    assert_eq!(
        service.primary_path_scope_status("%1").provenance,
        "project-trust-rejected"
    );
    let configured = service.configured_permissions();
    let policy_only_boundary = crate::security::sandbox::effective_sandbox_boundary(
        &configured.sandbox,
        service.permission_policy().approval_policy,
        crate::security::sandbox::SandboxExecutionHost::Pane,
    );
    assert_eq!(policy_only_boundary, "policy-only");
    let policy_only_state = crate::security::sandbox::effective_sandbox_status(
        &configured.sandbox,
        service.permission_policy().approval_policy,
        crate::security::sandbox::SandboxExecutionHost::Pane,
    );
    assert_eq!(policy_only_state.enforcement_str(), "none");
    assert_eq!(policy_only_state.network_mode_str(), "unenforced");
    assert_eq!(policy_only_state.reason_str(), "policy-only");

    configure_trusted_project_bubblewrap(&mut service);
    let bubblewrap_boundary = crate::security::sandbox::effective_sandbox_boundary(
        &service.configured_permissions().sandbox,
        service.permission_policy().approval_policy,
        crate::security::sandbox::SandboxExecutionHost::Pane,
    );
    let expected_bubblewrap_boundary = if crate::security::sandbox::sandbox_executable_available(
        std::path::Path::new("/usr/bin/bwrap"),
    ) {
        "bubblewrap"
    } else {
        "unavailable"
    };
    assert_eq!(bubblewrap_boundary, expected_bubblewrap_boundary);
    assert_eq!(
        service.primary_path_scope_status("%1").provenance,
        "project-trust-rejected"
    );

    fs::remove_dir_all(root).unwrap();
}

/// Builds a ready pane with Bubblewrap configured for capability-probe tests.
fn bubblewrap_probe_service() -> RuntimeSessionService {
    let root = temp_root("runtime-bubblewrap-probe");
    fs::create_dir_all(&root).unwrap();
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    // These fixtures test probe ownership, not the executable transition of
    // the disposable shell as it starts the sink command.
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    service
}

/// Builds a ready macOS pane with the fixed Seatbelt backend configured for
/// capability-probe transaction and cache tests.
#[cfg(target_os = "macos")]
fn seatbelt_probe_service() -> RuntimeSessionService {
    let root = temp_root("runtime-seatbelt-probe");
    fs::create_dir_all(&root).unwrap();
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let configured =
        crate::runtime::config::runtime_configured_permissions_from_config(&serde_json::json!({
            "permissions": {
                "sandbox": "seatbelt",
                "read_scopes": ["."],
                "write_scopes": ["."],
                "network_policy": "deny",
                "env_whitelist": [],
                "seatbelt": {
                    "executable": "/usr/bin/sandbox-exec",
                    "unavailable": "fail",
                    "network": "isolated",
                    "environment": "minimal"
                }
            }
        }))
        .unwrap();
    service
        .integration
        .replace_configured_permissions(configured);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    mark_test_pane_ready(&mut service, "%1");
    service
}

/// Verifies semantic patch phases use one deterministic no-forwarding
/// environment profile for both Bubblewrap probing and workload compilation.
///
/// A nonempty pane-variable whitelist previously made `apply_patch` fail before
/// probing because its evidence transaction had deliberately been removed.
/// Patch phases must now omit those variables without starting that unrelated
/// transaction, while retaining an exact digest match through final dispatch.
#[test]
fn runtime_semantic_patch_with_env_whitelist_uses_no_forwarding_profile() {
    let root = std::env::current_dir().unwrap().join(format!(
        "target/mez-runtime-patch-environment-profile-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    configure_path_resolution_bubblewrap_with_environment(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    cache_path_resolution_maximum(&mut service, &root);
    mark_test_pane_ready(&mut service, "%1");
    service.permission_policy_mut().set_approval_bypass(true);
    let turn = path_resolution_turn();
    let action_id = "patch-environment-profile";
    let request = mez_agent::shell::PaneEnvironmentRequest::new(vec!["CI".to_string()]).unwrap();
    let expected_evidence = service
        .bubblewrap_environment_evidence_for_action(
            &turn,
            action_id,
            &request,
            crate::runtime::BubblewrapEnvironmentProfile::SemanticPatchNoForwarding,
        )
        .unwrap();
    assert_eq!(
        expected_evidence.omitted.get("CI").map(String::as_str),
        Some("semantic_patch_not_forwarded")
    );

    assert!(
        !service
            .ensure_bubblewrap_capability_for_action_with_environment_profile(
                &turn,
                action_id,
                crate::runtime::BubblewrapEnvironmentProfile::SemanticPatchNoForwarding,
            )
            .unwrap()
    );
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .all(|transaction| !matches!(
                transaction.kind,
                RunningShellTransactionKind::EnvironmentEvidence { .. }
            ))
    );
    let (marker, mut transaction) = take_bubblewrap_probe_transaction(&mut service);
    let RunningShellTransactionKind::BubblewrapCapabilityProbe { probe_plan, .. } =
        &transaction.kind
    else {
        unreachable!();
    };
    assert_eq!(
        probe_plan.environment_sha256,
        expected_evidence.value_sha256
    );
    assert!(!probe_plan.arguments.iter().any(|argument| argument == "CI"));
    transaction.observed_output_preview = probe_plan.expected_stdout.to_string();
    service
        .observe_bubblewrap_capability_probe_transaction_end(&marker, transaction, 0)
        .unwrap();

    let action = mez_agent::AgentAction {
        id: action_id.to_string(),

        payload: mez_agent::AgentActionPayload::ApplyPatch {
            patch: "*** Begin Patch\n*** Add File: note.txt\n+hello\n*** End Patch".to_string(),
            strip: None,
        },
    };
    assert!(
        service
            .dispatch_shell_action_to_pane_for_tests(
                &turn,
                &action,
                "# __MEZ_APPLY_PATCH_READ_PHASE__",
                None,
            )
            .unwrap()
    );
    let patch_marker = service
        .running_shell_transactions_for_tests()
        .iter()
        .find_map(|(marker, transaction)| {
            matches!(
                &transaction.kind,
                RunningShellTransactionKind::AgentAction { action_id: running }
                    if running == action_id
            )
            .then(|| marker.clone())
        })
        .expect("semantic patch phase should dispatch after capability settlement");
    assert!(service.shell_transaction_is_sandboxed_for_tests(&patch_marker));
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .all(|transaction| !matches!(
                transaction.kind,
                RunningShellTransactionKind::EnvironmentEvidence { .. }
            ))
    );

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies ordinary Bubblewrap actions derive configured values from the
/// Mez-server snapshot without starting a pane-shell evidence transaction.
#[test]
fn runtime_ordinary_action_with_env_whitelist_uses_server_environment_evidence() {
    let mut service = bubblewrap_probe_service();
    configure_path_resolution_bubblewrap_with_environment(&mut service);
    service.set_server_environment_for_tests(vec![mez_mux::process::RawEnvironmentEntry {
        key: b"CI".to_vec(),
        value: b"server-ci".to_vec(),
    }]);
    let turn = path_resolution_turn();
    let request = mez_agent::shell::PaneEnvironmentRequest::new(vec!["CI".to_string()]).unwrap();

    assert!(
        service
            .ensure_bubblewrap_environment_evidence_for_action(&turn, "ordinary-action")
            .unwrap()
    );
    let evidence = service
        .bubblewrap_environment_evidence_for_action(
            &turn,
            "ordinary-action",
            &request,
            crate::runtime::BubblewrapEnvironmentProfile::ConfiguredForwarding,
        )
        .unwrap();
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .all(|transaction| !matches!(
                transaction.kind,
                RunningShellTransactionKind::EnvironmentEvidence { .. }
            ))
    );
    assert_eq!(
        evidence.values.get("CI").map(String::as_str),
        Some("server-ci")
    );

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies host access skips Bubblewrap path and capability preflight without
/// consuming an exact fallback grant, while returning to full access makes the
/// configured Bubblewrap backend effective for the next action.
#[test]
fn runtime_host_access_skips_bubblewrap_preflight_and_transition_reenables_it() {
    let mut service = bubblewrap_probe_service();
    let turn = path_resolution_turn();
    service.permission_policy_mut().approval_policy = ApprovalPolicy::HostAccess;
    service.grant_sandbox_bypass_after_approval(&turn.turn_id, "fallback-action");

    assert!(
        service
            .ensure_bubblewrap_path_resolution_for_action(&turn, "host-action", None)
            .unwrap()
    );
    assert!(
        service
            .ensure_bubblewrap_capability_for_action(&turn, "host-action")
            .unwrap()
    );
    assert!(service.running_shell_transactions_for_tests().is_empty());
    assert!(service.activate_sandbox_bypass_after_approval(&turn.turn_id, "fallback-action"));

    service.permission_policy_mut().approval_policy = ApprovalPolicy::FullAccess;
    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "sandboxed-action")
            .unwrap()
    );
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .any(|transaction| matches!(
                transaction.kind,
                RunningShellTransactionKind::BubblewrapCapabilityProbe { .. }
            ))
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies host access dispatches an ordinary pane-shell transaction even
/// while Bubblewrap remains configured, and does not consume an unrelated
/// exact fallback grant while doing so.
#[test]
fn runtime_host_access_dispatches_unwrapped_without_consuming_fallback() {
    let mut service = bubblewrap_probe_service();
    let turn = path_resolution_turn();
    let action = sandbox_audit_action();
    service.permission_policy_mut().approval_policy = ApprovalPolicy::HostAccess;
    service.grant_sandbox_bypass_after_approval(&turn.turn_id, "fallback-action");

    assert!(
        service
            .dispatch_shell_action_to_pane_for_tests(&turn, &action, "pwd", None)
            .unwrap()
    );
    let (marker, transaction) = service
        .running_shell_transactions_for_tests()
        .iter()
        .find(|(_, transaction)| {
            matches!(
                transaction.kind,
                RunningShellTransactionKind::AgentAction { .. }
            )
        })
        .unwrap();
    assert_eq!(transaction.command, "pwd");
    assert!(!service.shell_transaction_is_sandboxed_for_tests(marker));
    assert!(service.activate_sandbox_bypass_after_approval(&turn.turn_id, "fallback-action"));
    assert!(matches!(
        service.configured_permissions().sandbox,
        crate::runtime::SandboxConfig::Bubblewrap(_)
    ));
    service.terminate_all_pane_processes().unwrap();
}

/// The wrapper belongs to the transaction just registered, not the first
/// transaction found for this pane. Use an inert sink and never send the bytes.
#[test]
fn runtime_pane_shell_wrapper_retains_its_exact_transaction_marker() {
    let mut service = bubblewrap_probe_service();
    let turn = path_resolution_turn();
    let mut action = sandbox_audit_action();
    let mez_agent::AgentActionPayload::ShellCommand { command, .. } = &mut action.payload else {
        unreachable!();
    };
    *command = "pwd".into();
    service.permission_policy_mut().approval_policy = ApprovalPolicy::HostAccess;
    let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
    let expected_instance = service.adapter_owned_pane_process_instance("%1").unwrap();
    mark_test_pane_ready(&mut service, "%1");

    // Seed only the lookup table, not a competing adapter lease. Its empty
    // key sorts first regardless of the new transaction's random marker.
    service.running_shell_transactions_mut_for_tests().insert(
        String::new(),
        RunningShellTransactionRef {
            turn_id: "other-turn".into(),
            kind: RunningShellTransactionKind::ReadinessProbe,
            pane_id: "%1".into(),
            command: "pwd".into(),
            started_at_unix_ms: 0,
            timeout_ms: None,
            pending_input_payload: None,
            observed_output_bytes: 0,
            observed_output_preview: String::new(),
            observed_output_truncated: false,
        },
    );
    let dispatched = service.dispatch_shell_action_to_pane_for_tests(&turn, &action, "pwd", None);
    let effects = service.drain_pane_io_transition().side_effects;
    let expected = service
        .running_shell_transactions_for_tests()
        .iter()
        .find_map(|(marker, transaction)| {
            (transaction.turn_id == turn.turn_id
                && matches!(&transaction.kind,
            RunningShellTransactionKind::AgentAction { action_id } if action_id == &action.id))
            .then(|| marker.clone())
        });
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();
    service.terminate_all_pane_processes().unwrap();

    assert!(dispatched.unwrap());
    let [
        RuntimeSideEffect::PaneProcessIo {
            instance,
            effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
        },
    ] = pane_input_effects(&effects).as_slice()
    else {
        panic!("expected one adapter-owned wrapper");
    };
    assert_eq!(instance, &expected_instance);
    assert_eq!(
        delivery.delivery_id.as_deref(),
        Some(expected.as_deref().unwrap())
    );
}

/// A ready pane with an existing input lease cannot enqueue a second wrapper.
/// The adapter is held by the fixture; no bytes reach the PTY.
#[test]
fn runtime_pane_shell_refuses_a_competing_input_lease_before_enqueue() {
    let mut service = bubblewrap_probe_service();
    let turn = path_resolution_turn();
    let action = sandbox_audit_action();
    service.permission_policy_mut().approval_policy = ApprovalPolicy::HostAccess;
    let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
    let original_marker = "original-input-lease";
    service.register_running_shell_transaction(
        original_marker.into(),
        RunningShellTransactionRef {
            turn_id: "original-turn".into(),
            kind: RunningShellTransactionKind::ReadinessProbe,
            pane_id: "%1".into(),
            command: "pwd".into(),
            started_at_unix_ms: 0,
            timeout_ms: None,
            pending_input_payload: None,
            observed_output_bytes: 0,
            observed_output_preview: String::new(),
            observed_output_truncated: false,
        },
        true,
    );
    let prior_effects = service.drain_pane_io_transition().side_effects;
    // Readiness alone does not convey exclusive input authority.
    mark_test_pane_ready(&mut service, "%1");
    let dispatch = service.dispatch_shell_action_to_pane_for_tests(&turn, &action, "pwd", None);
    let effects = service.drain_pane_io_transition().side_effects;
    let readiness = service.pane_readiness_state("%1");
    let markers = service
        .running_shell_transactions_for_tests()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();
    service.terminate_all_pane_processes().unwrap();

    assert!(prior_effects.iter().any(|effect| matches!(
        effect,
        RuntimeSideEffect::PaneProcessIo {
            effect: crate::runtime::PaneProcessIoEffect::AcquireShellInputLease { owner_id },
            ..
        } if owner_id == original_marker
    )));
    assert_eq!(
        dispatch.unwrap_err().kind(),
        crate::error::MezErrorKind::Conflict
    );
    assert!(effects.is_empty());
    assert_eq!(readiness, PaneReadinessState::Ready);
    assert_eq!(markers, [original_marker]);
}

/// Preparation does not convey authority to enqueue after the deadline or
/// after readiness or shell identity changes. Hold the adapter so no command reaches the PTY.
#[test]
fn runtime_prepared_pane_shell_revalidates_transfer_authority() {
    for (readiness, remaining, change) in [
        (PaneReadinessState::Ready, 0, None),
        (PaneReadinessState::Degraded, 30_000, None),
        (PaneReadinessState::Ready, 30_000, Some("shell")),
        (PaneReadinessState::Ready, 30_000, Some("turn")),
        (PaneReadinessState::Ready, 30_000, Some("conversation")),
        (PaneReadinessState::Ready, 30_000, Some("agent")),
        (PaneReadinessState::Ready, 30_000, Some("pane")),
        (PaneReadinessState::Ready, 30_000, Some("action")),
        (PaneReadinessState::Ready, 30_000, None),
    ] {
        let mut service = bubblewrap_probe_service();
        let mut turn = path_resolution_turn();
        let action = sandbox_audit_action();
        let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
        service.set_pane_readiness("%1", readiness);
        turn.deadline_at_unix_millis = crate::runtime::current_unix_millis() + remaining;

        let result = service.transfer_prepared_pane_shell_for_tests(
            &turn,
            &action,
            |service, current, action| match change {
                Some("shell") => service.set_pane_process_executable_for_tests("%1", "/bin/bash"),
                Some("turn") => current.turn_id.push_str("-replacement"),
                Some("conversation") => current.conversation_id.push_str("-replacement"),
                Some("agent") => current.agent_id.push_str("-replacement"),
                Some("pane") => current.pane_id.push_str("-replacement"),
                Some("action") => action.id.push_str("-replacement"),
                None => {}
                other => unreachable!("unknown fixture change {other:?}"),
            },
        );
        let effects = service.drain_pane_io_transition().side_effects;
        let after = service.pane_readiness_state("%1");
        let transactions = service
            .running_shell_transactions_for_tests()
            .values()
            .map(|tx| (tx.started_at_unix_ms, tx.timeout_ms.unwrap()))
            .collect::<Vec<_>>();
        process
            .terminate(std::time::Duration::from_millis(100))
            .unwrap();
        service.terminate_all_pane_processes().unwrap();

        if readiness == PaneReadinessState::Ready && remaining != 0 && change.is_none() {
            result.unwrap();
            assert_eq!(after, PaneReadinessState::Busy);
            assert_eq!(pane_input_effects(&effects).len(), 1);
            let [(started, timeout)] = transactions.as_slice() else {
                panic!("expected exactly one issued transaction");
            };
            assert_eq!(started + timeout, turn.deadline_at_unix_millis);
        } else {
            let error = result.unwrap_err();
            if change.is_some_and(|change| change != "shell") {
                assert_eq!(
                    error.message(),
                    "prepared pane shell transfer owner changed"
                );
            }
            assert_eq!(after, readiness);
            assert!(transactions.is_empty());
            assert!(effects.is_empty());
        }
    }
}

/// No lease or input may be issued when a prepared probe loses readiness,
/// runs out of turn time, or no longer matches the observed shell identity.
#[test]
fn runtime_prepared_readiness_probe_rechecks_pane_and_deadline() {
    use PaneReadinessState::{InteractiveBlocked, Probing, PromptCandidate};

    for (readiness, expired, shell_changed, replacement) in [
        (InteractiveBlocked, false, false, None),
        (PromptCandidate, true, false, None),
        (PromptCandidate, false, true, None),
        (PromptCandidate, false, false, Some("turn")),
        (PromptCandidate, false, false, Some("conversation")),
        (PromptCandidate, false, false, None),
    ] {
        let mut service = bubblewrap_probe_service();
        let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
        service.set_pane_process_executable_for_tests("%1", "/bin/sh");
        service.set_pane_readiness("%1", PromptCandidate);
        let mut turn = path_resolution_turn();
        turn.deadline_at_unix_millis = crate::runtime::current_unix_millis() + 4_000;

        let mut prepared_effects = Vec::new();
        let result = service.transfer_readiness_probe_after_for_tests(&turn, |service, current| {
            prepared_effects = service.drain_pane_io_transition().side_effects;
            service.set_pane_readiness("%1", readiness);
            if shell_changed {
                service.set_pane_process_executable_for_tests("%1", "/bin/bash");
            }
            if expired {
                current.deadline_at_unix_millis = crate::runtime::current_unix_millis();
            }
            match replacement {
                Some("turn") => current.turn_id.push_str("-replacement"),
                Some("conversation") => current.conversation_id.push_str("-replacement"),
                _ => {}
            }
        });
        let effects = service.drain_pane_io_transition().side_effects;
        let after = service.pane_readiness_state("%1");
        let transactions = service.running_shell_transactions_for_tests().clone();
        process
            .terminate(std::time::Duration::from_millis(100))
            .unwrap();
        service.terminate_all_pane_processes().unwrap();

        assert!(prepared_effects.is_empty());
        if readiness == PromptCandidate && !expired && !shell_changed && replacement.is_none() {
            result.unwrap();
            assert_eq!(after, Probing);
            assert_eq!(transactions.len(), 1);
            let (marker, tx) = transactions.iter().next().unwrap();
            assert_eq!(
                tx.started_at_unix_ms + tx.timeout_ms.unwrap(),
                turn.deadline_at_unix_millis
            );
            assert_eq!(pane_input_effects(&effects).len(), 1);
            assert!(effects.iter().any(|effect| matches!(effect,
                RuntimeSideEffect::PaneProcessIo {
                    effect: crate::runtime::PaneProcessIoEffect::AcquireShellInputLease { owner_id },
                    ..
                } if owner_id == marker)));
        } else {
            assert!(result.is_err());
            assert_eq!(after, readiness);
            assert!(transactions.is_empty());
            assert!(effects.is_empty());
        }
    }
}

/// A delayed start receipt for a probe consumes no additional turn time.
/// Deliver the receipt through the normal marker handler with the PTY held.
#[test]
fn runtime_readiness_probe_start_keeps_registration_clock() {
    let mut service = bubblewrap_probe_service();
    let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    service.set_pane_readiness("%1", PaneReadinessState::PromptCandidate);
    let mut turn = path_resolution_turn();
    turn.deadline_at_unix_millis = crate::runtime::current_unix_millis() + 4_000;
    service.dispatch_readiness_probe_to_pane(&turn).unwrap();
    let (marker, before) = {
        let (marker, tx) = service
            .running_shell_transactions_mut_for_tests()
            .iter_mut()
            .next()
            .unwrap();
        // Age the queued probe without sleeping, retaining its original deadline.
        tx.started_at_unix_ms -= 1_000;
        *tx.timeout_ms.as_mut().unwrap() += 1_000;
        (marker.clone(), (tx.started_at_unix_ms, tx.timeout_ms))
    };
    let accepted = service.observe_agent_shell_transaction_start(
        "%1",
        &marker,
        &turn.turn_id,
        &turn.agent_id,
        "%1",
    );
    let tx = &service.running_shell_transactions_for_tests()[&marker];
    let after = (tx.started_at_unix_ms, tx.timeout_ms);
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();
    service.terminate_all_pane_processes().unwrap();

    assert_eq!(accepted.unwrap(), 1);
    assert_eq!(after, before);
}

/// A fresh adapter handoff for the same live process is a new endpoint, even
/// when its pane ID and PID did not change. Neither attempt writes to the PTY.
#[test]
fn runtime_pane_shell_delivery_refuses_a_stale_adapter_endpoint() {
    let mut service = bubblewrap_probe_service();
    let process = service.take_running_pane_process_for_adapter("%1").unwrap();
    let original = service.adapter_owned_pane_process_instance("%1").unwrap();
    service
        .restore_running_pane_process_from_adapter("%1", process)
        .unwrap();
    let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
    let current = service.adapter_owned_pane_process_instance("%1").unwrap();
    let delivery = mez_mux::process::ShellInputDelivery::generated_source(b"pwd\n".to_vec());
    let stale = service.write_pane_shell_delivery_to_instance(original.clone(), delivery.clone());
    let stale_effects = service.drain_pane_io_transition().side_effects;
    let fresh = service.write_pane_shell_delivery_to_instance(current.clone(), delivery.clone());
    let fresh_effects = service.drain_pane_io_transition().side_effects;
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();
    service.terminate_all_pane_processes().unwrap();

    assert_ne!(original.generation, current.generation);
    assert_eq!(
        stale.unwrap_err().kind(),
        crate::error::MezErrorKind::Conflict
    );
    assert!(pane_input_effects(&stale_effects).is_empty());
    fresh.unwrap();
    let [
        RuntimeSideEffect::PaneProcessIo {
            instance,
            effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery: queued },
        },
    ] = pane_input_effects(&fresh_effects).as_slice()
    else {
        panic!("expected one exact-generation delivery");
    };
    assert_eq!(instance, &current);
    assert_eq!(queued, &delivery);
}

/// A late Start or receiver-ready observation cannot spend the original
/// transaction's deferred payload on a replacement adapter generation.
#[test]
fn runtime_pane_shell_payload_callbacks_refuse_stale_adapter_endpoint() {
    for fish_receiver in [false, true] {
        let mut service = bubblewrap_probe_service();
        let turn = path_resolution_turn();
        let process = service.take_running_pane_process_for_adapter("%1").unwrap();
        let original = service.adapter_owned_pane_process_instance("%1").unwrap();
        let marker = "stale-payload-endpoint";
        let payload = mez_mux::process::ShellInputDelivery::receiver_acknowledged(
            b"true\n".to_vec(),
            marker.to_string(),
            false,
        );
        service.register_running_shell_transaction(
            marker.to_string(),
            RunningShellTransactionRef {
                turn_id: turn.turn_id.clone(),
                kind: RunningShellTransactionKind::AgentAction {
                    action_id: "stale-payload-action".to_string(),
                },
                pane_id: turn.pane_id.clone(),
                command: "true".to_string(),
                started_at_unix_ms: 0,
                timeout_ms: None,
                pending_input_payload: Some(payload.clone()),
                observed_output_bytes: 0,
                observed_output_preview: String::new(),
                observed_output_truncated: false,
            },
            true,
        );
        if fish_receiver {
            service.require_shell_transaction_payload_receiver_ready(marker);
            assert_eq!(
                service
                    .observe_agent_shell_transaction_start(
                        "%1",
                        marker,
                        &turn.turn_id,
                        &turn.agent_id,
                        "%1",
                    )
                    .unwrap(),
                1
            );
        }
        let _ = service.drain_pane_io_transition();
        service
            .restore_running_pane_process_from_adapter("%1", process)
            .unwrap();
        let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
        let current = service.adapter_owned_pane_process_instance("%1").unwrap();
        let outcome = if fish_receiver {
            service.observe_shell_transaction_payload_receiver_ready(
                "%1",
                marker,
                &turn.turn_id,
                &turn.agent_id,
                "%1",
            )
        } else {
            service.observe_agent_shell_transaction_start(
                "%1",
                marker,
                &turn.turn_id,
                &turn.agent_id,
                "%1",
            )
        };
        let effects = service.drain_pane_io_transition().side_effects;
        let retained = service
            .running_shell_transactions_for_tests()
            .get(marker)
            .cloned();
        process
            .terminate(std::time::Duration::from_millis(100))
            .unwrap();
        service.terminate_all_pane_processes().unwrap();

        assert_ne!(original, current);
        assert!(pane_input_effects(&effects).is_empty());
        assert_eq!(outcome.unwrap(), 0);
        assert_eq!(retained.unwrap().pending_input_payload, Some(payload));
    }
}

/// Expiry settles the old action without interrupting or degrading its replacement.
#[test]
fn runtime_pane_shell_timeout_retires_only_the_stale_adapter_lease() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    register_dispatch_fixture_chronology(&mut service, &turn_id);
    let marker = "stale-timeout-endpoint";
    let pane_id = "%1";
    let process = service
        .take_running_pane_process_for_adapter(pane_id)
        .unwrap();
    let original = service
        .adapter_owned_pane_process_instance(pane_id)
        .unwrap();
    service.register_running_shell_transaction(
        marker.to_string(),
        RunningShellTransactionRef {
            turn_id: turn_id.clone(),
            kind: RunningShellTransactionKind::AgentAction { action_id },
            pane_id: pane_id.to_string(),
            command: "env".to_string(),
            started_at_unix_ms: 0,
            timeout_ms: Some(1),
            pending_input_payload: None,
            observed_output_bytes: 0,
            observed_output_preview: String::new(),
            observed_output_truncated: false,
        },
        true,
    );
    let _ = service.drain_pane_io_transition();
    service
        .restore_running_pane_process_from_adapter(pane_id, process)
        .unwrap();
    let mut process = service
        .take_running_pane_process_for_adapter(pane_id)
        .unwrap();
    let replacement = service
        .adapter_owned_pane_process_instance(pane_id)
        .unwrap();
    mark_test_pane_ready(&mut service, pane_id);
    let before = service.pane_readiness_state(pane_id);

    let expired = service.expire_timed_out_shell_transactions(1);
    let duplicate = service.expire_timed_out_shell_transactions(1);
    let effects = service.drain_pane_io_transition().side_effects;
    let after = service.pane_readiness_state(pane_id);
    let retired = service.running_shell_transaction(marker).is_none();
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();
    service.terminate_all_pane_processes().unwrap();

    assert_ne!(original, replacement);
    assert_eq!(expired.unwrap(), 1);
    assert_eq!(duplicate.unwrap(), 0);
    assert!(retired);
    assert_eq!(before, after);
    assert!(pane_input_effects(&effects).is_empty());
    assert!(!effects.iter().any(|effect| matches!(effect,
        RuntimeSideEffect::PaneProcessIo { instance, .. } if instance == &replacement
    )));
    assert!(effects.iter().any(|effect| matches!(effect,
        RuntimeSideEffect::PaneProcessIo {
            instance,
            effect: crate::runtime::PaneProcessIoEffect::ReleaseShellInputLease { owner_id },
        } if instance == &original && owner_id == marker
    )));
}

/// Verifies the final pane-transaction boundary reauthorizes the exact command
/// against current policy instead of trusting a planning-time allow decision.
#[test]
fn runtime_shell_dispatch_rejects_authority_narrowed_after_planning() {
    let mut service = bubblewrap_probe_service();
    let turn = path_resolution_turn();
    let mut action = sandbox_audit_action();
    let mez_agent::AgentActionPayload::ShellCommand { command, .. } = &mut action.payload else {
        unreachable!();
    };
    *command = "pwd".to_string();
    service.permission_policy_mut().approval_policy = ApprovalPolicy::HostAccess;
    let retained = service
        .permission_policy_for_turn(&turn)
        .evaluate_shell_command_structured("pwd");
    assert_eq!(retained.decision, RuleDecision::Allow);

    service.permission_policy_mut().add_rule(
        mez_agent::permissions::CommandRule::new(["pwd"], RuleDecision::Forbid, RuleMatch::Exact)
            .unwrap(),
    );

    let error = service
        .dispatch_shell_action_to_pane_for_tests(&turn, &action, "pwd", Some(&retained))
        .unwrap_err();
    assert_eq!(error.kind(), crate::error::MezErrorKind::Forbidden);
    assert!(service.running_shell_transactions_for_tests().is_empty());
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies host access bypasses advisory network prompts and dispatches
/// without a backend-independent network denial.
#[test]
fn runtime_host_access_does_not_enforce_network_policy() {
    let (mut service, turn_id, _) = sandbox_fallback_execution_service();
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    configure_path_resolution_bubblewrap(&mut service);
    service.permission_policy_mut().approval_policy = ApprovalPolicy::HostAccess;
    let evaluation = service
        .agent_turn_executions_mut()
        .get_mut(&turn_id)
        .unwrap()
        .action_results[0]
        .permission_evaluation
        .as_mut()
        .unwrap();
    evaluation.effects.network = true;
    evaluation.candidates[0].effects.network = true;

    let execution = service
        .dispatch_stored_running_shell_actions(&turn_id)
        .unwrap()
        .unwrap();

    assert_eq!(execution.action_results[0].status, ActionStatus::Running);
    assert!(execution.action_results[0].error.is_none());
    assert_eq!(service.running_shell_transactions_for_tests().len(), 1);
    let sandbox_state = service.effective_sandbox_state_for_pane("%1");
    assert_eq!(sandbox_state.boundary_str(), "host-bypass");
    assert_eq!(sandbox_state.enforcement_str(), "none");
    assert_eq!(sandbox_state.network_mode_str(), "unenforced");
    assert_eq!(sandbox_state.reason_str(), "host-access-bypass");
    service.terminate_all_pane_processes().unwrap();
}

/// A required audit refusal after enqueue cannot relabel the original pane
/// action as never dispatched. The adapter is an inert sink in this fixture.
#[test]
fn runtime_pane_shell_audit_refusal_preserves_queued_occurrence() {
    qualify_refused_pane_shell_result(false, false);
}

/// Neither losing chronology nor refusing fallback-result audit can discard
/// the original result. The shell text resembles a patch read but is not one.
#[test]
fn runtime_pane_shell_audit_refusal_retains_required_settlement_errors() {
    qualify_refused_pane_shell_result(true, false);
}

/// A successful read marker records the issued read, not a successful patch
/// or authorization to generate and send the write phase.
#[test]
fn runtime_pane_shell_audit_refusal_fences_patch_write_after_read() {
    qualify_refused_pane_shell_result(false, true);
}

fn qualify_refused_pane_shell_result(fallback_with_missing_context: bool, patch_read: bool) {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    if fallback_with_missing_context {
        configure_available_bubblewrap(&mut service);
        arm_sandbox_bypass_for_action(&mut service, &turn_id, &action_id, "original-fallback");
    } else {
        service.permission_policy_mut().approval_policy = ApprovalPolicy::HostAccess;
    }
    let execution = service
        .agent_turn_executions_mut()
        .get_mut(&turn_id)
        .unwrap();
    execution.action_results[0].status = ActionStatus::Running;
    execution.terminal_state = AgentTurnState::Running;
    let action = &mut execution.response.action_batch.as_mut().unwrap().actions[0];
    if patch_read {
        action.payload = mez_agent::AgentActionPayload::ApplyPatch {
            patch:
                "*** Begin Patch\n*** Add File: inert-pane-test-note.txt\n+fixture\n*** End Patch"
                    .into(),
            strip: None,
        };
        execution.action_results[0].action_type = "apply_patch";
    } else {
        let mez_agent::AgentActionPayload::ShellCommand { command, .. } = &mut action.payload
        else {
            unreachable!();
        };
        *command = "true # __MEZ_APPLY_PATCH_READ_PHASE__".into();
    }
    register_dispatch_fixture_chronology(&mut service, &turn_id);
    let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
    let instance = service.adapter_owned_pane_process_instance("%1").unwrap();
    // The detached adapter is an inert sink, not an executable-identity test.
    // Supply its POSIX dialect independently of the placeholder's exec timing.
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: false,
        path: std::path::PathBuf::new(),
        hash_chain: false,
        required: true,
    }));

    let dispatched = service.dispatch_stored_running_shell_actions(&turn_id);
    let effects = service.drain_pane_io_transition().side_effects;
    let retained = service.agent_turn_executions().get(&turn_id).cloned();
    let marker = service
        .running_shell_transactions_for_tests()
        .iter()
        .find_map(|(marker, transaction)| {
            (transaction.turn_id == turn_id
                && matches!(&transaction.kind,
                    RunningShellTransactionKind::AgentAction { action_id: owned } if owned == &action_id))
            .then(|| marker.clone())
        });
    let refusal = service.provider_failure_cause_for_tests(&turn_id).cloned();
    if fallback_with_missing_context && refusal.is_some() {
        service.agent_turn_contexts_mut().remove(&turn_id);
    }
    let settlement = marker.as_ref().map(|marker| {
        // Model the worker's correlated start/end observations without ever
        // sending the detached adapter's queued wrapper to the PTY.
        let expected_payload = service.running_shell_transactions_for_tests()[marker]
            .pending_input_payload
            .clone();
        let start =
            service.observe_agent_shell_transaction_start("%1", marker, &turn_id, "agent-%1", "%1");
        let start_effects = service.drain_pane_io_transition().side_effects;
        let end = service
            .observe_agent_shell_transaction_end("%1", marker, &turn_id, "agent-%1", "%1", 0);
        let duplicate = service
            .observe_agent_shell_transaction_end("%1", marker, &turn_id, "agent-%1", "%1", 1);
        (start, end, duplicate, expected_payload, start_effects)
    });
    let settled = service.agent_turn_executions().get(&turn_id).cloned();
    let redispatch = service.dispatch_stored_running_shell_actions(&turn_id);
    let followup_effects = service.drain_pane_io_transition().side_effects;
    let context_results = service.agent_turn_contexts().get(&turn_id).map(|context| {
        let status = if patch_read {
            "apply_patch failed"
        } else {
            "shell_command succeeded"
        };
        let header = format!("[action_result {action_id} {status}]");
        context
            .blocks()
            .iter()
            .filter(|block| {
                block.source == mez_agent::ContextSourceKind::ActionResult
                    && block.content.contains(&header)
            })
            .count()
    });
    let still_refused = service.agent_provider_failure_is_refused(&turn_id);
    let (audit_error, context_error) = if still_refused {
        let (audit, context) = service.refused_pane_settlement_errors_for_tests(&turn_id);
        (audit.cloned(), context.cloned())
    } else {
        (None, None)
    };
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();
    service.terminate_all_pane_processes().unwrap();

    let marker = marker.unwrap_or_else(|| {
        panic!("queued wrapper must retain its original transaction: {dispatched:?}")
    });
    let [
        RuntimeSideEffect::PaneProcessIo {
            instance: target,
            effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
        },
    ] = pane_input_effects(&effects).as_slice()
    else {
        panic!("expected exactly one queued wrapper");
    };
    assert_eq!(target, &instance);
    assert_eq!(delivery.delivery_id.as_deref(), Some(marker.as_str()));
    assert_eq!(
        retained.unwrap().action_results[0].status,
        ActionStatus::Running,
        "audit refusal must not fabricate an unexecuted action result: {dispatched:?}"
    );
    assert_eq!(
        refusal.unwrap().kind(),
        crate::error::MezErrorKind::Forbidden
    );
    let (start, end, duplicate, expected_payload, start_effects) = settlement.unwrap();
    start.unwrap();
    match (
        expected_payload,
        pane_input_effects(&start_effects).as_slice(),
    ) {
        (None, []) => {}
        (
            Some(expected),
            [
                RuntimeSideEffect::PaneProcessIo {
                    instance: target,
                    effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
                },
            ],
        ) => {
            assert_eq!(target, &instance);
            assert_eq!(delivery, &expected);
        }
        _ => panic!("start must release only the original transaction payload"),
    }
    assert_eq!(end.unwrap(), 1);
    assert_eq!(duplicate.unwrap(), 0);
    let settled = settled.unwrap();
    let result = &settled.action_results[0];
    if patch_read {
        assert_eq!(result.status, ActionStatus::Failed);
        assert_eq!(
            result.error.as_ref().unwrap().code,
            "patch_followup_refused"
        );
        let observation: serde_json::Value =
            serde_json::from_str(result.structured_content_json.as_deref().unwrap()).unwrap();
        assert_eq!(observation["terminal_observation"]["marker"], marker);
        assert_eq!(observation["terminal_observation"]["exit_code"], 0);
    } else {
        assert_eq!(result.status, ActionStatus::Succeeded);
    }
    assert!(redispatch.unwrap().is_none());
    assert!(pane_input_effects(&followup_effects).is_empty());
    assert!(still_refused);
    if fallback_with_missing_context {
        assert_eq!(
            audit_error.unwrap().kind(),
            crate::error::MezErrorKind::Forbidden
        );
        assert!(
            context_error
                .unwrap()
                .message()
                .contains("turn context is unavailable")
        );
    } else {
        assert!(audit_error.is_none());
        assert!(context_error.is_none());
        assert_eq!(context_results, Some(1));
    }
}

/// Builds one explicitly authorized shell evaluation for sandbox fallback
/// lifecycle tests that begin after permission approval has completed.
fn sandbox_fallback_allowed_evaluation() -> mez_agent::permissions::PermissionEvaluation {
    let effects = path_resolution_effects();
    let confinement_effects = Some(effects.clone());
    mez_agent::permissions::PermissionEvaluation {
        decision: RuleDecision::Allow,
        search_plan: None,
        candidates: vec![mez_agent::permissions::CandidateEvaluation {
            command: "env".to_string(),
            decision: RuleDecision::Allow,
            matched_rule_ids: vec!["sandbox-fallback-allow".to_string()],
            effects: effects.clone(),
            confinement_effects: confinement_effects.clone(),
            completeness: mez_agent::permissions::EffectCompleteness::Complete,
        }],
        matched_rule_ids: vec!["sandbox-fallback-allow".to_string()],
        effects,
        confinement_effects,
        completeness: mez_agent::permissions::EffectCompleteness::Complete,
    }
}

/// Builds a live prompt turn whose sole shell action is awaiting sandbox
/// settlement.
fn sandbox_fallback_execution_service() -> (RuntimeSessionService, String, String) {
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    mark_test_pane_ready(&mut service, "%1");
    let started = service
        .start_agent_prompt_turn("%1", "show the environment")
        .unwrap();
    service.remove_pending_agent_provider_task(&started.turn_id);
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == started.turn_id)
        .cloned()
        .unwrap();
    let action_id = "sandbox-fallback-shell".to_string();
    let action = mez_agent::AgentAction {
        id: action_id.clone(),

        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Inspect the environment".to_string(),
            command: "env".to_string(),
            interactive: false,
            stateful: false,
            timeout_ms: None,
        },
    };
    let mut result = mez_agent::ActionResult::running(
        &turn,
        &action,
        vec!["local action accepted for sandbox-first dispatch".to_string()],
        None,
    );
    result.permission_evaluation = Some(Box::new(sandbox_fallback_allowed_evaluation()));
    service.agent_turn_executions_mut().insert(
        turn.turn_id.clone(),
        mez_agent::AgentTurnExecution {
            request: runtime_model_request_fixture(&turn.turn_id),
            response: mez_agent::ModelResponse {
                provider: "runtime-batch".to_string(),
                model: "test".to_string(),
                raw_text: "run env".to_string(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "exercise sandbox fallback".to_string(),

                    actions: vec![action],
                }),
                provider_transcript_events: Vec::new(),
            },
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: std::collections::BTreeMap::new(),
            action_results: vec![result],
            final_turn: false,
            terminal_state: AgentTurnState::Running,
        },
    );
    (service, turn.turn_id, action_id)
}

/// A retained Running action is not eligible after its live turn deadline.
/// A caller holding the old record cannot supply the superseded deadline.
#[test]
fn runtime_budget_pane_shell_slot_uses_the_live_turn_deadline() {
    let (mut service, turn_id, _) = sandbox_fallback_execution_service();
    let root = temp_root("runtime-budget-pane-slot");
    fs::create_dir_all(&root).unwrap();
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    let original = service.agent_turn_ledger().turn(&turn_id).unwrap().clone();
    let eligible_before = service.has_budget_pane_shell_slot_for_tests(&original);
    service
        .agent_turn_ledger_mut()
        .set_turn_deadline(&turn_id, 1)
        .unwrap();
    let expired = service.agent_turn_ledger().turn(&turn_id).unwrap();
    let eligible_after = service.has_budget_pane_shell_slot_for_tests(expired);
    let eligible_stale = service.has_budget_pane_shell_slot_for_tests(&original);
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(eligible_before, "the live original slot must qualify");
    assert!(!eligible_after, "an expired ledger turn must not qualify");
    assert!(
        !eligible_stale,
        "a stale turn record must not extend the deadline"
    );
}

/// Adds one additional sandbox-first shell action to a running test turn so a
/// shared capability probe can exercise terminal settlement for every waiter.
fn add_sandbox_fallback_probe_waiter(
    service: &mut RuntimeSessionService,
    turn_id: &str,
    action_id: &str,
) {
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();
    let mut action = service
        .agent_turn_executions()
        .get(turn_id)
        .and_then(|execution| execution.response.action_batch.as_ref())
        .and_then(|batch| batch.actions.first())
        .cloned()
        .unwrap();
    action.id = action_id.to_string();
    let mut result = mez_agent::ActionResult::running(
        &turn,
        &action,
        vec!["local action accepted for sandbox-first dispatch".to_string()],
        None,
    );
    result.permission_evaluation = Some(Box::new(sandbox_fallback_allowed_evaluation()));
    let execution = service
        .agent_turn_executions_mut()
        .get_mut(turn_id)
        .unwrap();
    execution
        .response
        .action_batch
        .as_mut()
        .unwrap()
        .actions
        .push(action);
    execution.action_results.push(result);
}

/// Primes one sandbox-first action through a successful capability probe so
/// workload preparation can exercise typed compiler failures without running
/// a real Bubblewrap process.
fn settle_bubblewrap_probe_for_preparation_test(
    service: &mut RuntimeSessionService,
    turn_id: &str,
    action_id: &str,
    root: &Path,
) {
    configure_path_resolution_bubblewrap(service);
    service
        .session_approvals_mut()
        .decide_prefix(
            ["env"],
            mez_agent::permissions::ApprovalScope::Session,
            mez_agent::permissions::ApprovalDecision::Approve,
        )
        .unwrap();
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(root));
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    cache_path_resolution_maximum(service, root);
    mark_test_pane_ready(service, "%1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();
    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, action_id)
            .unwrap()
    );
    let (marker, mut transaction) = take_bubblewrap_probe_transaction(service);
    let RunningShellTransactionKind::BubblewrapCapabilityProbe { probe_plan, .. } =
        &transaction.kind
    else {
        unreachable!();
    };
    transaction.observed_output_preview = probe_plan.expected_stdout.to_string();
    service
        .observe_bubblewrap_capability_probe_transaction_end(&marker, transaction, 0)
        .unwrap();
}

/// Verifies trusted evidence that Bubblewrap closed without an exit-code event
/// creates one normal approval for an exact unsandboxed retry while retaining
/// the original explicit authorization.
#[test]
fn runtime_bubblewrap_pre_payload_failure_offers_exact_fallback_approval() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();

    assert!(
        service
            .offer_sandbox_pre_payload_fallback_approval(
                crate::runtime::SandboxBackend::Bubblewrap,
                "sandbox-marker",
                &turn_id,
                &action_id,
                "trusted_status_closed_without_exit_code",
            )
            .unwrap()
    );

    let execution = service.agent_turn_executions().get(&turn_id).unwrap();
    assert_eq!(execution.terminal_state, AgentTurnState::Blocked);
    assert_eq!(execution.action_results[0].status, ActionStatus::Blocked);
    assert_eq!(
        execution.action_results[0]
            .permission_evaluation
            .as_ref()
            .map(|evaluation| evaluation.decision),
        Some(RuleDecision::Allow)
    );
    let approval_ids = service.blocked_agent_approval_ids_by_turn();
    let approval_id = approval_ids.get(&turn_id).unwrap().first().unwrap();
    assert!(service.blocked_approval_grants_sandbox_bypass_for_tests(approval_id));
    assert!(
        service
            .blocked_approvals()
            .get(approval_id)
            .unwrap()
            .action_summary
            .contains("env")
    );
}

/// Verifies an unsupported Bubblewrap workload requirement is preserved as a
/// typed preparation failure and offers one exact approval without launching.
#[test]
fn runtime_bubblewrap_unsupported_preparation_offers_exact_fallback_approval() {
    let root = temp_root("runtime-bubblewrap-preparation-fallback");
    fs::create_dir_all(&root).unwrap();
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    let execution = service
        .agent_turn_executions_mut()
        .get_mut(&turn_id)
        .unwrap();
    let action = execution
        .response
        .action_batch
        .as_mut()
        .unwrap()
        .actions
        .first_mut()
        .unwrap();
    let mez_agent::AgentActionPayload::ShellCommand { interactive, .. } = &mut action.payload
    else {
        unreachable!();
    };
    *interactive = true;

    settle_bubblewrap_probe_for_preparation_test(&mut service, &turn_id, &action_id, &root);

    let execution = service.agent_turn_executions().get(&turn_id).unwrap();
    assert_eq!(execution.terminal_state, AgentTurnState::Blocked);
    assert_eq!(execution.action_results[0].status, ActionStatus::Blocked);
    let structured = execution.action_results[0]
        .structured_content_json
        .as_deref()
        .unwrap();
    assert!(structured.contains(r#""reason":"preparation_failure""#));
    assert!(structured.contains("unsupported_requirement"));
    assert!(service.running_shell_transactions_for_tests().is_empty());
    let approval_id = service
        .blocked_agent_approval_ids_by_turn()
        .get(&turn_id)
        .unwrap()
        .first()
        .unwrap()
        .clone();
    assert!(service.blocked_approval_grants_sandbox_bypass_for_tests(&approval_id));
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a policy-denied network requirement remains terminal and cannot
/// be converted into an approval-gated unsandboxed retry.
#[test]
#[cfg(target_os = "linux")]
fn runtime_bubblewrap_hard_preparation_failure_does_not_offer_fallback() {
    let root = temp_root("runtime-bubblewrap-hard-preparation-failure");
    fs::create_dir_all(&root).unwrap();
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    let evaluation = service
        .agent_turn_executions_mut()
        .get_mut(&turn_id)
        .unwrap()
        .action_results[0]
        .permission_evaluation
        .as_mut()
        .unwrap();
    evaluation.effects.network = true;
    evaluation.candidates[0].effects.network = true;

    settle_bubblewrap_probe_for_preparation_test(&mut service, &turn_id, &action_id, &root);

    assert!(service.blocked_approvals().pending().is_empty());
    assert!(
        service.agent_turn_executions().get(&turn_id).is_none(),
        "hard preparation failure should settle the execution: execution={:?} transactions={:?}",
        service.agent_turn_executions().get(&turn_id),
        service.running_shell_transactions_for_tests()
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Failed)
    );
    assert!(service.running_shell_transactions_for_tests().is_empty());
    fs::remove_dir_all(root).unwrap();
}

/// Verifies an approved sandbox bypass is scoped to one exact turn/action,
/// remains active across internal phases, and cannot survive settlement.
#[test]
fn runtime_sandbox_fallback_bypass_is_exact_and_cleared_on_settlement() {
    let mut service = test_runtime_service();
    service.grant_sandbox_bypass_after_approval("turn-1", "action-1");

    assert!(service.activate_sandbox_bypass_after_approval("turn-1", "action-1"));
    assert!(service.activate_sandbox_bypass_after_approval("turn-1", "action-1"));
    assert!(!service.activate_sandbox_bypass_after_approval("turn-1", "action-2"));
    assert!(!service.activate_sandbox_bypass_after_approval("turn-2", "action-1"));

    service.clear_sandbox_bypass_for_action("turn-1", "action-1");
    assert!(!service.activate_sandbox_bypass_after_approval("turn-1", "action-1"));
}

/// Verifies a settled approved one-shot unsandboxed retry reports its true
/// effective state instead of falling through to an unproven backend claim.
#[test]
fn runtime_settled_sandbox_bypass_reports_policy_only_effective_state() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_available_bubblewrap(&mut service);
    assert!(
        service
            .offer_sandbox_fallback_approval(
                "sandbox-bypass-settlement-marker",
                &turn_id,
                &action_id,
                crate::runtime::RuntimeSandboxFallbackAudit {
                    backend: crate::runtime::SandboxBackend::Bubblewrap,
                    reason: "pre_payload_failure".to_string(),
                    proof: "trusted status closed without an exit-code event".to_string(),
                    partial_effect_warning: false,
                    approving_client_id: None,
                },
            )
            .unwrap()
    );
    service.grant_sandbox_bypass_after_approval(&turn_id, &action_id);
    assert!(service.activate_sandbox_bypass_after_approval(&turn_id, &action_id));
    // The fallback offer blocked the action and replaced its result, so restore
    // the running result the approved resume dispatches from.
    {
        let execution = service
            .agent_turn_executions_mut()
            .get_mut(&turn_id)
            .unwrap();
        execution.action_results[0].status = ActionStatus::Running;
        execution.terminal_state = AgentTurnState::Running;
    }
    // Register the unwrapped pane transaction an approved bypass dispatches:
    // no sandbox plan is retained, mirroring dispatch with sandbox_bypassed.
    let marker = "sandbox-bypass-settlement-marker".to_string();
    service.running_shell_transactions_mut_for_tests().insert(
        marker.clone(),
        RunningShellTransactionRef {
            turn_id: turn_id.clone(),
            kind: RunningShellTransactionKind::AgentAction {
                action_id: action_id.clone(),
            },
            pane_id: "%1".to_string(),
            command: "env".to_string(),
            started_at_unix_ms: 0,
            timeout_ms: None,
            pending_input_payload: None,
            observed_output_bytes: 0,
            observed_output_preview: String::new(),
            observed_output_truncated: false,
        },
    );
    assert!(!service.shell_transaction_is_sandboxed_for_tests(&marker));
    // The synthetic fixture has no owning assistant execution block, so the
    // settlement's transcript commit reports a context semantic violation after
    // the action result and bounded sandbox projection are already stored.
    let _ =
        service.observe_agent_shell_transaction_end("%1", &marker, &turn_id, "agent-%1", "%1", 0);

    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();
    let execution = service.agent_turn_executions().get(&turn_id).unwrap();
    assert_eq!(execution.action_results[0].status, ActionStatus::Succeeded);
    let structured = execution.action_results[0]
        .structured_content_json
        .as_deref()
        .expect("the settled result must carry structured content");
    let document: serde_json::Value = serde_json::from_str(structured).unwrap();
    let effective = document["sandbox_effective"]
        .as_object()
        .expect("the settled result must carry the bounded sandbox projection");
    assert_eq!(effective.len(), 4);
    assert_eq!(effective["execution_boundary"], "policy-only");
    assert_eq!(effective["enforcement"], "none");
    assert_eq!(effective["network_mode"], "unenforced");
    assert_eq!(effective["reason"], "sandbox-bypass-approved");
    assert!(!service.sandbox_bypass_active_for_action(&turn_id, &action_id));

    // The ordinary sandboxed pane path still reports the configured backend
    // without inheriting the one-shot bypass.
    let evaluation = execution.action_results[0].permission_evaluation.clone();
    let action = execution
        .response
        .action_batch
        .as_ref()
        .unwrap()
        .actions
        .first()
        .unwrap()
        .clone();
    let ordinary =
        service.effective_sandbox_state_for_action(&turn, &action, None, evaluation.as_deref());
    assert_eq!(ordinary.boundary_str(), "bubblewrap");
    assert_eq!(ordinary.enforcement_str(), "none");
    assert_eq!(ordinary.network_mode_str(), "unknown");
    assert_eq!(ordinary.reason_str(), "not-probed");

    service.terminate_all_pane_processes().unwrap();
}

/// Builds one unwrapped pane transaction for approved-bypass failure tests.
fn sandbox_bypass_settlement_transaction(
    turn_id: &str,
    action_id: &str,
) -> RunningShellTransactionRef {
    RunningShellTransactionRef {
        turn_id: turn_id.to_string(),
        kind: RunningShellTransactionKind::AgentAction {
            action_id: action_id.to_string(),
        },
        pane_id: "%1".to_string(),
        command: "env".to_string(),
        started_at_unix_ms: 0,
        timeout_ms: None,
        pending_input_payload: None,
        observed_output_bytes: 0,
        observed_output_preview: String::new(),
        observed_output_truncated: false,
    }
}

/// Inject an already-issued marker into the real retirement reducers. No
/// wrapper is sent to the held adapter, and no workload grant is activated.
#[test]
fn runtime_budget_pane_terminal_settlement_is_occurrence_bound() {
    for terminal in ["end", "write-failure", "expiry", "protocol-violation"] {
        for replace_action in [false, true] {
            let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
            register_dispatch_fixture_chronology(&mut service, &turn_id);
            let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
            let endpoint = service.adapter_owned_pane_process_instance("%1").unwrap();
            let marker = "budget-pane-terminal-fixture";
            let mut transaction = sandbox_bypass_settlement_transaction(&turn_id, &action_id);
            transaction.kind = RunningShellTransactionKind::BudgetAgentAction {
                owner: Box::new(service.capture_budget_pane_occurrence_for_tests(&turn_id)),
            };
            transaction.started_at_unix_ms = crate::runtime::current_unix_millis();
            transaction.timeout_ms = Some(30_000);
            let deadline = transaction.started_at_unix_ms + 30_000;
            service.register_running_shell_transaction(marker.into(), transaction.clone(), false);
            service.retain_issued_pane_audit_refusal_for_tests(&turn_id);
            service.set_pane_readiness("%1", PaneReadinessState::Busy);
            let _ = service.drain_pane_io_transition();
            if replace_action {
                let execution = service
                    .agent_turn_executions_mut()
                    .get_mut(&turn_id)
                    .unwrap();
                let action = &mut execution.response.action_batch.as_mut().unwrap().actions[0];
                let mez_agent::AgentActionPayload::ShellCommand { command, .. } =
                    &mut action.payload
                else {
                    unreachable!("fixture contains a shell command");
                };
                command.push(' ');
            }
            let prior_result = service.agent_turn_executions()[&turn_id].action_results[0].clone();
            let applied = match terminal {
                "end" => service
                    .observe_agent_shell_transaction_end(
                        "%1", marker, &turn_id, "agent-%1", "%1", 0,
                    )
                    .map(|value| value != 0),
                "write-failure" => service.settle_budget_capability_write_failure(
                    &endpoint,
                    marker,
                    "fixture write failure",
                ),
                "expiry" => service
                    .expire_timed_out_shell_transactions(deadline)
                    .map(|value| value == 1),
                "protocol-violation" => service
                    .fail_shell_transaction_protocol_violation(
                        marker,
                        transaction,
                        "fixture-protocol-failure",
                        "fixture protocol failure",
                    )
                    .map(|value| value != 0),
                _ => unreachable!(),
            };
            let effects = service.drain_pane_io_transition().side_effects;
            let retired = service.running_shell_transaction(marker).is_none();
            let readiness = service.pane_readiness_state("%1");
            let result = service
                .agent_turn_executions()
                .get(&turn_id)
                .map(|execution| execution.action_results[0].clone());
            let late_end = service
                .observe_agent_shell_transaction_end("%1", marker, &turn_id, "agent-%1", "%1", 1);
            process
                .terminate(std::time::Duration::from_millis(100))
                .unwrap();
            service.terminate_all_pane_processes().unwrap();

            let label = format!("{terminal}, replacement={replace_action}");
            assert!(retired, "{label}");
            assert_eq!(late_end.unwrap(), 0, "{label}");
            assert_eq!(effects.iter().filter(|effect| matches!(effect,
                RuntimeSideEffect::PaneProcessIo {
                    instance,
                    effect: crate::runtime::PaneProcessIoEffect::ReleaseShellInputLease { owner_id },
                } if instance == &endpoint && owner_id == marker
            )).count(), 1, "{label}");
            assert_eq!(
                applied.unwrap(),
                !replace_action || matches!(terminal, "expiry" | "write-failure"),
                "{label}"
            );
            let result = result.unwrap_or_else(|| panic!("missing retained result: {label}"));
            if replace_action {
                assert_eq!(result, prior_result, "{label}");
                assert_eq!(readiness, PaneReadinessState::Busy, "{label}");
                assert!(pane_input_effects(&effects).is_empty(), "{label}");
            } else {
                let expected = match terminal {
                    "end" => ActionStatus::Succeeded,
                    "expiry" => ActionStatus::TimedOut,
                    _ => ActionStatus::Failed,
                };
                assert_eq!(result.status, expected, "{label}");
            }
        }
    }
}

/// A protocol failure retires the issued marker, not a new stop observer.
#[test]
fn runtime_budget_pane_failure_does_not_offer_unclaimed_stop_hooks() {
    for staged in [false, true] {
        let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
        register_dispatch_fixture_chronology(&mut service, &turn_id);
        service.use_hook_effect_adapter();
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "primary".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: "[agents]\nshell_mode='pane'\n\
                       [hooks.stop_program]\nevent='agent_turn_stop'\nprogram='/missing/stop-observer'\n\
                       [hooks.stop_shell]\nevent='agent_turn_stop'\ncommand='printf stop-observer'\n"
                    .into(),
            }])
            .unwrap();
        let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
        let endpoint = service.adapter_owned_pane_process_instance("%1").unwrap();
        let marker = "budget-pane-protocol-failure";
        let mut transaction = sandbox_bypass_settlement_transaction(&turn_id, &action_id);
        if staged {
            transaction.kind = RunningShellTransactionKind::BudgetAgentAction {
                owner: Box::new(service.capture_budget_pane_occurrence_for_tests(&turn_id)),
            };
        }
        transaction.started_at_unix_ms = crate::runtime::current_unix_millis();
        transaction.timeout_ms = Some(30_000);
        service.register_running_shell_transaction(marker.into(), transaction.clone(), false);
        service.set_pane_readiness("%1", PaneReadinessState::Busy);
        let _ = service.drain_pane_io_transition();
        let applied = service.fail_shell_transaction_protocol_violation(
            marker,
            transaction,
            "fixture-protocol-failure",
            "fixture protocol failure",
        );
        let effects = service.drain_pane_io_transition().side_effects;
        let program_offers = service.drain_program_hook_transition().side_effects.len();
        let shell_offers = service.focused_shell_hook_queue_len();
        let state = service.agent_turn_ledger().turn(&turn_id).unwrap().state;
        let retired = service.running_shell_transaction(marker).is_none();
        let records = service
            .event_log()
            .unwrap()
            .replay_for(&crate::protocol::event::EventAudience::SessionView);
        process
            .terminate(std::time::Duration::from_millis(100))
            .unwrap();
        service.terminate_all_pane_processes().unwrap();

        assert_eq!(applied.unwrap(), 1, "staged={staged}");
        assert_eq!(state, AgentTurnState::Failed, "staged={staged}");
        assert!(retired, "staged={staged}");
        assert_eq!(effects.iter().filter(|effect| matches!(effect,
            RuntimeSideEffect::PaneProcessIo {
                instance,
                effect: crate::runtime::PaneProcessIoEffect::ReleaseShellInputLease { owner_id },
            } if instance == &endpoint && owner_id == marker
        )).count(), 1, "staged={staged}");
        assert_eq!(
            records
                .iter()
                .filter(|event| event.kind == crate::protocol::event::EventKind::AgentStatus)
                .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).ok())
                .filter(|payload| {
                    payload["agent_prompt_turn"] == turn_id.as_str()
                        && payload["state"] == "failed"
                        && payload["shell_transaction"] == "failed"
                        && payload["marker"] == marker
                        && payload["reason"] == "shell_protocol_violation"
                })
                .count(),
            1,
            "staged={staged}"
        );
        assert_eq!(
            program_offers,
            usize::from(!staged),
            "program hooks: staged={staged}"
        );
        assert_eq!(
            shell_offers,
            usize::from(!staged),
            "focused shell hooks: staged={staged}"
        );
    }
}

/// A completion owns the original action and lease, not a new executable
/// observer. Inject a registration and drive the real pane end reducer.
#[test]
fn runtime_budget_pane_end_does_not_offer_unclaimed_post_shell_hooks() {
    for (staged, reject_diagnostic, final_turn) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (false, false, true),
        (true, false, true),
    ] {
        let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
        service
            .agent_turn_executions_mut()
            .get_mut(&turn_id)
            .unwrap()
            .final_turn = final_turn;
        let sibling = (
            turn_id.clone(),
            "web-sibling".to_string(),
            "fixture-attempt".to_string(),
        );
        let sibling_error = MezError::invalid_state("original sibling publication error");
        if reject_diagnostic {
            let turn = service.agent_turn_ledger().turn(&turn_id).unwrap().clone();
            let action = mez_agent::AgentAction {
                id: sibling.1.clone(),
                payload: mez_agent::AgentActionPayload::WebSearch {
                    query: "offline fixture".into(),
                    domains: vec![],
                    recency_days: None,
                    max_results: None,
                },
            };
            let execution = service
                .agent_turn_executions_mut()
                .get_mut(&turn_id)
                .unwrap();
            execution
                .action_results
                .push(mez_agent::ActionResult::running(
                    &turn,
                    &action,
                    vec![],
                    None,
                ));
            execution
                .response
                .action_batch
                .as_mut()
                .unwrap()
                .actions
                .push(action);
        }
        register_dispatch_fixture_chronology(&mut service, &turn_id);
        if reject_diagnostic {
            service
                .seed_external_completion_diagnostic_for_tests(&sibling, sibling_error.clone())
                .unwrap();
        }
        service.use_hook_effect_adapter();
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "primary".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: "[agents]\nshell_mode='pane'\n\
                       [hooks.post_program]\nevent='post_shell_command'\nprogram='/missing/observer'\n\
                       [hooks.post_shell]\nevent='post_shell_command'\ncommand='printf observer'\n\
                       [hooks.stop_program]\nevent='agent_turn_stop'\nprogram='/missing/stop-observer'\n\
                       [hooks.stop_shell]\nevent='agent_turn_stop'\ncommand='printf stop-observer'\n"
                    .into(),
            }])
            .unwrap();
        let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
        let endpoint = service.adapter_owned_pane_process_instance("%1").unwrap();
        let marker = "post";
        let mut transaction = sandbox_bypass_settlement_transaction(&turn_id, &action_id);
        if staged {
            transaction.kind = RunningShellTransactionKind::BudgetAgentAction {
                owner: Box::new(service.capture_budget_pane_occurrence_for_tests(&turn_id)),
            };
        }
        transaction.started_at_unix_ms = crate::runtime::current_unix_millis();
        transaction.timeout_ms = Some(30_000);
        service.register_running_shell_transaction(marker.into(), transaction, false);
        service.set_pane_readiness("%1", PaneReadinessState::Busy);
        let _ = service.drain_pane_io_transition();
        // The matched-hook diagnostic is larger than the ordinary shell
        // status record. Reject only the optional publication in this case.
        if reject_diagnostic {
            service.control.replace_event_log(Some(
                crate::protocol::event::EventLog::new(100, 180).unwrap(),
            ));
        }
        let applied = service
            .observe_agent_shell_transaction_end("%1", marker, &turn_id, "agent-%1", "%1", 0);
        let pane_effects = service.drain_pane_io_transition().side_effects;
        let program_offers = service.drain_program_hook_transition().side_effects.len();
        let shell_offers = service.focused_shell_hook_queue_len();
        let readiness = service.pane_readiness_state("%1");
        let retired = service.running_shell_transaction(marker).is_none();
        let completed =
            service.agent_turn_ledger().turn(&turn_id).unwrap().state == AgentTurnState::Completed;
        let terminal_records = service
            .event_log()
            .unwrap()
            .replay_for(&crate::protocol::event::EventAudience::SessionView)
            .iter()
            .filter(|event| event.kind == crate::protocol::event::EventKind::AgentStatus)
            .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).ok())
            .filter(|payload| {
                payload["agent_prompt_turn"] == turn_id.as_str()
                    && payload["state"] == "completed"
                    && payload["shell_transaction"] == "observed"
                    && payload["marker"] == marker
            })
            .count();
        let status = service
            .agent_turn_executions()
            .get(&turn_id)
            .map(|execution| {
                let result = &execution.action_results[0];
                (result.action_id.clone(), result.status)
            });
        let diagnostic_unavailable = service
            .agent_pane_trace_log_text("%1")
            .is_some_and(|trace| {
                trace.contains(
                    "shell transaction marker: post post-shell hook diagnostic unavailable",
                )
            });
        let sibling_diagnostic = service
            .external_completion_diagnostic_for_tests(&sibling)
            .cloned();
        let duplicate = service
            .observe_agent_shell_transaction_end("%1", marker, &turn_id, "agent-%1", "%1", 0);
        process
            .terminate(std::time::Duration::from_millis(100))
            .unwrap();
        service.terminate_all_pane_processes().unwrap();

        assert_eq!(applied.unwrap(), 1, "staged={staged}");
        assert_eq!(diagnostic_unavailable, reject_diagnostic);
        assert_eq!(
            sibling_diagnostic
                .as_ref()
                .map(|error| (error.kind(), error.message())),
            reject_diagnostic.then(|| (sibling_error.kind(), sibling_error.message()))
        );
        assert_eq!(duplicate.unwrap(), 0, "staged={staged}");
        assert!(retired, "staged={staged}");
        assert_eq!(readiness, PaneReadinessState::Ready, "staged={staged}");
        assert_eq!(completed, final_turn, "staged={staged}");
        assert_eq!(terminal_records, usize::from(final_turn), "staged={staged}");
        assert_eq!(
            status,
            (!final_turn).then_some((action_id, ActionStatus::Succeeded)),
            "staged={staged}"
        );
        assert_eq!(pane_effects.iter().filter(|effect| matches!(effect,
            RuntimeSideEffect::PaneProcessIo {
                instance,
                effect: crate::runtime::PaneProcessIoEffect::ReleaseShellInputLease { owner_id },
            } if instance == &endpoint && owner_id == marker
        )).count(), 1, "staged={staged}");
        let expected_offers = if staged {
            0
        } else {
            1 + usize::from(final_turn)
        };
        assert_eq!(
            program_offers, expected_offers,
            "program hooks: staged={staged}, final_turn={final_turn}"
        );
        assert_eq!(
            shell_offers, expected_offers,
            "focused-shell hooks: staged={staged}, final_turn={final_turn}"
        );
    }
}

/// A retired adapter's marker may time out, but the next adapter's output
/// is not evidence for that result or its live preview.
#[test]
fn runtime_budget_pane_terminal_output_uses_original_adapter() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    register_dispatch_fixture_chronology(&mut service, &turn_id);
    let pane_id = "%1";
    let marker = "budget-pane-output-fixture";
    let process = service
        .take_running_pane_process_for_adapter(pane_id)
        .unwrap();
    let original = service
        .adapter_owned_pane_process_instance(pane_id)
        .unwrap();
    let mut transaction = sandbox_bypass_settlement_transaction(&turn_id, &action_id);
    transaction.kind = RunningShellTransactionKind::BudgetAgentAction {
        owner: Box::new(service.capture_budget_pane_occurrence_for_tests(&turn_id)),
    };
    transaction.started_at_unix_ms = crate::runtime::current_unix_millis();
    transaction.timeout_ms = Some(30_000);
    let deadline = transaction.started_at_unix_ms + 30_000;
    service.register_running_shell_transaction(marker.into(), transaction, true);
    service.retain_issued_pane_audit_refusal_for_tests(&turn_id);
    let started = service
        .observe_agent_shell_transaction_start(pane_id, marker, &turn_id, "agent-%1", pane_id);
    let trace_before = service.agent_pane_trace_log_text(pane_id);
    let write_report = service.apply_pane_input_written_event(pane_id, 19);
    let trace_after = service.agent_pane_trace_log_text(pane_id);
    service.record_running_shell_transaction_output(pane_id, b"original-fixture-output\n");
    let captured = service.running_shell_transaction(marker).unwrap().clone();
    let previews = service.agent_shell_output_previews_for_tests(pane_id);
    let _ = service.drain_pane_io_transition();
    service
        .restore_running_pane_process_from_adapter(pane_id, process)
        .unwrap();
    let mut process = service
        .take_running_pane_process_for_adapter(pane_id)
        .unwrap();
    let replacement = service
        .adapter_owned_pane_process_instance(pane_id)
        .unwrap();
    mark_test_pane_ready(&mut service, pane_id);
    let before = service.pane_readiness_state(pane_id);
    service.record_running_shell_transaction_output(pane_id, b"replacement-fixture-output\n");
    let after_output = service.running_shell_transaction(marker).unwrap().clone();
    let after_previews = service.agent_shell_output_previews_for_tests(pane_id);
    let expired = service.expire_timed_out_shell_transactions(deadline);
    let duplicate = service.expire_timed_out_shell_transactions(deadline);
    let effects = service.drain_pane_io_transition().side_effects;
    let after = service.pane_readiness_state(pane_id);
    let retired = service.running_shell_transaction(marker).is_none();
    let result = service.agent_turn_executions()[&turn_id].action_results[0].clone();
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();
    service.terminate_all_pane_processes().unwrap();

    assert_eq!(started.unwrap(), 1);
    assert!(write_report.unwrap());
    assert_eq!(
        trace_after, trace_before,
        "pane-wide writes do not identify the workload"
    );
    assert_ne!(original, replacement);
    assert!(captured.observed_output_bytes > 0);
    assert!(
        captured
            .observed_output_preview
            .contains("original-fixture-output")
    );
    assert_eq!(after_output, captured);
    assert_eq!(after_previews, previews);
    assert_eq!(expired.unwrap(), 1);
    assert_eq!(duplicate.unwrap(), 0);
    assert!(retired);
    assert_eq!(before, after);
    assert_eq!(result.status, ActionStatus::TimedOut);
    let evidence = result.structured_content_json.unwrap();
    assert!(evidence.contains("original-fixture-output"), "{evidence}");
    assert!(
        !evidence.contains("replacement-fixture-output"),
        "{evidence}"
    );
    assert!(!effects.iter().any(|effect| matches!(effect,
        RuntimeSideEffect::PaneProcessIo { instance, .. } if instance == &replacement
    )));
    assert_eq!(effects.iter().filter(|effect| matches!(effect,
        RuntimeSideEffect::PaneProcessIo {
            instance,
            effect: crate::runtime::PaneProcessIoEffect::ReleaseShellInputLease { owner_id },
        } if instance == &original && owner_id == marker
    )).count(), 1);
}

/// An issued workload's deadline is recovered from its live registration,
/// not by requesting another writer grant or reissuing pane input.
#[tokio::test(start_paused = true)]
async fn runtime_budget_pane_terminal_timer_recovers_after_actor_drain() {
    use crate::host::async_runtime::{
        AsyncRuntimeActorConfig, AsyncRuntimeSessionActor, AsyncRuntimeSideEffectServiceConfig,
        run_async_runtime_timer_side_effect_service,
    };
    use crate::runtime::{
        RuntimeEvent, RuntimeEventBatch, RuntimeTimerKey, RuntimeTimerKind, TimerEvent,
    };
    use std::time::Duration;

    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    register_dispatch_fixture_chronology(&mut service, &turn_id);
    service.enable_runtime_budget_membership_for_tests();
    let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
    let marker = "budget-pane-timer-pressure";
    let mut transaction = sandbox_bypass_settlement_transaction(&turn_id, &action_id);
    transaction.kind = RunningShellTransactionKind::BudgetAgentAction {
        owner: Box::new(service.capture_budget_pane_occurrence_for_tests(&turn_id)),
    };
    transaction.started_at_unix_ms = crate::runtime::current_unix_millis();
    transaction.timeout_ms = Some(30_000);
    let deadline = transaction.started_at_unix_ms + 30_000;
    let key = RuntimeTimerKey::new(
        RuntimeTimerKind::BudgetPaneWorkload,
        marker,
        transaction.started_at_unix_ms,
    );
    service.register_running_shell_transaction(marker.into(), transaction, false);
    service.retain_issued_pane_audit_refusal_for_tests(&turn_id);
    let _ = service.drain_pane_io_transition();
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(
        service,
        AsyncRuntimeActorConfig {
            side_effect_buffer: 2,
            ..Default::default()
        },
    )
    .unwrap();
    actor.seed_budget_timer_pressure_for_tests(
        RuntimeTimerKey::new(RuntimeTimerKind::PanePipeHealth, "workload-pressure", 1),
        0,
    );
    let control = async {
        let first = handle.drain_timer_side_effects(1).await.unwrap();
        let filler = handle.drain_timer_side_effects(1).await.unwrap();
        // The first drain admits the workload timer. Hold it in the actor
        // queue past the entire original allowance before offering it.
        tokio::time::advance(Duration::from_secs(31)).await;
        let mut stale = RuntimeEventBatch::new();
        stale.push(RuntimeEvent::Timer(TimerEvent {
            key: RuntimeTimerKey::new(key.kind, marker, key.generation - 1),
            now_ms: deadline,
        }));
        let stale = handle.submit_runtime_events(stale).await.unwrap();
        // Tokio time is paused but scheduling sampled real wall time. Start
        // the worker's Unix epoch at the already-due point in this fixture.
        // One poll cannot wait for any newly restarted relative delay.
        let worker = run_async_runtime_timer_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                ..Default::default()
            },
            deadline + 1_000,
            |_, _| false,
        )
        .await;
        let mut duplicate = RuntimeEventBatch::new();
        duplicate.push(RuntimeEvent::Timer(TimerEvent {
            key: key.clone(),
            now_ms: deadline + 1_000,
        }));
        let duplicate = handle.submit_runtime_events(duplicate).await.unwrap();
        let remaining = handle.drain_timer_side_effects(8).await.unwrap();
        handle.shutdown().await.unwrap();
        (first, filler, stale, worker, duplicate, remaining)
    };
    let ((first, filler, stale, worker, duplicate, remaining), exit) =
        tokio::join!(control, actor.run());
    let retired = exit.service.running_shell_transaction(marker).is_none();
    let status = exit
        .service
        .agent_turn_executions()
        .get(&turn_id)
        .map(|execution| execution.action_results[0].status);
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();

    let is_workload_timer = |effect: &RuntimeSideEffect| {
        matches!(effect, RuntimeSideEffect::ScheduleTimer { key, .. }
            | RuntimeSideEffect::ScheduleTimerAt { key, .. }
            if key.kind == RuntimeTimerKind::BudgetPaneWorkload)
    };
    assert_eq!(first.len(), 1);
    assert_eq!(filler.len(), 1);
    assert!(!first.iter().chain(&filler).any(is_workload_timer));
    assert_eq!(stale.applied, 0);
    let worker = worker.unwrap();
    // The committed queue can also contain reserve-capacity fillers. These
    // relative timers start at worker receipt and cannot fire in this poll.
    assert_eq!(worker.drained, worker.scheduled);
    assert_eq!(worker.fired, 1, "queue residence must not renew the timer");
    assert_eq!(worker.applied_events, 1);
    assert_eq!(duplicate.applied, 0);
    assert!(!remaining.iter().any(is_workload_timer));
    assert!(retired);
    assert_eq!(status, Some(ActionStatus::TimedOut));
}

/// Offers, grants, and activates one approved one-shot unsandboxed retry.
fn arm_sandbox_bypass_for_action(
    service: &mut RuntimeSessionService,
    turn_id: &str,
    action_id: &str,
    marker: &str,
) {
    assert!(
        service
            .offer_sandbox_fallback_approval(
                marker,
                turn_id,
                action_id,
                crate::runtime::RuntimeSandboxFallbackAudit {
                    backend: crate::runtime::SandboxBackend::Bubblewrap,
                    reason: "pre_payload_failure".to_string(),
                    proof: "trusted status closed without an exit-code event".to_string(),
                    partial_effect_warning: false,
                    approving_client_id: None,
                },
            )
            .unwrap()
    );
    service.grant_sandbox_bypass_after_approval(turn_id, action_id);
    assert!(service.activate_sandbox_bypass_after_approval(turn_id, action_id));
}

/// Returns the bounded sandbox projection one shell result reports.
fn bounded_sandbox_projection(result: &mez_agent::ActionResult) -> serde_json::Value {
    let structured = result
        .structured_content_json
        .as_deref()
        .expect("the shell result must carry structured content");
    let document: serde_json::Value = serde_json::from_str(structured).unwrap();
    let effective = document["sandbox_effective"]
        .as_object()
        .expect("the shell result must carry the bounded sandbox projection");
    assert_eq!(effective.len(), 4);
    serde_json::Value::Object(effective.clone())
}

/// Asserts one settled result carries exactly the bounded projection of an
/// approved unsandboxed retry rather than the configured backend.
fn assert_policy_only_sandbox_bypass_result(result: &mez_agent::ActionResult) {
    let effective = bounded_sandbox_projection(result);
    assert_eq!(effective["execution_boundary"], "policy-only");
    assert_eq!(effective["enforcement"], "none");
    assert_eq!(effective["network_mode"], "unenforced");
    assert_eq!(effective["reason"], "sandbox-bypass-approved");
}

/// Verifies a failed shell transaction settlement reports the approved
/// one-shot unsandboxed retry it settled under instead of the configured
/// backend.
#[test]
fn runtime_failed_shell_transaction_settlement_reports_policy_only_effective_state() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_available_bubblewrap(&mut service);
    arm_sandbox_bypass_for_action(
        &mut service,
        &turn_id,
        &action_id,
        "sandbox-bypass-settlement-failure-marker",
    );
    // The fallback offer blocked the action and replaced its result, so restore
    // the running result the approved resume dispatches from.
    {
        let execution = service
            .agent_turn_executions_mut()
            .get_mut(&turn_id)
            .unwrap();
        execution.action_results[0].status = ActionStatus::Running;
        execution.terminal_state = AgentTurnState::Running;
    }
    let transaction_ref = sandbox_bypass_settlement_transaction(&turn_id, &action_id);
    // The synthetic fixture registers no agent turn context, so the settlement's
    // commit_settled_action_results_context step fails with "runtime agent turn
    // context is unavailable" after the failed result and its bounded sandbox
    // projection are already stored.
    let _ = service.fail_running_shell_transaction_action(
        &transaction_ref,
        "sandbox-bypass-settlement-failure-marker",
        crate::runtime::RuntimeShellTransactionActionFailure {
            action_id: action_id.clone(),
            status: ActionStatus::Failed,
            code: "pane_input_write_failed".to_string(),
            message: "pane input write failed while sending shell action: test fixture".to_string(),
            sent_to_pane: false,
            terminal_observation: serde_json::json!({"state": "failed"}),
            trace_reason: "shell_transaction_runtime_failure".to_string(),
        },
    );

    let execution = service.agent_turn_executions().get(&turn_id).unwrap();
    assert_eq!(execution.action_results[0].status, ActionStatus::Failed);
    assert_policy_only_sandbox_bypass_result(&execution.action_results[0]);
    assert!(!service.sandbox_bypass_active_for_action(&turn_id, &action_id));

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a batched shell transaction failure settlement reports the approved
/// one-shot unsandboxed retry for every action it settles.
#[test]
fn runtime_failed_shell_transaction_batch_settlement_reports_policy_only_effective_state() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_available_bubblewrap(&mut service);
    let waiter_action_id = "sandbox-fallback-batch-waiter".to_string();
    add_sandbox_fallback_probe_waiter(&mut service, &turn_id, &waiter_action_id);
    arm_sandbox_bypass_for_action(
        &mut service,
        &turn_id,
        &action_id,
        "sandbox-bypass-batch-lead-marker",
    );
    arm_sandbox_bypass_for_action(
        &mut service,
        &turn_id,
        &waiter_action_id,
        "sandbox-bypass-batch-waiter-marker",
    );
    // The fallback offers blocked both actions and replaced their results, so
    // restore the running results the approved resume dispatches from.
    {
        let execution = service
            .agent_turn_executions_mut()
            .get_mut(&turn_id)
            .unwrap();
        for result in &mut execution.action_results {
            result.status = ActionStatus::Running;
        }
        execution.terminal_state = AgentTurnState::Running;
    }
    let settlement_failure =
        |action_id: &str| crate::runtime::RuntimeShellTransactionActionFailure {
            action_id: action_id.to_string(),
            status: ActionStatus::Failed,
            code: "pane_input_write_failed".to_string(),
            message: "pane input write failed while sending shell action: test fixture".to_string(),
            sent_to_pane: false,
            terminal_observation: serde_json::json!({"state": "failed"}),
            trace_reason: "shell_transaction_runtime_failure".to_string(),
        };
    let transaction_ref = sandbox_bypass_settlement_transaction(&turn_id, &action_id);
    // The synthetic fixture registers no agent turn context, so the settlement's
    // commit_settled_action_results_context step fails with "runtime agent turn
    // context is unavailable" after the failed results and their bounded sandbox
    // projections are already stored.
    let _ = service.fail_running_shell_transaction_actions(
        &transaction_ref,
        "sandbox-bypass-batch-marker",
        vec![
            settlement_failure(&action_id),
            settlement_failure(&waiter_action_id),
        ],
    );

    let execution = service.agent_turn_executions().get(&turn_id).unwrap();
    for (index, candidate) in [&action_id, &waiter_action_id].into_iter().enumerate() {
        assert_eq!(execution.action_results[index].action_id, *candidate);
        assert_eq!(execution.action_results[index].status, ActionStatus::Failed);
        assert_policy_only_sandbox_bypass_result(&execution.action_results[index]);
        assert!(!service.sandbox_bypass_active_for_action(&turn_id, candidate));
    }

    service.terminate_all_pane_processes().unwrap();
}

/// Forces the dispatcher's pane-not-ready terminal result for one stored
/// running shell action.
///
/// The dispatcher only reports `pane_not_ready` for a readiness state it will
/// not write into, and only while the pane foreground group is not the certified
/// shell, so the fixture moves the pane into that pair of conditions.
fn force_pane_not_ready_dispatch(service: &mut RuntimeSessionService) {
    let primary_pid = service
        .pane_processes()
        .primary_pid("%1")
        .expect("the dispatch fixture keeps a live pane shell");
    service
        .pane_processes_mut()
        .set_foreground_process_group_id_for_test("%1", Some(primary_pid.saturating_add(1)));
    service.set_pane_readiness("%1", PaneReadinessState::FullScreen);
}

/// Registers the owning assistant execution for one stored dispatch fixture.
///
/// A dispatch-time terminal result settles into the turn chronology, which
/// rejects evidence whose assistant execution is not part of that chronology.
fn register_dispatch_fixture_chronology(service: &mut RuntimeSessionService, turn_id: &str) {
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .expect("the dispatch fixture keeps its turn");
    let execution = service
        .agent_turn_executions()
        .get(turn_id)
        .cloned()
        .expect("the dispatch fixture keeps its execution");
    append_test_execution_assistant_context(service, &turn, &execution);
}

/// Verifies a dispatch-time terminal failure reports the approved one-shot
/// unsandboxed retry that was armed when the dispatcher refused the pane,
/// instead of the configured backend a later settlement-time read would report
/// once the bypass marker and fallback audit entry are consumed.
#[test]
fn runtime_dispatch_failure_reports_armed_sandbox_bypass_effective_state() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_available_bubblewrap(&mut service);
    assert!(
        service
            .offer_sandbox_fallback_approval(
                "sandbox-bypass-dispatch-failure-marker",
                &turn_id,
                &action_id,
                crate::runtime::RuntimeSandboxFallbackAudit {
                    backend: crate::runtime::SandboxBackend::Bubblewrap,
                    reason: "pre_payload_failure".into(),
                    proof: "fixture pre-payload refusal".into(),
                    partial_effect_warning: false,
                    approving_client_id: None,
                },
            )
            .unwrap()
    );
    service.grant_sandbox_bypass_after_approval(&turn_id, &action_id);
    assert!(!service.sandbox_bypass_active_for_action(&turn_id, &action_id));
    // The fallback offer blocked the action and replaced its result, so restore
    // the running result the approved resume dispatches from.
    {
        let execution = service
            .agent_turn_executions_mut()
            .get_mut(&turn_id)
            .unwrap();
        execution.action_results[0].status = ActionStatus::Running;
        execution.terminal_state = AgentTurnState::Running;
    }
    force_pane_not_ready_dispatch(&mut service);
    register_dispatch_fixture_chronology(&mut service, &turn_id);

    let execution = service
        .dispatch_stored_running_shell_actions(&turn_id)
        .unwrap()
        .expect("the stored running action should be dispatched");
    assert_eq!(execution.action_results[0].status, ActionStatus::Failed);
    assert_eq!(
        execution.action_results[0]
            .error
            .as_ref()
            .map(|error| error.code.as_str()),
        Some("pane_not_ready")
    );
    assert_policy_only_sandbox_bypass_result(&execution.action_results[0]);

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a dispatch-time terminal failure that never entered an approved
/// unsandboxed retry reports the configured backend with a plan-less
/// projection instead of claiming enforcement nothing proved.
#[test]
fn runtime_dispatch_failure_reports_configured_backend_without_a_bypass() {
    let (mut service, turn_id, _) = sandbox_fallback_execution_service();
    configure_available_bubblewrap(&mut service);
    force_pane_not_ready_dispatch(&mut service);
    register_dispatch_fixture_chronology(&mut service, &turn_id);

    let execution = service
        .dispatch_stored_running_shell_actions(&turn_id)
        .unwrap()
        .expect("the stored running action should be dispatched");
    assert_eq!(execution.action_results[0].status, ActionStatus::Failed);
    let effective = bounded_sandbox_projection(&execution.action_results[0]);
    assert_eq!(effective["execution_boundary"], "bubblewrap");
    assert_eq!(effective["enforcement"], "none");
    assert_eq!(effective["network_mode"], "unknown");
    assert_eq!(effective["reason"], "not-probed");

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a dispatch-time terminal result for a semantic patch action carries
/// the same bounded sandbox projection its shell sibling reports.
///
/// The dispatch-time terminal boundaries resolve their sandbox projection
/// before the terminal result is stored. Existing coverage only drove shell
/// payloads through those boundaries, so this regression pins the
/// `apply_patch` payload to the same four conservative keys.
#[test]
fn runtime_dispatch_time_apply_patch_terminal_reports_effective_sandbox_boundary() {
    let (mut service, turn_id, action_id) = apply_patch_dispatch_execution_service();
    force_pane_not_ready_dispatch(&mut service);
    register_dispatch_fixture_chronology(&mut service, &turn_id);

    let execution = service
        .dispatch_stored_running_shell_actions(&turn_id)
        .unwrap()
        .expect("the stored running patch action should be dispatched");
    assert_eq!(execution.action_results[0].action_id, action_id);
    assert_eq!(execution.action_results[0].status, ActionStatus::Failed);
    assert_eq!(
        execution.action_results[0]
            .error
            .as_ref()
            .map(|error| error.code.as_str()),
        Some("pane_not_ready")
    );
    let effective = bounded_sandbox_projection(&execution.action_results[0]);
    assert_eq!(effective["execution_boundary"], "policy-only");
    assert_eq!(effective["enforcement"], "none");
    assert_eq!(effective["network_mode"], "unenforced");
    assert_eq!(effective["reason"], "policy-only");

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a dispatch-time denial for a semantic patch action blocked behind a
/// persistent uncertified foreground program carries the bounded sandbox
/// projection its shell sibling reports.
///
/// The `foreground_process_blocked_dispatch` terminal resolves its sandbox
/// projection before the denial is stored. The shell sibling only drove a
/// `ShellCommand` payload through that boundary, so this regression pins the
/// `apply_patch` payload to the same four conservative keys.
#[test]
fn runtime_dispatch_time_apply_patch_denial_reports_effective_sandbox_boundary() {
    let (mut service, turn_id, action_id) = apply_patch_dispatch_execution_service();
    force_foreground_blocked_dispatch(&mut service, &turn_id, &action_id);
    register_dispatch_fixture_chronology(&mut service, &turn_id);

    let execution = service
        .dispatch_stored_running_shell_actions(&turn_id)
        .unwrap()
        .expect("the stored running patch action should be dispatched");
    assert_eq!(execution.action_results[0].action_id, action_id);
    assert_eq!(execution.action_results[0].status, ActionStatus::Denied);
    assert_eq!(
        execution.action_results[0]
            .error
            .as_ref()
            .map(|error| error.code.as_str()),
        Some("foreground_process_blocked_dispatch")
    );
    let effective = bounded_sandbox_projection(&execution.action_results[0]);
    assert_eq!(effective["execution_boundary"], "policy-only");
    assert_eq!(effective["enforcement"], "none");
    assert_eq!(effective["network_mode"], "unenforced");
    assert_eq!(effective["reason"], "policy-only");

    service.terminate_all_pane_processes().unwrap();
}

/// Forces the dispatcher's uncertified-foreground denial for one stored running
/// patch action.
///
/// The dispatcher only fails closed once the pane is busy, its foreground
/// process group is not the certified shell, and the bounded recovery loop has
/// confirmed enough fresh foreign foreground observations. The fixture records
/// those confirmations through the same counter the recovery observation
/// transition fills, so the denial is reached without replaying four rounds of
/// pane foreground observation transport.
fn force_foreground_blocked_dispatch(
    service: &mut RuntimeSessionService,
    turn_id: &str,
    action_id: &str,
) {
    let primary_pid = service
        .pane_processes()
        .primary_pid("%1")
        .expect("the dispatch fixture keeps a live pane shell");
    let foreign_process_group = primary_pid.saturating_add(1);
    service
        .pane_processes_mut()
        .set_foreground_process_group_id_for_test("%1", Some(foreign_process_group));
    service.set_pane_readiness("%1", PaneReadinessState::Busy);
    for expected_confirmations in 1..=3 {
        assert_eq!(
            service.record_pending_shell_dispatch_blocked_recovery_observation(
                turn_id,
                action_id,
                primary_pid,
                0,
                foreign_process_group,
            ),
            expected_confirmations
        );
    }
}

/// Proves the Bubblewrap capability one semantic patch preflight requires.
///
/// The dispatcher resolves path authority and starts the no-forwarding
/// capability probe for the patch action instead of dispatching it. The fixture
/// parses that probe's expected stdout exactly as a settled probe would and
/// records the proven capability, so the next dispatch resumes the same action
/// under an applied Bubblewrap boundary without replaying the probe transport,
/// which would otherwise reset pane readiness and re-dispatch the action.
fn prove_bubblewrap_capability_for_patch(service: &mut RuntimeSessionService, turn_id: &str) {
    let in_flight = service
        .dispatch_stored_running_shell_actions(turn_id)
        .unwrap()
        .expect("the stored running patch action should be offered to the pane");
    assert_eq!(in_flight.action_results[0].status, ActionStatus::Running);
    let (_marker, transaction) = take_bubblewrap_probe_transaction(service);
    let RunningShellTransactionKind::BubblewrapCapabilityProbe {
        cache_key,
        probe_plan,
        ..
    } = transaction.kind.clone()
    else {
        unreachable!();
    };
    let capability = crate::security::sandbox::parse_bubblewrap_capability_probe(
        &cache_key.pane_id,
        &cache_key.pane_environment_signature,
        cache_key.config_generation,
        &probe_plan,
        0,
        probe_plan.expected_stdout,
    )
    .unwrap();
    service.record_bubblewrap_capability(*cache_key, capability);
}

/// Verifies a dispatch-time terminal result for a semantic patch action reports
/// the Bubblewrap boundary that applied to its permission policy.
///
/// Unlike a shell payload, a semantic patch action resolves Bubblewrap path
/// authority and settles its no-forwarding capability probe before it reaches a
/// dispatch-time terminal, so this variant needs the write-scope and
/// path-resolution fixture. The stored terminal result must still carry only the
/// bounded four-key projection.
#[test]
fn runtime_dispatch_time_apply_patch_terminal_reports_applied_bubblewrap_boundary() {
    let root = temp_root("runtime-dispatch-patch-bubblewrap-boundary");
    fs::create_dir_all(&root).unwrap();
    let (mut service, turn_id, action_id) = apply_patch_dispatch_execution_service();
    configure_available_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    cache_path_resolution_maximum(&mut service, &root);
    // Both the probe settlement and the readiness terminal settle action
    // results, so the turn chronology must already own the assistant execution
    // before the patch action is offered to the pane.
    register_dispatch_fixture_chronology(&mut service, &turn_id);
    prove_bubblewrap_capability_for_patch(&mut service, &turn_id);

    force_pane_not_ready_dispatch(&mut service);
    let execution = service
        .dispatch_stored_running_shell_actions(&turn_id)
        .unwrap()
        .expect("the stored running patch action should be dispatched");
    assert_eq!(execution.action_results[0].action_id, action_id);
    assert_eq!(execution.action_results[0].status, ActionStatus::Failed);
    assert_eq!(
        execution.action_results[0]
            .error
            .as_ref()
            .map(|error| error.code.as_str()),
        Some("pane_not_ready")
    );
    let effective = bounded_sandbox_projection(&execution.action_results[0]);
    assert_eq!(effective["execution_boundary"], "bubblewrap");
    assert_eq!(effective["enforcement"], "none");
    assert_eq!(effective["network_mode"], "unknown");
    assert_eq!(effective["reason"], "not-probed");

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies the pre-shell hook block terminal reports the effective boundary
/// the retained action settled under.
///
/// A failing blocking program hook reaches
/// `fail_pending_shell_action_for_hook_block`, which owns the hook-blocked
/// denial for the async completion, hook transaction, and expiry callers. The
/// stored terminal result must carry the same bounded four-key projection as
/// its dispatch-time siblings rather than structured hook content alone.
#[test]
fn runtime_dispatch_time_apply_patch_terminal_reports_hook_blocked_boundary() {
    let (mut service, turn_id, action_id) = apply_patch_dispatch_execution_service();
    // The terminal settles into the turn chronology, which rejects evidence
    // whose assistant execution is not part of that chronology.
    register_dispatch_fixture_chronology(&mut service, &turn_id);
    // A sibling action left blocked keeps the turn open: the hook-blocked
    // denial alone settles the execution out of the running map before the
    // stored terminal result can be read.
    add_blocked_sibling_action(&mut service, &turn_id);
    service.use_hook_effect_adapter();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            // Replacing the fixture layers must restate the configured pane
            // boundary, or the resolver falls back to the host backend.
            text: "[permissions]\nsandbox = \"policy-only\"\n\n[hooks.guard]\nevent = \"pre_shell_command\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", \"false\"]\non_failure = \"block\"\n"
                .to_string(),
        }])
        .unwrap();
    let decision = service
        .run_configured_pre_action_hooks_with_continuation(
            HookEvent::PreShellCommand,
            r#"{"command":"apply patch guarded"}"#,
            Some(crate::runtime::PendingFocusedShellHookContinuation {
                turn_id: turn_id.clone(),
                action_id: action_id.clone(),
                phase_command_sha256: "phase-digest".to_string(),
            }),
        )
        .unwrap();
    assert_eq!(
        decision,
        crate::runtime::RuntimeHookPipelineDecision::Pending
    );
    let mut effects = service.drain_program_hook_transition().side_effects;
    assert_eq!(effects.len(), 1);
    let RuntimeSideEffect::RunProgramHook {
        plan,
        triggering_event_completed,
        continuation: pending,
    } = effects.pop().unwrap()
    else {
        panic!("a blocking program hook should produce a hook-worker side effect");
    };
    assert!(!triggering_event_completed);
    let pending = pending.expect("the blocking program hook should retain its continuation");
    let result = crate::integrations::hooks::HookExecutionResult {
        hook_id: plan.hook_id.clone(),
        event: plan.event,
        status: crate::integrations::hooks::HookExecutionStatus::Failed,
        exit_code: Some(1),
        stdout: String::new(),
        stderr: String::new(),
        stdout_bytes: 0,
        stderr_bytes: 0,
        stdout_truncated: false,
        stderr_truncated: false,
        failure: Some(crate::integrations::hooks::HookFailure {
            hook_id: plan.hook_id.clone(),
            event: plan.event,
            kind: crate::integrations::hooks::HookFailureKind::ExitNonZero,
            message: "guard rejected the retained action".to_string(),
            retryable: false,
        }),
    };

    service
        .apply_hook_transition(crate::runtime::AsyncHookEvent::ProgramCompleted {
            receipt: Default::default(),
            plan,
            result: Box::new(result),
            triggering_event_completed: false,
            continuation: Some(pending),
        })
        .unwrap();

    let execution = service
        .agent_turn_executions()
        .get(&turn_id)
        .cloned()
        .expect("the hook-blocked terminal keeps the fixture execution");
    assert_eq!(execution.action_results[0].action_id, action_id);
    assert_eq!(execution.action_results[0].status, ActionStatus::Denied);
    assert_eq!(
        execution.action_results[0]
            .error
            .as_ref()
            .map(|error| error.code.as_str()),
        Some("hook_blocked")
    );
    let effective = bounded_sandbox_projection(&execution.action_results[0]);
    assert_eq!(effective["execution_boundary"], "policy-only");
    assert_eq!(effective["enforcement"], "none");
    assert_eq!(effective["network_mode"], "unenforced");
    assert_eq!(effective["reason"], "policy-only");
    assert!(
        service
            .integration
            .pending_program_hook_continuations()
            .is_empty()
    );

    service.terminate_all_pane_processes().unwrap();
}

/// A legacy hook identity can exceed the event budget at both failure
/// publication and terminal settlement. Neither may undo the denial or
/// truncate the identity supplied to the original turn-stop observer.
#[test]
fn runtime_oversized_hook_diagnostic_preserves_terminal_denial() {
    use crate::integrations::hooks::{HookExecutionPlan, HookOnFailure, execute_program_hook};
    use crate::protocol::event::{EventAudience, EventKind, EventLog};
    use crate::runtime::{
        AsyncHookEvent, PendingFocusedShellHookContinuation, PendingProgramHookContinuation,
    };

    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    register_dispatch_fixture_chronology(&mut service, &turn_id);
    service.use_hook_effect_adapter();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".into(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nshell_mode='pane'\n[hooks.observer]\nevent='agent_turn_stop'\nprogram='/bin/true'\n".into(),
        }])
        .unwrap();
    let root = temp_root("legacy-hook-completion-audit");
    let audit_path = root.join("audit.jsonl");
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: true,
        path: audit_path.clone(),
        hash_chain: false,
        required: true,
    }));
    service
        .control
        .replace_event_log(Some(EventLog::new(32, 4096).unwrap()));
    let hook_id = "é\\".repeat(1400);
    let pending = PendingProgramHookContinuation::new(
        &PendingFocusedShellHookContinuation {
            turn_id: turn_id.clone(),
            action_id,
            phase_command_sha256: "legacy-phase".into(),
        },
        hook_id.clone(),
    );
    assert!(
        service
            .integration
            .pending_program_hook_continuations_mut()
            .insert(pending.clone())
    );
    let plan = HookExecutionPlan {
        hook_id: hook_id.clone(),
        event: HookEvent::PreShellCommand,
        run_in_focused_shell: false,
        target_pane_id: None,
        blocks_on_shell_availability: false,
        program: Some("/bin/sh".into()),
        args: vec!["-c".into(), "exit 7".into()],
        shell_command: None,
        event_payload_json: "{}".into(),
        timeout_ms: 1_000,
        on_failure: HookOnFailure::Block,
    };
    let result = execute_program_hook(&plan).unwrap();
    assert_eq!(result.exit_code, Some(7));
    let completion = AsyncHookEvent::ProgramCompleted {
        receipt: Default::default(),
        plan: Box::new(plan),
        result: Box::new(result),
        triggering_event_completed: false,
        continuation: Some(crate::runtime::ProgramHookContinuation::Shell(pending)),
    };
    assert!(
        service
            .apply_hook_transition(completion.clone())
            .unwrap()
            .applied
    );
    assert!(!service.apply_hook_transition(completion).unwrap().applied);
    assert_eq!(
        service.agent_turn_ledger().turn(&turn_id).unwrap().state,
        AgentTurnState::Failed
    );
    let events = service
        .event_log()
        .unwrap()
        .replay_for(&EventAudience::SessionView);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == EventKind::HookFailed
                && event.payload == r#"{"details_omitted":true}"#)
            .count(),
        1
    );
    let status = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).ok())
        .find(|payload| payload["hook_blocked"] == true)
        .unwrap();
    assert_eq!(status["hook_details_omitted"], true);
    assert!(status.get("hook_id").is_none());
    let effects = service.drain_program_hook_transition().side_effects;
    let observers = effects
        .iter()
        .filter_map(|effect| match effect {
            RuntimeSideEffect::RunProgramHook { plan, .. } => {
                let payload =
                    serde_json::from_str::<serde_json::Value>(&plan.event_payload_json).ok()?;
                (payload["hook_blocked"] == true).then_some(payload)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(observers.len(), 1);
    assert_eq!(observers[0]["hook_id"], hook_id);
    let records = fs::read_to_string(&audit_path).unwrap();
    let completions: Vec<_> = records
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|record| record["action"] == "runtime_lifecycle_program_hook")
        .collect();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0]["metadata"]["hook_id"], hook_id);
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Adds one blocked sibling action to a running dispatch fixture turn.
///
/// A hook-blocked denial carries an error status, so the resulting failed turn
/// would settle the execution out of the running map. An unrelated blocked
/// approval keeps the turn open and the stored terminal result readable, which
/// is what a genuinely pending approval does.
fn add_blocked_sibling_action(service: &mut RuntimeSessionService, turn_id: &str) {
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .expect("the dispatch fixture keeps its turn");
    let mut sibling = service
        .agent_turn_executions()
        .get(turn_id)
        .and_then(|execution| execution.response.action_batch.as_ref())
        .and_then(|batch| batch.actions.first())
        .cloned()
        .expect("the dispatch fixture keeps its action batch");
    sibling.id = "sandbox-fallback-patch-sibling".to_string();
    let result = mez_agent::ActionResult::blocked(
        &turn,
        &sibling,
        vec!["blocked pending approval".to_string()],
        serde_json::json!({"state":"pending"}).to_string(),
    );
    let execution = service
        .agent_turn_executions_mut()
        .get_mut(turn_id)
        .expect("the dispatch fixture keeps its execution");
    execution
        .response
        .action_batch
        .as_mut()
        .expect("the dispatch fixture keeps its action batch")
        .actions
        .push(sibling);
    execution.action_results.push(result);
}

/// Builds a live prompt turn whose sole `apply_patch` action awaits dispatch.
///
/// The pane-not-ready siblings drive a shell payload through the same
/// dispatcher. A semantic patch action needs no Bubblewrap write-scope setup
/// while the fixture stays policy-only, because `apply_patch` only resolves
/// sandbox path authority when a backend applies to the permission policy.
fn apply_patch_dispatch_execution_service() -> (RuntimeSessionService, String, String) {
    let (mut service, turn_id, _) = sandbox_fallback_execution_service();
    let action_id = "sandbox-fallback-patch".to_string();
    let action = mez_agent::AgentAction {
        id: action_id.clone(),

        payload: mez_agent::AgentActionPayload::ApplyPatch {
            patch: "*** Begin Patch\n*** Add File: dispatch-boundary-note.txt\n+bounded sandbox projection\n*** End Patch"
                .to_string(),
            strip: None,
        },
    };
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .expect("the dispatch fixture keeps its turn");
    let mut result = mez_agent::ActionResult::running(&turn, &action, Vec::new(), None);
    // The shell fixture already completed permission approval, so the patch
    // action reuses that settled evaluation instead of re-entering admission.
    result.permission_evaluation = Some(Box::new(sandbox_fallback_allowed_evaluation()));
    let execution = service
        .agent_turn_executions_mut()
        .get_mut(&turn_id)
        .expect("the dispatch fixture keeps its execution");
    execution.response.action_batch = Some(mez_agent::MaapBatch {
        rationale: "exercise the dispatch-time patch boundary".to_string(),

        actions: vec![action],
    });
    execution.action_results = vec![result];
    (service, turn_id, action_id)
}

/// Builds one settled Bubblewrap payload transaction for assessment tests.
fn sandbox_failure_transaction(turn_id: &str, action_id: &str) -> RunningShellTransactionRef {
    RunningShellTransactionRef {
        turn_id: turn_id.to_string(),
        kind: RunningShellTransactionKind::AgentAction {
            action_id: action_id.to_string(),
        },
        pane_id: "%1".to_string(),
        command: "env".to_string(),
        started_at_unix_ms: 0,
        timeout_ms: None,
        pending_input_payload: None,
        observed_output_bytes: 18,
        observed_output_preview: "permission denied\n".to_string(),
        observed_output_truncated: false,
    }
}

/// Verifies a valid model-attributed sandbox failure creates one approval and
/// warns that the already-executed payload may have produced partial effects.
#[test]
fn runtime_sandbox_failure_assessment_offers_warned_fallback_approval() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();
    assert!(
        service
            .queue_sandbox_failure_assessment(
                crate::runtime::SandboxBackend::Bubblewrap,
                &turn,
                &action_id,
                "sandbox-assessment-marker",
                sandbox_failure_transaction(&turn_id, &action_id),
                1,
            )
            .unwrap()
    );
    let request = service
        .sandbox_failure_assessment_request_for_tests(&turn_id)
        .unwrap();
    assert_eq!(
        request.interaction_kind,
        mez_agent::ModelInteractionKind::SandboxFailureAssessment
    );
    let request_text = request
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    for restriction in crate::security::sandbox::BUBBLEWRAP_RESTRICTION_IDS {
        assert!(request_text.contains(restriction), "{request_text}");
    }
    assert!(request_text.contains("synthetic-home"), "{request_text}");
    assert!(request_text.contains("minimal-path"), "{request_text}");
    assert!(
        request_text.contains("network-policy-enforced"),
        "{request_text}"
    );
    assert!(request.messages.iter().all(|message| {
        !message.content.contains("show the environment")
            && !message.content.contains("sandbox-fallback-shell")
    }));
    let response = mez_agent::ModelResponse {
        provider: "runtime-batch".to_string(),
        model: "test".to_string(),
        raw_text: r#"{"version":1,"class":"sandbox_failure","confidence":0.93,"rationale":"the fixed minimal path removed an irreducible required executable","decision":"unsandboxed_approval","restriction_id":"minimal-path","sandboxed_recovery_exhausted":true}"#.to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: None,
        provider_transcript_events: Vec::new(),
    };

    service
        .apply_sandbox_failure_assessment_provider_response(&turn, &response)
        .unwrap();

    let execution = service.agent_turn_executions().get(&turn_id).unwrap();
    assert_eq!(execution.terminal_state, AgentTurnState::Blocked);
    let structured = execution.action_results[0]
        .structured_content_json
        .as_deref()
        .unwrap();
    assert!(structured.contains(r#""reason":"model_assessed_sandbox_failure""#));
    assert!(structured.contains(r#""partial_effect_warning":true"#));
    assert_eq!(
        service
            .blocked_agent_approval_ids_by_turn()
            .get(&turn_id)
            .map(Vec::len),
        Some(1)
    );
}

/// Verifies Seatbelt assessment evidence names only Seatbelt restrictions and
/// preserves the Seatbelt origin when a high-confidence result offers one
/// warned, approval-gated unsandboxed retry.
#[test]
fn runtime_seatbelt_failure_assessment_preserves_backend_provenance() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();
    assert!(
        service
            .queue_sandbox_failure_assessment(
                crate::runtime::SandboxBackend::Seatbelt,
                &turn,
                &action_id,
                "seatbelt-assessment-marker",
                sandbox_failure_transaction(&turn_id, &action_id),
                1,
            )
            .unwrap()
    );
    let request = service
        .sandbox_failure_assessment_request_for_tests(&turn_id)
        .unwrap();
    let request_text = request
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(request_text.contains(r#""backend":"seatbelt""#));
    for restriction in crate::security::sandbox::SEATBELT_RESTRICTION_IDS {
        assert!(request_text.contains(restriction), "{request_text}");
    }
    assert!(!request_text.contains("synthetic-home"), "{request_text}");
    let response = mez_agent::ModelResponse {
        provider: "runtime-batch".to_string(),
        model: "test".to_string(),
        raw_text: r#"{"version":1,"class":"sandbox_failure","confidence":0.94,"rationale":"the required host path is denied by the active operation policy","decision":"unsandboxed_approval","restriction_id":"host-path-authority-only","sandboxed_recovery_exhausted":true}"#.to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: None,
        provider_transcript_events: Vec::new(),
    };

    service
        .apply_sandbox_failure_assessment_provider_response(&turn, &response)
        .unwrap();

    let execution = service.agent_turn_executions().get(&turn_id).unwrap();
    assert_eq!(execution.terminal_state, AgentTurnState::Blocked);
    let structured = execution.action_results[0]
        .structured_content_json
        .as_deref()
        .unwrap();
    assert!(structured.contains(r#""backend":"seatbelt""#));
    assert!(structured.contains(r#""reason":"model_assessed_sandbox_failure""#));
    assert!(structured.contains(r#""partial_effect_warning":true"#));
    assert_eq!(
        service
            .blocked_agent_approval_ids_by_turn()
            .get(&turn_id)
            .map(Vec::len),
        Some(1)
    );
}

/// Verifies a plausible sandbox-preserving correction returns structured
/// failure facts to the acting model without approval or automatic replay.
#[test]
fn runtime_sandbox_failure_assessment_prefers_model_recovery() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();
    let execution = service
        .agent_turn_executions()
        .get(&turn_id)
        .cloned()
        .unwrap();
    append_test_execution_assistant_context(&mut service, &turn, &execution);
    service
        .queue_sandbox_failure_assessment(
            crate::runtime::SandboxBackend::Bubblewrap,
            &turn,
            &action_id,
            "sandbox-model-recovery-marker",
            sandbox_failure_transaction(&turn_id, &action_id),
            1,
        )
        .unwrap();
    let response = mez_agent::ModelResponse {
        provider: "runtime-batch".to_string(),
        model: "test".to_string(),
        raw_text: r#"{"version":1,"class":"sandbox_failure","confidence":0.78,"rationale":"a narrower command can locate the executable within the sandbox","decision":"model_recovery","restriction_id":"minimal-path","sandboxed_recovery_exhausted":false}"#.to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: None,
        provider_transcript_events: Vec::new(),
    };

    service
        .apply_sandbox_failure_assessment_provider_response(&turn, &response)
        .unwrap();

    assert!(service.blocked_approvals().pending().is_empty());
    assert!(service.running_shell_transactions_for_tests().is_empty());
    let execution = service.agent_turn_executions().get(&turn_id).unwrap();
    assert_eq!(execution.terminal_state, AgentTurnState::Running);
    let structured = execution.action_results[0]
        .structured_content_json
        .as_deref()
        .unwrap();
    assert!(structured.contains(r#""decision":"model_recovery""#));
    assert!(structured.contains(r#""backend":"bubblewrap""#));
    assert!(structured.contains(r#""sandbox_status":"payload_executed_nonzero""#));
    assert!(structured.contains(r#""partial_effect_warning":true"#));
    assert!(structured.contains(r#""automatic_replay":false"#));
    assert!(structured.contains(r#""exit_code":1"#));
    assert!(structured.contains("permission denied"));
}

/// Verifies a delayed Bubblewrap completion for an action superseded by a
/// provider continuation does not make sandbox assessment fail the pane
/// supervisor before ordinary shell settlement can discard the stale marker.
#[test]
fn runtime_stale_sandbox_failure_action_skips_assessment() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();
    service
        .agent_turn_executions_mut()
        .get_mut(&turn_id)
        .unwrap()
        .response
        .action_batch
        .as_mut()
        .unwrap()
        .actions
        .clear();

    assert!(
        !service
            .queue_sandbox_failure_assessment(
                crate::runtime::SandboxBackend::Bubblewrap,
                &turn,
                &action_id,
                "stale-sandbox-assessment-marker",
                sandbox_failure_transaction(&turn_id, &action_id),
                1,
            )
            .unwrap()
    );
    assert!(
        service
            .sandbox_failure_assessment_request_for_tests(&turn_id)
            .is_none()
    );
}

/// Verifies command-failure or uncertain assessments never create authority
/// and instead settle the original non-zero shell result normally.
#[test]
fn runtime_command_failure_assessment_does_not_offer_unsandboxed_retry() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();
    let execution = service
        .agent_turn_executions()
        .get(&turn_id)
        .cloned()
        .unwrap();
    append_test_execution_assistant_context(&mut service, &turn, &execution);
    service
        .queue_sandbox_failure_assessment(
            crate::runtime::SandboxBackend::Bubblewrap,
            &turn,
            &action_id,
            "sandbox-command-failure-marker",
            sandbox_failure_transaction(&turn_id, &action_id),
            1,
        )
        .unwrap();
    let response = mez_agent::ModelResponse {
        provider: "runtime-batch".to_string(),
        model: "test".to_string(),
        raw_text: r#"{"version":1,"class":"command_failure","confidence":0.88,"rationale":"the command reported its own invalid input","decision":"ordinary_failure","restriction_id":null,"sandboxed_recovery_exhausted":false}"#.to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: None,
        provider_transcript_events: Vec::new(),
    };

    service
        .apply_sandbox_failure_assessment_provider_response(&turn, &response)
        .unwrap();

    assert!(service.blocked_approvals().pending().is_empty());
    assert!(
        !service
            .blocked_agent_approval_ids_by_turn()
            .contains_key(&turn_id)
    );
    assert_eq!(
        service
            .agent_turn_executions()
            .get(&turn_id)
            .unwrap()
            .action_results[0]
            .status,
        ActionStatus::Succeeded
    );
}

/// Verifies malformed assessment output cannot create retry authority and
/// settles the original command result through the ordinary shell path.
#[test]
fn runtime_malformed_sandbox_assessment_does_not_offer_unsandboxed_retry() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();
    let execution = service
        .agent_turn_executions()
        .get(&turn_id)
        .cloned()
        .unwrap();
    append_test_execution_assistant_context(&mut service, &turn, &execution);
    service
        .queue_sandbox_failure_assessment(
            crate::runtime::SandboxBackend::Bubblewrap,
            &turn,
            &action_id,
            "sandbox-malformed-assessment-marker",
            sandbox_failure_transaction(&turn_id, &action_id),
            1,
        )
        .unwrap();
    let response = mez_agent::ModelResponse {
        provider: "runtime-batch".to_string(),
        model: "test".to_string(),
        raw_text: "not valid assessment json".to_string(),
        usage: Default::default(),
        latest_request_usage: None,
        quota_usage: Default::default(),
        action_batch: None,
        provider_transcript_events: Vec::new(),
    };

    service
        .apply_sandbox_failure_assessment_provider_response(&turn, &response)
        .unwrap();

    assert!(service.blocked_approvals().pending().is_empty());
    assert!(
        !service
            .blocked_agent_approval_ids_by_turn()
            .contains_key(&turn_id)
    );
    assert!(
        service
            .sandbox_failure_assessment_request_for_tests(&turn_id)
            .is_none()
    );
}

/// Verifies provider failure or timeout during assessment cannot create retry
/// authority and instead settles the retained command result normally.
#[test]
fn runtime_failed_sandbox_assessment_does_not_offer_unsandboxed_retry() {
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();
    let execution = service
        .agent_turn_executions()
        .get(&turn_id)
        .cloned()
        .unwrap();
    append_test_execution_assistant_context(&mut service, &turn, &execution);
    service
        .queue_sandbox_failure_assessment(
            crate::runtime::SandboxBackend::Bubblewrap,
            &turn,
            &action_id,
            "sandbox-provider-failure-marker",
            sandbox_failure_transaction(&turn_id, &action_id),
            1,
        )
        .unwrap();

    assert!(
        service
            .settle_pending_sandbox_failure_assessment(&turn_id, "provider_timeout")
            .unwrap()
    );

    assert!(service.blocked_approvals().pending().is_empty());
    assert!(
        !service
            .blocked_agent_approval_ids_by_turn()
            .contains_key(&turn_id)
    );
    assert!(
        service
            .sandbox_failure_assessment_request_for_tests(&turn_id)
            .is_none()
    );
}

/// Removes and returns the sole in-flight Bubblewrap capability probe.
fn take_bubblewrap_probe_transaction(
    service: &mut RuntimeSessionService,
) -> (String, RunningShellTransactionRef) {
    let marker = service
        .running_shell_transactions_for_tests()
        .iter()
        .find_map(|(marker, transaction)| {
            matches!(
                transaction.kind,
                RunningShellTransactionKind::BubblewrapCapabilityProbe { .. }
            )
            .then(|| marker.clone())
        })
        .unwrap();
    let transaction = service
        .running_shell_transactions_mut_for_tests()
        .remove(&marker)
        .unwrap();
    (marker, transaction)
}

/// Verifies one failed probe settles only its waiting action and a later
/// independent action sends a fresh probe for the same capability identity.
#[test]
fn runtime_bubblewrap_probe_failure_allows_later_reprobe() {
    let mut service = bubblewrap_probe_service();
    let turn = path_resolution_turn();
    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "action-1")
            .unwrap()
    );
    let (marker, transaction) = take_bubblewrap_probe_transaction(&mut service);

    service
        .fail_bubblewrap_capability_probe_transaction(
            &marker,
            transaction,
            "bubblewrap_probe_failed",
            "transient probe failure",
            false,
            false,
        )
        .unwrap();

    assert_eq!(
        service.pane_readiness_state("%1"),
        PaneReadinessState::Ready
    );
    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "action-2")
            .unwrap()
    );
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .any(|transaction| matches!(
                &transaction.kind,
                RunningShellTransactionKind::BubblewrapCapabilityProbe { action_id, .. }
                    if action_id == "action-2"
            ))
    );
}

/// Verifies Bubblewrap probe ownership and strict marker state are installed
/// before any wrapper bytes can be delivered to the owning pane.
#[test]
fn runtime_bubblewrap_probe_registers_before_pane_delivery() {
    let mut service = bubblewrap_probe_service();
    let turn = path_resolution_turn();
    service.require_registered_transaction_on_next_write_for_tests();

    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "action-1")
            .unwrap()
    );
    let (marker, transaction) = service
        .running_shell_transactions_for_tests()
        .iter()
        .next()
        .expect("Bubblewrap probe transaction should be registered");
    assert!(matches!(
        transaction.kind,
        RunningShellTransactionKind::BubblewrapCapabilityProbe { .. }
    ));
    assert!(service.shell_transaction_requires_start_marker_for_tests(marker));
}

/// An unmapped group is reported once even if the selected child cannot be probed.
#[test]
fn runtime_bubblewrap_mapping_warning_survives_probe_plan_error() {
    let mut service = bubblewrap_probe_service();
    let root = service
        .pane_environment_signature("%1")
        .unwrap()
        .working_directory
        .clone();
    service
        .agent_shell_store_mut()
        .ensure_session("%1")
        .unwrap();
    let crate::runtime::SandboxConfig::Bubblewrap(mut config) =
        service.sandbox_config_for_pane("%1")
    else {
        panic!("expected Bubblewrap fixture");
    };
    config.group_whitelist.requested_names = vec!["fixture-unmapped-group".into()];
    service.integration.set_pane_sandbox_override(
        "%1",
        Some(crate::runtime::SandboxConfig::Bubblewrap(config)),
    );
    let mut errors = Vec::new();
    for _ in 0..2 {
        errors.push(
            service
                .ensure_bubblewrap_capability_for_action_with_environment_profile_and_child_shell(
                    &path_resolution_turn(),
                    "action-1",
                    crate::runtime::BubblewrapEnvironmentProfile::ConfiguredForwarding,
                    Some("/opt/fixture/sh"),
                ),
        );
    }
    let pane_text = service
        .agent_pane_screen("%1")
        .map(|screen| screen.normal_content_lines().join("\n"))
        .unwrap_or_default();
    let no_transaction = service.running_shell_transactions_for_tests().is_empty();
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
    for error in errors {
        assert!(
            error
                .unwrap_err()
                .message()
                .contains("supports child shells under /bin or /usr only")
        );
    }
    assert!(no_transaction);
    assert_eq!(
        pane_text.matches("agent warning:").count(),
        1,
        "{pane_text}"
    );
    assert!(pane_text.contains("fixture-unmapped-group"), "{pane_text}");
}

/// Rendering leaves no input or lease behind; transfer requires the exact
/// prepared shell and configuration and queues only the original marker.
#[test]
fn runtime_bubblewrap_prepared_probe_rechecks_transfer_authority() {
    for drift in ["configuration", "pane sandbox", "shell", "none"] {
        let mut service = bubblewrap_probe_service();
        let root = service
            .pane_environment_signature("%1")
            .unwrap()
            .working_directory
            .clone();
        let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
        let expected = service.adapter_owned_pane_process_instance("%1").unwrap();
        service.set_pane_process_executable_for_tests("%1", "/bin/sh");
        let _ = service.drain_pane_io_transition();
        let mut inert = false;
        let result = service.transfer_bubblewrap_capability_after_for_tests(
            &path_resolution_turn(),
            |service| {
                inert = service.running_shell_transactions_for_tests().is_empty()
                    && service.pane_readiness_state("%1") == PaneReadinessState::Ready
                    && service.drain_pane_io_transition().side_effects.is_empty();
                match drift {
                    "configuration" => {
                        service.session.advance_config_generation();
                    }
                    "pane sandbox" => service.integration.set_pane_sandbox_override(
                        "%1",
                        Some(crate::runtime::SandboxConfig::PolicyOnly),
                    ),
                    "shell" => service.set_pane_process_executable_for_tests("%1", "/bin/bash"),
                    _ => {}
                }
            },
        );
        let effects = service.drain_pane_io_transition().side_effects;
        let transactions = service.running_shell_transactions_for_tests().clone();
        process
            .terminate(std::time::Duration::from_millis(100))
            .unwrap();
        service.terminate_all_pane_processes().unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(inert, "{drift}");
        if drift == "none" {
            assert!(!result.unwrap());
            assert_eq!(transactions.len(), 1);
            let (marker, transaction) = transactions.iter().next().unwrap();
            assert!(matches!(
                transaction.kind,
                RunningShellTransactionKind::BubblewrapCapabilityProbe { .. }
            ));
            assert_eq!(pane_input_effects(&effects).len(), 1);
            assert!(effects.iter().any(|effect| matches!(effect,
                RuntimeSideEffect::PaneProcessIo {
                    instance,
                    effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
                } if instance == &expected && delivery.delivery_id.as_deref() == Some(marker.as_str())
            )));
        } else {
            assert!(result.is_err(), "{drift}");
            assert!(transactions.is_empty(), "{drift}");
            assert!(effects.is_empty(), "{drift}");
        }
    }
}

/// Probe completion contributes only cached evidence; adapter rollover
/// leaves the old occurrence to its timer and does not affect the new pane.
#[tokio::test]
async fn runtime_bubblewrap_staged_probe_settlement_is_endpoint_bound() {
    for (replace_adapter, refuse_audit, actor_handoff, refuse_before_input) in [
        (false, false, false, false),
        (true, false, false, false),
        (false, true, false, false),
        (false, true, true, false),
        (false, true, true, true),
    ] {
        let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
        let root = temp_root("runtime-staged-probe-settlement");
        fs::create_dir_all(&root).unwrap();
        configure_path_resolution_bubblewrap_with_environment(&mut service);
        service.set_server_environment_for_tests(vec![mez_mux::process::RawEnvironmentEntry {
            key: b"CI".to_vec(),
            value: crate::security::sandbox::BUBBLEWRAP_COMMAND_FILE_HOST_PLACEHOLDER
                .as_bytes()
                .to_vec(),
        }]);
        // A fixture under /tmp cannot be writable inside Bubblewrap's fixed
        // runtime projection. Keep its explicit read authority for planning.
        let mut configured = service.configured_permissions().clone();
        configured.resources.write_scopes.clear();
        service
            .integration
            .replace_configured_permissions(configured);
        service.permission_policy_mut().set_approval_bypass(true);
        let config_root = root.join("not-acquired");
        service
            .integration
            .set_config_root(Some(config_root.clone()));
        service.set_pane_current_working_directory("%1", root.clone());
        service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
        let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
        let original = service.adapter_owned_pane_process_instance("%1").unwrap();
        // The bootstrap signature reports /bin/sh. The staged probe and
        // workload must key the same live interpreter even when it differs.
        service.set_pane_process_executable_for_tests("%1", "/usr/bin/sh");
        mark_test_pane_ready(&mut service, "%1");
        let turn = service.agent_turn_ledger().turn(&turn_id).unwrap().clone();
        let execution = &service.agent_turn_executions()[&turn_id];
        let slot = execution.action_results[0].clone();
        let owner = crate::runtime::service_state::BudgetCapabilityProbeOwner {
            agent_id: turn.agent_id.clone(),
            conversation_id: turn.conversation_id.clone(),
            group: mez_agent::context::ContextExecutionGroupId::new("fixture-group").unwrap(),
            action: execution.response.action_batch.as_ref().unwrap().actions[0].clone(),
            slot: slot.clone(),
        };
        cache_path_resolution_maximum(&mut service, &root);
        let scopes = service
            .complete_bubblewrap_path_scopes_for_turn(
                &turn,
                slot.permission_evaluation.as_deref().unwrap(),
            )
            .unwrap();
        let candidate_before_probe = service.select_budget_pane_workload_plan(&turn);
        let prepared = service
            .prepare_budget_bubblewrap_capability(&turn, &action_id, scopes.clone(), owner)
            .unwrap()
            .unwrap();
        service
            .transfer_claimed_budget_bubblewrap_capability(&turn, &scopes, prepared)
            .unwrap();
        let (marker, key, deadline) = {
            let (marker, tx) = service
                .running_shell_transactions_mut_for_tests()
                .iter_mut()
                .next()
                .unwrap();
            let RunningShellTransactionKind::BubblewrapCapabilityProbe {
                cache_key,
                probe_plan,
                budget_owner: Some(_),
                waiters,
                ..
            } = &tx.kind
            else {
                panic!("expected staged capability probe");
            };
            assert!(waiters.is_empty());
            tx.observed_output_preview = probe_plan.expected_stdout.to_owned();
            tx.observed_output_bytes = tx.observed_output_preview.len();
            (
                marker.clone(),
                cache_key.clone(),
                tx.started_at_unix_ms + tx.timeout_ms.unwrap(),
            )
        };
        assert!(
            service
                .ensure_bubblewrap_capability_for_action(&turn, "legacy-waiter")
                .is_err()
        );
        let _ = service.drain_pane_io_transition();
        let started = service
            .observe_agent_shell_transaction_start("%1", &marker, &turn_id, &turn.agent_id, "%1")
            .unwrap();
        assert_eq!(started, 1);
        let _ = service.drain_pane_io_transition();
        if replace_adapter {
            service
                .restore_running_pane_process_from_adapter("%1", process)
                .unwrap();
            process = service.take_running_pane_process_for_adapter("%1").unwrap();
            service.set_pane_readiness("%1", PaneReadinessState::InteractiveBlocked);
        }
        let current = service.adapter_owned_pane_process_instance("%1").unwrap();
        let _ = service.drain_pane_io_transition();
        let observed = service
            .observe_agent_shell_transaction_end("%1", &marker, &turn_id, &turn.agent_id, "%1", 0)
            .unwrap();
        let expired = service
            .expire_timed_out_shell_transactions(deadline)
            .unwrap();
        let readiness = service.pane_readiness_state("%1");
        let cached = service.bubblewrap_capability(&key).is_some();
        let candidate_after_probe = service.select_budget_pane_workload_plan(&turn);
        let slot_after_probe = service.agent_turn_executions()[&turn_id].action_results[0].clone();
        if actor_handoff {
            assert!(candidate_after_probe.is_ok());
            assert_eq!(slot_after_probe, slot);
            let checked = Box::pin(exercise_joined_pane_workload_claim(
                service,
                &turn,
                &root,
                if refuse_before_input {
                    JoinedPaneWorkloadOutcome::RefusedBeforeInput
                } else {
                    JoinedPaneWorkloadOutcome::Issued
                },
            ))
            .await;
            process
                .terminate(std::time::Duration::from_millis(100))
                .unwrap();
            fs::remove_dir_all(root).unwrap();
            checked.unwrap();
            continue;
        }
        let workload_claims = (!replace_adapter)
            .then(|| exercise_staged_pane_workload_claim(&mut service, &turn, &root, refuse_audit));
        let replacement_candidate = if !replace_adapter && !refuse_audit {
            let execution = service
                .agent_turn_executions_mut()
                .get_mut(&turn_id)
                .unwrap();
            let action = &mut execution.response.action_batch.as_mut().unwrap().actions[0];
            let mez_agent::AgentActionPayload::ShellCommand { command, .. } = &mut action.payload
            else {
                unreachable!("fixture retains a shell command")
            };
            // Change the typed source, not its ID, summary, or confinement shape.
            command.push(' ');
            let replacement = service.select_budget_pane_workload_plan(&turn);
            let execution = service
                .agent_turn_executions_mut()
                .get_mut(&turn_id)
                .unwrap();
            let action = &mut execution.response.action_batch.as_mut().unwrap().actions[0];
            let mez_agent::AgentActionPayload::ShellCommand { command, .. } = &mut action.payload
            else {
                unreachable!("fixture retains a shell command")
            };
            command.pop();
            Some(replacement)
        } else {
            None
        };
        let mut trust = ProjectTrustStore::default();
        trust
            .decide_at(root.clone(), TrustDecision::Trusted, None, 1)
            .unwrap();
        service.set_project_trust_store(trust, None);
        let candidate_with_trust = service.select_budget_pane_workload_plan(&turn);
        let config_created = config_root.exists();
        let effects = service.drain_pane_io_transition().side_effects;
        let slot_after = service.agent_turn_executions()[&turn_id].action_results[0].clone();
        let retired = !service
            .running_shell_transactions_for_tests()
            .contains_key(&marker);
        process
            .terminate(std::time::Duration::from_millis(100))
            .unwrap();
        service.terminate_all_pane_processes().unwrap();
        fs::remove_dir_all(root).unwrap();

        assert!(retired);
        assert_eq!(slot_after_probe, slot);
        assert!(pane_input_effects(&effects).is_empty());
        assert_eq!(cached, !replace_adapter);
        assert!(candidate_before_probe.is_err());
        assert!(!config_created, "planning must not acquire a managed home");
        assert_eq!(
            candidate_after_probe.is_ok(),
            !replace_adapter,
            "{candidate_after_probe:?}"
        );
        if replace_adapter {
            assert_ne!(current, original);
            assert_eq!(
                (observed, expired, readiness),
                (0, 1, PaneReadinessState::InteractiveBlocked)
            );
            assert!(!effects.iter().any(|effect| matches!(effect,
                RuntimeSideEffect::PaneProcessIo { instance, .. } if instance == &current)));
        } else {
            assert_eq!(
                (observed, expired, readiness),
                (1, 0, PaneReadinessState::Ready)
            );
            assert_eq!(workload_claims, Some([true; 10]));
            if refuse_audit {
                assert_eq!(slot_after.status, ActionStatus::TimedOut);
                continue;
            }
            assert_eq!(slot_after, slot);
            let candidate = candidate_after_probe.unwrap();
            let plan = candidate.launch_plan_for_tests();
            assert!(
                plan.arguments
                    .iter()
                    .any(|argument| argument == "/usr/bin/sh")
            );
            let replacement = replacement_candidate.unwrap().unwrap();
            assert_eq!(replacement.launch_plan_for_tests(), plan);
            assert_ne!(
                replacement, candidate,
                "same launch plan is not the same action"
            );
            let error = candidate_with_trust.unwrap_err();
            assert!(
                error
                    .message()
                    .contains("separately qualified managed-home evidence")
            );
        }
    }
}

/// An explicitly policy-only pane requires the same writer grant as a
/// confined pane, but needs no Bubblewrap capability or launch plan.
#[tokio::test]
async fn runtime_budget_policy_only_pane_workload_resumes_after_lift() {
    exercise_policy_only_pane_workload("explicit").await;
}

/// Issue the read through maintenance before exhaustion, then deliver its
/// framed result through the original pane adapter. An enqueue is not a disk write.
#[tokio::test]
async fn runtime_budget_policy_only_pane_patch_releases_exact_write_after_lift() {
    for lift in [false, true] {
        Box::pin(exercise_budget_pane_patch_handoff(
            PanePatchHandoff::Complete { lift },
        ))
        .await;
    }
}

/// A matching hook must fence even the prerequisite resolver input.
#[tokio::test]
async fn runtime_budget_policy_only_pane_patch_hook_fences_cold_resolver() {
    exercise_budget_pane_patch_handoff(PanePatchHandoff::Hooked).await;
}

/// The retired read cannot become selectable again if displaying the next
/// phase's diagnostic fails after the write has been prepared.
#[tokio::test]
async fn runtime_budget_policy_only_pane_patch_retains_write_on_trace_refusal() {
    exercise_budget_pane_patch_handoff(PanePatchHandoff::RefuseTrace).await;
}

/// A lift may publish the original transport error but must not repeat an
/// issued read or generate a mutating write from an incomplete frame.
#[tokio::test]
async fn runtime_budget_policy_only_pane_patch_does_not_replay_incomplete_read() {
    exercise_budget_pane_patch_handoff(PanePatchHandoff::IncompleteRead).await;
}

enum PanePatchHandoff {
    Complete { lift: bool },
    Hooked,
    RefuseTrace,
    IncompleteRead,
}

async fn exercise_budget_pane_patch_handoff(case: PanePatchHandoff) {
    use crate::host::async_runtime::{
        AsyncRuntimeActorConfig, AsyncRuntimeSessionActor, PaneEvent,
    };
    use crate::runtime::{PaneProcessEvent, PaneProcessIoEffect, RuntimeEvent, RuntimeEventBatch};
    use crate::storage::token_usage::budget::operations::BudgetPolicyOperation;
    use crate::storage::token_usage::{TokenUsageStore, new_token_usage_event_id};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use futures_util::FutureExt;
    use mez_agent::semantic_patch_planning::{
        ApplyPatchPathBoundary, apply_patch_write_plan_from_read_outputs_with_boundary,
    };
    use mez_agent::token_budget::{BudgetOverride, TokenLimit};

    let hooked = matches!(case, PanePatchHandoff::Hooked);
    let incomplete = matches!(case, PanePatchHandoff::IncompleteRead);
    let lift = incomplete || matches!(case, PanePatchHandoff::Complete { lift: true });
    let refuse_trace = matches!(case, PanePatchHandoff::RefuseTrace);
    let root = temp_root("runtime-budget-pane-patch-handoff");
    fs::create_dir_all(&root).unwrap();
    let directory = root.canonicalize().unwrap();
    let target = directory.join("note.txt");
    let (mut service, turn_id, action_id) = admission_action_execution_service(
        "budget-patch",
        admission_apply_patch_payload("note.txt"),
    );
    let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
    let result = std::panic::AssertUnwindSafe(Box::pin(async {
        let configured = crate::runtime::config::runtime_configured_permissions_from_config(
            &serde_json::json!({"permissions": {
                "sandbox": "policy-only",
                "approval_policy": "ask",
                "write_scopes": ["."],
                "command_rules": [{"pattern": ["apply_patch"], "decision": "allow", "scope": "user", "match": "prefix"}]
            }}),
        ).unwrap();
        service.integration.replace_configured_permissions(configured);
        service.integration.set_pane_sandbox_override("%1", Some(crate::runtime::SandboxConfig::PolicyOnly));
        service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&directory));
        service.set_pane_current_working_directory("%1", directory.clone());
        service.set_pane_process_executable_for_tests("%1", "/bin/sh");
        mark_test_pane_ready(&mut service, "%1");
        if hooked {
            use crate::integrations::hooks::{HookDefinition, HookEvent, HookInvocation};
            service.integration.replace_hook_definitions(vec![HookDefinition {
                id: "budget-patch-guard".into(),
                event: HookEvent::PreShellCommand,
                invocation: HookInvocation::FocusedShell { command: "true".into() },
                enabled: true,
                required: true,
                agent_hook: false,
                matcher_groups: Vec::new(),
                timeout_ms: None,
                on_failure: None,
            }]);
        } else {
            let request = mez_agent::shell::PanePathResolutionRequest::new(
                Vec::new(), Vec::new(), vec!["note.txt".into()],
            ).unwrap();
            cache_path_resolution_request(&mut service, &directory, &request);
        }

        let store = TokenUsageStore::new(root.join("budget.sqlite"));
        store.initialize(crate::runtime::current_unix_seconds()).unwrap();
        use crate::storage::token_usage::budget::policy_projection::{BudgetConfigPolicy, BudgetPolicyPublication};
        use mez_agent::token_budget::{BudgetLimits, BudgetReceiptId};
        let projection = store.budget_policy_projection().unwrap();
        let publication = BudgetPolicyPublication {
            namespace: projection.namespace,
            id: BudgetReceiptId::new(new_token_usage_event_id()).unwrap(),
            expected_revision: projection.revision,
            previous_digest: "a".repeat(64),
            proposed: BudgetConfigPolicy {
                source: "primary".into(),
                digest: "b".repeat(64),
                limits: BudgetLimits {
                    input: TokenLimit::Unlimited,
                    output: TokenLimit::Unlimited,
                },
            },
            supersedes: None,
        };
        store.begin_budget_policy_publication(&publication).unwrap();
        store.reconcile_budget_policy_publication(&publication, &publication.proposed.digest).unwrap();
        service.set_token_usage_store(store.clone());
        service.set_agent_transcript_store(AgentTranscriptStore::new(root.join("transcripts")));
        service.enable_runtime_budget_membership_for_tests();
        let membership = service.prepare_runtime_budget_membership(&turn_id).unwrap().unwrap();
        service.apply_runtime_budget_membership(membership.execute()).unwrap();
        let turn = service.agent_turn_ledger().turn(&turn_id).unwrap().clone();
        let (member, _) = store.budget_membership(&turn.conversation_id).unwrap().unwrap();
        let original = service.agent_turn_executions()[&turn_id].action_results[0].clone();
        let owner = service.capture_budget_pane_occurrence_for_tests(&turn_id);
        let endpoint = service.adapter_owned_pane_process_instance("%1").unwrap();
        assert!(service.has_budget_pane_shell_slot_for_tests(&turn));
        if !hooked {
            service.select_budget_pane_workload_plan(&turn).expect("qualified patch read");
        }
        let _ = service.drain_pane_io_transition();
        let (handle, actor) = AsyncRuntimeSessionActor::new(service, AsyncRuntimeActorConfig::default()).unwrap();
        let drive = async {
            let take_writes = || async {
                handle.drain_pane_process_io_side_effects(endpoint.clone(), 32).await.unwrap()
                    .into_iter().filter_map(|effect| match effect {
                        RuntimeSideEffect::PaneProcessIo { instance, effect: PaneProcessIoEffect::WriteShellInput { delivery } } => {
                            assert_eq!(instance, endpoint);
                            Some(delivery)
                        }
                        _ => None,
                    }).collect::<Vec<_>>()
            };
            if hooked {
                for _ in 0..2 {
                    handle.refresh_held_provider_budget_activity().await.unwrap();
                    assert!(take_writes().await.is_empty(), "hooked patch offered resolver input");
                }
                handle.shutdown().await.unwrap();
                return None;
            }
            let change_limit = |limit| {
                let store = store.clone();
                let op = BudgetPolicyOperation {
                    id: new_token_usage_event_id(),
                    namespace: member.namespace.clone(),
                    root: member.root.clone(),
                    input: Some(BudgetOverride::Explicit(limit)),
                    output: None,
                };
                tokio::task::spawn_blocking(move || store.commit_budget_policy(&op))
            };
            handle.refresh_held_provider_budget_activity().await.unwrap();
            let [read]: [_; 1] = take_writes().await.try_into().expect("one read input offer");
            let marker = read.write_failure_marker().unwrap().to_owned();
            let tags = format!("mez_marker={marker};mez_turn={turn_id};mez_agent={};mez_pane=%1", turn.agent_id);
            let snapshot = format!(
                "__MEZ_APPLY_PATCH_READ_BEGIN__\n__MEZ_APPLY_PATCH_FILE_BEGIN__\nPATH_B64 {}\nRESOLVED_B64 {}\nSTATUS missing\n__MEZ_APPLY_PATCH_FILE_END__\n__MEZ_APPLY_PATCH_READ_END__\n",
                STANDARD.encode("note.txt"), STANDARD.encode(target.to_str().unwrap()),
            );
            let boundary = ApplyPatchPathBoundary::ExactPaneTarget {
                working_directory: directory.to_str().unwrap().into(),
                target: target.to_str().unwrap().into(),
            };
            let expected = if incomplete {
                mez_agent::semantic_patch_planning::apply_patch_error_plan(
                    "apply_patch read phase output was truncated or transport-incomplete before Rust could build the write phase: the transport end marker was missing",
                )
            } else {
                apply_patch_write_plan_from_read_outputs_with_boundary(
                    "*** Begin Patch\n*** Add File: note.txt\n+admission\n*** End Patch",
                    std::slice::from_ref(&snapshot),
                    &boundary,
                ).unwrap()
            };
            assert_eq!(expected.input_sidecar.is_some(), !incomplete);
            let framed = STANDARD.encode(snapshot);
            let end = format!("\x1b]133;D;0;{tags}\x1b\\");
            let send = |bytes: String| async {
                let mut batch = RuntimeEventBatch::new();
                batch.push(RuntimeEvent::PaneProcess {
                    instance: endpoint.clone(),
                    event: PaneProcessEvent::Pane(PaneEvent::Output { pane_id: "%1".into(), bytes: bytes.into_bytes() }),
                });
                assert_eq!(handle.submit_runtime_events(batch).await.unwrap().applied, 1);
            };
            send(format!("\x1b]133;C;{tags}\x1b\\")).await;
            let [read_payload]: [_; 1] = take_writes().await.try_into().expect("issued read receiver payload");
            assert_eq!(read_payload.write_failure_marker(), Some(marker.as_str()));
            let frame_end = if incomplete { "" } else { "__MEZ_SHELL_OUTPUT_BASE64_END__\n" };
            send(format!("__MEZ_SHELL_OUTPUT_BASE64_BEGIN__\n{framed}\n{frame_end}")).await;
            change_limit(TokenLimit::Limited(0)).await.unwrap().unwrap();
            handle.refresh_completion_budget_activity(&turn_id).await.unwrap();
            assert!(handle.budget_activity_has_only_numeric_hold_for_tests(&turn_id).await.unwrap());
            let mut stale = RuntimeEventBatch::new();
            stale.push(RuntimeEvent::PaneProcess {
                instance: crate::runtime::PaneProcessInstance {
                    pane_id: endpoint.pane_id.clone(),
                    generation: endpoint.generation.checked_add(1).unwrap(),
                },
                event: PaneProcessEvent::Pane(PaneEvent::Output {
                    pane_id: endpoint.pane_id.clone(),
                    bytes: end.as_bytes().to_vec(),
                }),
            });
            assert_eq!(handle.submit_runtime_events(stale).await.unwrap().applied, 0);
            assert!(take_writes().await.is_empty());
            if refuse_trace {
                handle.shutdown().await.unwrap();
                return Some((expected, boundary, None, marker));
            }
            for _ in 0..2 {
                send(end.clone()).await;
                handle.refresh_held_provider_budget_activity().await.unwrap();
                assert!(take_writes().await.is_empty());
            }
            let write_marker = if lift {
                change_limit(TokenLimit::Unlimited).await.unwrap().unwrap();
                handle.refresh_held_provider_budget_activity().await.unwrap();
                handle.refresh_held_provider_budget_activity().await.unwrap();
                let [write]: [_; 1] = take_writes().await.try_into().expect("one write input offer");
                let write_marker = write.write_failure_marker().unwrap();
                assert_ne!(write_marker, marker);
                assert!(take_writes().await.is_empty());
                Some(write_marker.to_owned())
            } else {
                None
            };
            handle.shutdown().await.unwrap();
            Some((expected, boundary, write_marker, marker))
        };
        let (observed, exit) = tokio::join!(drive, actor.run());
        let mut service = exit.service;
        if refuse_trace {
            let (_, _, _, marker) = observed.as_ref().unwrap();
            service.agent_shell_store_mut().set_log_level("%1", mez_agent::AgentLogLevel::Trace).unwrap();
            // The first install traces the observed end; the second traces the
            // generated follow-up. Use the normal end reducer on the issued read.
            service.fail_agent_presentation_install_for_tests(1);
            assert_eq!(service.observe_agent_shell_transaction_end("%1", marker, &turn_id, &turn.agent_id, "%1", 0).unwrap(), 1);
            assert!(service.presentation.agent_install_failure_countdown.is_none());
            assert_eq!(service.observe_agent_shell_transaction_end("%1", marker, &turn_id, &turn.agent_id, "%1", 0).unwrap(), 0);
        }
        let transactions = service.running_shell_transactions_for_tests();
        assert_eq!(service.agent_turn_executions()[&turn_id].action_results[0], original);
        let pending = service.pending_pane_patch_phase(&turn_id, &action_id);
        let Some((expected, boundary, write_marker, _)) = observed else {
            assert!(transactions.is_empty() && pending.is_none());
            return;
        };
        if let Some(marker) = write_marker {
            assert!(pending.is_none());
            assert_eq!(transactions.len(), 1);
            let tx = &transactions[&marker];
            assert_eq!(tx.command, expected.command);
            assert!(matches!(&tx.kind, RunningShellTransactionKind::BudgetAgentAction { owner: actual } if actual.as_ref() == &owner));
        } else {
            assert!(transactions.is_empty(), "read must retire at zero budget");
            let pending = pending.expect("write phase retained at exhaustion");
            assert_eq!(pending.plan, expected);
            assert_eq!(pending.path_boundary, boundary);
        }
        assert!(!target.exists(), "the fixture never delivers adapter input");
    })).catch_unwind().await;
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();
    fs::remove_dir_all(root).unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// The same lifted budget cannot stand in for a backend choice, path evidence,
/// or project trust. Keep the adapter alive without delivering any offer.
#[tokio::test]
async fn runtime_budget_policy_only_pane_workload_retains_unqualified_actions() {
    for case in [
        "default",
        "unresolved",
        "rejected",
        "revoked",
        "seatbelt",
        "full-access",
        "host-access",
    ] {
        Box::pin(exercise_policy_only_pane_workload(case)).await;
    }
}

async fn exercise_policy_only_pane_workload(case: &str) {
    use futures_util::FutureExt;

    let prompt_promotion = matches!(case, "full-access" | "host-access");
    let command = if prompt_promotion { "env" } else { "ls ." };
    let (mut service, turn_id, _) = admission_action_execution_service(
        "budget-policy-only-read",
        admission_shell_payload(command),
    );
    let root = temp_root("runtime-budget-policy-only-workload");
    fs::create_dir_all(&root).unwrap();
    let implicit = matches!(case, "rejected" | "revoked");
    let backend = match case {
        "default" => None,
        "seatbelt" => Some(crate::runtime::SandboxConfig::default_seatbelt()),
        _ => Some(crate::runtime::SandboxConfig::PolicyOnly),
    };
    let mut configured =
        crate::runtime::config::runtime_configured_permissions_from_config(&serde_json::json!({
            "permissions": {
                "approval_policy": if prompt_promotion { case } else { "ask" },
                "read_scopes": if implicit { vec![] } else { vec!["."] }
            }
        }))
        .unwrap();
    configured.sandbox = crate::runtime::SandboxConfig::PolicyOnly;
    service
        .integration
        .replace_configured_permissions(configured);
    service.integration.set_pane_sandbox_override("%1", backend);
    let directory = if implicit {
        root.join("nested")
    } else {
        root.clone()
    };
    fs::create_dir_all(&directory).unwrap();
    let trust_path = root.join("trust.sqlite");
    if case == "rejected" {
        install_nested_rejection(&mut service, &root, &directory);
    } else if case == "revoked" {
        ProjectTrustStore::update_file(&trust_path, |trust| {
            trust.decide_at(root.clone(), TrustDecision::Trusted, None, 1)?;
            trust.decide_at(directory.clone(), TrustDecision::Trusted, None, 1)?;
            Ok(())
        })
        .unwrap();
        let snapshot = ProjectTrustStore::load_snapshot_from_file(&trust_path).unwrap();
        service.set_project_trust_store(snapshot.store, Some(trust_path));
    }
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&directory));
    let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
    service.set_pane_current_working_directory("%1", directory.clone());
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    let turn = service.agent_turn_ledger().turn(&turn_id).unwrap().clone();
    let expected = match case {
        "explicit" | "unresolved" => JoinedPaneWorkloadOutcome::Issued,
        "revoked" => JoinedPaneWorkloadOutcome::ImplicitTrustRevoked,
        _ => JoinedPaneWorkloadOutcome::Unqualified,
    };
    let outcome = std::panic::AssertUnwindSafe(Box::pin(async {
        if prompt_promotion || matches!(case, "explicit" | "default" | "revoked") {
            let request = service.primary_path_resolution_request("%1")?.unwrap();
            cache_path_resolution_request(&mut service, &directory, &request);
            let scopes = service
                .path_scopes_for_pane_request("%1", &request)?
                .unwrap();
            let policy = service.permission_policy_for_turn(&turn);
            assert_eq!(
                policy.evaluate_shell_command_in_scope(command, &scopes),
                mez_agent::permissions::RuleDecision::Allow,
                "{case}"
            );
            if prompt_promotion {
                assert!(!policy.approval_bypass());
                assert_eq!(
                    policy
                        .with_approval_policy(ApprovalPolicy::Ask)
                        .evaluate_shell_command_in_scope(command, &scopes),
                    mez_agent::permissions::RuleDecision::Prompt,
                    "{case}"
                );
            }
        }
        exercise_joined_pane_workload_claim(service, &turn, &root, expected).await
    }))
    .catch_unwind()
    .await;
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();
    fs::remove_dir_all(root).unwrap();
    match outcome {
        Ok(result) => result.unwrap_or_else(|error| panic!("{case}: {error}")),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JoinedPaneWorkloadOutcome {
    Issued,
    RefusedBeforeInput,
    Unqualified,
    ImplicitTrustRevoked,
}

/// The writer releases its lock before the actor adopts its result. The held
/// adapter is never driven: only exact process and timer offers are inspected.
async fn exercise_joined_pane_workload_claim(
    mut service: RuntimeSessionService,
    turn: &mez_agent::AgentTurnRecord,
    root: &Path,
    expected: JoinedPaneWorkloadOutcome,
) -> crate::error::Result<()> {
    use crate::host::async_runtime::{AsyncRuntimeActorConfig, AsyncRuntimeSessionActor};
    use crate::runtime::{PaneProcessIoEffect, RuntimeTimerKey, RuntimeTimerKind};
    use crate::storage::token_usage::budget::operations::BudgetPolicyOperation;
    use crate::storage::token_usage::budget::policy_projection::{
        BudgetConfigPolicy, BudgetPolicyPublication,
    };
    use crate::storage::token_usage::{TokenUsageStore, new_token_usage_event_id};
    use mez_agent::token_budget::{BudgetLimits, BudgetOverride, BudgetReceiptId, TokenLimit};

    let store = TokenUsageStore::new(root.join("joined-workload-budget.sqlite"));
    store.initialize(crate::runtime::current_unix_seconds())?;
    let projection = store.budget_policy_projection()?;
    let publication = BudgetPolicyPublication {
        namespace: projection.namespace,
        id: BudgetReceiptId::new(new_token_usage_event_id()).unwrap(),
        expected_revision: projection.revision,
        previous_digest: "a".repeat(64),
        proposed: BudgetConfigPolicy {
            source: "primary".into(),
            digest: "b".repeat(64),
            limits: BudgetLimits {
                input: TokenLimit::Limited(0),
                output: TokenLimit::Unlimited,
            },
        },
        supersedes: None,
    };
    store.begin_budget_policy_publication(&publication)?;
    store.reconcile_budget_policy_publication(&publication, &publication.proposed.digest)?;
    service.set_token_usage_store(store.clone());
    service.set_agent_transcript_store(AgentTranscriptStore::new(root.join("joined-transcripts")));
    service.enable_runtime_budget_membership_for_tests();
    let membership = service
        .prepare_runtime_budget_membership(&turn.turn_id)?
        .unwrap();
    service.apply_runtime_budget_membership(membership.execute())?;
    let unqualified = matches!(
        expected,
        JoinedPaneWorkloadOutcome::Unqualified | JoinedPaneWorkloadOutcome::ImplicitTrustRevoked
    );
    if expected == JoinedPaneWorkloadOutcome::RefusedBeforeInput {
        service.refuse_pane_workload_before_input_for_tests();
    }
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: false,
        path: std::path::PathBuf::new(),
        hash_chain: false,
        required: true,
    }));
    let endpoint = service
        .adapter_owned_pane_process_instance(&turn.pane_id)
        .unwrap();
    let policy_only_positive = expected == JoinedPaneWorkloadOutcome::Issued
        && matches!(
            service.sandbox_config_for_pane(&turn.pane_id),
            crate::runtime::SandboxConfig::PolicyOnly
        );
    let owner = service.capture_budget_pane_occurrence_for_tests(&turn.turn_id);
    let _ = service.drain_pane_io_transition();
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(
        service,
        AsyncRuntimeActorConfig {
            side_effect_buffer: 2,
            ..Default::default()
        },
    )?;
    actor.seed_budget_timer_pressure_for_tests(
        RuntimeTimerKey::new(
            RuntimeTimerKind::PanePipeHealth,
            "joined-workload-pressure",
            1,
        ),
        0,
    );
    let drive = async {
        // The normal maintenance worker must adopt the refusal without
        // producing a wrapper. The same slot is reconsidered after the lift.
        if unqualified {
            // Authority denial may prevent any writer from observing the
            // budget. Use the existing independent receipt observation path.
            let _ = handle
                .refresh_completion_budget_activity(&turn.turn_id)
                .await?;
        }
        handle.refresh_held_provider_budget_activity().await?;
        assert!(
            handle
                .budget_activity_has_only_numeric_hold_for_tests(&turn.turn_id)
                .await?
        );
        assert!(
            handle
                .drain_pane_process_io_side_effects(endpoint.clone(), 8)
                .await?
                .is_empty()
        );
        let (member, _) = store.budget_membership(&turn.conversation_id)?.unwrap();
        if expected == JoinedPaneWorkloadOutcome::ImplicitTrustRevoked {
            let trust_path = root.join("trust.sqlite");
            let directory = root.join("nested");
            tokio::task::spawn_blocking(move || {
                ProjectTrustStore::update_file(&trust_path, |trust| {
                    trust.decide_at(directory, TrustDecision::Revoked, None, 2)?;
                    Ok(())
                })
            })
            .await
            .unwrap()?;
        }
        let lift = BudgetPolicyOperation {
            id: new_token_usage_event_id(),
            namespace: member.namespace,
            root: member.root,
            input: Some(BudgetOverride::Explicit(TokenLimit::Unlimited)),
            output: None,
        };
        tokio::task::spawn_blocking(move || store.commit_budget_policy(&lift))
            .await
            .unwrap()?;
        if unqualified {
            let _ = handle
                .refresh_completion_budget_activity(&turn.turn_id)
                .await?;
        }
        handle.refresh_held_provider_budget_activity().await?;
        assert!(
            handle
                .budget_capability_lift_evidence_for_tests(&turn.turn_id)
                .await?
                .0,
            "capacity refusal must retain the joined writer's observation"
        );
        assert!(
            handle
                .drain_pane_process_io_side_effects(endpoint.clone(), 8)
                .await?
                .is_empty()
        );
        let fillers = handle.drain_timer_side_effects(4).await?;
        assert_eq!(fillers.len(), 4);
        assert!(fillers.iter().all(|effect| matches!(effect,
            RuntimeSideEffect::ScheduleTimer { key, .. } if key.kind == RuntimeTimerKind::PanePipeHealth)));
        if policy_only_positive {
            // The writer has accepted the original slot, but the actor must
            // reject its claim while the command differs. The helper restores
            // the original before the next ordinary maintenance sweep.
            handle
                .finish_changed_budget_readiness_action_for_tests(&turn.turn_id)
                .await?;
            let mut timers = handle.drain_timer_side_effects(64).await?;
            timers.extend(handle.drain_timer_side_effects(64).await?);
            assert!(!timers.iter().any(|effect| matches!(effect,
                RuntimeSideEffect::ScheduleTimerAt { key, .. }
                    if key.kind == RuntimeTimerKind::BudgetPaneWorkload
            )));
            assert!(
                handle
                    .drain_pane_process_io_side_effects(endpoint.clone(), 8)
                    .await?
                    .is_empty()
            );
        }
        handle.refresh_held_provider_budget_activity().await?;
        // A repeated sweep cannot recreate the issued input or deadline.
        handle.refresh_held_provider_budget_activity().await?;
        let mut timers = handle.drain_timer_side_effects(64).await?;
        timers.extend(handle.drain_timer_side_effects(64).await?);
        let keys = timers
            .iter()
            .filter_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimerAt { key, .. }
                    if key.kind == RuntimeTimerKind::BudgetPaneWorkload =>
                {
                    Some(key.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if expected != JoinedPaneWorkloadOutcome::Issued {
            assert!(keys.is_empty());
            assert!(
                handle
                    .drain_pane_process_io_side_effects(endpoint.clone(), 8)
                    .await?
                    .is_empty()
            );
            return Ok(None);
        }
        let [key] = keys.as_slice() else {
            panic!("expected exactly one staged workload timer");
        };
        let writes = handle
            .drain_pane_process_io_side_effects(endpoint.clone(), 8)
            .await?;
        let [
            RuntimeSideEffect::PaneProcessIo {
                instance,
                effect: PaneProcessIoEffect::WriteShellInput { delivery },
            },
        ] = writes.as_slice()
        else {
            panic!("expected exactly one staged workload write");
        };
        assert_eq!(instance, &endpoint);
        assert_eq!(delivery.write_failure_marker(), Some(key.owner_id.as_str()));
        assert!(
            handle
                .drain_pane_process_io_side_effects(endpoint.clone(), 8)
                .await?
                .is_empty()
        );
        Ok::<_, crate::error::MezError>(Some(key.clone()))
    };
    let client = async {
        let result = drive.await;
        handle.shutdown().await?;
        result
    };
    let (result, mut exit) = tokio::join!(client, actor.run());
    let Some(key) = result? else {
        assert!(
            exit.service
                .running_shell_transactions_for_tests()
                .is_empty()
        );
        assert_eq!(
            exit.service
                .agent_provider_failure_is_refused(&turn.turn_id),
            expected == JoinedPaneWorkloadOutcome::RefusedBeforeInput
        );
        assert_eq!(
            exit.service
                .capture_budget_pane_occurrence_for_tests(&turn.turn_id),
            owner
        );
        exit.service.terminate_all_pane_processes()?;
        return Ok(());
    };
    let transactions = exit.service.running_shell_transactions_for_tests();
    assert_eq!(transactions.len(), 1);
    let tx = &transactions[&key.owner_id];
    assert_eq!(tx.started_at_unix_ms, key.generation);
    assert!(matches!(&tx.kind,
        RunningShellTransactionKind::BudgetAgentAction { owner: actual } if actual.as_ref() == &owner));
    let deadline = tx.started_at_unix_ms + tx.timeout_ms.unwrap();
    assert!(deadline <= turn.deadline_at_unix_millis);
    assert!(
        exit.service
            .agent_provider_failure_is_refused(&turn.turn_id)
    );
    assert_eq!(
        exit.service.expire_timed_out_shell_transactions(deadline)?,
        1
    );
    assert_eq!(
        exit.service.expire_timed_out_shell_transactions(deadline)?,
        0
    );
    assert_eq!(
        exit.service.agent_turn_executions()[&turn.turn_id].action_results[0].status,
        ActionStatus::TimedOut
    );
    exit.service.terminate_all_pane_processes()?;
    Ok(())
}

/// Exercises the real writer and staged transfer against a private account.
/// The adapter stays held: no generated wrapper is delivered to the PTY.
fn exercise_staged_pane_workload_claim(
    service: &mut RuntimeSessionService,
    turn: &mez_agent::AgentTurnRecord,
    root: &Path,
    refuse_audit: bool,
) -> [bool; 10] {
    use crate::runtime::agent::BudgetPaneWorkloadTransfer;
    use crate::storage::token_usage::budget::{
        operations::BudgetPolicyOperation,
        policy_projection::{BudgetConfigPolicy, BudgetPolicyPublication},
    };
    use crate::storage::token_usage::{TokenUsageStore, new_token_usage_event_id};
    use mez_agent::token_budget::{BudgetLimits, BudgetOverride, BudgetReceiptId, TokenLimit};

    let store = TokenUsageStore::new(root.join("workload-budget.sqlite"));
    store
        .initialize(crate::runtime::current_unix_seconds())
        .unwrap();
    service.set_token_usage_store(store.clone());
    service.set_agent_transcript_store(AgentTranscriptStore::new(root.join("transcripts")));
    service.enable_runtime_budget_membership_for_tests();
    let membership = service
        .prepare_runtime_budget_membership(&turn.turn_id)
        .unwrap()
        .unwrap();
    service
        .apply_runtime_budget_membership(membership.execute())
        .unwrap();
    let (member, _) = store
        .budget_membership(&turn.conversation_id)
        .unwrap()
        .unwrap();
    let projection = store.budget_policy_projection().unwrap();
    let publication = BudgetPolicyPublication {
        namespace: projection.namespace,
        id: BudgetReceiptId::new(new_token_usage_event_id()).unwrap(),
        expected_revision: projection.revision,
        previous_digest: projection
            .committed
            .map_or_else(|| "a".repeat(64), |p| p.digest),
        proposed: BudgetConfigPolicy {
            source: "primary".into(),
            digest: "b".repeat(64),
            limits: BudgetLimits {
                input: TokenLimit::Limited(0),
                output: TokenLimit::Unlimited,
            },
        },
        supersedes: None,
    };
    store.begin_budget_policy_publication(&publication).unwrap();
    store
        .reconcile_budget_policy_publication(&publication, &publication.proposed.digest)
        .unwrap();
    let denied = service
        .prepare_budget_pane_workload_claim(&turn.turn_id)
        .unwrap()
        .unwrap()
        .execute();
    let numeric_denial = denied.writer_numerically_denied_for_tests()
        && service.finish_budget_pane_workload_claim(*denied).is_none()
        && service.budget_activity_has_only_numeric_hold_for_tests(&turn.turn_id);
    store
        .commit_budget_policy(&BudgetPolicyOperation {
            id: new_token_usage_event_id(),
            namespace: member.namespace,
            root: member.root,
            input: Some(BudgetOverride::Explicit(TokenLimit::Unlimited)),
            output: None,
        })
        .unwrap();

    let work = service
        .prepare_budget_pane_workload_claim(&turn.turn_id)
        .unwrap()
        .unwrap();
    let duplicate_refused = service
        .prepare_budget_pane_workload_claim(&turn.turn_id)
        .unwrap()
        .is_none();
    let claim = work.execute();
    fn swap_command(
        service: &mut RuntimeSessionService,
        turn: &str,
        mut replacement: String,
    ) -> String {
        let execution = service.agent_turn_executions_mut().get_mut(turn).unwrap();
        let action = &mut execution.response.action_batch.as_mut().unwrap().actions[0];
        let mez_agent::AgentActionPayload::ShellCommand { command, .. } = &mut action.payload
        else {
            unreachable!("fixture retains a shell command");
        };
        std::mem::swap(command, &mut replacement);
        replacement
    }
    let original = swap_command(service, &turn.turn_id, "env ".into());
    let replacement_refused = claim.writer_claimed_for_tests()
        && service.finish_budget_pane_workload_claim(*claim).is_none();
    swap_command(service, &turn.turn_id, original);

    let claim = service
        .prepare_budget_pane_workload_claim(&turn.turn_id)
        .unwrap()
        .unwrap()
        .execute();
    let writer_claimed = claim.writer_claimed_for_tests();
    let permit = service.finish_budget_pane_workload_claim(*claim).unwrap();
    let held_refuses_overlap = service
        .prepare_budget_pane_workload_claim(&turn.turn_id)
        .unwrap()
        .is_none();
    let unchanged_qualified = writer_claimed && service.consume_budget_pane_workload_permit(permit);

    let claim = service
        .prepare_budget_pane_workload_claim(&turn.turn_id)
        .unwrap()
        .unwrap()
        .execute();
    let permit = service.finish_budget_pane_workload_claim(*claim).unwrap();
    let original = swap_command(service, &turn.turn_id, "env ".into());
    let adopted_replacement_refused = matches!(
        service.transfer_budget_pane_workload(permit),
        Ok(BudgetPaneWorkloadTransfer::Deferred)
    );
    swap_command(service, &turn.turn_id, original);

    let claim = service
        .prepare_budget_pane_workload_claim(&turn.turn_id)
        .unwrap()
        .unwrap()
        .execute();
    let permit = service.finish_budget_pane_workload_claim(*claim).unwrap();
    let membership = service
        .prepare_runtime_budget_membership(&turn.turn_id)
        .unwrap()
        .unwrap();
    let membership_not_ready = !service.runtime_budget_membership_is_ready(turn);
    let unready_membership_refused = !service.consume_budget_pane_workload_permit(permit);
    service
        .apply_runtime_budget_membership(membership.execute())
        .unwrap();

    let claim = service
        .prepare_budget_pane_workload_claim(&turn.turn_id)
        .unwrap()
        .unwrap()
        .execute();
    service.integration.set_pane_sandbox_override(
        &turn.pane_id,
        Some(crate::runtime::SandboxConfig::PolicyOnly),
    );
    let sandbox_refused = claim.writer_claimed_for_tests()
        && service.finish_budget_pane_workload_claim(*claim).is_none();
    service
        .integration
        .set_pane_sandbox_override(&turn.pane_id, None);

    let claim = service
        .prepare_budget_pane_workload_claim(&turn.turn_id)
        .unwrap()
        .unwrap()
        .execute();
    let original_deadline = service
        .agent_turn_ledger()
        .turn(&turn.turn_id)
        .unwrap()
        .deadline_at_unix_millis;
    service
        .agent_turn_ledger_mut()
        .set_turn_deadline(&turn.turn_id, 1)
        .unwrap();
    let expired_refused = claim.writer_claimed_for_tests()
        && service.finish_budget_pane_workload_claim(*claim).is_none();
    service
        .agent_turn_ledger_mut()
        .set_turn_deadline(&turn.turn_id, original_deadline)
        .unwrap();

    let claim = service
        .prepare_budget_pane_workload_claim(&turn.turn_id)
        .unwrap()
        .unwrap()
        .execute();
    assert_ne!(
        turn.initial_capability,
        Some(mez_agent::AgentCapability::RespondOnly)
    );
    service
        .agent_turn_ledger_mut()
        .set_turn_capability(&turn.turn_id, mez_agent::AgentCapability::RespondOnly)
        .unwrap();
    let writer_claimed = claim.writer_claimed_for_tests();
    let capability_refused = service.finish_budget_pane_workload_claim(*claim).is_none();

    // The cached capability and original action remain intact. Neither the
    // old caller snapshot nor a fresh writer preparation can reopen the slot.
    let slot_refused = !service.has_budget_pane_shell_slot_for_tests(turn);
    let preparation_refused = service
        .prepare_budget_pane_workload_claim(&turn.turn_id)
        .is_err_and(|error| error.message() == "staged pane workload slot is no longer eligible");
    service
        .agent_turn_ledger_mut()
        .set_turn_capability(&turn.turn_id, mez_agent::AgentCapability::Shell)
        .unwrap();

    // The adapter is held by the fixture. Inspect the actual transfer's
    // queue and lease without delivering any generated command to the PTY.
    let before = service.drain_pane_io_transition().side_effects;
    let claim = service
        .prepare_budget_pane_workload_claim(&turn.turn_id)
        .unwrap()
        .unwrap()
        .execute();
    let permit = service.finish_budget_pane_workload_claim(*claim).unwrap();
    let expected_owner = service.capture_budget_pane_occurrence_for_tests(&turn.turn_id);
    if refuse_audit {
        service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
            enabled: false,
            path: std::path::PathBuf::new(),
            hash_chain: false,
            required: true,
        }));
    }
    service
        .agent_shell_store_mut()
        .set_log_level(&turn.pane_id, mez_agent::AgentLogLevel::Trace)
        .unwrap();
    service.fail_agent_presentation_install_for_tests(0);
    let transferred = service.transfer_budget_pane_workload(permit);
    let presentation_fault_consumed = service
        .presentation
        .agent_install_failure_countdown
        .is_none();
    service
        .agent_shell_store_mut()
        .set_log_level(&turn.pane_id, mez_agent::AgentLogLevel::Normal)
        .unwrap();
    let effects = service.drain_pane_io_transition().side_effects;
    let endpoint = service
        .adapter_owned_pane_process_instance(&turn.pane_id)
        .unwrap();
    let transactions = service.running_shell_transactions_for_tests();
    let exact_transfer = transactions.len() == 1
        && transactions.iter().next().is_some_and(|(marker, tx)| {
            let owns_original_action = matches!(&tx.kind,
            RunningShellTransactionKind::BudgetAgentAction { owner }
                if owner.as_ref() == &expected_owner);
            let initial_write_matches = match pane_input_effects(&effects).as_slice() {
                [
                    RuntimeSideEffect::PaneProcessIo {
                        instance,
                        effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
                    },
                ] if instance == &endpoint
                    && delivery.write_failure_marker() == Some(marker.as_str()) =>
                {
                    let source = decoded_posix_shell_wrapper_sources(
                        std::str::from_utf8(&delivery.bytes).unwrap(),
                    );
                    let placeholder =
                        crate::security::sandbox::BUBBLEWRAP_COMMAND_FILE_HOST_PLACEHOLDER;
                    let literal = format!("'--setenv' 'CI' '{placeholder}'");
                    let bind = "'--ro-bind' \"$MEZ_COMMAND_FILE\" '/run/mez/command'";
                    let mut invocations = source
                        .lines()
                        .filter(|line| line.contains("'/usr/bin/bwrap'"));
                    let preserves_operands = |line: &str| {
                        line.contains(&literal)
                            && line.contains(bind)
                            && line.matches(placeholder).count() == 1
                    };
                    invocations.next().is_some_and(preserves_operands)
                        && invocations.all(preserves_operands)
                }
                _ => false,
            };
            let lease_matches = effects
                .iter()
                .filter(|effect| {
                    matches!(effect,
            RuntimeSideEffect::PaneProcessIo {
                instance,
                effect: crate::runtime::PaneProcessIoEffect::AcquireShellInputLease { owner_id },
            } if instance == &endpoint && owner_id == marker)
                })
                .count()
                == 1;
            owns_original_action
                && initial_write_matches
                && lease_matches
                && tx.timeout_ms.is_some_and(|timeout| {
                    tx.started_at_unix_ms.saturating_add(timeout) <= turn.deadline_at_unix_millis
                })
        });
    let issued = transactions.iter().next().map(|(marker, tx)| {
        (
            marker.clone(),
            tx.started_at_unix_ms + tx.timeout_ms.unwrap(),
        )
    });
    let expected_disposition = if refuse_audit {
        BudgetPaneWorkloadTransfer::IssuedAuditRefused
    } else {
        BudgetPaneWorkloadTransfer::Issued
    };
    let settled = issued.is_some_and(|(marker, deadline)| {
        if !refuse_audit {
            service.remove_running_shell_transaction(&marker);
            service.clear_shell_transaction_protocol_state(&marker);
            service.set_pane_readiness(&turn.pane_id, PaneReadinessState::Ready);
            return !service.agent_provider_failure_is_refused(&turn.turn_id);
        }
        let retained = service
            .provider_failure_cause_for_tests(&turn.turn_id)
            .is_some_and(|error| error.message().contains("audit logging is required but disabled"));
        let still_running = service.agent_turn_executions()[&turn.turn_id].action_results[0].status
            == ActionStatus::Running;
        let expired = service.expire_timed_out_shell_transactions(deadline);
        let settlement = service.drain_pane_io_transition().side_effects;
        let repeat = service.expire_timed_out_shell_transactions(deadline);
        let redispatch = service.dispatch_stored_running_shell_actions(&turn.turn_id);
        let followup = service.drain_pane_io_transition().side_effects;
        let releases = settlement
            .iter()
            .filter(|effect| {
                matches!(effect,
                    RuntimeSideEffect::PaneProcessIo {
                        instance,
                        effect: crate::runtime::PaneProcessIoEffect::ReleaseShellInputLease { owner_id },
                    } if instance == &endpoint && owner_id == &marker
                )
            })
            .count();
        retained
            && still_running
            && matches!(expired, Ok(1))
            && matches!(repeat, Ok(0))
            && matches!(redispatch, Ok(None))
            && releases == 1
            && service.running_shell_transaction(&marker).is_none()
            && service.agent_provider_failure_is_refused(&turn.turn_id)
            && !pane_input_effects(&settlement).iter().any(|effect| {
                matches!(effect, RuntimeSideEffect::WritePaneShellInput { .. }
                    | RuntimeSideEffect::PaneProcessIo {
                        effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { .. },
                        ..
                    })
            })
            && pane_input_effects(&followup).is_empty()
    });
    [
        numeric_denial,
        duplicate_refused && held_refuses_overlap,
        replacement_refused && adopted_replacement_refused,
        membership_not_ready && unready_membership_refused,
        unchanged_qualified,
        sandbox_refused,
        expired_refused,
        writer_claimed && capability_refused,
        slot_refused && preparation_refused,
        pane_input_effects(&before).is_empty()
            && transferred.is_ok_and(|outcome| outcome == expected_disposition)
            && presentation_fault_consumed
            && exact_transfer
            && settled,
    ]
}

/// Verifies concurrent waiters share one exact in-flight capability probe and
/// may both continue once that probe has populated the capability cache.
#[test]
fn runtime_bubblewrap_probe_deduplicates_in_flight_requests() {
    let mut service = bubblewrap_probe_service();
    let turn = path_resolution_turn();

    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "action-1")
            .unwrap()
    );
    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "action-2")
            .unwrap()
    );
    assert_eq!(service.running_shell_transactions_for_tests().len(), 1);
    let waiters = service
        .running_shell_transactions_for_tests()
        .values()
        .find_map(|transaction| match &transaction.kind {
            RunningShellTransactionKind::BubblewrapCapabilityProbe { waiters, .. } => {
                Some(waiters.clone())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(
        waiters,
        vec![
            ("path-resolution-turn".to_string(), "action-1".to_string()),
            ("path-resolution-turn".to_string(), "action-2".to_string()),
        ]
    );
    let (marker, mut transaction) = take_bubblewrap_probe_transaction(&mut service);
    let RunningShellTransactionKind::BubblewrapCapabilityProbe { probe_plan, .. } =
        &transaction.kind
    else {
        unreachable!();
    };
    transaction.observed_output_preview = probe_plan.expected_stdout.to_string();
    service
        .observe_bubblewrap_capability_probe_transaction_end(&marker, transaction, 0)
        .unwrap();
    assert!(
        service
            .ensure_bubblewrap_capability_for_action(&turn, "action-1")
            .unwrap()
    );
    assert!(
        service
            .ensure_bubblewrap_capability_for_action(&turn, "action-2")
            .unwrap()
    );
}

/// Verifies a failed shared capability probe settles every waiting action
/// rather than leaving later actions in the running state indefinitely.
#[test]
fn runtime_bubblewrap_probe_failure_settles_all_waiters() {
    let root = temp_root("runtime-bubblewrap-probe-failure-waiters");
    fs::create_dir_all(&root).unwrap();
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    // Exercise waiter settlement, not the sink shell's startup executable transition.
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    add_sandbox_fallback_probe_waiter(&mut service, &turn_id, "second-waiter");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();

    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, &action_id)
            .unwrap()
    );
    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "second-waiter")
            .unwrap()
    );
    let (marker, transaction) = take_bubblewrap_probe_transaction(&mut service);
    service
        .fail_bubblewrap_capability_probe_transaction(
            &marker,
            transaction,
            "bubblewrap_probe_failed",
            "probe failed",
            false,
            false,
        )
        .unwrap();

    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Failed)
    );
    let trace = service.agent_pane_trace_log_text("%1").unwrap();
    assert!(trace.contains(&action_id), "{trace}");
    assert!(trace.contains("second-waiter"), "{trace}");
    assert!(trace.contains("bubblewrap_probe_failed"), "{trace}");
    assert!(trace.contains("mez sandbox status --verbose"), "{trace}");
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a timed-out shared capability probe settles every waiting action
/// rather than leaving later actions in the running state indefinitely.
#[test]
fn runtime_bubblewrap_probe_timeout_settles_all_waiters() {
    let root = temp_root("runtime-bubblewrap-probe-timeout-waiters");
    fs::create_dir_all(&root).unwrap();
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    add_sandbox_fallback_probe_waiter(&mut service, &turn_id, "second-waiter");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();

    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, &action_id)
            .unwrap()
    );
    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "second-waiter")
            .unwrap()
    );
    let (marker, transaction) = take_bubblewrap_probe_transaction(&mut service);
    service
        .fail_bubblewrap_capability_probe_transaction(
            &marker,
            transaction,
            "bubblewrap_probe_timeout",
            "probe timed out",
            true,
            true,
        )
        .unwrap();

    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Failed)
    );
    let trace = service.agent_pane_trace_log_text("%1").unwrap();
    assert!(trace.contains(&action_id), "{trace}");
    assert!(trace.contains("second-waiter"), "{trace}");
    assert!(trace.contains("bubblewrap_probe_timeout"), "{trace}");
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a successful probe remains cached and suppresses later probes for
/// the same pane environment, configuration generation, and runtime-profile
/// identity, while a generation change requires fresh pane-shell evidence.
#[test]
fn runtime_bubblewrap_successful_probe_is_cached() {
    let mut service = bubblewrap_probe_service();
    let turn = path_resolution_turn();
    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "action-1")
            .unwrap()
    );
    let (marker, mut transaction) = take_bubblewrap_probe_transaction(&mut service);
    let RunningShellTransactionKind::BubblewrapCapabilityProbe { probe_plan, .. } =
        &transaction.kind
    else {
        unreachable!();
    };
    transaction.observed_output_preview = probe_plan.expected_stdout.to_string();

    service
        .observe_bubblewrap_capability_probe_transaction_end(&marker, transaction, 0)
        .unwrap();

    assert!(
        service
            .ensure_bubblewrap_capability_for_action(&turn, "action-2")
            .unwrap()
    );
    assert!(service.running_shell_transactions_for_tests().is_empty());

    service.session.advance_config_generation();
    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "action-3")
            .unwrap()
    );
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .any(|transaction| matches!(
                transaction.kind,
                RunningShellTransactionKind::BubblewrapCapabilityProbe { .. }
            ))
    );
}

/// Verifies concurrent Seatbelt pane requests share one exact framed probe,
/// strict success populates the cache for every waiter, and a configuration
/// generation change requires a fresh probe rather than reusing stale proof.
#[cfg(target_os = "macos")]
#[test]
fn runtime_seatbelt_probe_deduplicates_caches_and_invalidates_by_generation() {
    let mut service = seatbelt_probe_service();
    let turn = path_resolution_turn();

    assert!(
        !service
            .ensure_seatbelt_capability_for_action(&turn, "action-1", None, false)
            .unwrap()
    );
    assert!(
        !service
            .ensure_seatbelt_capability_for_action(&turn, "action-2", None, false)
            .unwrap()
    );
    assert_eq!(service.running_shell_transactions_for_tests().len(), 1);
    let (marker, mut transaction) = service
        .running_shell_transactions_mut_for_tests()
        .pop_first()
        .unwrap();
    let RunningShellTransactionKind::SeatbeltCapabilityProbe {
        waiters,
        probe_plan,
        ..
    } = &transaction.kind
    else {
        panic!("expected Seatbelt capability transaction");
    };
    assert_eq!(waiters.len(), 2);
    transaction.observed_output_preview = probe_plan.expected_stdout.to_string();
    service
        .observe_seatbelt_capability_probe_transaction_end(&marker, transaction, 0)
        .unwrap();

    assert!(
        service
            .ensure_seatbelt_capability_for_action(&turn, "action-3", None, false)
            .unwrap()
    );
    assert!(service.running_shell_transactions_for_tests().is_empty());

    service.session.advance_config_generation();
    assert!(
        !service
            .ensure_seatbelt_capability_for_action(&turn, "action-4", None, false)
            .unwrap()
    );
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .any(|transaction| matches!(
                transaction.kind,
                RunningShellTransactionKind::SeatbeltCapabilityProbe { .. }
            ))
    );
}

/// Verifies a failed Seatbelt pane probe leaves no negative or successful
/// cache entry, allowing a later independent action to issue a fresh exact
/// probe instead of falling back or inheriting the failed result.
#[cfg(target_os = "macos")]
#[test]
fn runtime_seatbelt_probe_failure_is_not_cached_and_allows_reprobe() {
    let mut service = seatbelt_probe_service();
    let turn = path_resolution_turn();
    assert!(
        !service
            .ensure_seatbelt_capability_for_action(&turn, "action-1", None, false)
            .unwrap()
    );
    let (marker, transaction) = service
        .running_shell_transactions_mut_for_tests()
        .pop_first()
        .unwrap();
    service
        .fail_seatbelt_capability_probe_transaction(
            &marker,
            transaction,
            "seatbelt_probe_failed",
            "transient Seatbelt capability failure",
            false,
            false,
        )
        .unwrap();

    assert_eq!(
        service.pane_readiness_state("%1"),
        PaneReadinessState::Ready
    );
    assert!(
        !service
            .ensure_seatbelt_capability_for_action(&turn, "action-2", None, false)
            .unwrap()
    );
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .any(|transaction| matches!(
                &transaction.kind,
                RunningShellTransactionKind::SeatbeltCapabilityProbe { action_id, .. }
                    if action_id == "action-2"
            ))
    );
}

/// Verifies pane dispatch consumes an exact successful Seatbelt capability,
/// retains backend-tagged lifecycle and private workload ownership, and drops
/// the action/home/temp lease when the transaction is removed.
#[cfg(target_os = "macos")]
#[test]
fn runtime_seatbelt_pane_dispatch_retains_backend_and_cleans_workload_lease() {
    let mut service = seatbelt_probe_service();
    let turn = path_resolution_turn();
    let working_directory = PathBuf::from(
        service
            .pane_environment_signature("%1")
            .unwrap()
            .working_directory
            .clone(),
    );
    cache_path_resolution_maximum(&mut service, &working_directory);
    service.permission_policy_mut().set_approval_bypass(true);

    assert!(
        !service
            .ensure_seatbelt_capability_for_action(&turn, "workload", None, false)
            .unwrap()
    );
    let (probe_marker, mut probe_transaction) = service
        .running_shell_transactions_mut_for_tests()
        .pop_first()
        .unwrap();
    let RunningShellTransactionKind::SeatbeltCapabilityProbe { probe_plan, .. } =
        &probe_transaction.kind
    else {
        panic!("expected Seatbelt capability transaction");
    };
    probe_transaction.observed_output_preview = probe_plan.expected_stdout.to_string();
    service
        .observe_seatbelt_capability_probe_transaction_end(&probe_marker, probe_transaction, 0)
        .unwrap();

    let action = mez_agent::AgentAction {
        id: "workload".to_string(),

        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Print working directory".to_string(),
            command: "pwd".to_string(),
            interactive: false,
            stateful: false,
            timeout_ms: None,
        },
    };
    let evaluation = path_resolution_evaluation(
        mez_agent::permissions::EffectCompleteness::Unknown,
        path_resolution_effects(),
    );
    assert!(
        service
            .dispatch_shell_action_to_pane_for_tests(&turn, &action, "pwd", Some(&evaluation),)
            .unwrap()
    );
    let marker = service
        .running_shell_transactions_for_tests()
        .iter()
        .find_map(|(marker, transaction)| {
            matches!(
                transaction.kind,
                RunningShellTransactionKind::AgentAction { ref action_id }
                    if action_id == "workload"
            )
            .then(|| marker.clone())
        })
        .unwrap();
    assert_eq!(
        service.shell_transaction_sandbox_backend_for_tests(&marker),
        Some(crate::runtime::SandboxBackend::Seatbelt)
    );
    let action_directory = service
        .seatbelt_workload_directory_for_tests(&marker)
        .unwrap();
    assert!(action_directory.exists());

    service.remove_running_shell_transaction(&marker);
    service.clear_shell_transaction_protocol_state(&marker);
    assert!(!action_directory.exists());
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(working_directory).unwrap();
}

/// Verifies a Fish pane runs the fixed internal capability script under POSIX
/// sh without an unused command-payload receiver, accepts the exact sentinel,
/// and preserves Fish pane identity. The modeled test captures typed dispatch
/// at the adapter boundary and supplies protocol observations explicitly; real
/// Fish receiver execution is covered by managed-shell acceptance tests.
#[test]
fn runtime_bubblewrap_fish_pane_probe_uses_posix_sh_and_caches_success() {
    let root = temp_root("runtime-bubblewrap-fish-probe");
    fs::create_dir_all(&root).unwrap();
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    // This is a modeled policy/cache test, not an executing Fish receiver.
    // Retain the real placeholder process guard while capturing typed dispatch
    // through the adapter boundary instead of asking cat to acknowledge Fish.
    let process = service.take_running_pane_process_for_adapter("%1").unwrap();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_fish_environment(&root));
    // Declare the pane's OS-verified dialect directly: the live pane process
    // is a placeholder command, so the typed evidence model would otherwise
    // fall back to the session spawn record instead of the Fish pane under
    // test.
    service.set_pane_process_executable_for_tests("%1", "/usr/bin/fish");
    mark_test_pane_ready(&mut service, "%1");

    let turn = path_resolution_turn();
    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "fish-action-1")
            .unwrap()
    );
    let effects = service.drain_pane_io_transition().side_effects;
    let inputs = pane_input_effects(&effects);
    let [
        RuntimeSideEffect::PaneProcessIo {
            instance,
            effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
        },
    ] = inputs.as_slice()
    else {
        panic!("expected one generation-owned probe wrapper delivery: {inputs:?}");
    };
    assert_eq!(instance.pane_id, "%1");
    assert!(
        delivery
            .bytes
            .starts_with(b"__mez_agent_wrapper_receive '__MEZ_WRAPPER_SOURCE_END_")
    );
    let marker = service
        .running_shell_transactions_for_tests()
        .iter()
        .find_map(|(marker, transaction)| {
            matches!(
                transaction.kind,
                RunningShellTransactionKind::BubblewrapCapabilityProbe { .. }
            )
            .then(|| marker.clone())
        })
        .unwrap();
    let transaction = service
        .running_shell_transactions_for_tests()
        .get(&marker)
        .unwrap();
    assert!(transaction.pending_input_payload.is_none());
    let start = format!(
        "\x1b]133;C;mez_marker={marker};mez_turn={};mez_agent={};mez_pane=%1\x1b\\",
        turn.turn_id, turn.agent_id
    );
    service.record_running_shell_transaction_output("%1", start.as_bytes());
    service
        .observe_agent_shell_transaction_events(
            "%1",
            &[TerminalOscEvent::ShellTransactionStart {
                marker: marker.clone(),
                turn_id: turn.turn_id.clone(),
                agent_id: turn.agent_id.clone(),
                pane_id: "%1".to_string(),
            }],
        )
        .unwrap();
    service.record_running_shell_transaction_output("%1", b"mez-bubblewrap-capability-v6");

    let (observed_marker, transaction) = take_bubblewrap_probe_transaction(&mut service);
    assert_eq!(observed_marker, marker);
    let RunningShellTransactionKind::BubblewrapCapabilityProbe { probe_plan, .. } =
        &transaction.kind
    else {
        unreachable!();
    };
    assert_eq!(
        probe_plan.arguments[probe_plan.arguments.len() - 3],
        "/bin/sh"
    );
    assert_eq!(
        transaction.observed_output_preview,
        probe_plan.expected_stdout
    );
    service
        .observe_bubblewrap_capability_probe_transaction_end(&marker, transaction, 0)
        .unwrap();

    assert_eq!(
        service
            .pane_environment_signature("%1")
            .map(|signature| signature.shell_path.as_str()),
        Some("/usr/bin/fish")
    );
    assert!(
        service
            .ensure_bubblewrap_capability_for_action(&turn, "fish-action-2")
            .unwrap()
    );
    assert!(service.running_shell_transactions_for_tests().is_empty());
    service
        .restore_running_pane_process_from_adapter("%1", process)
        .unwrap();
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a non-zero capability probe retains the real child status and a
/// bounded escaped output preview while classifying the failure precisely.
#[test]
fn runtime_bubblewrap_probe_nonzero_exit_retains_typed_evidence() {
    let root = temp_root("runtime-bubblewrap-probe-nonzero-evidence");
    fs::create_dir_all(&root).unwrap();
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();

    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, &action_id)
            .unwrap()
    );
    let (marker, mut transaction) = take_bubblewrap_probe_transaction(&mut service);
    let cache_key = match &transaction.kind {
        RunningShellTransactionKind::BubblewrapCapabilityProbe { cache_key, .. } => {
            cache_key.clone()
        }
        _ => unreachable!(),
    };
    transaction.observed_output_preview =
        "bwrap: namespace denied\n\u{1b}[31mfailed\u{1b}[0m\n".to_string();
    transaction.observed_output_bytes = transaction.observed_output_preview.len();

    service
        .observe_bubblewrap_capability_probe_transaction_end(&marker, transaction, 23)
        .unwrap();

    let trace = service.agent_pane_trace_log_text("%1").unwrap();
    assert!(trace.contains("bubblewrap_probe_nonzero_exit"), "{trace}");
    assert!(trace.contains("\"exit_code\": 23"), "{trace}");
    assert!(
        trace.contains("\"failure_class\": \"nonzero_exit\""),
        "{trace}"
    );
    assert!(trace.contains("\"combined_output_bytes\": 40"), "{trace}");
    assert!(trace.contains("bwrap: namespace denied"), "{trace}");
    assert!(trace.contains("\\\\u{1b}"), "{trace}");
    assert!(trace.contains("mez sandbox status --verbose"), "{trace}");
    assert!(
        trace.contains("\"execution_transport\": \"pane_shell\""),
        "{trace}"
    );
    assert!(trace.contains("\"sent_to_pane\": true"), "{trace}");
    assert!(service.bubblewrap_capability(&cache_key).is_none());
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a PTY-translated CRLF appended to the newline-free sentinel is a
/// distinct fail-closed mismatch and never populates the capability cache.
#[test]
fn runtime_bubblewrap_probe_contaminated_sentinel_fails_closed() {
    let root = temp_root("runtime-bubblewrap-probe-contaminated-evidence");
    fs::create_dir_all(&root).unwrap();
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();

    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, &action_id)
            .unwrap()
    );
    let (marker, mut transaction) = take_bubblewrap_probe_transaction(&mut service);
    let (cache_key, expected_stdout) = match &transaction.kind {
        RunningShellTransactionKind::BubblewrapCapabilityProbe {
            cache_key,
            probe_plan,
            ..
        } => (cache_key.clone(), probe_plan.expected_stdout),
        _ => unreachable!(),
    };
    transaction.observed_output_preview = format!("{expected_stdout}\r\n");
    transaction.observed_output_bytes = transaction.observed_output_preview.len();

    service
        .observe_bubblewrap_capability_probe_transaction_end(&marker, transaction, 0)
        .unwrap();

    let trace = service.agent_pane_trace_log_text("%1").unwrap();
    assert!(
        trace.contains("bubblewrap_probe_output_mismatch"),
        "{trace}"
    );
    assert!(
        trace.contains("\"failure_class\": \"output_mismatch\""),
        "{trace}"
    );
    assert!(trace.contains("\"exit_code\": 0"), "{trace}");
    assert!(trace.contains("\"exact_sentinel\": false"), "{trace}");
    assert!(service.bubblewrap_capability(&cache_key).is_none());
    fs::remove_dir_all(root).unwrap();
}

/// Verifies truncated capability evidence is classified before sentinel
/// parsing and cannot create a successful cache entry.
#[test]
fn runtime_bubblewrap_probe_truncation_fails_closed_with_typed_evidence() {
    let root = temp_root("runtime-bubblewrap-probe-truncated-evidence");
    fs::create_dir_all(&root).unwrap();
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();

    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, &action_id)
            .unwrap()
    );
    let (marker, mut transaction) = take_bubblewrap_probe_transaction(&mut service);
    let cache_key = match &transaction.kind {
        RunningShellTransactionKind::BubblewrapCapabilityProbe { cache_key, .. } => {
            cache_key.clone()
        }
        _ => unreachable!(),
    };
    transaction.observed_output_preview = "mez-bubblewrap-capability-v1\n".to_string();
    transaction.observed_output_bytes = 4096;
    transaction.observed_output_truncated = true;

    service
        .observe_bubblewrap_capability_probe_transaction_end(&marker, transaction, 0)
        .unwrap();

    let trace = service.agent_pane_trace_log_text("%1").unwrap();
    assert!(
        trace.contains("bubblewrap_probe_output_truncated"),
        "{trace}"
    );
    assert!(
        trace.contains("\"failure_class\": \"output_truncated\""),
        "{trace}"
    );
    assert!(trace.contains("\"combined_output_bytes\": 4096"), "{trace}");
    assert!(trace.contains("\"output_truncated\": true"), "{trace}");
    assert!(service.bubblewrap_capability(&cache_key).is_none());
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a timed-out probe leaves no durable negative entry, while pane
/// readiness recovery remains an explicit prerequisite for a later reprobe.
#[test]
fn runtime_bubblewrap_probe_timeout_allows_reprobe_after_readiness_recovery() {
    let mut service = bubblewrap_probe_service();
    // The test supplies pane environment evidence directly. Match its shell
    // identity rather than racing the placeholder process's startup exec.
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    let turn = path_resolution_turn();
    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "action-1")
            .unwrap()
    );
    let (marker, transaction) = take_bubblewrap_probe_transaction(&mut service);

    service
        .fail_bubblewrap_capability_probe_transaction(
            &marker,
            transaction,
            "bubblewrap_probe_timeout",
            "transient probe timeout",
            true,
            true,
        )
        .unwrap();
    assert_eq!(
        service.pane_readiness_state("%1"),
        PaneReadinessState::Degraded
    );

    mark_test_pane_ready(&mut service, "%1");
    assert!(
        !service
            .ensure_bubblewrap_capability_for_action(&turn, "action-2")
            .unwrap()
    );
}

/// Verifies the maximum-authority fixture caches the exact primary request,
/// including Seatbelt's platform toolchain reads. This needs no PTY: dispatch
/// must find authority under the same request identity used by the resolver,
/// rather than a reduced project-only request that silently misses the cache.
#[cfg(target_os = "macos")]
#[test]
fn runtime_seatbelt_maximum_authority_fixture_caches_exact_primary_request() {
    let root = temp_root("runtime-seatbelt-exact-primary-authority");
    fs::create_dir_all(&root).unwrap();
    let mut service = test_runtime_service();
    let configured =
        crate::runtime::config::runtime_configured_permissions_from_config(&serde_json::json!({
            "permissions": {
                "sandbox": "seatbelt",
                "read_scopes": ["."],
                "write_scopes": ["."],
                "network_policy": "deny",
                "env_whitelist": [],
                "seatbelt": {
                    "executable": "/usr/bin/sandbox-exec",
                    "unavailable": "fail",
                    "network": "isolated",
                    "environment": "minimal"
                }
            }
        }))
        .unwrap();
    service
        .integration
        .replace_configured_permissions(configured);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    let request = service
        .primary_path_resolution_request("%1")
        .unwrap()
        .unwrap();
    assert!(request.read_scopes.len() > 1);
    assert!(
        service
            .path_scopes_for_pane_request("%1", &request)
            .unwrap()
            .is_none()
    );

    cache_path_resolution_maximum(&mut service, &root);

    assert!(
        service
            .path_scopes_for_pane_request("%1", &request)
            .unwrap()
            .is_some()
    );
    fs::remove_dir_all(root).unwrap();
}

/// Resolves and caches the exact configured primary authority, including
/// platform toolchain reads, under the production resolver request identity.
fn cache_path_resolution_maximum(service: &mut RuntimeSessionService, root: &Path) {
    let request = service
        .primary_path_resolution_request("%1")
        .unwrap()
        .expect("configured primary authority should require path resolution");
    cache_path_resolution_request(service, root, &request);
}

fn cache_path_resolution_request(
    service: &mut RuntimeSessionService,
    root: &Path,
    request: &mez_agent::shell::PanePathResolutionRequest,
) {
    let command = mez_agent::shell::pane_path_resolution_command(
        request,
        mez_agent::ShellClassification::PosixSh,
    )
    .unwrap();
    let output = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let cache_key = service.path_resolution_cache_key("%1", request).unwrap();
    service
        .observe_path_resolution_transaction_end(
            "maximum-path-resolution",
            "%1",
            0,
            cache_key,
            &String::from_utf8(output.stdout).unwrap(),
            false,
        )
        .unwrap();
}

/// A missing or degraded resolver result must not qualify a staged probe.
#[test]
fn runtime_staged_bubblewrap_requires_complete_path_resolution() {
    let root = temp_root("runtime-staged-path-evidence");
    fs::create_dir_all(root.join("src")).unwrap();
    let mut service = test_runtime_service();
    let permissions = crate::runtime::config::runtime_configured_permissions_from_config(
        &serde_json::json!({"permissions": {
            "sandbox": "bubblewrap", "read_scopes": ["src"], "write_scopes": ["output"]
        }}),
    )
    .unwrap();
    service
        .integration
        .replace_configured_permissions(permissions);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    let turn = path_resolution_turn();
    let mut effects = path_resolution_effects();
    effects.reads = vec!["src".to_string()];
    let evaluation = path_resolution_evaluation(
        mez_agent::permissions::EffectCompleteness::Complete,
        effects,
    );

    assert!(
        service
            .complete_bubblewrap_path_scopes_for_turn(&turn, &evaluation)
            .is_err()
    );
    cache_path_resolution_maximum(&mut service, &root);
    let request = service
        .next_bubblewrap_path_resolution_request(&turn, &evaluation)
        .unwrap()
        .unwrap();
    assert_eq!(request.additional_paths, ["src"]);
    assert!(request.read_scopes.is_empty());
    assert!(request.write_scopes.is_empty());
    assert!(
        service
            .complete_bubblewrap_path_scopes_for_turn(&turn, &evaluation)
            .is_err()
    );

    let key = service.path_resolution_cache_key("%1", &request).unwrap();
    service
        .observe_path_resolution_transaction_end("degraded-evidence", "%1", 1, key, "", false)
        .unwrap();
    assert!(
        service
            .next_bubblewrap_path_resolution_request(&turn, &evaluation)
            .unwrap()
            .is_none()
    );
    assert!(
        service
            .bubblewrap_path_scopes_for_turn(&turn, &evaluation)
            .unwrap()
            .read_scopes
            .is_empty()
    );
    assert!(
        service
            .complete_bubblewrap_path_scopes_for_turn(&turn, &evaluation)
            .is_err()
    );

    cache_path_resolution_request(&mut service, &root, &request);
    let strict = service
        .complete_bubblewrap_path_scopes_for_turn(&turn, &evaluation)
        .unwrap();
    assert_eq!(
        strict,
        service
            .bubblewrap_path_scopes_for_turn(&turn, &evaluation)
            .unwrap()
    );
    assert!(strict.path_evidence.contains_key("src"));
    assert_eq!(
        strict.write_scopes,
        [root
            .canonicalize()
            .unwrap()
            .join("output")
            .to_str()
            .unwrap()]
    );
    service.session.advance_config_generation();
    assert!(
        service
            .complete_bubblewrap_path_scopes_for_turn(&turn, &evaluation)
            .is_err()
    );
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a Bubblewrap action that reaches preflight before pane bootstrap
/// is retained behind that bootstrap and resumes after environment discovery.
#[test]
fn runtime_missing_environment_defers_bubblewrap_action_for_pending_bootstrap() {
    let root = temp_root("runtime-pending-bootstrap-bubblewrap-action");
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_path_resolution_bubblewrap(&mut service);
    service.mark_pane_bootstrap_pending_for_tests("%1");

    assert!(service.pane_bootstrap_is_pending_for_tests("%1"));
    service
        .dispatch_stored_running_shell_actions(&turn_id)
        .unwrap();
    let (marker, bootstrap_turn_id) = service
        .running_shell_transactions_for_tests()
        .iter()
        .find_map(|(marker, transaction)| {
            (transaction.kind == RunningShellTransactionKind::Bootstrap)
                .then(|| (marker.clone(), transaction.turn_id.clone()))
        })
        .unwrap();
    let output = format!(
        "env\tos\tLinux\n\
env\tarch\tx86_64\n\
env\thost\ttest-host\n\
env\tuser\ttest-user\n\
env\tshell_path\t/bin/sh\n\
env\tshell_class\tposix-sh\n\
env\tpath\t/usr/bin:/bin\n\
env\tcwd\t{}\n\
env\tgit_repo\t0\n\
bootstrap\tcomplete\t1714500000\n",
        root.to_string_lossy()
    );
    let transaction = service
        .running_shell_transactions_mut_for_tests()
        .get_mut(&marker)
        .unwrap();
    transaction.pending_input_payload = None;
    transaction.observed_output_bytes = output.len();
    transaction.observed_output_preview = output;

    service
        .observe_agent_shell_transaction_start("%1", &marker, &bootstrap_turn_id, "agent-%1", "%1")
        .unwrap();
    service
        .observe_agent_shell_transaction_end("%1", &marker, &bootstrap_turn_id, "agent-%1", "%1", 0)
        .unwrap();

    let execution = service.agent_turn_executions().get(&turn_id).unwrap();
    assert_eq!(execution.action_results[0].status, ActionStatus::Running);
    assert!(execution.action_results[0].error.is_none());
    assert!(service.pane_environment_signature("%1").is_some());
    assert!(!service.pane_bootstrap_is_pending_for_tests("%1"));
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .any(|transaction| matches!(
                &transaction.kind,
                RunningShellTransactionKind::PathResolution { waiters, .. }
                    if waiters.contains(&(turn_id.clone(), action_id.clone()))
            ))
    );

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a completed but unparseable one-shot bootstrap makes Bubblewrap
/// preflight fail closed without dispatching an action or retrying bootstrap.
#[test]
fn runtime_missing_environment_after_bootstrap_fails_bubblewrap_action_closed() {
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_readiness("%1", PaneReadinessState::Busy);
    service
        .observe_bootstrap_transaction_end(
            "bootstrap-unparsed-marker",
            "%1",
            0,
            "bootstrap output without an environment signature",
            false,
        )
        .unwrap();
    let evaluation = path_resolution_evaluation(
        mez_agent::permissions::EffectCompleteness::Unknown,
        path_resolution_effects(),
    );

    let error = service
        .ensure_bubblewrap_path_resolution_for_action(
            &path_resolution_turn(),
            "action-1",
            Some(&evaluation),
        )
        .unwrap_err();

    assert_eq!(
        error.message(),
        "pane bootstrap completed without a parseable environment signature"
    );
    assert_eq!(
        service.pane_environment_authority("%1"),
        crate::runtime::processes::RuntimePaneEnvironmentAuthority::Unavailable(
            crate::runtime::processes::RuntimePaneEnvironmentAuthorityUnavailableReason::EnvironmentSignatureMissing,
        )
    );
    assert!(!service.pane_bootstrap_is_pending_for_tests("%1"));
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .all(|transaction| transaction.kind != RunningShellTransactionKind::Bootstrap)
    );

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a rejected agent-subshell certification explains a later
/// Bubblewrap preflight failure using its stable retained reason.
///
/// Ordinary one-shot bootstrap failures keep the generic missing-signature
/// message, while a proof rejection must remain actionable without retrying.
#[test]
fn runtime_agent_subshell_certification_rejection_explains_bubblewrap_preflight() {
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_readiness("%1", PaneReadinessState::Busy);
    service
        .observe_bootstrap_transaction_end(
            "bootstrap-rejected-marker",
            "%1",
            0,
            "bootstrap output without an environment signature",
            false,
        )
        .unwrap();
    service.set_pane_agent_subshell_certification_rejection_for_tests(
        "%1",
        RuntimeAgentSubshellCertificationRejection::ForegroundProcessGroupChanged,
    );
    let evaluation = path_resolution_evaluation(
        mez_agent::permissions::EffectCompleteness::Unknown,
        path_resolution_effects(),
    );

    let error = service
        .ensure_bubblewrap_path_resolution_for_action(
            &path_resolution_turn(),
            "action-1",
            Some(&evaluation),
        )
        .unwrap_err();

    assert_eq!(
        error.message(),
        "pane agent-subshell bootstrap certification failed: foreground_process_group_changed"
    );
    assert!(!service.pane_bootstrap_is_pending_for_tests("%1"));
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies runtime-owned agent entry rejects a missing startup owner before
/// creating or exposing an agent-shell session.
#[test]
fn runtime_owned_agent_entry_without_startup_owner_does_not_expose_session() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(Some("cat")).unwrap();

    let error = service
        .enter_runtime_owned_agent_mode_for_pane(
            "%1",
            crate::runtime::PaneCloseLifecycleOrigin::Ordinary,
        )
        .unwrap_err();

    assert_eq!(
        error.message(),
        "runtime-owned agent pane is missing its startup owner"
    );
    assert!(service.agent_shell_store().get("%1").is_none());
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a failed child-shell exit write preserves ownership and the
/// line-oriented exit decision so the operation can be retried safely.
#[test]
fn runtime_agent_subshell_exit_write_failure_preserves_retry_state() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(Some("cat")).unwrap();
    service.enter_agent_subshell("%1");
    service.begin_agent_subshell_shell_handoff("%1").unwrap();
    let (marker, wrapper) = service
        .prepare_bootstrap_to_pane("%1")
        .unwrap()
        .expect("exit rollback fixture should register bootstrap");
    service.bind_agent_subshell_bootstrap_marker("%1", &marker);
    service.defer_agent_subshell_bootstrap_wrapper("%1", &marker, wrapper);
    service.mark_agent_subshell_command_exit("%1");
    service.fail_next_pane_input_write_for_tests();

    let error = service.exit_agent_subshell_if_active("%1").unwrap_err();

    assert_eq!(error.message(), "injected pane input write failure");
    assert!(service.agent_subshell_is_active("%1"));
    assert!(service.agent_subshell_command_exit_is_pending_for_tests("%1"));
    assert!(
        service
            .running_shell_transactions_for_tests()
            .contains_key(&marker)
    );
    assert!(service.pane_bootstrap_is_pending_for_tests("%1"));
    assert!(service.exit_agent_subshell_if_active("%1").unwrap());
    assert!(!service.agent_subshell_is_active("%1"));
    assert!(!service.agent_subshell_command_exit_is_pending_for_tests("%1"));
    assert!(
        !service
            .running_shell_transactions_for_tests()
            .contains_key(&marker)
    );
    assert!(!service.pane_bootstrap_is_pending_for_tests("%1"));
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies certification rejection does not send an unauthenticated exit to
/// an active child whose managed receiver installation was never proven.
#[test]
fn runtime_agent_subshell_certification_rejection_preserves_uninstalled_child() {
    let mut service = test_runtime_service();
    service.set_agent_shell_mode_override("%1", Some(crate::runtime::config::ShellMode::Pane));
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(Some("cat")).unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.enter_agent_subshell("%1");
    service.set_pane_agent_subshell_certification_rejection_for_tests(
        "%1",
        RuntimeAgentSubshellCertificationRejection::ForegroundProcessGroupChanged,
    );

    service.resume_after_bootstrap_settlement("%1").unwrap();

    assert!(service.agent_subshell_is_active("%1"));
    assert_eq!(
        service.agent_shell_store().get("%1").unwrap().visibility,
        mez_agent::AgentShellVisibility::Visible
    );
    let effects = service.drain_pane_io_transition().side_effects;
    assert!(
        pane_input_effects(&effects).is_empty(),
        "rejection must not send an unauthenticated exit to the uninstalled child"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies an ordinary missing primary-authority cache entry retains the
/// Bubblewrap action behind a resolver instead of failing dispatch.
#[test]
fn runtime_missing_primary_authority_requests_path_resolution() {
    let root = temp_root("runtime-missing-primary-path-resolution");
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    configure_path_resolution_bubblewrap(&mut service);
    // This fixture supplies the environment directly; bind its matching shell
    // identity too, independently of the live startup executable transition.
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    mark_test_pane_ready(&mut service, "%1");

    let evaluation = path_resolution_evaluation(
        mez_agent::permissions::EffectCompleteness::Unknown,
        path_resolution_effects(),
    );

    assert!(
        !service
            .ensure_bubblewrap_path_resolution_for_action(
                &path_resolution_turn(),
                "action-1",
                Some(&evaluation),
            )
            .unwrap()
    );
    let transaction = service
        .running_shell_transactions_for_tests()
        .values()
        .find(|transaction| {
            matches!(
                &transaction.kind,
                RunningShellTransactionKind::PathResolution {
                    waiters,
                    ..
                } if waiters == &vec![("path-resolution-turn".to_string(), "action-1".to_string())]
            )
        })
        .unwrap();
    let RunningShellTransactionKind::PathResolution { cache_key, .. } = &transaction.kind else {
        unreachable!();
    };
    assert_eq!(cache_key.request.read_scopes, vec!["."]);
    assert_eq!(cache_key.request.write_scopes, vec!["."]);
    assert!(cache_key.request.additional_paths.is_empty());

    fs::remove_dir_all(root).unwrap();
}

/// Verifies bootstrap environment replacement invalidates stale authority and
/// resumes a retained Bubblewrap action behind fresh primary path resolution.
#[test]
fn runtime_bootstrap_resumption_rebuilds_primary_path_authority() {
    let root = temp_root("runtime-bootstrap-primary-path-resolution");
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    cache_path_resolution_maximum(&mut service, &root);
    assert!(service.path_scopes_for_pane("%1").is_some());
    service.set_pane_readiness("%1", PaneReadinessState::Busy);

    let output = format!(
        "env\tos\tLinux\n\
env\tarch\tx86_64\n\
env\thost\ttest-host\n\
env\tuser\ttest-user\n\
env\tshell_path\t/bin/sh\n\
env\tshell_class\tposix-sh\n\
env\tpath\t/usr/bin:/bin\n\
env\tcwd\t{}\n\
env\tgit_repo\t0\n\
bootstrap\tcomplete\t1714500000\n",
        root.to_string_lossy()
    );

    service
        .observe_bootstrap_transaction_end("bootstrap-marker", "%1", 0, &output, false)
        .unwrap();

    let execution = service.agent_turn_executions().get(&turn_id).unwrap();
    assert_eq!(execution.action_results[0].status, ActionStatus::Running);
    assert!(execution.action_results[0].error.is_none());
    let transactions = service
        .running_shell_transactions_for_tests()
        .values()
        .filter(|transaction| {
            matches!(
                &transaction.kind,
                RunningShellTransactionKind::PathResolution {
                    waiters,
                    ..
                } if waiters.contains(&(turn_id.clone(), action_id.clone()))
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(transactions.len(), 1);
    let RunningShellTransactionKind::PathResolution { cache_key, .. } = &transactions[0].kind
    else {
        unreachable!();
    };
    assert_eq!(cache_key.request.read_scopes, vec!["."]);
    assert_eq!(cache_key.request.write_scopes, vec!["."]);
    assert!(cache_key.request.additional_paths.is_empty());
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .all(|transaction| !matches!(
                transaction.kind,
                RunningShellTransactionKind::AgentAction { .. }
                    | RunningShellTransactionKind::BubblewrapCapabilityProbe { .. }
            ))
    );

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies two actions share one exact primary resolver, duplicate joins are
/// idempotent, and successful evidence resumes their owning turn exactly once.
#[test]
fn runtime_path_resolution_success_resumes_all_waiters() {
    let root = temp_root("runtime-path-resolution-success-waiters");
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    add_sandbox_fallback_probe_waiter(&mut service, &turn_id, "second-waiter");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();

    for pending_action_id in [&action_id, "second-waiter", &action_id] {
        let evaluation = service
            .agent_turn_executions()
            .get(&turn_id)
            .and_then(|execution| {
                execution
                    .action_results
                    .iter()
                    .find(|result| result.action_id == pending_action_id)
            })
            .and_then(|result| result.permission_evaluation.as_deref())
            .cloned();
        assert!(
            !service
                .ensure_bubblewrap_path_resolution_for_action(
                    &turn,
                    pending_action_id,
                    evaluation.as_ref(),
                )
                .unwrap()
        );
    }
    let (marker, transaction) = service
        .running_shell_transactions_for_tests()
        .iter()
        .find(|(_, transaction)| {
            matches!(
                transaction.kind,
                RunningShellTransactionKind::PathResolution { .. }
            )
        })
        .map(|(marker, transaction)| (marker.clone(), transaction.clone()))
        .unwrap();
    let RunningShellTransactionKind::PathResolution {
        cache_key,
        waiters,
        budget_claimed: false,
    } = &transaction.kind
    else {
        unreachable!();
    };
    assert_eq!(
        waiters,
        &vec![
            (turn_id.clone(), action_id.clone()),
            (turn_id.clone(), "second-waiter".to_string()),
        ]
    );
    let command = mez_agent::shell::pane_path_resolution_command(
        &cache_key.request,
        mez_agent::ShellClassification::PosixSh,
    )
    .unwrap();
    let output = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let resolved_output = String::from_utf8(output.stdout).unwrap();
    service
        .running_shell_transactions_mut_for_tests()
        .remove(&marker)
        .unwrap();
    service
        .observe_path_resolution_transaction_end(
            &marker,
            "%1",
            0,
            cache_key.clone(),
            &resolved_output,
            false,
        )
        .unwrap();
    service
        .settle_action_path_resolution_transaction(&marker, &transaction, cache_key, waiters)
        .unwrap();

    assert!(
        service
            .path_scopes_for_pane_request("%1", &cache_key.request)
            .unwrap()
            .is_some()
    );
    let trace = service.agent_pane_trace_log_text("%1").unwrap();
    assert_eq!(
        trace
            .matches("pending shell dispatch resume started")
            .count(),
        1,
        "{trace}"
    );
    assert!(!trace.contains("path-resolution request is already retained"));

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a failed shared resolver resumes every live action with empty
/// authority while an already-stale waiter does not block continuation.
#[test]
fn runtime_path_resolution_failure_resumes_all_live_waiters() {
    let root = temp_root("runtime-path-resolution-failure-waiters");
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    add_sandbox_fallback_probe_waiter(&mut service, &turn_id, "second-waiter");
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .cloned()
        .unwrap();

    for pending_action_id in [&action_id, "second-waiter"] {
        let evaluation = service
            .agent_turn_executions()
            .get(&turn_id)
            .and_then(|execution| {
                execution
                    .action_results
                    .iter()
                    .find(|result| result.action_id == pending_action_id)
            })
            .and_then(|result| result.permission_evaluation.as_deref())
            .cloned();
        assert!(
            !service
                .ensure_bubblewrap_path_resolution_for_action(
                    &turn,
                    pending_action_id,
                    evaluation.as_ref(),
                )
                .unwrap()
        );
    }
    let marker = service
        .running_shell_transactions_for_tests()
        .iter()
        .find(|(_, transaction)| {
            matches!(
                transaction.kind,
                RunningShellTransactionKind::PathResolution { .. }
            )
        })
        .map(|(marker, _)| marker.clone())
        .unwrap();
    let mut transaction = service
        .running_shell_transactions_mut_for_tests()
        .remove(&marker)
        .unwrap();
    let RunningShellTransactionKind::PathResolution { waiters, .. } = &mut transaction.kind else {
        unreachable!();
    };
    waiters.push((turn_id.clone(), "already-finished".to_string()));

    service
        .fail_path_resolution_for_pane_write_failure(
            &marker,
            transaction,
            "simulated resolver write failure",
        )
        .unwrap();

    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Running)
    );
    let trace = service.agent_pane_trace_log_text("%1").unwrap();
    assert!(
        trace.contains("pending shell dispatch resume started"),
        "{trace}"
    );
    assert!(
        !trace.contains("bubblewrap_path_resolution_write_failed"),
        "{trace}"
    );

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// An expired lease cannot affect the replacement endpoint, but the original
/// action still needs an explicit failure instead of an orphaned Running slot.
#[test]
fn runtime_path_resolution_stale_lease_settles_live_waiter() {
    let root = temp_root("runtime-stale-resolver-lease");
    fs::create_dir_all(&root).unwrap();
    let (mut service, turn_id, action_id) = sandbox_fallback_execution_service();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    let process = service.take_running_pane_process_for_adapter("%1").unwrap();
    let original = service.adapter_owned_pane_process_instance("%1").unwrap();
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");
    let turn = service.agent_turn_ledger().turn(&turn_id).unwrap().clone();
    assert!(
        service
            .dispatch_action_path_resolution_to_pane(
                &turn,
                &action_id,
                service
                    .primary_path_resolution_request("%1")
                    .unwrap()
                    .unwrap(),
            )
            .unwrap()
    );
    let (marker, transaction) = service
        .running_shell_transactions_for_tests()
        .iter()
        .find(|(_, transaction)| {
            matches!(
                transaction.kind,
                RunningShellTransactionKind::PathResolution { .. }
            )
        })
        .map(|(marker, transaction)| (marker.clone(), transaction.clone()))
        .unwrap();
    let RunningShellTransactionKind::PathResolution { cache_key, .. } = &transaction.kind else {
        unreachable!();
    };
    let _ = service.drain_pane_io_transition();
    service
        .restore_running_pane_process_from_adapter("%1", process)
        .unwrap();
    let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
    let replacement = service.adapter_owned_pane_process_instance("%1").unwrap();
    assert_ne!(original, replacement);
    service.set_pane_readiness("%1", PaneReadinessState::InteractiveBlocked);
    let _ = service.drain_pane_io_transition();

    let expired = service.expire_timed_out_shell_transactions(
        transaction.started_at_unix_ms + transaction.timeout_ms.unwrap(),
    );
    let effects = service.drain_pane_io_transition().side_effects;
    let trace = service.agent_pane_trace_log_text("%1").unwrap();
    let readiness = service.pane_readiness_state("%1");
    let scopes = service.path_scopes_for_pane_request("%1", &cache_key.request);
    let removed = !service
        .running_shell_transactions_for_tests()
        .contains_key(&marker);
    process
        .terminate(std::time::Duration::from_millis(100))
        .unwrap();
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();

    assert_eq!(expired.unwrap(), 1);
    assert!(removed);
    assert_eq!(readiness, PaneReadinessState::InteractiveBlocked);
    assert!(scopes.unwrap().is_none());
    assert!(!effects.iter().any(|effect| matches!(effect,
        RuntimeSideEffect::PaneProcessIo { instance, .. } if instance == &replacement)));
    assert!(
        trace.contains("bubblewrap_path_resolution_stale"),
        "{trace}"
    );
}

/// Verifies complete read, write, create, delete, and touch effects are
/// deduplicated into one action-specific resolver request before execution.
#[test]
fn runtime_complete_effects_request_action_specific_path_resolution() {
    let root = temp_root("runtime-action-path-resolution");
    for directory in ["src", "target", "generated", "obsolete", "metadata"] {
        fs::create_dir_all(root.join(directory)).unwrap();
    }
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");

    let mut effects = path_resolution_effects();
    effects.reads = vec!["src".to_string(), "src".to_string()];
    effects.writes = vec!["target".to_string()];
    effects.creates = vec!["generated/new.txt".to_string()];
    effects.deletes = vec!["obsolete/old.txt".to_string()];
    effects.touches = vec!["metadata/stamp".to_string()];
    let evaluation = path_resolution_evaluation(
        mez_agent::permissions::EffectCompleteness::Complete,
        effects,
    );

    let turn = path_resolution_turn();
    let primary_request = service
        .primary_path_resolution_request("%1")
        .unwrap()
        .unwrap();
    assert_eq!(
        service
            .next_bubblewrap_path_resolution_request(&turn, &evaluation)
            .unwrap(),
        Some(primary_request)
    );
    assert!(service.running_shell_transactions_for_tests().is_empty());
    assert_eq!(
        service.pane_readiness_state("%1"),
        PaneReadinessState::Ready
    );
    cache_path_resolution_maximum(&mut service, &root);
    let selected = service
        .next_bubblewrap_path_resolution_request(&turn, &evaluation)
        .unwrap()
        .unwrap();
    assert!(service.running_shell_transactions_for_tests().is_empty());
    assert_eq!(
        service.pane_readiness_state("%1"),
        PaneReadinessState::Ready
    );

    assert!(
        !service
            .ensure_bubblewrap_path_resolution_for_action(&turn, "action-1", Some(&evaluation),)
            .unwrap()
    );
    let transaction = service
        .running_shell_transactions_for_tests()
        .values()
        .find(|transaction| {
            matches!(
                &transaction.kind,
                RunningShellTransactionKind::PathResolution {
                    waiters,
                    ..
                } if waiters == &vec![("path-resolution-turn".to_string(), "action-1".to_string())]
            )
        })
        .unwrap();
    let RunningShellTransactionKind::PathResolution { cache_key, .. } = &transaction.kind else {
        unreachable!();
    };
    assert_eq!(cache_key.request, selected);
    assert_eq!(
        cache_key.request.additional_paths,
        vec![
            "generated/new.txt",
            "metadata/stamp",
            "obsolete/old.txt",
            "src",
            "target",
        ]
    );
    assert!(cache_key.request.read_scopes.is_empty());
    assert!(cache_key.request.write_scopes.is_empty());

    fs::remove_dir_all(root).unwrap();
}

/// Verifies advisory filesystem operands retain maximum authority and do not
/// dispatch an action-specific resolver. Concrete outside, missing, glob,
/// tilde, symlink, and heuristic operands remain payload-level observations.
#[test]
fn runtime_advisory_effects_skip_action_specific_path_resolution() {
    let root = temp_root("runtime-unknown-action-path-resolution");
    fs::create_dir_all(root.join("src")).unwrap();
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    cache_path_resolution_maximum(&mut service, &root);
    mark_test_pane_ready(&mut service, "%1");

    let mut effects = path_resolution_effects();
    effects.reads = vec![
        "/home/alice".to_string(),
        "missing.txt".to_string(),
        "*.rs".to_string(),
        "~/secret.txt".to_string(),
        "escape-link".to_string(),
        "5".to_string(),
    ];
    let evaluation =
        path_resolution_evaluation(mez_agent::permissions::EffectCompleteness::Unknown, effects);

    assert!(
        service
            .ensure_bubblewrap_path_resolution_for_action(
                &path_resolution_turn(),
                "action-1",
                Some(&evaluation),
            )
            .unwrap()
    );
    assert!(service.running_shell_transactions_for_tests().is_empty());

    fs::remove_dir_all(root).unwrap();
}

/// Verifies unknown effects do not inspect credential-named descendants of a
/// user-configured home scope.
#[test]
fn runtime_user_home_authority_does_not_resolve_credential_paths() {
    let root = temp_root("runtime-user-home-path-resolution");
    let home = root.join("home").join("alice");
    fs::create_dir_all(&home).unwrap();
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    configure_path_resolution_bubblewrap(&mut service);
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&home));
    cache_path_resolution_maximum(&mut service, &home);
    mark_test_pane_ready(&mut service, "%1");

    let mut effects = path_resolution_effects();
    effects.unknown = true;
    let evaluation =
        path_resolution_evaluation(mez_agent::permissions::EffectCompleteness::Unknown, effects);

    assert!(
        service
            .ensure_bubblewrap_path_resolution_for_action(
                &path_resolution_turn(),
                "action-1",
                Some(&evaluation),
            )
            .unwrap()
    );
    assert!(service.running_shell_transactions_for_tests().is_empty());

    fs::remove_dir_all(root).unwrap();
}

/// Rendering does not reserve pane input. Only a still-current prepared
/// resolver can register its original marker and queue a write.
#[test]
fn runtime_prepared_path_resolution_rechecks_transfer_authority() {
    let root = temp_root("prepared-path-resolution");
    fs::create_dir_all(&root).unwrap();
    let request =
        mez_agent::shell::PanePathResolutionRequest::new(vec![".".into()], Vec::new(), Vec::new())
            .unwrap();
    for drift in ["configuration", "shell", "readiness", "none"] {
        let mut service = bubblewrap_probe_service();
        let mut process = service.take_running_pane_process_for_adapter("%1").unwrap();
        service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
        service.set_pane_process_executable_for_tests("%1", "/bin/sh");
        mark_test_pane_ready(&mut service, "%1");
        let _ = service.drain_pane_io_transition();
        let mut preparation_was_inert = false;
        let result = service.transfer_path_resolution_after_for_tests("%1", &request, |service| {
            preparation_was_inert = service.running_shell_transactions_for_tests().is_empty()
                && service.drain_pane_io_transition().side_effects.is_empty();
            match drift {
                "configuration" => {
                    service.session.advance_config_generation();
                }
                "shell" => service.set_pane_process_executable_for_tests("%1", "/bin/bash"),
                "readiness" => {
                    service.set_pane_readiness("%1", PaneReadinessState::InteractiveBlocked)
                }
                _ => {}
            }
        });
        let effects = service.drain_pane_io_transition().side_effects;
        let transactions = service.running_shell_transactions_for_tests().clone();
        process
            .terminate(std::time::Duration::from_millis(100))
            .unwrap();
        service.terminate_all_pane_processes().unwrap();
        assert!(preparation_was_inert, "{drift}");
        if drift == "none" {
            assert!(result.unwrap());
            assert_eq!(transactions.len(), 1);
            let (marker, transaction) = transactions.iter().next().unwrap();
            assert!(
                matches!(&transaction.kind, RunningShellTransactionKind::PathResolution { cache_key, .. }
                if cache_key.request == request)
            );
            assert_eq!(pane_input_effects(&effects).len(), 1);
            assert!(effects.iter().any(|effect| matches!(effect,
                RuntimeSideEffect::PaneProcessIo {
                    effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery }, ..
                } if delivery.delivery_id.as_deref() == Some(marker))));
        } else {
            assert!(result.is_err(), "{drift}");
            assert!(transactions.is_empty(), "{drift}");
            assert!(effects.is_empty(), "{drift}");
        }
    }
    fs::remove_dir_all(root).unwrap();
}

/// Verifies resolved authority is cached only for the exact pane environment,
/// configuration generation, and bounded request that produced it.
#[test]
fn runtime_path_resolution_cache_invalidates_on_config_generation() {
    let root = temp_root("runtime-path-resolution-cache");
    fs::create_dir_all(root.join("target")).unwrap();
    let mut service = test_runtime_service();
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    let request = mez_agent::shell::PanePathResolutionRequest::new(
        vec![".".to_string()],
        vec!["target/generated".to_string()],
        Vec::new(),
    )
    .unwrap();
    let command = mez_agent::shell::pane_path_resolution_command(
        &request,
        mez_agent::ShellClassification::PosixSh,
    )
    .unwrap();
    let output = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let cache_key = service.path_resolution_cache_key("%1", &request).unwrap();

    service
        .observe_path_resolution_transaction_end(
            "path-resolution-marker",
            "%1",
            0,
            cache_key,
            &String::from_utf8(output.stdout).unwrap(),
            false,
        )
        .unwrap();
    let scopes = service
        .path_scopes_for_pane_request("%1", &request)
        .unwrap()
        .unwrap();
    assert_eq!(scopes.current_directory, root.to_string_lossy());
    assert_eq!(
        scopes.write_scopes,
        vec![root.join("target/generated").to_string_lossy()]
    );

    service.session.advance_config_generation();
    assert!(
        service
            .path_scopes_for_pane_request("%1", &request)
            .unwrap()
            .is_none()
    );
    fs::remove_dir_all(root).unwrap();
}

/// Verifies exact path-resolution requests coexist within one unchanged pane
/// environment so action-specific evidence does not evict maximum authority.
#[test]
fn runtime_path_resolution_cache_retains_distinct_exact_requests() {
    let root = temp_root("runtime-path-resolution-cache-coexistence");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("target")).unwrap();
    let mut service = test_runtime_service();
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    let maximum_request = mez_agent::shell::PanePathResolutionRequest::new(
        vec![".".to_string()],
        vec![".".to_string()],
        Vec::new(),
    )
    .unwrap();
    let action_request = mez_agent::shell::PanePathResolutionRequest::new(
        vec![root.to_string_lossy().into_owned()],
        vec![root.to_string_lossy().into_owned()],
        vec!["src".to_string(), "target".to_string()],
    )
    .unwrap();

    for (marker, request) in [
        ("maximum-path-resolution", &maximum_request),
        ("action-path-resolution", &action_request),
    ] {
        let command = mez_agent::shell::pane_path_resolution_command(
            request,
            mez_agent::ShellClassification::PosixSh,
        )
        .unwrap();
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let cache_key = service.path_resolution_cache_key("%1", request).unwrap();
        service
            .observe_path_resolution_transaction_end(
                marker,
                "%1",
                0,
                cache_key,
                &String::from_utf8(output.stdout).unwrap(),
                false,
            )
            .unwrap();
    }

    assert!(
        service
            .path_scopes_for_pane_request("%1", &maximum_request)
            .unwrap()
            .is_some()
    );
    assert!(
        service
            .path_scopes_for_pane_request("%1", &action_request)
            .unwrap()
            .is_some()
    );
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a resolver failure is retained as empty authority for the exact
/// cache key so provider polling continues without repeatedly launching it.
#[test]
fn runtime_path_resolution_failure_degrades_for_exact_identity() {
    let root = temp_root("runtime-path-resolution-failure");
    fs::create_dir_all(&root).unwrap();
    let mut service = test_runtime_service();
    service.set_pane_environment_signature_for_tests("%1", path_resolution_environment(&root));
    let request = mez_agent::shell::PanePathResolutionRequest::new(
        vec![".".to_string()],
        Vec::new(),
        Vec::new(),
    )
    .unwrap();
    let cache_key = service.path_resolution_cache_key("%1", &request).unwrap();
    let transaction = RunningShellTransactionRef {
        turn_id: "path-resolution-turn".to_string(),
        kind: RunningShellTransactionKind::PathResolution {
            cache_key: cache_key.clone(),
            budget_claimed: false,
            waiters: Vec::new(),
        },
        pane_id: "%1".to_string(),
        command: "path resolution".to_string(),
        started_at_unix_ms: 0,
        timeout_ms: Some(10_000),
        pending_input_payload: None,
        observed_output_bytes: 0,
        observed_output_preview: String::new(),
        observed_output_truncated: false,
    };

    service
        .fail_path_resolution_transaction(
            "path-resolution-marker",
            &transaction,
            "resolver protocol failed",
        )
        .unwrap();
    let scopes = service
        .path_scopes_for_pane_request("%1", &request)
        .unwrap()
        .unwrap();
    assert!(scopes.read_scopes.is_empty());
    assert!(scopes.write_scopes.is_empty());
    let pane_text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        pane_text.contains("agent warning: sandbox omitted"),
        "{pane_text}"
    );
    assert!(
        pane_text.contains("resolver protocol failed"),
        "{pane_text}"
    );

    service.session.advance_config_generation();
    assert!(
        service
            .path_scopes_for_pane_request("%1", &request)
            .unwrap()
            .is_none()
    );
    fs::remove_dir_all(root).unwrap();
}

/// Verifies runtime control agent shell state persists in service.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn runtime_control_agent_shell_state_persists_in_service() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();

    let show = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"show","method":"agent/shell/show","params":{"target":{"pane_id":"%1"},"idempotency_key":"show-agent"}}"#,
        &primary,
    );
    assert!(show.contains(r#""visible":true"#), "{show}");
    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    assert!(
        show.contains(&format!(r#""conversation_id":"{conversation_id}""#)),
        "{show}"
    );

    let list = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"list","method":"agent/list","params":{}}"#,
        &primary,
    );
    assert!(list.contains(r#""pane_id":"%1""#), "{list}");
    assert!(list.contains(r#""visible":true"#), "{list}");
    assert!(
        list.contains(&format!(r#""conversation_id":"{conversation_id}""#)),
        "{list}"
    );

    let targeted_list = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"targeted-list","method":"agent/list","params":{"target":{"default":true}}}"#,
        &primary,
    );
    assert!(
        targeted_list.contains(&format!(r#""conversation_id":"{conversation_id}""#)),
        "{targeted_list}"
    );

    let missing_session_list = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"missing-list","method":"agent/list","params":{"target":{"session_id":"missing"}}}"#,
        &primary,
    );
    assert!(
        missing_session_list.contains(r#""mezzanine_code":"not_found""#),
        "{missing_session_list}"
    );

    let hide = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"hide","method":"agent/shell/hide","params":{"target":{"pane_id":"%1"},"idempotency_key":"hide-agent"}}"#,
        &primary,
    );
    assert!(hide.contains(r#""visible":false"#), "{hide}");

    let relist = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"relist","method":"agent/list","params":{}}"#,
        &primary,
    );
    assert!(relist.contains(r#""visible":false"#), "{relist}");
    assert!(
        relist.contains(&format!(r#""conversation_id":"{conversation_id}""#)),
        "{relist}"
    );
}

/// Verifies control API reentry selects the retained agent screen without
/// clearing its viewport or mutating the independent process screen.
#[test]
fn runtime_control_agent_shell_show_preserves_retained_surface_state() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(20, 2).unwrap(), 120)
        .unwrap();
    let mut process_screen = TerminalScreen::new(Size::new(20, 2).unwrap(), 10).unwrap();
    process_screen.feed(b"process history\r\nprocess visible");
    service.set_process_pane_screen("%1", process_screen);

    let first_show = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"show-first","method":"agent/shell/show","params":{"target":{"pane_id":"%1"},"idempotency_key":"show-agent-first"}}"#,
        &primary,
    );
    assert!(first_show.contains(r#""visible":true"#), "{first_show}");
    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let mut agent_screen = TerminalScreen::new(Size::new(20, 2).unwrap(), 10).unwrap();
    agent_screen.feed(b"agent history\r\nagent visible");
    service.set_agent_pane_screen("%1", &conversation_id, agent_screen);

    let hide = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"hide","method":"agent/shell/hide","params":{"target":{"pane_id":"%1"},"idempotency_key":"hide-agent"}}"#,
        &primary,
    );
    assert!(hide.contains(r#""visible":false"#), "{hide}");
    let agent_visible_before = service.agent_pane_screen("%1").unwrap().visible_lines();
    let agent_history_before = service
        .agent_pane_screen("%1")
        .unwrap()
        .history()
        .lines()
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    let agent_cursor_before = service.agent_pane_screen("%1").unwrap().cursor_state();
    let process_content_before = service
        .process_pane_screen("%1")
        .unwrap()
        .normal_content_lines();

    let second_show = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"show-second","method":"agent/shell/show","params":{"target":{"pane_id":"%1"},"idempotency_key":"show-agent-second"}}"#,
        &primary,
    );
    assert!(second_show.contains(r#""visible":true"#), "{second_show}");
    let agent_screen_after = service.agent_pane_screen("%1").unwrap();
    assert_eq!(agent_screen_after.visible_lines(), agent_visible_before);
    assert_eq!(
        agent_screen_after
            .history()
            .lines()
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>(),
        agent_history_before
    );
    assert_eq!(agent_screen_after.cursor_state(), agent_cursor_before);
    assert_eq!(
        service
            .process_pane_screen("%1")
            .unwrap()
            .normal_content_lines(),
        process_content_before
    );
}

/// Verifies that the JSON-RPC agent shell visibility endpoints apply the same
/// live pane subshell side effects as the terminal `agent-shell` command. This
/// protects clients that enter agent mode through control APIs from bypassing
/// the parent-shell isolation boundary.
#[test]
fn runtime_control_agent_shell_visibility_enters_and_exits_pane_subshell() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(Some("cat")).unwrap();
    let pane_id = service
        .session()
        .active_window()
        .unwrap()
        .active_pane()
        .id
        .to_string();
    let mut process = service
        .take_running_pane_process_for_adapter(&pane_id)
        .unwrap();
    service
        .process_pane_screen_mut(&pane_id)
        .unwrap()
        .feed(b"control show history\ncontrol show visible text");

    let show = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"show","method":"agent/shell/show","params":{"target":{"pane_id":"%1"},"idempotency_key":"show-agent"}}"#,
        &primary,
    );
    assert!(show.contains(r#""visible":true"#), "{show}");
    let after_show_screen = service.agent_pane_screen(&pane_id).unwrap();
    assert!(
        !after_show_screen
            .visible_lines()
            .join("\n")
            .contains("control show visible text")
    );
    assert!(
        service
            .process_pane_screen(&pane_id)
            .unwrap()
            .visible_lines()
            .join("\n")
            .contains("control show visible text")
    );
    let enter_input = service.drain_pane_io_transition().side_effects;
    let enter_inputs = pane_input_effects(&enter_input);
    assert!(enter_inputs.is_empty(), "{enter_input:?}");
    assert!(!service.agent_subshell_is_active(&pane_id));
    assert!(service.pane_bootstrap_is_pending_for_tests(&pane_id));

    let hide = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"hide","method":"agent/shell/hide","params":{"target":{"pane_id":"%1"},"idempotency_key":"hide-agent"}}"#,
        &primary,
    );
    assert!(hide.contains(r#""visible":false"#), "{hide}");
    let exit_effects = service.drain_pane_io_transition().side_effects;
    let exit_inputs = pane_input_effects(&exit_effects);
    assert!(exit_inputs.is_empty(), "{exit_effects:?}");
    assert!(!service.agent_subshell_is_active(&pane_id));
    assert!(!service.pane_bootstrap_is_pending_for_tests(&pane_id));
    service
        .apply_pane_output_bytes(
            pane_id.clone(),
            b"if [ \"${MEZ_ZSH_HISTORY_ACTIVE-}\" = token ]; then fc -P; fi\n".to_vec(),
        )
        .unwrap();
    assert!(
        !service
            .process_pane_screen(&pane_id)
            .unwrap()
            .normal_content_lines()
            .join("\n")
            .contains("MEZ_ZSH_HISTORY_ACTIVE"),
        "zsh child-shell exit framing must not reach the process pane buffer"
    );
    let _ = process.terminate(Duration::from_millis(10));
}

/// Verifies hidden agent-shell output retains transaction markers while the
/// incremental protocol observer processes a large command-output chunk.
#[test]
fn runtime_hidden_agent_shell_protocol_parser_handles_large_command_bodies() {
    let mut service = test_runtime_service();
    let size = Size::new(80, 24).unwrap();
    service
        .pane_transaction_osc_screens_mut_for_tests()
        .remove("%1");
    service.running_shell_transactions_mut_for_tests().insert(
        "marker-1".to_string(),
        RunningShellTransactionRef {
            turn_id: "turn-1".to_string(),
            kind: RunningShellTransactionKind::AgentAction {
                action_id: "read-1".to_string(),
            },
            pane_id: "%1".to_string(),
            command: "head -c 1048577 -- src/lib.rs".to_string(),
            started_at_unix_ms: 0,
            timeout_ms: None,
            pending_input_payload: None,
            observed_output_bytes: 0,
            observed_output_preview: String::new(),
            observed_output_truncated: false,
        },
    );
    let mut output = vec![b'x'; 2 * 1024 * 1024];
    output.extend_from_slice(b"\x1b[?1049hignored alternate-screen bytes from file content\n");
    output.extend_from_slice(
        b"\x1b]133;D;0;mez_marker=marker-1;mez_turn=turn-1;mez_agent=agent-%1;mez_pane=%1\x1b\\",
    );

    let (events, alternate_active, _) = service
        .terminal_osc_events_for_pane_bytes("%1", size, &output)
        .unwrap();

    assert!(alternate_active);
    assert_eq!(
        events,
        vec![TerminalOscEvent::ShellTransactionEnd {
            marker: "marker-1".to_string(),
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            exit_code: 0,
        }]
    );
    assert!(
        service
            .pane_transaction_osc_screens_for_tests()
            .contains_key("%1"),
        "hidden agent shell output should retain the incremental protocol parser"
    );
}

/// Verifies the hidden-output protocol parser preserves transaction markers
/// split across PTY reads.
#[test]
fn runtime_hidden_agent_shell_protocol_parser_preserves_fragmented_markers() {
    let mut service = test_runtime_service();
    let size = Size::new(80, 24).unwrap();
    service
        .pane_transaction_osc_screens_mut_for_tests()
        .remove("%1");
    service.running_shell_transactions_mut_for_tests().insert(
        "marker-1".to_string(),
        RunningShellTransactionRef {
            turn_id: "turn-1".to_string(),
            kind: RunningShellTransactionKind::AgentAction {
                action_id: "read-1".to_string(),
            },
            pane_id: "%1".to_string(),
            command: "head -c 1048577 -- src/lib.rs".to_string(),
            started_at_unix_ms: 0,
            timeout_ms: None,
            pending_input_payload: None,
            observed_output_bytes: 0,
            observed_output_preview: String::new(),
            observed_output_truncated: false,
        },
    );

    let (first_events, _, _) = service
        .terminal_osc_events_for_pane_bytes(
            "%1",
            size,
            b"large body\n\x1b]133;D;0;mez_marker=marker-1;mez_turn=turn-1;mez_agent=agent-%1;mez",
        )
        .unwrap();
    let (second_events, _, _) = service
        .terminal_osc_events_for_pane_bytes("%1", size, b"_pane=%1\x1b\\")
        .unwrap();

    assert_eq!(first_events, Vec::<TerminalOscEvent>::new());
    assert_eq!(
        second_events,
        vec![TerminalOscEvent::ShellTransactionEnd {
            marker: "marker-1".to_string(),
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            exit_code: 0,
        }]
    );
    assert!(
        service
            .pane_transaction_osc_screens_for_tests()
            .contains_key("%1")
    );
}

/// Leaving a genuinely delegating parent shell must retire its actual native
/// child, scope and shell state. The fixture uses the real spawn commit rather
/// than manufacturing lifecycle authority from structural lineage metadata;
/// kernel process identity proves retirement beyond in-memory map cleanup.
#[test]
fn runtime_parent_agent_shell_exit_closes_child_subagent_panes() {
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.start_initial_pane_process(Some("cat")).unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.configure_subagent_policy(8, 8, 8, 8, SubagentWaitPolicy::Detach);
    let parent = service
        .start_agent_prompt_turn("%1", "delegate generated child")
        .unwrap();
    service.remove_pending_agent_provider_task(&parent.turn_id);
    let parent = service
        .agent_turn_ledger()
        .turn(&parent.turn_id)
        .unwrap()
        .clone();
    let spawned = service
        .execute_spawn_action_for_turn(
            &parent,
            &runtime_spawn_agent_action("shell-exit-child", "generated owned child"),
        )
        .unwrap();
    let spawned: serde_json::Value =
        serde_json::from_str(spawned.structured_content_json.as_deref().unwrap()).unwrap();
    let child_agent_id = spawned["spawn"]["agent"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let child_pane_id = child_agent_id.strip_prefix("agent-").unwrap();
    let child_pid = service
        .primary_pid_for_live_pane_process(child_pane_id)
        .unwrap();
    let child_token = mez_mux::process::process_start_token_for_pid(child_pid).unwrap();

    service.request_agent_shell_exit_for_pane("%1").unwrap();
    assert!(
        service
            .session()
            .windows()
            .iter()
            .flat_map(|window| window.panes())
            .all(|pane| pane.id.as_str() != child_pane_id)
    );
    assert!(!service.has_subagent_lineage(&child_agent_id));
    assert!(!service.has_subagent_scope_declaration(&child_agent_id));
    assert!(service.agent_shell_store().get(child_pane_id).is_none());
    assert_ne!(
        mez_mux::process::process_start_token_for_pid(child_pid),
        Some(child_token)
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies that foreground pane input applied through the async deferred I/O
/// path clears retained agent-shell output filters before the pane process
/// echoes new user-owned bytes. Without this boundary reset, a delayed parent
/// prompt repaint can be reduced to a carriage return while the foreground
/// cursor remains visually placed after the old prompt, causing the next echoed
/// input to render at column zero.
#[test]
fn runtime_deferred_foreground_input_clears_agent_shell_output_filters() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.remember_hidden_shell_render_suppression("%1");
    service.remember_mez_wrapper_filter_command("%1", "MEZ_MARKER_TOKEN='abc'");

    let (report, deferred) = service
        .apply_attached_terminal_step_transition(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardToPane(b"a".to_vec())],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();

    assert_eq!(report.forwarded_bytes, 1);
    let pane_inputs = pane_input_effects(&deferred.side_effects);
    assert_eq!(pane_inputs.len(), 1);
    assert_eq!(pane_inputs[0].pane_input_parts().0, "%1");
    assert_eq!(pane_inputs[0].pane_input_parts().1, b"a");
    assert!(!service.hidden_shell_render_retention_timer_needed());
    let prompt_repaint = service.visible_pane_output_bytes("%1", b"\r$ ");
    assert_eq!(prompt_repaint, b"\r$ ");
}

/// Verifies managed-shell parent settlement without queued foreground input
/// preserves the bounded delayed-render window until real user input arrives.
///
/// Bash can emit its authenticated parent-ready event before a final prompt
/// repaint reaches the PTY. Releasing render suppression at settlement would
/// append that repaint to the retained prompt and leave the cursor one prompt
/// width too far to the right.
#[test]
fn runtime_managed_shell_settlement_retains_delayed_parent_prompt_suppression() {
    let mut service = test_runtime_service();
    let marker = "bash-parent-settlement";
    service.running_shell_transactions_mut_for_tests().insert(
        marker.to_string(),
        RunningShellTransactionRef {
            turn_id: "bash-parent-settlement-turn".to_string(),
            kind: RunningShellTransactionKind::Bootstrap,
            pane_id: "%1".to_string(),
            command: "bootstrap".to_string(),
            started_at_unix_ms: 0,
            timeout_ms: None,
            pending_input_payload: None,
            observed_output_bytes: 0,
            observed_output_preview: String::new(),
            observed_output_truncated: false,
        },
    );
    service.prepend_bash_shell_handoff_payload(
        marker,
        mez_mux::process::ShellInputDelivery::generated_source(Vec::new()),
        &mez_agent::MarkerToken::new("0123456789abcdef0123456789abcdef").unwrap(),
    );
    service.remember_hidden_shell_render_suppression("%1");

    service
        .settle_managed_shell_runtime_ownership(
            "%1",
            Vec::new(),
            ManagedShellSettlementRenderPolicy::RetainManagedBashRepaintSuppression,
        )
        .unwrap();

    assert!(service.hidden_shell_render_retention_timer_needed());
    assert!(
        service
            .renderable_pane_output_bytes("%1", b"\rparent$ ")
            .is_empty(),
        "delayed parent repaint must remain hidden after no-input settlement"
    );

    service
        .running_shell_transactions_mut_for_tests()
        .remove(marker);
    service.clear_shell_output_filters_for_foreground_input("%1");
    assert_eq!(
        service.renderable_pane_output_bytes("%1", b"ordinary parent output\r\n"),
        b"ordinary parent output\r\n"
    );
}

/// Verifies a visible agent surface hides retained process mouse modes from
/// input classification and rejects stale direct mouse-forward actions.
#[test]
fn runtime_agent_surface_blocks_hidden_process_mouse_forwarding() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service.set_process_pane_screen(
        "%1",
        TerminalScreen::new(Size::new(80, 24).unwrap(), 100).unwrap(),
    );
    service
        .process_pane_screen_mut("%1")
        .unwrap()
        .feed(b"\x1b[?1000h\x1b[?1006h");
    assert!(
        service
            .process_pane_screen("%1")
            .unwrap()
            .application_mouse_enabled()
    );

    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .ensure_agent_pane_screen("%1", &conversation_id, Size::new(80, 24).unwrap())
        .unwrap();

    let agent_config = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap();
    assert!(!agent_config.mouse_policy.pane_application_mouse_mode);
    assert!(!agent_config.mouse_policy.pane_sgr_mouse_mode);
    let agent_region = agent_config
        .mouse_pane_regions
        .iter()
        .find(|region| region.pane_id == "%1")
        .unwrap();
    assert!(!agent_region.application_mouse_mode);
    assert!(!agent_region.application_sgr_mouse_mode);

    let mouse_input = b"\x1b[<0;1;1M".to_vec();
    let (blocked, blocked_effects) = service
        .apply_attached_terminal_step_transition(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardMouseToPane {
                    pane_id: "%1".to_string(),
                    input: mouse_input.clone(),
                }],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    assert_eq!(blocked.forwarded_bytes, 0);
    assert!(pane_input_effects(&blocked_effects.side_effects).is_empty());

    service.agent_shell_store_mut().request_exit("%1").unwrap();
    let process_config = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap();
    assert!(process_config.mouse_policy.pane_application_mouse_mode);
    assert!(process_config.mouse_policy.pane_sgr_mouse_mode);

    let (forwarded, forwarded_effects) = service
        .apply_attached_terminal_step_transition(
            &primary,
            &AttachedTerminalClientStepPlan {
                actions: vec![TerminalClientLoopAction::ForwardMouseToPane {
                    pane_id: "%1".to_string(),
                    input: mouse_input.clone(),
                }],
                output_lines: Vec::new(),
                output_line_style_spans: Vec::new(),
                input_hangup: false,
                output_hangup: false,
                error_roles: Vec::new(),
            },
        )
        .unwrap();
    assert_eq!(forwarded.forwarded_bytes, mouse_input.len());
    let pane_inputs = pane_input_effects(&forwarded_effects.side_effects);
    assert_eq!(pane_inputs.len(), 1);
    assert_eq!(pane_inputs[0].pane_input_parts().0, "%1");
    assert_eq!(pane_inputs[0].pane_input_parts().1, mouse_input);
}

/// Verifies that a visible pane agent shell publishes the active model profile,
/// reasoning profile, and idle status into pane frame context before any turn
/// has started. The default header relies on these fields for agent mode.
#[test]
fn runtime_frame_context_reports_visible_agent_shell_metadata() {
    let mut service = test_runtime_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\ndefault_provider = \"openai\"\ndefault_model_profile = \"work\"\n[providers.openai]\nkind = \"openai\"\nmodels = [\"gpt-work\"]\ndefault_model = \"gpt-work\"\n[model_profiles.work]\nprovider = \"openai\"\nmodel = \"gpt-work\"\nreasoning_profile = \"high\"\n"
                .to_string(),
        }])
        .unwrap();
    let pane_id = service
        .session()
        .active_window()
        .unwrap()
        .active_pane()
        .id
        .to_string();
    service
        .agent_shell_store_mut()
        .enter_or_resume(&pane_id)
        .unwrap();

    let config = service
        .terminal_client_loop_config(TerminalClientLoopConfig::default())
        .unwrap();
    let pane_context = config.frame_context.panes.get(&pane_id).unwrap();

    assert_eq!(pane_context.mode.as_deref(), Some("agent"));
    assert_eq!(pane_context.agent_name.as_deref(), Some("manager"));
    assert_eq!(pane_context.agent_status.as_deref(), Some("idle"));
    assert_eq!(pane_context.agent_model.as_deref(), Some("gpt-work"));
    assert_eq!(pane_context.agent_reasoning.as_deref(), Some("high"));
}

/// Configures policy-only permissions without explicit filesystem scopes.
fn configure_policy_only_permissions_without_scopes(service: &mut RuntimeSessionService) {
    let configured =
        crate::runtime::config::runtime_configured_permissions_from_config(&serde_json::json!({
            "permissions": {
                "sandbox": "policy-only",
                "approval_policy": "ask",
                "network_policy": "prompt"
            }
        }))
        .unwrap();
    service
        .integration
        .replace_configured_permissions(configured);
}

/// Builds one shell payload for project-trust admission-dispatch tests.
fn admission_shell_payload(command: &str) -> mez_agent::AgentActionPayload {
    mez_agent::AgentActionPayload::ShellCommand {
        summary: "Inspect the project".to_string(),
        command: command.to_string(),
        interactive: false,
        stateful: false,
        timeout_ms: None,
    }
}

/// Builds one semantic patch payload for admission-dispatch tests.
fn admission_apply_patch_payload(path: &str) -> mez_agent::AgentActionPayload {
    mez_agent::AgentActionPayload::ApplyPatch {
        patch: format!("*** Begin Patch\n*** Add File: {path}\n+admission\n*** End Patch"),
        strip: None,
    }
}

/// Builds a live prompt turn whose sole shell-backed action awaits dispatch.
///
/// Both the shell and `apply_patch` admission paths share this fixture so a
/// project-trust admission decision can be asserted through real dispatch.
fn admission_action_execution_service(
    action_id: &str,
    payload: mez_agent::AgentActionPayload,
) -> (RuntimeSessionService, String, String) {
    admission_action_execution_service_at(action_id, payload, None, None)
}

/// Builds a retained action with a real pane process started in the given cwd.
fn admission_action_execution_service_at(
    action_id: &str,
    payload: mez_agent::AgentActionPayload,
    directory: Option<&Path>,
    store: Option<AgentTranscriptStore>,
) -> (RuntimeSessionService, String, String) {
    let mut service = test_runtime_service();
    if let Some(store) = store {
        service.set_agent_transcript_store(store);
    }
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process_with_launch_context(Some("cat >/dev/null"), directory, None)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    mark_test_pane_ready(&mut service, "%1");
    let started = service
        .start_agent_prompt_turn("%1", "inspect the project")
        .unwrap();
    service.remove_pending_agent_provider_task(&started.turn_id);
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == started.turn_id)
        .cloned()
        .unwrap();
    let action = mez_agent::AgentAction {
        id: action_id.to_string(),
        payload,
    };
    let mut result = mez_agent::ActionResult::running(
        &turn,
        &action,
        vec!["local action accepted for sandbox-first dispatch".to_string()],
        None,
    );
    result.permission_evaluation = Some(Box::new(sandbox_fallback_allowed_evaluation()));
    service.agent_turn_executions_mut().insert(
        turn.turn_id.clone(),
        mez_agent::AgentTurnExecution {
            request: runtime_model_request_fixture(&turn.turn_id),
            response: mez_agent::ModelResponse {
                provider: "runtime-batch".to_string(),
                model: "test".to_string(),
                raw_text: "run the retained action".to_string(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "exercise project-trust admission".to_string(),
                    actions: vec![action],
                }),
                provider_transcript_events: Vec::new(),
            },
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: std::collections::BTreeMap::new(),
            action_results: vec![result],
            final_turn: false,
            terminal_state: AgentTurnState::Running,
        },
    );
    (service, turn.turn_id, action_id.to_string())
}

/// Installs a trusted project root with a deeper rejected nested decision.
fn install_nested_rejection(
    service: &mut RuntimeSessionService,
    project_root: &Path,
    nested_root: &Path,
) {
    let mut trust_store = ProjectTrustStore::default();
    trust_store
        .decide_at(project_root.to_path_buf(), TrustDecision::Trusted, None, 1)
        .unwrap();
    trust_store
        .decide_at(nested_root.to_path_buf(), TrustDecision::Rejected, None, 2)
        .unwrap();
    service.set_project_trust_store(trust_store, None);
}

/// Installs a trusted project root plus a persisted nested pending decision.
fn install_nested_pending_decision(
    service: &mut RuntimeSessionService,
    trust_path: &Path,
    project_root: &Path,
    nested_root: &Path,
) {
    ProjectTrustStore::update_file(trust_path, |store| {
        store.decide_at(project_root.to_path_buf(), TrustDecision::Trusted, None, 1)?;
        store.insert_record_for_tests(pending_nested_trust_record(nested_root));
        Ok(())
    })
    .unwrap();
    let snapshot = ProjectTrustStore::load_snapshot_from_file(trust_path).unwrap();
    service.set_project_trust_store(snapshot.store, Some(trust_path.to_path_buf()));
}

/// Builds the pending nested decision the trust store cannot decide itself.
fn pending_nested_trust_record(nested_root: &Path) -> crate::security::project::ProjectTrustRecord {
    crate::security::project::ProjectTrustRecord {
        project_root: nested_root.to_path_buf(),
        state: TrustDecision::Pending,
        git_marker_path: None,
        trusted_at_unix_seconds: 0,
        decided_by_client_id: None,
        trust_policy_version: 1,
        configuration_schema_version: crate::config::CURRENT_CONFIG_SCHEMA_VERSION as u32,
        vcs_remote: None,
    }
}

/// Runs the retained action through real dispatch and asserts a trust denial.
///
/// The denial must be a `forbidden` policy outcome the model cannot repair, with
/// no shell transaction and therefore no dispatched payload.
fn dispatch_retained_action_and_assert_trust_denial(
    service: &mut RuntimeSessionService,
    turn_id: &str,
    action_type: &str,
    expected_message: &str,
) {
    let execution = service
        .dispatch_stored_running_shell_actions(turn_id)
        .unwrap()
        .expect("the retained action should resume dispatch");
    let result = execution
        .action_results
        .first()
        .expect("the dispatched action should have a result");
    assert_eq!(result.action_type, action_type);
    assert_eq!(result.status, ActionStatus::Failed);
    let error = result
        .error
        .as_ref()
        .expect("the denial should carry an error");
    assert_eq!(error.code, "forbidden");
    assert!(error.message.contains(expected_message), "{error:?}");
    assert!(
        !mez_agent::outcome::runtime_action_result_is_feedback_candidate(result),
        "a project-trust denial must not become a model retry target"
    );
    assert!(
        service.running_shell_transactions_for_tests().is_empty(),
        "a project-trust denial must not open a shell transaction"
    );
}

/// Writes one stale-schema trusted record and installs it as live trust.
fn install_stale_schema_trusted_record(
    service: &mut RuntimeSessionService,
    trust_path: &Path,
    project_root: &Path,
) {
    ProjectTrustStore::update_file(trust_path, |store| {
        store.insert_record_for_tests(crate::security::project::ProjectTrustRecord {
            project_root: project_root.to_path_buf(),
            state: TrustDecision::Trusted,
            git_marker_path: None,
            trusted_at_unix_seconds: 1,
            decided_by_client_id: None,
            trust_policy_version: 1,
            configuration_schema_version: (crate::config::CURRENT_CONFIG_SCHEMA_VERSION - 1) as u32,
            vcs_remote: None,
        });
        Ok(())
    })
    .unwrap();
    let snapshot = ProjectTrustStore::load_snapshot_from_file(trust_path).unwrap();
    service.set_project_trust_store(snapshot.store, Some(trust_path.to_path_buf()));
}

/// Verifies a policy-only shell dispatch cannot run with withheld authority.
///
/// `policy-only` applies no operating-system confinement, so the implicit
/// project-authority decision must still deny admission instead of dispatching
/// with the withheld default authority.
#[test]
fn policy_only_shell_dispatch_denies_withheld_implicit_authority() {
    let root = temp_root("runtime-implicit-authority-policy-only-shell");
    let project_root = root.join("project");
    let rejected_root = project_root.join("vendor/rejected");
    let working_directory = rejected_root.join("src");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(rejected_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let (mut service, turn_id, _) = admission_action_execution_service(
        "implicit-authority-policy-only",
        admission_shell_payload("env"),
    );
    configure_policy_only_permissions_without_scopes(&mut service);
    install_nested_rejection(&mut service, &project_root, &rejected_root);
    service.set_pane_environment_signature_for_tests(
        "%1",
        path_resolution_environment(&working_directory),
    );
    service.set_pane_current_working_directory("%1".to_string(), working_directory);

    dispatch_retained_action_and_assert_trust_denial(
        &mut service,
        &turn_id,
        "shell_command",
        "implicit project authority",
    );

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies native shell mode cannot dispatch with withheld authority.
///
/// Native mode skips the Bubblewrap path-resolution admission, so the denial
/// must be decided before any backend-specific work.
#[test]
fn native_shell_mode_dispatch_denies_withheld_implicit_authority() {
    let root = temp_root("runtime-implicit-authority-native-shell");
    let project_root = root.join("project");
    let rejected_root = project_root.join("vendor/rejected");
    let working_directory = rejected_root.join("src");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(rejected_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let (mut service, turn_id, _) = admission_action_execution_service_at(
        "implicit-authority-native-shell",
        admission_shell_payload("env"),
        Some(&working_directory),
        None,
    );
    configure_trusted_project_bubblewrap(&mut service);
    service.set_agent_native_shell_mode_for_tests("%1");
    install_nested_rejection(&mut service, &project_root, &rejected_root);
    service
        .set_pane_environment_signature_for_tests("%1", path_resolution_environment(&project_root));
    service.set_pane_current_working_directory("%1".to_string(), project_root);

    dispatch_retained_action_and_assert_trust_denial(
        &mut service,
        &turn_id,
        "shell_command",
        "implicit project authority",
    );

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// A required but missing Bubblewrap executable cannot turn an otherwise
/// allowed native command into a host execution or produce its payload file.
#[cfg(target_os = "linux")]
#[test]
fn native_shell_required_missing_backend_fails_closed() {
    let generated = std::env::current_dir().unwrap().join("target");
    fs::create_dir_all(&generated).unwrap();
    let root = generated.join(format!(
        "native-required-missing-backend-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let mut service = test_runtime_service();
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process_with_launch_context(Some("cat"), Some(&root), None)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_agent_native_shell_mode_for_tests("%1");
    let permissions = crate::runtime::config::runtime_configured_permissions_from_config(
        &serde_json::json!({"permissions": {
            "sandbox": "bubblewrap", "read_scopes": [&root], "write_scopes": [&root],
            "bubblewrap": {"executable": root.join("no-bwrap"), "unavailable": "fail"}
        }}),
    )
    .unwrap();
    service
        .integration
        .replace_configured_permissions(permissions);
    service.permission_policy_mut().set_approval_bypass(true);
    let turn_id = service
        .start_agent_prompt_turn("%1", "test required sandbox unavailable")
        .unwrap()
        .turn_id;
    service.remove_pending_agent_provider_task(&turn_id);
    let action_id = "required-missing-backend";
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".into(),
            model: "test".into(),
            raw_text: "native shell".into(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "verify required sandbox admission".into(),
                actions: vec![mez_agent::AgentAction {
                    id: action_id.into(),
                    payload: admission_shell_payload("printf payload > must-not-exist"),
                }],
            }),
            provider_transcript_events: Vec::new(),
        },
    };
    let execution = service
        .execute_agent_turn_with_provider(
            &turn_id,
            &provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();
    let refused = if let Some(dispatch) = service
        .claim_native_shell_action(&turn_id, action_id)
        .unwrap()
    {
        let outcome = crate::runtime::execute_native_shell_dispatch(dispatch);
        let failure = outcome
            .result
            .as_ref()
            .expect_err("required sandbox may not run on host");
        let message = failure.message.clone();
        assert!(service.complete_native_shell_action(outcome).unwrap());
        message
    } else {
        let result = &execution.action_results[0];
        assert_eq!(result.status, ActionStatus::Failed, "{result:?}");
        result.error.as_ref().unwrap().message.clone()
    };
    assert!(
        refused.contains("native Bubblewrap capability probe could not start"),
        "{refused}"
    );
    assert!(refused.contains("No such file or directory"), "{refused}");
    assert!(service.pending_native_shell_actions().is_empty());
    assert!(service.running_shell_transactions_for_tests().is_empty());
    assert!(!root.join("must-not-exist").exists());
    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies an approved sandbox bypass cannot dispatch a patch with withheld
/// authority.
///
/// Host access executes local work outside the configured backend, so an
/// `apply_patch` admission must still deny the withheld implicit authority
/// instead of treating the bypass as permission to proceed.
#[test]
fn sandbox_bypass_dispatch_denies_withheld_implicit_authority_for_apply_patch() {
    let root = temp_root("runtime-implicit-authority-sandbox-bypass");
    let project_root = root.join("project");
    let rejected_root = project_root.join("vendor/rejected");
    let working_directory = rejected_root.join("src");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(rejected_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let (mut service, turn_id, _) = admission_action_execution_service(
        "implicit-authority-sandbox-bypass",
        admission_apply_patch_payload("admission.txt"),
    );
    configure_trusted_project_bubblewrap(&mut service);
    service.permission_policy_mut().approval_policy = ApprovalPolicy::HostAccess;
    install_nested_rejection(&mut service, &project_root, &rejected_root);
    service.set_pane_environment_signature_for_tests(
        "%1",
        path_resolution_environment(&working_directory),
    );
    service.set_pane_current_working_directory("%1".to_string(), working_directory);

    dispatch_retained_action_and_assert_trust_denial(
        &mut service,
        &turn_id,
        "apply_patch",
        "is withheld",
    );

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Exact fallback approval cannot turn dormant configured scopes into a trust
/// grant. Both shell and pane patch must fail without a payload and settle the
/// original fallback audit exactly once.
#[test]
fn exact_approved_fallback_denies_withheld_project_trust() {
    for patch in [false, true] {
        let root = temp_root("runtime-exact-fallback-trust");
        let project = root.join("project");
        let rejected = project.join("nested");
        fs::create_dir_all(rejected.join(".git")).unwrap();
        fs::create_dir(project.join(".git")).unwrap();
        let (payload, kind) = if patch {
            (
                admission_apply_patch_payload("must-not-exist"),
                "apply_patch",
            )
        } else {
            (admission_shell_payload("pwd"), "shell_command")
        };
        let store = AgentTranscriptStore::new(root.join("transcripts"));
        let (mut service, turn, action) = admission_action_execution_service_at(
            "exact-fallback-trust",
            payload,
            Some(&rejected),
            Some(store.clone()),
        );
        service.set_agent_shell_mode_override("%1", Some(crate::runtime::config::ShellMode::Pane));
        configure_path_resolution_bubblewrap(&mut service);
        install_nested_rejection(&mut service, &project, &rejected);
        service.set_pane_current_working_directory("%1", rejected.clone());
        service
            .set_pane_environment_signature_for_tests("%1", path_resolution_environment(&rejected));
        let conversation = service
            .agent_turn_ledger()
            .turn(&turn)
            .unwrap()
            .conversation_id
            .clone();
        let audit = root.join("audit.jsonl");
        service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
            enabled: true,
            path: audit.clone(),
            hash_chain: false,
            required: true,
        }));
        let primary = service
            .session()
            .clients()
            .iter()
            .find(|client| service.session().is_attached_primary(&client.id))
            .unwrap()
            .id
            .clone();
        assert!(
            service
                .offer_sandbox_fallback_approval(
                    "original-fallback",
                    &turn,
                    &action,
                    crate::runtime::RuntimeSandboxFallbackAudit {
                        backend: crate::runtime::SandboxBackend::Bubblewrap,
                        reason: "pre_payload_failure".into(),
                        proof: "fixture pre-payload refusal".into(),
                        partial_effect_warning: false,
                        approving_client_id: None,
                    },
                )
                .unwrap()
        );
        let id = service
            .blocked_approvals()
            .requests()
            .find(|request| request.action_kind == kind)
            .unwrap()
            .id
            .clone();
        let now = crate::runtime::current_unix_seconds();
        service
            .integration
            .blocked_approvals_mut()
            .decide_with_client_at(
                &id,
                mez_agent::permissions::ApprovalDecision::Approve,
                None,
                Some(primary.to_string()),
                now,
            )
            .unwrap();
        let approved = service.blocked_approvals().get(&id).unwrap().clone();
        service
            .resume_approved_blocked_agent_action(&id, &approved, &primary)
            .unwrap();
        assert_eq!(
            service.agent_turn_ledger().turn(&turn).unwrap().state,
            AgentTurnState::Failed
        );
        let rows = store.inspect(&conversation).unwrap();
        assert!(
            rows.iter().any(
                |row| row.role == mez_agent::transcript::TranscriptRole::Tool
                    && row.content.contains("forbidden")
                    && row.content.contains("is withheld")
            ),
            "{rows:?}"
        );
        assert!(service.running_shell_transactions_for_tests().is_empty());
        assert!(service.pending_native_shell_actions().is_empty());
        assert!(!service.sandbox_bypass_active_for_action(&turn, &action));
        assert!(!rejected.join("must-not-exist").exists());
        let records = fs::read_to_string(audit).unwrap();
        let fallback = records
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|record| record["action"] == "sandbox_fallback_result")
            .collect::<Vec<_>>();
        assert_eq!(fallback.len(), 1);
        assert_eq!(
            fallback[0]["approval_state"],
            "approved_exact_sandbox_bypass"
        );
        assert_eq!(fallback[0]["outcome"], "failed");
        service.terminate_all_pane_processes().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}

/// Verifies a pending nested decision blocks shell dispatch as a denial.
#[test]
fn pending_nested_decision_denies_shell_dispatch_without_payload() {
    let root = temp_root("runtime-pending-decision-shell-dispatch");
    let project_root = root.join("project");
    let nested_root = project_root.join("vendor/nested");
    let working_directory = nested_root.join("src");
    let trust_path = root.join("project-trust.sqlite");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(nested_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let (mut service, turn_id, _) = admission_action_execution_service(
        "pending-decision-shell",
        admission_shell_payload("env"),
    );
    configure_trusted_project_bubblewrap(&mut service);
    install_nested_pending_decision(&mut service, &trust_path, &project_root, &nested_root);
    service.set_pane_environment_signature_for_tests(
        "%1",
        path_resolution_environment(&working_directory),
    );
    service.set_pane_current_working_directory("%1".to_string(), working_directory);
    assert_eq!(
        service.primary_path_scope_status("%1").provenance,
        "project-trust-pending"
    );

    dispatch_retained_action_and_assert_trust_denial(
        &mut service,
        &turn_id,
        "shell_command",
        "the deepest stored project-trust decision is pending",
    );

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a pending nested decision blocks `apply_patch` as a denial too.
///
/// A pending decision must classify identically for both shell-backed action
/// types so `apply_patch` cannot treat it as a correctable self-correction
/// target while `shell_command` blocks.
#[test]
fn pending_nested_decision_denies_apply_patch_dispatch_without_payload() {
    let root = temp_root("runtime-pending-decision-patch-dispatch");
    let project_root = root.join("project");
    let nested_root = project_root.join("vendor/nested");
    let working_directory = nested_root.join("src");
    let trust_path = root.join("project-trust.sqlite");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(nested_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let (mut service, turn_id, _) = admission_action_execution_service(
        "pending-decision-patch",
        admission_apply_patch_payload("pending.txt"),
    );
    configure_trusted_project_bubblewrap(&mut service);
    install_nested_pending_decision(&mut service, &trust_path, &project_root, &nested_root);
    service.set_pane_environment_signature_for_tests(
        "%1",
        path_resolution_environment(&working_directory),
    );
    service.set_pane_current_working_directory("%1".to_string(), working_directory);

    dispatch_retained_action_and_assert_trust_denial(
        &mut service,
        &turn_id,
        "apply_patch",
        "the deepest stored project-trust decision is pending",
    );

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a stale-schema trusted record grants no implicit authority at
/// dispatch.
///
/// The stricter project lookup already refuses a record written under another
/// configuration schema, so dispatch must treat the same record as no decision
/// and refuse to run the action without authority.
#[test]
fn stale_schema_trusted_record_grants_no_implicit_authority_at_dispatch() {
    let root = temp_root("runtime-stale-schema-trusted-record");
    let project_root = root.join("project");
    let working_directory = project_root.join("src");
    let trust_path = root.join("project-trust.sqlite");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    fs::create_dir_all(&working_directory).unwrap();
    let (mut service, turn_id, _) = admission_action_execution_service(
        "stale-schema-trusted-record",
        admission_shell_payload("env"),
    );
    configure_trusted_project_bubblewrap(&mut service);
    install_stale_schema_trusted_record(&mut service, &trust_path, &project_root);
    service.set_pane_environment_signature_for_tests(
        "%1",
        path_resolution_environment(&working_directory),
    );
    service.set_pane_current_working_directory("%1".to_string(), working_directory);

    assert_eq!(
        service.primary_path_scope_status("%1").provenance,
        "none",
        "a stale-schema record must not grant trusted-project authority"
    );
    let execution = service
        .dispatch_stored_running_shell_actions(&turn_id)
        .unwrap()
        .expect("the retained action should resume dispatch");
    let result = execution.action_results.first().unwrap();
    let error = result.error.as_ref().expect("dispatch should fail closed");
    assert_eq!(error.code, "invalid_state");
    assert!(
        error
            .message
            .contains("filesystem authority is unavailable"),
        "{error:?}"
    );
    assert!(
        service.running_shell_transactions_for_tests().is_empty(),
        "no payload may be dispatched without implicit authority"
    );

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}
