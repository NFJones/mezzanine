//! Native basic-action admission for executable hooks and MCP preparation.
//!
//! These fixtures drive production preparation/admission without optional
//! tracing utilities. Queue and registry evidence is separate from filesystem
//! dispatch qualification, which remains a dependent issue.

use super::*;

/// Native preparation retains configured stdio metadata without starting it;
/// explicit discovery still returns its independently admitted startup plan.
#[test]
fn native_provider_preparation_does_not_start_stdio_mcp() {
    let mut service = test_runtime_service();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_agent_shell_mode_override("%1", Some(crate::runtime::config::ShellMode::Native));
    service
        .mcp_registry_mut()
        .add_server(mez_agent::mcp::McpServerConfig::stdio(
            "fixture",
            "Fixture",
            "/missing/absolute/mez-helper",
            Vec::new(),
        ))
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "inspect native preparation")
        .unwrap();
    let work = service
        .prepare_agent_provider_work(&started.turn_id)
        .unwrap();
    assert!(!work.allow_stdio);
    assert!(work.mcp_plans.is_empty());
    assert_eq!(work.attempted_mcp_servers, 0);
    assert_eq!(
        service.mcp_registry().list_servers()[0].status,
        mez_agent::mcp::McpServerStatus::Configured
    );
    let explicit = service.prepare_runtime_mcp_discovery_work().unwrap();
    assert!(explicit.allow_stdio);
    assert_eq!(explicit.mcp_plans.len(), 1);
}

/// Native preparation may retain direct HTTP discovery work without admitting
/// executable stdio startup; no synthetic callable schema is invented.
#[test]
fn native_provider_preparation_preserves_http_discovery() {
    let mut service = test_runtime_service();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_agent_shell_mode_override("%1", Some(crate::runtime::config::ShellMode::Native));
    service
        .mcp_registry_mut()
        .add_server(mez_agent::mcp::McpServerConfig::streamable_http(
            "http",
            "HTTP",
            "https://example.invalid/mcp",
        ))
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "inspect HTTP preparation")
        .unwrap();
    let work = service
        .prepare_agent_provider_work(&started.turn_id)
        .unwrap();
    assert!(!work.allow_stdio);
    assert_eq!(work.mcp_plans.len(), 1);
    assert!(matches!(
        work.mcp_plans[0].transport,
        mez_agent::mcp::McpStartupTransportPlan::StreamableHttp { .. }
    ));
}

/// The external worker independently rejects an incompatible stdio plan before
/// attempting even an absolute missing executable, rather than relying only
/// on the actor-side server filter to preserve the no-implicit-process rule.
#[tokio::test]
async fn native_preparation_worker_rejects_stdio_before_spawn() {
    let mut service = test_runtime_service();
    service
        .mcp_registry_mut()
        .add_server(mez_agent::mcp::McpServerConfig::stdio(
            "fixture",
            "Fixture",
            "/missing/absolute/mez-helper",
            Vec::new(),
        ))
        .unwrap();
    let mut work = service.prepare_runtime_mcp_discovery_work().unwrap();
    work.allow_stdio = false;
    let result = RuntimeSessionService::execute_agent_provider_preparation(work).await;
    assert_eq!(result.mcp.len(), 1);
    assert!(
        result.mcp[0]
            .result
            .as_ref()
            .err()
            .unwrap()
            .message()
            .contains("cannot start stdio")
    );
}

/// Required executable guards block native semantic admission even when their
/// failure policy says warn. Optional handlers are diagnosed without execution,
/// including completion handlers that must not erase already committed effects.
#[test]
fn native_hook_admission_blocks_required_and_never_queues_optional_handlers() {
    let mut service = test_runtime_service();
    service.use_hook_effect_adapter();
    service.replace_config_layers(vec![ConfigLayer {
        name: "primary".into(), path: None, format: ConfigFormat::Toml,
        scope: ConfigScope::Primary, trusted: true,
        text: "[hooks.required]\nevent = \"pre_shell_command\"\nprogram = \"/missing/absolute/guard\"\nrequired = true\non_failure = \"warn\"\n[hooks.optional]\nevent = \"permission_request\"\ncommand = \"printf optional\"\non_failure = \"warn\"\n[hooks.post]\nevent = \"post_shell_command\"\nprogram = \"/missing/absolute/post\"\n".into(),
    }]).unwrap();
    service.set_agent_shell_mode_override("%1", Some(crate::runtime::config::ShellMode::Native));
    let payload = r#"{"pane_id":"%1","action_type":"apply_patch"}"#;
    assert!(
        service
            .run_configured_pre_action_hooks(HookEvent::PreShellCommand, payload)
            .unwrap()
            .is_some()
    );
    assert!(
        service
            .run_configured_pre_action_hooks(HookEvent::PermissionRequest, payload)
            .unwrap()
            .is_none()
    );
    service
        .run_configured_completed_hooks(HookEvent::PostShellCommand, payload)
        .unwrap();
    assert!(
        service
            .drain_program_hook_transition()
            .side_effects
            .is_empty()
    );
    assert_eq!(service.focused_shell_hook_queue_len(), 0);
}

/// A permission proposal is not authority to run its hooks. Staged approval
/// publication must refuse unqualified guards, but need not block on observers.
#[test]
fn budget_permission_request_hooks_do_not_admit_unclaimed_work() {
    let optional = "[hooks.observe_shell]\nevent = 'permission_request'\ncommand = 'printf observer'\non_failure = 'warn'\n\
                    [hooks.observe_program]\nevent = 'permission_request'\nprogram = '/missing/observer'\non_failure = 'warn'\n";
    let required = "[hooks.guard]\nevent = 'permission_request'\nprogram = '/missing/guard'\nrequired = true\non_failure = 'warn'\n";
    let blocking = "[hooks.guard]\nevent = 'permission_request'\ncommand = 'printf guard'\non_failure = 'block'\n";
    let unmatched = "[hooks.other]\nevent = 'permission_decision'\nprogram = '/missing/other'\n";
    for (case, staged, hooks, denied) in [
        ("optional", true, optional, false),
        ("required", true, required, true),
        ("blocking", true, blocking, true),
        ("unmatched", true, unmatched, false),
        ("legacy optional", false, optional, false),
    ] {
        let mut service = test_runtime_service();
        service.use_hook_effect_adapter();
        service.set_agent_shell_mode_override("%1", Some(crate::runtime::config::ShellMode::Pane));
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "primary".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: hooks.into(),
            }])
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        let started = service
            .start_agent_prompt_turn("%1", "inspect approval")
            .unwrap();
        let turn = service
            .agent_turn_ledger()
            .turn(&started.turn_id)
            .unwrap()
            .clone();
        if staged {
            service.enable_runtime_budget_membership_for_tests();
        }
        let action = mez_agent::AgentAction {
            id: "permission-proposal".into(),
            payload: mez_agent::AgentActionPayload::ShellCommand {
                summary: "Inspect the environment".into(),
                command: "env".into(),
                interactive: false,
                stateful: false,
                timeout_ms: None,
            },
        };
        let result = mez_agent::ActionResult::blocked(&turn, &action, Vec::new(), "{}".into());
        let mut execution = mez_agent::AgentTurnExecution {
            request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
            response: mez_agent::ModelResponse {
                provider: "runtime-batch".into(),
                model: "test".into(),
                raw_text: "inspect environment".into(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "inspect environment".into(),
                    actions: vec![action],
                }),
                provider_transcript_events: Vec::new(),
            },
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: Default::default(),
            action_results: vec![result.clone()],
            final_turn: false,
            terminal_state: AgentTurnState::Blocked,
        };

        let refusals = service
            .apply_permission_request_hooks_for_execution(&turn, &mut execution)
            .unwrap();
        let offers = service.drain_program_hook_transition().side_effects;
        let expected_offers = usize::from(!staged);
        assert_eq!(offers.len(), expected_offers, "program hook offers: {case}");
        assert_eq!(
            service.focused_shell_hook_queue_len(),
            expected_offers,
            "focused shell queue: {case}"
        );
        assert_eq!(refusals, usize::from(denied), "{case}");
        if denied {
            let result = &execution.action_results[0];
            assert_eq!(result.status, ActionStatus::Denied, "{case}");
            assert_eq!(
                result.error.as_ref().unwrap().code,
                "hook_blocked",
                "{case}"
            );
            let diagnostic: serde_json::Value =
                serde_json::from_str(result.structured_content_json.as_deref().unwrap()).unwrap();
            assert_eq!(
                diagnostic["hook_blocked"]["failure_kind"], "PolicyDenied",
                "{case}"
            );
            assert_ne!(execution.terminal_state, AgentTurnState::Blocked, "{case}");
        } else {
            assert_eq!(execution.action_results[0], result, "{case}");
            assert_eq!(execution.terminal_state, AgentTurnState::Blocked, "{case}");
        }
        let approvals = service.queue_blocked_approvals_for_execution(&turn, &execution);
        if denied {
            assert_eq!(
                approvals.unwrap_err().message(),
                "blocked agent turn did not include blocked action results",
                "{case}"
            );
        } else {
            assert_eq!(approvals.unwrap().len(), 1, "{case}");
        }
        assert_eq!(
            service.blocked_approvals().pending().len(),
            usize::from(!denied),
            "{case}"
        );
    }
}

/// Terminal result reporting is not authority for a new executable observer.
#[tokio::test]
async fn budget_provider_terminal_report_does_not_offer_unclaimed_stop_hook() {
    for (staged, colliding_name, failure) in [
        (true, false, false),
        (true, true, false),
        (false, false, false),
        (true, false, true),
        (true, true, true),
        (false, false, true),
    ] {
        let mut service = test_runtime_service();
        service.use_hook_effect_adapter();
        service.set_agent_shell_mode_override("%1", Some(crate::runtime::config::ShellMode::Pane));
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        let started = service
            .start_agent_prompt_turn("%1", "inspect terminal reporting")
            .unwrap();
        service.remove_pending_agent_provider_task(&started.turn_id);
        let turn = service
            .agent_turn_ledger()
            .turn(&started.turn_id)
            .unwrap()
            .clone();
        let mut profile = service
            .agent_turn_model_profile(&turn.turn_id)
            .unwrap()
            .clone();
        if colliding_name {
            profile.provider = "turn_started".into();
        }
        // Install the start observer only after the turn has actually started.
        service.replace_config_layers(vec![ConfigLayer {
            name: "primary".into(), path: None, format: ConfigFormat::Toml,
            scope: ConfigScope::Primary, trusted: true,
            text: "[hooks.stop_observer]\nevent='agent_turn_stop'\nprogram='/missing/stop-observer'\n[hooks.stop_shell]\nevent='agent_turn_stop'\ncommand='printf observer'\n[hooks.start_observer]\nevent='agent_turn_start'\nprogram='/missing/start-observer'\n[hooks.start_shell]\nevent='agent_turn_start'\ncommand='printf observer'\n".into(),
        }]).unwrap();
        service.control.replace_event_log(Some(
            crate::protocol::event::EventLog::new(100, 8192).unwrap(),
        ));
        if staged {
            service.enable_runtime_budget_membership_for_tests();
        }
        if failure {
            service
                .fail_agent_turn_for_provider_error(
                    &turn,
                    &profile.provider,
                    &profile,
                    &MezError::invalid_state("offline provider failure"),
                )
                .unwrap();
        } else {
            let response = runtime_say_response(&turn.turn_id, "fixture complete", true);
            let action = &response.action_batch.as_ref().unwrap().actions[0];
            let result = mez_agent::ActionResult::succeeded(
                &turn,
                action,
                vec!["fixture complete".into()],
                None,
            );
            let execution = mez_agent::AgentTurnExecution {
                request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
                response,
                latest_response_usage: Default::default(),
                routing_token_usage_by_model: Default::default(),
                action_results: vec![result],
                final_turn: true,
                terminal_state: AgentTurnState::Completed,
            };
            let settled = service
                .apply_agent_provider_execution_async_for_tests(&turn, &profile, execution)
                .await
                .unwrap();
            assert_eq!(settled.terminal_state, AgentTurnState::Completed);
        }
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .unwrap()
                .state,
            if failure {
                AgentTurnState::Failed
            } else {
                AgentTurnState::Completed
            }
        );
        let records = service
            .control
            .event_log()
            .unwrap()
            .replay_for(&EventAudience::SessionView);
        let reported = records
            .iter()
            .filter(|event| event.kind == EventKind::AgentStatus)
            .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.payload).ok())
            .filter(|payload| {
                payload["agent_prompt_turn"] == turn.turn_id.as_str()
                    && payload["state"] == if failure { "failed" } else { "completed" }
                    && payload["provider"] == profile.provider.as_str()
                    && (!failure || payload["error"] == "provider_error")
            })
            .count();
        assert_eq!(
            reported, 1,
            "staged={staged}, colliding_name={colliding_name}, failure={failure}"
        );
        assert_eq!(
            service.drain_program_hook_transition().side_effects.len(),
            usize::from(!staged),
            "program hooks: staged={staged}, colliding_name={colliding_name}, failure={failure}"
        );
        assert_eq!(
            service.focused_shell_hook_queue_len(),
            usize::from(!staged),
            "focused-shell hooks: staged={staged}, colliding_name={colliding_name}, failure={failure}"
        );
    }
}

/// Legacy shell-shaped patch payloads still identify semantic ownership before
/// dispatch; prompt/start/stop handlers cannot become hidden process prerequisites.
#[test]
fn native_semantic_and_lifecycle_hooks_do_not_launch_or_queue() {
    let mut service = test_runtime_service();
    service.use_hook_effect_adapter();
    service.replace_config_layers(vec![ConfigLayer {
        name: "primary".into(), path: None, format: ConfigFormat::Toml,
        scope: ConfigScope::Primary, trusted: true,
        text: "[hooks.patch]\nevent = \"pre_shell_command\"\nprogram = \"/missing/guard\"\non_failure = \"block\"\n[hooks.prompt]\nevent = \"user_prompt_submit\"\nprogram = \"/missing/prompt\"\non_failure = \"warn\"\n[hooks.start]\nevent = \"agent_turn_start\"\ncommand = \"printf start\"\non_failure = \"warn\"\n[hooks.stop]\nevent = \"agent_turn_stop\"\nprogram = \"/missing/stop\"\n".into(),
    }]).unwrap();
    service.set_agent_shell_mode_override("%1", Some(crate::runtime::config::ShellMode::Native));
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let started = service
        .start_agent_prompt_turn("%1", "inspect semantic hooks")
        .unwrap();
    let turn = service
        .agent_turn_ledger()
        .turn(&started.turn_id)
        .unwrap()
        .clone();
    let action = mez_agent::AgentAction {
        id: "patch".into(),
        payload: mez_agent::AgentActionPayload::ApplyPatch {
            patch: "*** Begin Patch\n*** Add File: file\n+x\n*** End Patch".into(),
            strip: None,
        },
    };
    let payload = crate::runtime::runtime_pre_shell_hook_payload(
        &turn,
        &action,
        "generated inert patch phase",
    );
    assert!(
        service
            .run_configured_pre_action_hooks(HookEvent::PreShellCommand, &payload)
            .unwrap()
            .is_some()
    );
    let lifecycle = serde_json::json!({"turn_id": turn.turn_id}).to_string();
    assert!(
        service
            .run_configured_pre_action_hooks(HookEvent::AgentTurnStart, &lifecycle)
            .unwrap()
            .is_none()
    );
    service
        .run_configured_completed_hooks(HookEvent::AgentTurnStop, &lifecycle)
        .unwrap();
    assert!(
        service
            .drain_program_hook_transition()
            .side_effects
            .is_empty()
    );
    assert_eq!(service.focused_shell_hook_queue_len(), 0);
}
