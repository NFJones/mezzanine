//! Runtime tests for config hooks audit behavior.

use super::*;
use crate::runtime::run_external_shell_hook_command;

#[test]
fn oversized_hook_identifier_keeps_the_previously_activated_definitions() {
    let mut service = test_runtime_service();
    let layer = |key: &str| ConfigLayer {
        name: "primary".into(),
        path: None,
        format: ConfigFormat::Toml,
        scope: ConfigScope::Primary,
        trusted: true,
        text: format!("[hooks.\"{key}\"]\nevent='client_attach'\nprogram='/bin/true'\n"),
    };
    let limit = mez_config::document::MAX_HOOK_ID_BYTES;
    let exact = "é".repeat(limit / 2);
    service.replace_config_layers(vec![layer(&exact)]).unwrap();
    let mut direct = service.integration.hook_definitions()[0].clone();
    direct.validate().unwrap();
    direct.id.push('x');
    assert!(direct.validate().is_err());
    assert!(
        service
            .replace_config_layers(vec![layer(&direct.id)])
            .is_err()
    );
    assert_eq!(service.integration.hook_definitions()[0].id, exact);
    assert!(
        service
            .drain_program_hook_transition()
            .side_effects
            .is_empty()
    );
}

#[test]
fn async_hook_failure_diagnostic_accepts_budget_too_small_for_omission_record() {
    let mut service = test_runtime_service();
    service
        .control
        .replace_event_log(Some(crate::protocol::event::EventLog::new(16, 1).unwrap()));
    let transition = service
        .apply_hook_transition(crate::runtime::AsyncHookEvent::Failed {
            hook_id: "oversized".into(),
            error: "\n\"\\é".repeat(4096),
        })
        .unwrap();
    assert!(transition.applied);
    assert_eq!(service.event_log().unwrap().latest_event_id(), 0);
}

/// Verifies the external-shell compatibility runner drains large stdout and
/// stderr streams concurrently, retains bounded prefixes, and reports the
/// complete observed byte counts instead of blocking on full child pipes.
#[test]
fn external_shell_hook_drains_and_bounds_both_output_streams() {
    let hook = crate::integrations::hooks::HookDefinition {
        id: "external-large-output".to_string(),
        event: HookEvent::SessionDetach,
        invocation: crate::integrations::hooks::HookInvocation::FocusedShell {
            command: "i=0; while [ $i -lt 20000 ]; do printf '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'; printf 'fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210' >&2; i=$((i + 1)); done".to_string(),
        },
        enabled: true,
        required: false,
        agent_hook: true,
        matcher_groups: Vec::new(),
        timeout_ms: Some(5_000),
        on_failure: None,
    };
    let plan = crate::integrations::hooks::plan_hook(&hook)
        .unwrap()
        .unwrap();

    let output = run_external_shell_hook_command(Path::new("/bin/sh"), &plan).unwrap();

    assert_eq!(output.exit_code, Some(0));
    assert_eq!(output.stdout.len(), 1024 * 1024);
    assert_eq!(output.stderr.len(), 1024 * 1024);
    assert_eq!(output.stdout_bytes, 1_280_000);
    assert_eq!(output.stderr_bytes, 1_280_000);
    assert!(output.stdout_truncated);
    assert!(output.stderr_truncated);
}

/// Verifies runtime applies configured lifecycle hooks.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn runtime_applies_configured_lifecycle_hooks() {
    let root = temp_root("configured-hooks");
    let payload_path = root.join("attach-payload.json");
    let audit_path = root.join("audit.jsonl");
    let mut service = test_runtime_service();
    let report = service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: format!(
                "[audit]\nenabled=true\nrequired=true\npath={}\n\n[hooks.attach]\nevent = \"client_attach\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", \"cat > \\\"$1\\\"\", \"hook\", {}]\n\n[hooks.focused]\nevent = \"client_attach\"\ncommand = \"printf hook-from-config\"\nagent_hook = true\non_failure = \"warn\"\n",
                serde_json::to_string(&audit_path).unwrap(),
                serde_json::to_string(&payload_path).unwrap(),
            ),
        }])
        .unwrap();

    assert_eq!(report.hooks_configured, 2);
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();

    let payload = fs::read_to_string(&payload_path).unwrap();
    assert!(payload.contains(r#""client_id":"#), "{payload}");
    assert!(payload.contains(primary.as_str()), "{payload}");
    let hook_actions: Vec<_> = fs::read_to_string(&audit_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|entry| entry["metadata"]["hook_id"] == "attach")
        .map(|entry| entry["action"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        hook_actions,
        [
            "runtime_lifecycle_program_hook_start",
            "runtime_lifecycle_program_hook",
        ]
    );
    assert_eq!(service.focused_shell_hook_queue_len(), 1);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn required_disabled_audit_refuses_program_hook_admission() {
    for use_worker in [false, true] {
        let root = temp_root("required-disabled-hook-audit");
        let marker = root.join("hook-output");
        let audit_path = root.join("audit.jsonl");
        let mut service = test_runtime_service();
        if use_worker {
            service.use_hook_effect_adapter();
        }
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "primary".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: format!(
                    "[audit]\nenabled=false\nrequired=true\npath={}\n\n[hooks.attach]\nevent='client_attach'\nprogram='/bin/sh'\nargs=['-c', 'printf ran > \"$1\"', 'hook', {}]\n",
                    serde_json::to_string(&audit_path).unwrap(),
                    serde_json::to_string(&marker).unwrap(),
                ),
            }])
            .unwrap();

        let (plan, error) = service
            .run_configured_completed_hooks_with_audit_disposition(HookEvent::ClientAttach, "{}")
            .unwrap()
            .expect("the configured hook must be refused before execution");
        assert_eq!(plan.hook_id, "attach");
        assert_eq!(error.kind(), crate::error::MezErrorKind::Forbidden);
        assert!(
            service
                .drain_program_hook_transition()
                .side_effects
                .is_empty(),
            "refused start audit must not delegate work to the hook worker"
        );
        assert!(!marker.exists(), "the refused hook must not run inline");
        assert!(
            !audit_path.exists(),
            "refusal must not write a start record"
        );
        fs::remove_dir_all(root).unwrap();
    }
}

/// Verifies runtime config parses hook matcher groups.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn runtime_config_parses_hook_matcher_groups() {
    let mut service = test_runtime_service();
    let report = service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[hooks.prompt]\nevent = \"user_prompt_submit\"\nprogram = \"/bin/echo\"\n[hooks.prompt.match.pane_id]\nprefix = \"pane-\"\n[[hooks.prompt.matches]]\npath = \"agent_id\"\nequals = \"agent-1\"\n".to_string(),
        }])
        .unwrap();

    let matching = crate::integrations::hooks::plan_event(
        service.integration.hook_definitions(),
        HookEvent::UserPromptSubmit,
        r#"{"pane_id":"pane-2"}"#,
    )
    .unwrap();
    let fallback = crate::integrations::hooks::plan_event(
        service.integration.hook_definitions(),
        HookEvent::UserPromptSubmit,
        r#"{"agent_id":"agent-1"}"#,
    )
    .unwrap();
    let filtered = crate::integrations::hooks::plan_event(
        service.integration.hook_definitions(),
        HookEvent::UserPromptSubmit,
        r#"{"pane_id":"other","agent_id":"agent-2"}"#,
    )
    .unwrap();

    assert_eq!(report.hooks_configured, 1);
    assert_eq!(
        service.integration.hook_definitions()[0]
            .matcher_groups
            .len(),
        2
    );
    assert_eq!(matching.plans.len(), 1);
    assert_eq!(fallback.plans.len(), 1);
    assert!(filtered.plans.is_empty());
}

/// Verifies an adapter-owned blocking pre-shell program hook is queued for
/// async execution and its successful completion authorizes the guarded phase.
///
/// The serialized runtime must return a pending decision without spawning the
/// child itself. Applying the typed worker completion clears pending ownership
/// and prevents the same hook from being dispatched a second time.
#[test]
fn runtime_async_program_hook_completion_resumes_pre_shell_pipeline() {
    let mut service = test_runtime_service();
    service.use_hook_effect_adapter();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[hooks.guard]\nevent = \"pre_shell_command\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", \"true\"]\non_failure = \"block\"\n"
                .to_string(),
        }])
        .unwrap();
    let continuation = crate::runtime::PendingFocusedShellHookContinuation {
        turn_id: "turn-hook".to_string(),
        action_id: "action-hook".to_string(),
        phase_command_sha256: "phase-digest".to_string(),
    };

    let decision = service
        .run_configured_pre_action_hooks_with_continuation(
            HookEvent::PreShellCommand,
            r#"{"command":"printf guarded"}"#,
            Some(continuation.clone()),
        )
        .unwrap();

    assert_eq!(
        decision,
        crate::runtime::RuntimeHookPipelineDecision::Pending
    );
    assert_eq!(
        service
            .integration
            .pending_program_hook_continuations()
            .len(),
        1
    );
    let mut effects = service.drain_program_hook_transition().side_effects;
    assert_eq!(effects.len(), 1);
    let RuntimeSideEffect::RunProgramHook {
        plan,
        triggering_event_completed,
        continuation: pending,
    } = effects.pop().unwrap()
    else {
        panic!("blocking program hook should produce a hook-worker side effect");
    };
    assert!(!triggering_event_completed);
    let pending = pending.expect("blocking program hook should retain its continuation");
    let result = crate::integrations::hooks::HookExecutionResult {
        hook_id: plan.hook_id.clone(),
        event: plan.event,
        status: crate::integrations::hooks::HookExecutionStatus::Succeeded,
        exit_code: Some(0),
        stdout: String::new(),
        stderr: String::new(),
        stdout_bytes: 0,
        stderr_bytes: 0,
        stdout_truncated: false,
        stderr_truncated: false,
        failure: None,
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

    assert!(
        service
            .integration
            .pending_program_hook_continuations()
            .is_empty()
    );
    assert_eq!(
        service
            .run_configured_pre_action_hooks_with_continuation(
                HookEvent::PreShellCommand,
                r#"{"command":"printf guarded"}"#,
                Some(continuation),
            )
            .unwrap(),
        crate::runtime::RuntimeHookPipelineDecision::Continue
    );
    assert!(
        service
            .drain_program_hook_transition()
            .side_effects
            .is_empty()
    );
}

/// Verifies an adapter-owned blocking program hook never falls back to the
/// synchronous compatibility executor when its event lacks a continuation.
///
/// Unsupported continuation ownership must fail closed immediately rather
/// than spawn or wait for a subprocess while the serialized actor is held.
#[test]
fn runtime_adapter_rejects_blocking_program_hook_without_continuation() {
    let mut service = test_runtime_service();
    service.use_hook_effect_adapter();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[hooks.guard]\nevent = \"layout_load\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", \"sleep 30\"]\non_failure = \"block\"\n"
                .to_string(),
        }])
        .unwrap();

    let started = std::time::Instant::now();
    let error = service
        .run_configured_pre_action_hooks(HookEvent::LayoutLoad, r#"{"session_id":"test"}"#)
        .unwrap_err();

    assert!(started.elapsed() < std::time::Duration::from_millis(100));
    assert!(
        error
            .message()
            .contains("has no async continuation for event layout_load"),
        "{error}"
    );
    assert!(
        service
            .drain_program_hook_transition()
            .side_effects
            .is_empty()
    );
}

/// A deferred prompt with no blocking hook continuation must not start the
/// guard, regardless of whether the required audit writer is enabled.
#[test]
fn deferred_prompt_without_hook_continuation_does_not_audit_a_start() {
    use crate::error::MezErrorKind;

    for enabled in [true, false] {
        let root = temp_root("unissued-prompt-hook");
        let audit_path = root.join("audit.jsonl");
        let marker = root.join("guard-ran");
        let mut service = test_runtime_service();
        let primary = service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        service.set_pane_current_working_directory("%1", root.clone());
        service.use_hook_effect_adapter();
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "primary".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: format!(
                    "[agents]\nshell_mode='pane'\n\n[audit]\nenabled={enabled}\nrequired=true\npath={}\n\n[hooks.guard]\nevent='user_prompt_submit'\nprogram='/bin/sh'\nargs=['-c', 'printf ran > \"$1\"', 'hook', {}]\non_failure='block'\n",
                    serde_json::to_string(&audit_path).unwrap(),
                    serde_json::to_string(&marker).unwrap(),
                ),
            }])
            .unwrap();

        let error = service
            .begin_agent_prompt_history_preparation(primary, "%1", "held at submit hook")
            .unwrap_err();
        let audit = match fs::read_to_string(&audit_path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => panic!("read fixture audit: {error}"),
        };
        let ran = marker.exists();
        fs::remove_dir_all(root).unwrap();
        if enabled {
            assert_eq!(error.kind(), MezErrorKind::InvalidState);
            assert!(
                error
                    .message()
                    .contains("has no async continuation for event user_prompt_submit")
            );
        } else {
            assert_eq!(error.kind(), MezErrorKind::Forbidden);
            assert_eq!(error.message(), "audit logging is required but disabled");
        }
        assert!(!ran);
        assert!(
            service
                .drain_program_hook_transition()
                .side_effects
                .is_empty()
        );
        assert!(service.take_pending_agent_history_preparations().is_empty());
        assert!(!service.agent_command_is_active("%1"));
        assert!(service.agent_turn_ledger().turns().is_empty());
        assert!(
            !audit.lines().any(|line| {
                let row: serde_json::Value = serde_json::from_str(line).unwrap();
                row["action"] == "runtime_lifecycle_program_hook_start"
                    && row["metadata"]["hook_id"] == "guard"
            }),
            "unissued guard recorded a start"
        );
    }
}

/// Verifies that runtime configuration can initialize the audit writer from
/// `[audit]` settings. The path is resolved under the configured Mezzanine
/// config root when relative, and subsequent auditable runtime actions write
/// JSONL records through the configured hash-chain and retention modes.
#[test]
fn runtime_applies_audit_log_from_config_layers() {
    let mut service = test_runtime_service();
    let root = temp_root("runtime-audit-config");
    let config_root = root.join("config");
    service.set_config_root(config_root.clone());
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[audit]\nenabled = true\npath = \"security/audit.jsonl\"\nformat = \"jsonl\"\nretention_days = 1\nhash_chain = true\nrequired = true\n".to_string(),
        }])
        .unwrap();
    let audit_path = config_root.join("security/audit.jsonl");
    assert_eq!(service.audit_log().unwrap().path(), audit_path.as_path());
    fs::create_dir_all(audit_path.parent().unwrap()).unwrap();
    fs::write(
        &audit_path,
        "{\"timestamp\":\"unix:1\",\"action\":\"old\"}\n",
    )
    .unwrap();

    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let output = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"audit-approval","method":"agent/shell/command","params":{"idempotency_key":"audit-approval","input":"/approval host-access"}}"#,
        &primary,
    );

    assert!(output.contains("changed=true"), "{output}");
    let audit = fs::read_to_string(&audit_path).unwrap();
    assert!(audit.contains(r#""event_type":"permission""#), "{audit}");
    assert!(audit.contains(r#""decision":"host-access""#), "{audit}");
    assert!(
        audit.contains(r#""authority_source":"primary-user""#),
        "{audit}"
    );
    assert!(audit.contains(r#""hash":"#), "{audit}");
    assert!(!audit.contains(r#""action":"old""#), "{audit}");
    let _ = fs::remove_dir_all(root);
}

/// Verifies the daemon boundary enables deferred audit writes before its first
/// append, so no record pays the non-deferred path's per-record `sync_all`,
/// full-file retention scan, and full-file hash rescan.
#[test]
fn runtime_daemon_enables_deferred_audit_writes_before_first_append() {
    let mut service = test_runtime_service();
    let root = temp_root("runtime-audit-deferral-before-first-append");
    let audit_path = root.join("audit.jsonl");
    service.set_config_root(root.clone());
    service.use_audit_effect_adapter();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[audit]\nenabled = true\npath = \"audit.jsonl\"\nrequired = true\n".to_string(),
        }])
        .unwrap();

    // The boundary flag is set before any append happens, so the first record
    // already avoids the non-deferred path's per-record cost.
    let audit_log = service
        .persistence
        .audit_log_mut()
        .expect("adapter path installs an audit log");
    assert!(
        audit_log.writes_are_deferred(),
        "the daemon boundary must defer audit writes before the first append"
    );
    assert!(!audit_path.exists());

    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let output = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"audit-deferral-first-append","method":"agent/shell/command","params":{"idempotency_key":"audit-deferral-first-append","input":"/approval full-access"}}"#,
        &primary,
    );
    assert!(output.contains("changed=true"), "{output}");
    assert!(
        !audit_path.exists(),
        "the first record is deferred to the effect adapter instead of written synchronously"
    );
    let transition = service.drain_audit_persistence_transition();
    assert!(
        transition
            .side_effects
            .iter()
            .any(|effect| matches!(effect, RuntimeSideEffect::PersistAuditLog { .. })),
        "the deferred record surfaces as a PersistAuditLog side effect"
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies that an adapter-owned runtime keeps audit persistence deferred
/// when a live configuration reload installs a replacement audit writer. The
/// ownership decision belongs to the actor boundary rather than the global
/// external-effect compatibility mode.
#[test]
fn runtime_preserves_audit_adapter_ownership_across_config_reload() {
    let mut service = test_runtime_service();
    let root = temp_root("runtime-audit-adapter-reload");
    let audit_path = root.join("audit.jsonl");
    service.set_config_root(root.clone());
    service.use_audit_effect_adapter();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[audit]\nenabled = true\npath = \"audit.jsonl\"\nrequired = true\n".to_string(),
        }])
        .unwrap();

    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let output = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"audit-adapter-reload","method":"agent/shell/command","params":{"idempotency_key":"audit-adapter-reload","input":"/approval full-access"}}"#,
        &primary,
    );

    assert!(output.contains("changed=true"), "{output}");
    assert!(!audit_path.exists());
    let transition = service.drain_audit_persistence_transition();
    assert_eq!(transition.side_effects.len(), 1);
    assert!(matches!(
        &transition.side_effects[0],
        RuntimeSideEffect::PersistAuditLog { path, .. } if path == &audit_path
    ));
    let _ = fs::remove_dir_all(root);
}

/// Verifies that invalid audit retention configuration fails before replacing
/// the runtime audit writer. A zero-day retention window would immediately
/// discard useful audit history, so the config layer is rejected instead of
/// silently enabling destructive pruning.
#[test]
fn runtime_rejects_invalid_audit_retention_days() {
    let mut service = test_runtime_service();
    let error = service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[audit]\nenabled = true\nretention_days = 0\n".to_string(),
        }])
        .unwrap_err();

    assert!(error.message().contains("audit.retention_days"), "{error}");
    assert!(service.audit_log().is_none());
}
