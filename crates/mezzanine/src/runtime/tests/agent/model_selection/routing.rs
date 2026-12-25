//! Runtime tests for routed-worker model-selection workflows.
//!
//! These tests own the product integration between automatic model selection
//! and the routed child lifecycle, including worker creation, loop ownership,
//! cancellation, recovery, terminal handoff, and late-result idempotency.

use super::*;
use crate::runtime::RuntimeAgentCompactionTask;
use mez_agent::AutoSizingRoutingSelection;

mod cleanup;

/// A real routed native claim under the fixture's explicit ask/policy-only
/// policy must retain a synthetic terminal outcome before optional installation
/// fails. Debug proves no generic ordered RESULT is fabricated for a headerless
/// result; Verbose proves the shell-view raw body owner is retained.
/// No approval bypass, sandbox capability fabrication, command execution or
/// launch-count inference is used: only claim-derived delivery identity and
/// returned bytes are synthetic. This is not platform sandbox execution proof.
#[test]
fn runtime_routed_native_completion_retains_result_before_optional_install() {
    for level in [
        mez_agent::AgentLogLevel::Debug,
        mez_agent::AgentLogLevel::Verbose,
    ] {
        let (mut service, _, worker_turn) =
            selected_routed_loop("/loop --limit 3 inspect retained native outcome");
        assert!(!service.permission_policy().approval_bypass());
        service
            .agent_shell_store_mut()
            .set_log_level(&worker_turn.pane_id, level)
            .unwrap();
        let action = mez_agent::AgentAction {
            id: "native-completion-owner".to_string(),
            payload: mez_agent::AgentActionPayload::ShellCommand {
                summary: "Inspect completion ownership".to_string(),
                command: "printf unexecuted-fixture".to_string(),
                interactive: false,
                stateful: false,
                timeout_ms: Some(5_000),
            },
        };
        let provider = RuntimeBatchProvider {
            response: mez_agent::ModelResponse {
                provider: "runtime-batch".to_string(),
                model: "test".to_string(),
                raw_text: "admit native completion fixture".to_string(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "retain completed native payload".to_string(),
                    actions: vec![action.clone()],
                }),
                provider_transcript_events: Vec::new(),
            },
        };
        service
            .execute_agent_turn_with_provider(
                &worker_turn.turn_id,
                &provider,
                runtime_model_profile("runtime-batch", "test"),
            )
            .unwrap();
        let dispatch = service
            .claim_native_shell_action(&worker_turn.turn_id, &action.id)
            .unwrap()
            .expect("ordinary policy must admit the exact native dispatch");
        assert!(
            !dispatch.capability_probe_only,
            "policy-only fixture has no fabricated probe result"
        );
        assert!(!service.permission_policy().approval_bypass());
        let execution = service
            .agent_turn_executions()
            .get(&worker_turn.turn_id)
            .unwrap()
            .clone();
        service
            .flush_ordered_provider_headers(&worker_turn.pane_id, &execution)
            .unwrap();
        let body = "F668_NATIVE_CLAIMED_EXACT_BODY\n";
        let outcome = crate::runtime::RuntimeNativeShellOutcome {
            turn_id: dispatch.turn_id.clone(),
            action_id: dispatch.action_id.clone(),
            marker: dispatch.marker.clone(),
            command: dispatch.request.transaction.command.clone(),
            started_at_unix_ms: dispatch.started_at_unix_ms,
            sandbox_capability: None,
            capability_probe_only: dispatch.capability_probe_only,
            launch_counts: None,
            direct_workload_cleanup_verified: false,
            worker_retirement: crate::runtime::RuntimeNativeWorkerRetirement::Unobserved,
            budget_worker_join: None,
            result: Ok(mez_agent::ShellExecutionOutput::new(
                Some(0),
                body.to_string(),
                String::new(),
                false,
                false,
            )),
        };
        service.hold_agent_presentation_installs_for_tests(true);
        let pending_before_completion =
            service.agent_provider_task_is_pending(&worker_turn.turn_id);
        assert!(
            pending_before_completion,
            "the routed loop pre-queues its next iteration before completion"
        );
        assert!(
            service
                .complete_native_shell_action(outcome.clone())
                .unwrap()
        );
        let publication_ready = |service: &crate::runtime::RuntimeSessionService| {
            service
                .completion_provider_queue_flags_for_tests(&worker_turn.turn_id)
                .iter()
                .find(|(name, _)| *name == "publication_ready")
                .map(|(_, ready)| *ready)
                .expect("publication readiness flag is exposed for tests")
        };
        let verbose_shell_view = matches!(level, mez_agent::AgentLogLevel::Verbose);
        if verbose_shell_view {
            // Verbose shell-view retains the exact raw native RESULT tuple from
            // the original projection (marker transaction, raw diagnostics).
            // Completion must hold that original owner rather than fabricate a
            // generic one, and it may only acknowledge an actual install.
            assert!(
                service.completion_publication_retry_needed_for_turn(&worker_turn.turn_id),
                "verbose shell-view must retain its raw native publication obligation"
            );
            let expected_pane = worker_turn.pane_id.clone();
            let expected_turn = worker_turn.turn_id.clone();
            let expected_conversation = worker_turn.conversation_id.clone();
            let expected_ordinal = execution
                .response
                .action_batch
                .as_ref()
                .and_then(|batch| {
                    batch
                        .actions
                        .iter()
                        .position(|candidate| candidate.id == action.id)
                })
                .expect("native action ordinal");
            let expected_group = service
                .presentation
                .agent_provider_log_orders
                .keys()
                .find(|(pane, turn, conversation, _)| {
                    pane == &expected_pane
                        && turn == &expected_turn
                        && conversation == &expected_conversation
                })
                .map(|(_, _, _, group)| group.clone())
                .expect("native provider log order");
            let expected_text = body.to_string();
            let retained_key = (
                expected_pane,
                expected_turn,
                expected_conversation,
                expected_group,
                expected_ordinal,
            );
            let queued_tuple = |service: &crate::runtime::RuntimeSessionService| {
                service
                    .presentation
                    .agent_queued_provider_results
                    .get(&retained_key)
                    .cloned()
                    .expect("verbose shell-view retains the independently expected raw RESULT")
            };
            let retained_tuple = queued_tuple(&service);
            let held_execution = service
                .agent_turn_executions()
                .get(&worker_turn.turn_id)
                .cloned()
                .expect("canonical execution is retained while held");
            let held_result = held_execution
                .action_results
                .iter()
                .find(|result| result.action_id == action.id)
                .cloned()
                .expect("canonical native result is retained while held");
            assert_eq!(held_result.status, ActionStatus::Succeeded);
            assert_eq!(held_result.content_text(), expected_text);
            // The complete retained source must match the independently expected
            // action, canonical result, exact text, original entry and marker
            // transaction, with the shell-view raw diagnostic mode enabled.
            assert_eq!(retained_tuple.0, action);
            assert_eq!(retained_tuple.1, held_result);
            assert_eq!(retained_tuple.2, expected_text);
            assert!(!retained_tuple.3.id.is_empty());
            assert_eq!(
                retained_tuple.4.as_deref(),
                Some(dispatch.marker.as_str()),
                "the original marker transaction owns the retained source"
            );
            assert!(
                retained_tuple.5,
                "verbose shell-view retains the raw diagnostic owner"
            );
            let structured: serde_json::Value = serde_json::from_str(
                held_result
                    .structured_content_json
                    .as_deref()
                    .expect("canonical native structured content"),
            )
            .expect("canonical native structured content is JSON");
            assert_eq!(
                structured
                    .pointer("/terminal_observation/marker")
                    .and_then(serde_json::Value::as_str),
                Some(dispatch.marker.as_str()),
                "the canonical structured payload carries the exact dispatch marker at its schema field"
            );
            assert_eq!(
                structured
                    .pointer("/terminal_observation/exit_code")
                    .and_then(serde_json::Value::as_i64),
                Some(0),
                "the canonical structured payload retains the exact exit code"
            );
            assert_eq!(
                structured
                    .pointer("/terminal_observation/combined_output_preview")
                    .and_then(serde_json::Value::as_str),
                Some(expected_text.as_str()),
                "the canonical structured payload retains the exact combined output"
            );
            assert!(
                service
                    .presentation
                    .agent_published_provider_results
                    .iter()
                    .all(|(key, _)| key.1 != worker_turn.turn_id),
                "nothing may be acknowledged while the install is held"
            );
            assert!(!publication_ready(&service));
            assert_eq!(service.retry_completion_publications(), 0);
            assert_eq!(service.retry_completion_publications(), 0);
            assert_eq!(
                queued_tuple(&service),
                retained_tuple,
                "the complete retained source is immutable across held retries"
            );
            assert_eq!(
                service
                    .agent_turn_executions()
                    .get(&worker_turn.turn_id)
                    .and_then(|execution| {
                        execution
                            .action_results
                            .iter()
                            .find(|result| result.action_id == action.id)
                            .cloned()
                    })
                    .expect("canonical result survives held retries"),
                held_result,
                "held publication retries must not mutate canonical custody"
            );
            let held_rows = service
                .agent_pane_screen(&worker_turn.pane_id)
                .unwrap()
                .normal_content_lines()
                .join("\n");
            assert_eq!(
                held_rows.matches(body.trim()).count(),
                0,
                "a held install cannot show the body"
            );
            service.hold_agent_presentation_installs_for_tests(false);
            assert_eq!(service.retry_completion_publications(), 1);
            assert_eq!(service.retry_completion_publications(), 0);
            assert!(publication_ready(&service));
            assert!(
                service
                    .presentation
                    .agent_queued_provider_results
                    .keys()
                    .all(|key| key.1 != worker_turn.turn_id),
                "the installed raw source leaves the queue"
            );
            assert!(
                service
                    .presentation
                    .agent_published_provider_results
                    .contains(&(retained_key.clone(), expected_text.clone())),
                "the exact raw owner is acknowledged once installed"
            );
            assert_eq!(
                service
                    .agent_turn_executions()
                    .get(&worker_turn.turn_id)
                    .and_then(|execution| {
                        execution
                            .action_results
                            .iter()
                            .find(|result| result.action_id == action.id)
                            .cloned()
                    })
                    .expect("canonical result survives release"),
                held_result,
                "publication must not mutate canonical custody"
            );
        } else {
            // Debug carries no shell-view raw owner, and a headerless result has
            // no generic ordered renderer, so completion must not fabricate an
            // ordered source, an acknowledgment or a retry obligation.
            assert!(
                !service.completion_publication_retry_needed_for_turn(&worker_turn.turn_id),
                "a headerless shell result must not create a phantom publication obligation"
            );
            assert!(
                service
                    .presentation
                    .agent_queued_provider_results
                    .keys()
                    .all(|key| key.1 != worker_turn.turn_id)
                    && service
                        .presentation
                        .agent_published_provider_results
                        .iter()
                        .all(|(key, _)| key.1 != worker_turn.turn_id),
                "no ordered RESULT source may be created or acknowledged for a headerless shell result"
            );
            assert!(publication_ready(&service));
            assert_eq!(service.retry_completion_publications(), 0);
            service.hold_agent_presentation_installs_for_tests(false);
            assert_eq!(service.retry_completion_publications(), 0);
        }
        // Measured operands: entry and exit both saw the same inherited pending
        // routed task, so completion must not change that observed membership.
        assert_eq!(
            service.agent_provider_task_is_pending(&worker_turn.turn_id),
            pending_before_completion,
            "native completion must not change an inherited routed continuation"
        );
        assert!(!service.complete_native_shell_action(outcome).unwrap());
        assert!(
            service
                .claim_native_shell_action(&worker_turn.turn_id, &action.id)
                .unwrap()
                .is_none()
        );
        let retained = service
            .agent_turn_executions()
            .get(&worker_turn.turn_id)
            .unwrap();
        let result = retained
            .action_results
            .iter()
            .find(|result| result.action_id == action.id)
            .unwrap();
        assert_eq!(result.status, ActionStatus::Succeeded);
        assert!(result.content_text().contains(body.trim()));
        assert!(
            result
                .structured_content_json
                .as_deref()
                .unwrap()
                .contains(&dispatch.marker)
        );
        assert!(service.agent_provider_task_is_pending(&worker_turn.turn_id));
        service.ensure_completion_admission_open().unwrap();
        let final_rows = service
            .agent_pane_screen(&worker_turn.pane_id)
            .unwrap()
            .normal_content_lines()
            .join("\n");
        assert_eq!(
            final_rows.matches(body.trim()).count(),
            usize::from(verbose_shell_view),
            "{level:?}: the raw shell-view owner shows one body, Debug shows none: {final_rows}"
        );
        service.terminate_all_pane_processes().unwrap();
    }
}

/// Builds a stable pane identity for routed primary-authority tests.
fn routed_path_resolution_environment(working_directory: &Path) -> mez_agent::EnvironmentSignature {
    mez_agent::EnvironmentSignature::new(
        "linux",
        "x86_64",
        None,
        "test-host",
        "test-user",
        None,
        "/bin/sh",
        mez_agent::ShellClassification::PosixSh,
        None,
        Some("/usr/bin:/bin".to_string()),
        working_directory.to_string_lossy(),
        None,
        true,
        None,
        Vec::new(),
    )
    .unwrap()
}

/// Starts a routed loop with one explicit worker startup mode.
fn selected_routed_loop_with_mode(
    command: &str,
    shell_mode: crate::runtime::config::ShellMode,
) -> (RuntimeSessionService, String, mez_agent::AgentTurnRecord) {
    selected_routed_loop_with_parent(command, shell_mode, false)
}

/// Selects a real routed worker with an optional actual native parent owner.
/// Existing processless-parent scenarios remain supported by the public APIs.
fn selected_routed_loop_with_parent(
    command: &str,
    shell_mode: crate::runtime::config::ShellMode,
    start_parent: bool,
) -> (RuntimeSessionService, String, mez_agent::AgentTurnRecord) {
    let mut service = test_runtime_service();
    service.set_agent_default_shell_mode(shell_mode);
    service
        .agent_scheduler_mut()
        .set_max_concurrent_agents(1)
        .unwrap();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    if start_parent {
        service.start_initial_pane_process(Some("cat")).unwrap();
    }
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .execute_agent_shell_loop_command("%1", command)
        .unwrap();
    let parent_turn_id = service
        .agent_loop_turns_for_tests()
        .iter()
        .find(|(_, loop_turn)| loop_turn.pane_id == "%1")
        .map(|(turn_id, _)| turn_id.clone())
        .expect("loop command should create a parent-owned work turn");
    let worker_profile = service
        .agent_turn_model_profile(&parent_turn_id)
        .expect("parent profile should exist")
        .clone();
    service
        .apply_routing_selected_transition(
            &AgentId::opaque("agent-%1").unwrap(),
            &parent_turn_id,
            AutoSizingRoutingSelection {
                selected_profile: worker_profile,
                selected_profile_name: "default".to_string(),
                routing_token_usage_by_model: std::collections::BTreeMap::new(),
                decision_summary: None,
                fallback: None,
            },
        )
        .unwrap();
    let worker_turn_id = service
        .routed_workflow_for_tests(&parent_turn_id)
        .and_then(|workflow| workflow.child_turn_id.clone())
        .expect("selected worker should own a work turn");
    let worker_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == worker_turn_id)
        .cloned()
        .expect("selected worker turn should exist");
    (service, parent_turn_id, worker_turn)
}

/// Starts a routed loop whose worker is immediately ready through native mode.
fn selected_routed_loop(
    command: &str,
) -> (RuntimeSessionService, String, mez_agent::AgentTurnRecord) {
    selected_routed_loop_with_mode(command, crate::runtime::config::ShellMode::Native)
}

/// Verifies a routed worker starts a fresh delegation tree at depth zero, so
/// routing from a depth-limited parent does not consume the worker's depth.
#[test]
fn runtime_routed_worker_starts_at_root_depth() {
    let (mut service, _parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 1 inspect routing depth");
    let lineage = service
        .subagent_lineage(&worker_turn.agent_id)
        .expect("routed worker should retain active lineage");

    assert_eq!(lineage.depth, 0);
    assert_eq!(lineage.root_agent_id, worker_turn.agent_id);
    assert!(
        service
            .agent_provider_request_control_for_turn(&worker_turn)
            .expect("provider control should capture the worker action schema")
            .0
            .unwrap()
            .contains(mez_agent::AllowedAction::SpawnAgent)
    );
}

/// Verifies concurrent routed workers spawned by independent parent panes can
/// share one subagent bucket without sharing bootstrap or readiness ownership.
///
/// The second worker exercises the existing-window split path that differs
/// from the first worker's new-window path. Both panes must retain independent
/// bounded bootstrap transactions before either provider is allowed to run.
#[test]
fn runtime_concurrent_routed_workers_share_bucket_with_independent_bootstraps() {
    let mut service = test_runtime_service();
    service
        .agent_scheduler_mut()
        .set_max_concurrent_agents(2)
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 40).unwrap(), 120)
        .unwrap();
    let second_parent_pane = service
        .session
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    service.session.select_pane(&primary, "%1").unwrap();
    for pane_id in ["%1", second_parent_pane.as_str()] {
        let mut screen = TerminalScreen::new(Size::new(40, 12).unwrap(), 20).unwrap();
        screen.feed(b"ready\n");
        service.set_pane_screen(pane_id.to_string(), screen);
        service
            .agent_shell_store_mut()
            .enter_or_resume(pane_id)
            .unwrap();
        service
            .execute_agent_shell_loop_command(pane_id, "/loop inspect shared routed startup")
            .unwrap();
    }

    let parent_turns = ["%1", second_parent_pane.as_str()].map(|pane_id| {
        service
            .agent_loop_turns_for_tests()
            .iter()
            .find(|(_, loop_turn)| loop_turn.pane_id == pane_id)
            .map(|(turn_id, _)| turn_id.clone())
            .expect("each parent pane should own a routed loop turn")
    });
    let mut worker_turns = Vec::new();
    for (pane_id, parent_turn_id) in ["%1", second_parent_pane.as_str()]
        .into_iter()
        .zip(parent_turns)
    {
        let worker_profile = service
            .agent_turn_model_profile(&parent_turn_id)
            .cloned()
            .expect("parent profile should exist");
        service
            .apply_routing_selected_transition(
                &AgentId::opaque(format!("agent-{pane_id}")).unwrap(),
                &parent_turn_id,
                AutoSizingRoutingSelection {
                    selected_profile: worker_profile,
                    selected_profile_name: "default".to_string(),
                    routing_token_usage_by_model: std::collections::BTreeMap::new(),
                    decision_summary: None,
                    fallback: None,
                },
            )
            .unwrap();
        let worker_turn_id = service
            .routed_workflow_for_tests(&parent_turn_id)
            .and_then(|workflow| workflow.child_turn_id.clone())
            .expect("routing selection should create a worker turn");
        worker_turns.push(
            service
                .agent_turn_ledger()
                .turns()
                .iter()
                .find(|turn| turn.turn_id == worker_turn_id)
                .cloned()
                .expect("worker turn should remain in the ledger"),
        );
    }

    let worker_windows = worker_turns
        .iter()
        .map(|turn| {
            service
                .find_pane_descriptor(&turn.pane_id)
                .expect("worker pane should remain in the layout")
                .window_id
        })
        .collect::<Vec<_>>();
    assert_eq!(worker_windows[0], worker_windows[1]);
    assert_ne!(worker_turns[0].pane_id, worker_turns[1].pane_id);
    for worker in &worker_turns {
        assert!(service.pane_bootstrap_is_pending_for_tests(&worker.pane_id));
        assert_eq!(
            service.runtime_agent_surface_startup_phase_for_tests(&worker.pane_id),
            Some("managed-admitting")
        );
        assert_eq!(worker.state, AgentTurnState::Queued);
        assert!(!service.agent_provider_task_is_pending(&worker.turn_id));
        assert!(
            service
                .running_shell_transactions_for_tests()
                .values()
                .all(|transaction| transaction.pane_id != worker.pane_id)
        );
    }

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies native routed-worker startup does not inherit pane readiness or
/// foreign-shell bootstrap requirements before provider dispatch.
#[test]
fn runtime_routed_worker_native_startup_skips_pane_readiness() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 3 use native routed startup");

    assert_eq!(
        service.runtime_agent_surface_startup_phase_for_tests(&worker_turn.pane_id),
        Some("ready")
    );
    assert_eq!(worker_turn.state, AgentTurnState::Running);
    assert!(service.agent_provider_task_is_pending(&worker_turn.turn_id));
    assert!(!service.pane_bootstrap_is_pending_for_tests(&worker_turn.pane_id));
    assert!(!service.pane_has_uncertified_foreign_shell_boundary(&worker_turn.pane_id));
    assert!(
        service
            .running_shell_transactions_for_tests()
            .values()
            .all(|transaction| transaction.pane_id != worker_turn.pane_id)
    );
    assert_eq!(
        service
            .routed_workflow_for_tests(&parent_turn_id)
            .map(|workflow| workflow.phase.clone()),
        Some(mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult)
    );

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies restart metadata retains only the durable routed parent and never
/// restores its managed worker as an ordinary session on the parent transcript.
#[test]
fn runtime_routed_worker_checkpoint_restores_only_parent() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 3 inspect routed restart isolation");
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-routed-worker-checkpoint"));
    service.set_agent_transcript_store(transcript_store.clone());
    let mezzanine_session_id = service.session().id.as_str().to_string();
    let parent_pane_id = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == parent_turn_id)
        .map(|turn| turn.pane_id.clone())
        .expect("routed parent turn should remain in the ledger");
    let parent_conversation_id = service
        .agent_shell_store()
        .get(&parent_pane_id)
        .map(|session| session.session_id.clone())
        .expect("routed parent should retain its conversation");

    service.checkpoint_agent_session_metadata().unwrap();

    let metadata = transcript_store
        .load_agent_session_metadata(&mezzanine_session_id)
        .unwrap();
    assert_eq!(metadata.len(), 1);
    assert_eq!(metadata[0].pane_id, parent_pane_id);
    assert_eq!(metadata[0].conversation_id, parent_conversation_id);
    assert_eq!(
        metadata[0].running_turn_id.as_deref(),
        Some(parent_turn_id.as_str())
    );
    assert_eq!(
        metadata[0].running_turn_kind.as_deref(),
        Some("routed-workflow")
    );
    assert_ne!(metadata[0].pane_id, worker_turn.pane_id);

    let mut restored = test_runtime_service();
    restored.session.id = service.session().id.clone();
    restored.set_agent_transcript_store(transcript_store);
    let restored_count = restored
        .restore_agent_sessions_from_transcript_store()
        .unwrap();

    assert_eq!(restored_count, 1);
    assert_eq!(
        restored
            .agent_shell_store()
            .get(&parent_pane_id)
            .map(|session| session.session_id.as_str()),
        Some(parent_conversation_id.as_str())
    );
    assert!(
        restored
            .agent_shell_store()
            .get(&worker_turn.pane_id)
            .is_none()
    );
    assert_eq!(
        restored
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == parent_turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Interrupted)
    );
}

/// Builds a completed routed work execution containing one successful patch.
fn routed_patch_execution(turn: &mez_agent::AgentTurnRecord) -> mez_agent::AgentTurnExecution {
    let patch_action = mez_agent::AgentAction {
        id: format!("patch-{}", turn.turn_id),

        payload: mez_agent::AgentActionPayload::ApplyPatch {
            patch: "*** Begin Patch\n*** End Patch".to_string(),
            strip: None,
        },
    };
    mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test routed patch iteration".to_string(),

                actions: vec![patch_action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![mez_agent::ActionResult::succeeded(
            turn,
            &patch_action,
            vec!["patch applied".to_string()],
            None,
        )],
        final_turn: true,
        terminal_state: AgentTurnState::Completed,
    }
}

/// Verifies a lineage-owned subagent applies routing to its existing turn.
///
/// The classifier result must preserve the turn and agent identities, replace
/// only the turn-local profile, queue ordinary provider redispatch, and ignore
/// a duplicate classifier result without creating a routed-worker workflow.
#[test]
fn runtime_subagent_routing_applies_selected_profile_in_place_once() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let prompt = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"in-place-routing","method":"agent/shell/command","params":{"idempotency_key":"in-place-routing","input":"route this child turn"}}"#,
        &primary,
    );
    assert!(prompt.contains(r#""state":"running""#), "{prompt}");
    service.set_subagent_lineage(
        "agent-%1",
        RuntimeSubagentLineage {
            parent_agent_id: "agent-root".to_string(),
            root_agent_id: "agent-root".to_string(),
            depth: 1,
            display_name: "Child".to_string(),
            terminal: false,
        },
    );
    service.remove_pending_agent_provider_task("turn-1");
    let selected_profile = ModelProfile {
        reasoning_profile: Some("high".to_string()),
        ..runtime_model_profile("runtime-batch", "routed-child-model")
    };
    let selection = AutoSizingRoutingSelection {
        selected_profile: selected_profile.clone(),
        selected_profile_name: "default".to_string(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        decision_summary: Some("high reasoning on routed-child-model".to_string()),
        fallback: None,
    };
    let child_agent = AgentId::opaque("agent-%1").unwrap();

    service
        .apply_routing_selected_transition(&child_agent, "turn-1", selection.clone())
        .unwrap();

    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .expect("routed child turn should remain in place");
    assert_eq!(turn.agent_id, "agent-%1");
    assert_eq!(turn.pane_id, "%1");
    assert_eq!(turn.state, AgentTurnState::Running);
    assert_eq!(
        service.agent_turn_model_profile("turn-1"),
        Some(&selected_profile)
    );
    assert!(service.agent_turn_routing_applied("turn-1"));
    assert!(service.agent_provider_task_is_pending("turn-1"));
    assert!(service.routed_workflow_for_tests("turn-1").is_none());
    assert!(
        service
            .runtime_auto_sizing_dispatch_for_turn(turn, &selected_profile)
            .unwrap()
            .is_none()
    );

    service.remove_pending_agent_provider_task("turn-1");
    service
        .apply_routing_selected_transition(&child_agent, "turn-1", selection)
        .unwrap();
    assert!(!service.agent_provider_task_is_pending("turn-1"));
    assert!(service.routed_workflow_for_tests("turn-1").is_none());
}

/// Verifies managed routed workers retain the normal subagent pane transcript.
///
/// Routing creates an idle child before queueing the real instruction. The
/// queued prompt, transient command status, and durable assistant output must
/// therefore be presented in the child pane and counted in its transcript
/// without changing the parent workflow state.
#[test]
fn runtime_routed_worker_presents_child_prompt_status_and_output() {
    let mut service = test_runtime_service();
    service.set_agent_default_shell_mode(crate::runtime::config::ShellMode::Native);
    service.set_agent_default_routing(true);
    service.set_agent_enabled_actions(mez_agent::AllowedActionSet::say_only());
    service
        .agent_scheduler_mut()
        .set_max_concurrent_agents(1)
        .unwrap();
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-routed-presentation"));
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let prompt = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"routed-presentation","method":"agent/shell/command","params":{"idempotency_key":"routed-presentation","input":"implement routed logging"}}"#,
        &primary,
    );
    assert!(prompt.contains(r#""state":"running""#), "{prompt}");
    let parent_profile = service
        .agent_turn_model_profile("turn-1")
        .expect("parent profile should exist")
        .clone();
    let selection = AutoSizingRoutingSelection {
        selected_profile: parent_profile,
        selected_profile_name: "default".to_string(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        decision_summary: Some("large/high".to_string()),
        fallback: None,
    };
    let parent_agent = AgentId::opaque("agent-%1").unwrap();

    service
        .apply_routing_selected_transition(&parent_agent, "turn-1", selection)
        .unwrap();

    assert_eq!(service.agent_scheduler().snapshot().waiting, 1);
    assert_eq!(service.agent_scheduler().snapshot().running, 1);
    assert_eq!(service.agent_scheduler().snapshot().active_capacity_used, 1);
    assert_eq!(service.agent_routing_override("%2"), Some(true));
    assert!(service.agent_auto_sizing_override("%2").is_some());
    let child_turn_id = service
        .routed_workflow_for_tests("turn-1")
        .and_then(|workflow| workflow.child_turn_id.as_deref())
        .expect("routed worker should own a child turn");
    assert!(service.agent_turn_routing_applied(child_turn_id));

    let child_prompt = service
        .pane_screen("%2")
        .expect("routed child screen should exist")
        .visible_lines()
        .join("\n");
    assert!(
        child_prompt.contains("parent> implement routed logging"),
        "{child_prompt}"
    );
    let child_conversation_id = service
        .agent_shell_store()
        .get("%2")
        .expect("routed child shell should exist")
        .session_id
        .clone();
    assert!(
        transcript_store
            .inspect_presentation(&child_conversation_id)
            .unwrap()
            .is_empty()
    );

    service
        .update_agent_shell_output_preview(
            "%2",
            crate::runtime::render::RuntimeAgentShellPreviewOwner {
                turn_id: child_turn_id.to_string(),
                action_id: "routed-shell".to_string(),
                marker: "routed-marker".to_string(),
            },
            1,
            &["running routed command".to_string()],
        )
        .unwrap();
    let child_status = service
        .pane_screen("%2")
        .unwrap()
        .visible_lines()
        .join("\n");
    assert!(
        child_status.contains("running routed command"),
        "{child_status}"
    );

    service
        .append_agent_assistant_text_to_terminal_buffer("%2", "routed worker output")
        .unwrap();
    let child_output = service
        .pane_screen("%2")
        .unwrap()
        .visible_lines()
        .join("\n");
    assert!(
        child_output.contains("mez> routed worker output"),
        "{child_output}"
    );
    let presentation = transcript_store
        .inspect_presentation(&child_conversation_id)
        .unwrap();
    assert!(presentation.is_empty(), "{presentation:#?}");
    assert!(
        transcript_store
            .saved_sessions()
            .unwrap()
            .iter()
            .all(|session| session.summary.conversation_id != child_conversation_id)
    );
    assert_ne!(child_conversation_id, "routed-turn-1-worker");
    transcript_store
        .append_presentation(&crate::storage::transcript::AgentPresentationEntry {
            presentation: None,
            conversation_id: child_conversation_id,
            sequence: 1,
            created_at_unix_seconds: 1,
            pane_id: "%2".to_string(),
            turn_id: None,
            terminal_width: 20,
            style_names: vec!["assistant".to_string()],
            display_lines: vec!["stale routed worker sentinel".to_string()],
            copy_lines: vec!["stale routed worker sentinel".to_string()],
            ansi_text: None,
            source_text: Some("stale routed worker sentinel".to_string()),
            source_content_type: Some(mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string()),
        })
        .unwrap();
    assert!(
        !service
            .rebuild_agent_presentation_after_resize("%2", Size::new(20, 4).unwrap())
            .unwrap()
    );
    let child_after_resize = service
        .pane_screen("%2")
        .expect("routed child screen should remain in place")
        .visible_lines()
        .join("\n");
    assert!(
        child_after_resize.contains("parent> implement routed logging"),
        "{child_after_resize}"
    );
    assert!(
        !child_after_resize.contains("stale routed worker sentinel"),
        "{child_after_resize}"
    );
    assert_eq!(
        service
            .routed_workflow_for_tests("turn-1")
            .expect("routed workflow should remain active")
            .phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult
    );
}

/// Verifies transcript persistence leaves a routed root transient while its
/// queued worker retains the catalog created at the child spawn boundary.
///
/// A routed worker starts at depth zero and is later rebound to an ephemeral
/// conversation, so durable child-contract validation must not reject it as a
/// persisted ordinary descendant before it can run.
#[test]
fn runtime_persisted_routed_worker_rebinding_preserves_spawn_catalog() {
    let mut service = test_runtime_service();
    let transcript_store = AgentTranscriptStore::new(temp_root("persisted-routed-worker-catalog"));
    service.set_agent_transcript_store(transcript_store);
    let parent_actions = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::ShellCommand,
        mez_agent::AllowedAction::SpawnAgent,
    ]);
    service.set_agent_enabled_actions(parent_actions);
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let prompt = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"routed-catalog","method":"agent/shell/command","params":{"idempotency_key":"routed-catalog","input":"implement catalog preservation"}}"#,
        &primary,
    );
    assert!(prompt.contains(r#""state":"running""#), "{prompt}");
    let expected = service
        .agent_shell_store()
        .get("%1")
        .and_then(|session| session.allowed_actions.clone())
        .expect("parent request should capture its frozen catalog");
    service.set_agent_enabled_actions(mez_agent::AllowedActionSet::say_only());
    let selection = AutoSizingRoutingSelection {
        selected_profile: service.agent_turn_model_profile("turn-1").unwrap().clone(),
        selected_profile_name: "default".to_string(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        decision_summary: None,
        fallback: None,
    };
    service
        .apply_routing_selected_transition(
            &AgentId::opaque("agent-%1").unwrap(),
            "turn-1",
            selection,
        )
        .unwrap();
    let child_turn = service
        .routed_workflow_for_tests("turn-1")
        .and_then(|workflow| workflow.child_turn_id.as_deref())
        .and_then(|turn_id| {
            service
                .agent_turn_ledger()
                .turns()
                .iter()
                .find(|turn| turn.turn_id == turn_id)
        })
        .cloned()
        .expect("routed worker turn should be queued");
    let child_catalog = service
        .agent_provider_request_control_for_turn(&child_turn)
        .unwrap()
        .0
        .expect("routed worker request should retain a catalog");

    assert_eq!(child_catalog, expected);
    assert_eq!(
        mez_agent::provider_neutral_schema_digest(&child_catalog),
        mez_agent::provider_neutral_schema_digest(&expected)
    );
    assert_eq!(
        service
            .agent_shell_store()
            .get("%2")
            .and_then(|session| session.allowed_actions.as_ref()),
        Some(&expected)
    );
    assert!(matches!(
        child_turn.state,
        AgentTurnState::Queued | AgentTurnState::Running
    ));
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies routed selection setup failure is contained after classification.
///
/// A missing active prompt deterministically fails before worker creation. The
/// runtime must retain one bounded main-model explanation, avoid child state,
/// and treat replay of the consumed classifier event as an idempotent no-op.
#[test]
fn runtime_routed_selection_setup_failure_recovers_once() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let prompt = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"routed-setup-failure","method":"agent/shell/command","params":{"idempotency_key":"routed-setup-failure","input":"implement this"}}"#,
        &primary,
    );
    assert!(prompt.contains(r#""state":"running""#), "{prompt}");
    let parent_profile = service
        .agent_turn_model_profile("turn-1")
        .expect("parent profile should exist")
        .clone();
    service
        .agent_turn_contexts_mut()
        .get_mut("turn-1")
        .expect("parent context should exist")
        .retain_blocks(|block| {
            block.source != ContextSourceKind::UserInstruction || block.label != "user prompt"
        })
        .expect("removing the test prompt should preserve context validity");
    let selection = AutoSizingRoutingSelection {
        selected_profile: parent_profile,
        selected_profile_name: "default".to_string(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        decision_summary: Some("large/high".to_string()),
        fallback: None,
    };
    let parent_agent = AgentId::opaque("agent-%1").unwrap();

    service
        .apply_routing_selected_transition(&parent_agent, "turn-1", selection.clone())
        .unwrap();

    let workflow = service
        .routed_workflow_for_tests("turn-1")
        .expect("setup failure should retain recovery state");
    assert_eq!(
        workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::ReadyForErrorExplanation
    );
    assert!(workflow.error_explanation_attempted);
    assert!(workflow.child_turn_id.is_none());
    assert_eq!(service.pending_agent_provider_tasks().len(), 1);
    assert!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .all(|turn| turn.parent_turn_id.as_deref() != Some("turn-1"))
    );
    let diagnostic_count = service
        .agent_turn_contexts()
        .get("turn-1")
        .expect("parent context should remain available")
        .blocks()
        .iter()
        .filter(|block| {
            block.label == "routed workflow failure"
                && block
                    .content
                    .contains("routed parent prompt is unavailable")
        })
        .count();
    assert_eq!(diagnostic_count, 1);

    service
        .apply_routing_selected_transition(&parent_agent, "turn-1", selection)
        .unwrap();
    assert_eq!(service.pending_agent_provider_tasks().len(), 1);
    let replay_diagnostic_count = service
        .agent_turn_contexts()
        .get("turn-1")
        .expect("parent context should remain available")
        .blocks()
        .iter()
        .filter(|block| {
            block.label == "routed workflow failure"
                && block
                    .content
                    .contains("routed parent prompt is unavailable")
        })
        .count();
    assert_eq!(replay_diagnostic_count, 1);
}

/// Verifies post-spawn routed setup failure removes the unregistered worker.
///
/// A successful idle spawn acquires a pane, shell session, and subagent
/// authority before routed turn registration. Failure at that boundary must
/// tear those resources down directly instead of relying on child-turn lookup.
#[test]
fn runtime_routed_selection_post_spawn_failure_removes_worker() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let prompt = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"routed-post-spawn-failure","method":"agent/shell/command","params":{"idempotency_key":"routed-post-spawn-failure","input":"implement this"}}"#,
        &primary,
    );
    assert!(prompt.contains(r#""state":"running""#), "{prompt}");
    let parent_profile = service
        .agent_turn_model_profile("turn-1")
        .expect("parent profile should exist")
        .clone();
    service.fail_next_routed_worker_after_spawn_for_tests();
    let selection = AutoSizingRoutingSelection {
        selected_profile: parent_profile,
        selected_profile_name: "default".to_string(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        decision_summary: Some("large/high".to_string()),
        fallback: None,
    };
    let parent_agent = AgentId::opaque("agent-%1").unwrap();

    service
        .apply_routing_selected_transition(&parent_agent, "turn-1", selection)
        .unwrap();

    assert!(service.agent_shell_store().get("%2").is_none());
    assert!(service.find_pane_descriptor("%2").is_none());
    assert!(!service.has_subagent_authority_state("agent-%2"));
    assert!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .all(|turn| turn.parent_turn_id.as_deref() != Some("turn-1"))
    );
    let workflow = service
        .routed_workflow_for_tests("turn-1")
        .expect("setup failure should retain recovery state");
    assert_eq!(
        workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::ReadyForErrorExplanation
    );
    assert!(
        workflow
            .diagnostic
            .as_deref()
            .is_some_and(|value| value.contains("post-spawn setup failure"))
    );
}

/// Verifies a trace failure after child scheduler publication cannot orphan the
/// routed worker because workflow and reverse ownership are committed before
/// best-effort observability runs.
#[test]
fn runtime_routed_selection_keeps_enqueued_child_owned_after_trace_failure() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let prompt = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"routed-enqueue-trace-failure","method":"agent/shell/command","params":{"idempotency_key":"routed-enqueue-trace-failure","input":"implement this"}}"#,
        &primary,
    );
    assert!(prompt.contains(r#""state":"running""#), "{prompt}");
    let parent_profile = service
        .agent_turn_model_profile("turn-1")
        .expect("parent profile should exist")
        .clone();
    service.fail_next_routed_child_enqueue_trace_for_tests();

    service
        .apply_routing_selected_transition(
            &AgentId::opaque("agent-%1").unwrap(),
            "turn-1",
            AutoSizingRoutingSelection {
                selected_profile: parent_profile,
                selected_profile_name: "default".to_string(),
                routing_token_usage_by_model: std::collections::BTreeMap::new(),
                decision_summary: None,
                fallback: None,
            },
        )
        .unwrap();

    let child_turn_id = service
        .routed_workflow_for_tests("turn-1")
        .and_then(|workflow| workflow.child_turn_id.clone())
        .expect("enqueued child should remain owned after trace failure");
    assert_eq!(
        service
            .routed_parent_turn_id_for_child(&child_turn_id)
            .as_deref(),
        Some("turn-1")
    );
    assert!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .any(|turn| turn.turn_id == child_turn_id
                && turn.parent_turn_id.as_deref() == Some("turn-1"))
    );
}

/// Verifies routed `/loop` work transfers from the classifier turn to the
/// selected worker so patch accounting and later settlement remain attached to
/// one logical loop.
#[test]
fn runtime_routed_loop_transfers_work_turn_ownership_to_selected_worker() {
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .execute_agent_shell_loop_command("%1", "/loop implement routed ownership")
        .unwrap();

    let (parent_turn_id, parent_loop_turn) = service
        .agent_loop_turns_for_tests()
        .iter()
        .find(|(_, loop_turn)| loop_turn.pane_id == "%1")
        .map(|(turn_id, loop_turn)| (turn_id.clone(), loop_turn.clone()))
        .expect("loop command should create a parent-owned work turn");
    let parent_profile = service
        .agent_turn_model_profile(&parent_turn_id)
        .expect("parent profile should exist")
        .clone();
    let selection = AutoSizingRoutingSelection {
        selected_profile: parent_profile.clone(),
        selected_profile_name: "default".to_string(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        decision_summary: None,
        fallback: None,
    };
    let parent_agent = AgentId::opaque("agent-%1").unwrap();

    service
        .apply_routing_selected_transition(&parent_agent, &parent_turn_id, selection)
        .unwrap();

    let (child_turn_id, child_loop_turn) = service
        .agent_loop_turns_for_tests()
        .iter()
        .find(|(_, loop_turn)| loop_turn.pane_id == "%2")
        .map(|(turn_id, loop_turn)| (turn_id.clone(), loop_turn.clone()))
        .expect("selected worker should own the loop work turn");
    assert_ne!(child_turn_id, parent_turn_id);
    assert_eq!(child_loop_turn.loop_id, parent_loop_turn.loop_id);
    assert_eq!(child_loop_turn.iteration, parent_loop_turn.iteration);
    assert!(service.agent_loop_turn(&parent_turn_id).is_none());

    let state = service
        .agent_loop_state("%2")
        .expect("selected worker should index the logical loop");
    assert_eq!(state.execution_pane_id, "%2");
    assert_eq!(
        state.routed_parent_turn_id.as_deref(),
        Some(parent_turn_id.as_str())
    );
    assert_eq!(state.routed_worker_profile.as_ref(), Some(&parent_profile));
    // The routed child is a source copy with its own canonical incarnation,
    // not the parent's live replay owner under different request metadata.
    let parent = service.agent_turn_ledger().turn(&parent_turn_id).unwrap();
    let child = service.agent_turn_ledger().turn(&child_turn_id).unwrap();
    assert_ne!(parent.conversation_id, child.conversation_id);
    let parent_context = &service.agent_turn_contexts()[&parent_turn_id];
    let child_context = &service.agent_turn_contexts()[&child_turn_id];
    let original = parent_context
        .chronology()
        .iter()
        .find(|event| {
            event.block().source == ContextSourceKind::UserInstruction
                && event.block().label == "user prompt"
        })
        .unwrap();
    let copied = child_context
        .chronology()
        .iter()
        .find(|event| event.record().occurrence_id() == original.record().occurrence_id())
        .unwrap();
    assert_eq!(copied, original);
    assert!(
        mez_agent::ReplayEpochContext::from_owned_context(
            mez_agent::ReplayConversationId::new(&child.conversation_id).unwrap(),
            child_context.clone(),
        )
        .is_ok()
    );
    assert!(
        mez_agent::ReplayEpochContext::from_owned_context(
            mez_agent::ReplayConversationId::new(&parent.conversation_id).unwrap(),
            child_context.clone(),
        )
        .is_err()
    );
}

/// Verifies a routed `/loop` continues when a worker applies a patch before a
/// later provider continuation completes without another patch action.
///
/// The active execution is replaced for each provider response. Retaining the
/// patch fact on the loop controller prevents the terminal response from
/// incorrectly classifying the iteration as patch-free.
#[test]
fn runtime_routed_loop_retains_patch_work_across_provider_continuations() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 3 retain routed patch evidence");
    let worker_profile = service
        .agent_turn_model_profile(&worker_turn.turn_id)
        .expect("routed worker profile should exist")
        .clone();

    let mut patch_execution = routed_patch_execution(&worker_turn);
    patch_execution.final_turn = false;
    patch_execution.terminal_state = AgentTurnState::Running;
    service
        .apply_agent_provider_execution(
            &worker_turn,
            &worker_profile,
            "runtime-batch",
            patch_execution,
        )
        .unwrap();

    let completion_batch =
        runtime_complete_batch_for(worker_turn.turn_id.clone(), worker_turn.agent_id.clone());
    let completion_result = mez_agent::ActionResult::succeeded(
        &worker_turn,
        &completion_batch.actions[0],
        vec!["Done.".to_string()],
        None,
    );
    service
        .apply_agent_provider_execution(
            &worker_turn,
            &worker_profile,
            "runtime-batch",
            mez_agent::AgentTurnExecution {
                request: runtime_model_request_fixture_for_agent(
                    &worker_turn.turn_id,
                    &worker_turn.agent_id,
                ),
                response: mez_agent::ModelResponse {
                    provider: "runtime-batch".to_string(),
                    model: "test".to_string(),
                    raw_text: "completed work".to_string(),
                    usage: Default::default(),
                    latest_request_usage: None,
                    quota_usage: Default::default(),
                    action_batch: Some(completion_batch),
                    provider_transcript_events: Vec::new(),
                },
                latest_response_usage: Default::default(),
                routing_token_usage_by_model: std::collections::BTreeMap::new(),
                action_results: vec![completion_result],
                final_turn: true,
                terminal_state: AgentTurnState::Completed,
            },
        )
        .unwrap();

    let workflow = service
        .routed_workflow_for_tests(&parent_turn_id)
        .expect("patch work should retain the routed workflow");
    assert_ne!(
        workflow.child_turn_id.as_deref(),
        Some(worker_turn.turn_id.as_str())
    );
    assert_eq!(
        workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult
    );
}

/// Verifies a routed `/loop` keeps its parent blocked after patch work and
/// reuses the selected worker for the next iteration before queueing one
/// terminal handoff.
#[test]
fn runtime_routed_loop_continues_in_one_worker_before_terminal_handoff() {
    let mut service = test_runtime_service();
    let _primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .execute_agent_shell_loop_command("%1", "/loop implement routed iterations")
        .unwrap();

    let parent_turn_id = service
        .agent_loop_turns_for_tests()
        .iter()
        .find(|(_, loop_turn)| loop_turn.pane_id == "%1")
        .map(|(turn_id, _)| turn_id.clone())
        .expect("loop command should create a parent-owned work turn");
    let parent_profile = service
        .agent_turn_model_profile(&parent_turn_id)
        .expect("parent profile should exist")
        .clone();
    service
        .apply_routing_selected_transition(
            &AgentId::opaque("agent-%1").unwrap(),
            &parent_turn_id,
            AutoSizingRoutingSelection {
                selected_profile: parent_profile,
                selected_profile_name: "default".to_string(),
                routing_token_usage_by_model: std::collections::BTreeMap::new(),
                decision_summary: None,
                fallback: None,
            },
        )
        .unwrap();

    let first_worker_turn_id = service
        .routed_workflow_for_tests(&parent_turn_id)
        .expect("routed workflow should exist")
        .child_turn_id
        .clone()
        .expect("selected worker should have a work turn");
    let first_worker_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == first_worker_turn_id)
        .cloned()
        .expect("selected worker turn should exist");
    let patch_action = mez_agent::AgentAction {
        id: "patch-1".to_string(),

        payload: mez_agent::AgentActionPayload::ApplyPatch {
            patch: "*** Begin Patch\n*** End Patch".to_string(),
            strip: None,
        },
    };
    let patched_execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture(&first_worker_turn_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "test routed patch iteration".to_string(),

                actions: vec![patch_action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![mez_agent::ActionResult::succeeded(
            &first_worker_turn,
            &patch_action,
            vec!["patch applied".to_string()],
            None,
        )],
        final_turn: true,
        terminal_state: AgentTurnState::Completed,
    };
    service
        .emit_subagent_task_result_for_execution(&first_worker_turn, &patched_execution)
        .unwrap();
    assert!(service.terminal_result_claimed_by_execution(&first_worker_turn_id));
    service
        .complete_running_agent_turn_and_start_ready(
            &first_worker_turn,
            AgentTurnState::Completed,
            "routed_loop_iteration_settled",
        )
        .unwrap();

    let second_worker_turn_id = service
        .routed_workflow_for_tests(&parent_turn_id)
        .expect("routed workflow should remain active after patch work")
        .child_turn_id
        .clone()
        .expect("continued loop should queue a second worker turn");
    assert_ne!(second_worker_turn_id, first_worker_turn_id);
    assert_eq!(
        service
            .routed_workflow_for_tests(&parent_turn_id)
            .expect("routed workflow should remain active")
            .phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult
    );

    let second_worker_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == second_worker_turn_id)
        .cloned()
        .expect("continued worker turn should exist");
    assert!(service.agent_turn_routing_applied(&second_worker_turn_id));
    let second_worker_profile = service
        .agent_turn_model_profile(&second_worker_turn_id)
        .expect("continued worker should retain its selected profile");
    assert!(
        service
            .runtime_auto_sizing_dispatch_for_turn(&second_worker_turn, second_worker_profile)
            .unwrap()
            .is_none()
    );
    let completion_batch = runtime_complete_batch_for(
        second_worker_turn_id.clone(),
        second_worker_turn.agent_id.clone(),
    );
    let completion_result = mez_agent::ActionResult::succeeded(
        &second_worker_turn,
        &completion_batch.actions[0],
        vec!["Done.".to_string()],
        None,
    );
    let patch_free_execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture(&second_worker_turn_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "completed work".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(completion_batch),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![completion_result],
        final_turn: true,
        terminal_state: AgentTurnState::Completed,
    };
    service
        .emit_subagent_task_result_for_execution(&second_worker_turn, &patch_free_execution)
        .unwrap();
    assert!(service.terminal_result_claimed_by_execution(&second_worker_turn_id));
    service
        .complete_running_agent_turn_and_start_ready(
            &second_worker_turn,
            AgentTurnState::Completed,
            "routed_loop_terminal_iteration_settled",
        )
        .unwrap();

    let workflow = service
        .routed_workflow_for_tests(&parent_turn_id)
        .expect("patch-free iteration should queue a terminal handoff");
    assert_eq!(
        workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForHandoff,
        "{workflow:?}"
    );
    assert_ne!(
        workflow.child_turn_id.as_deref(),
        Some(second_worker_turn_id.as_str())
    );
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(!pane_text.contains("result committed: subagent task completed"));
}

/// Verifies a routed fresh iteration binds its next conversation only after the
/// patch-producing work turn releases the pinned worker's running-turn slot.
///
/// Terminal-result settlement previously started the next iteration directly.
/// The fork and new modes bind a fresh ephemeral conversation there, which the
/// pane shell refuses while the finished iteration still owns that slot, so the
/// controller failed instead of running a second iteration. Settlement must
/// record the pending iteration and completion must perform the transition.
#[test]
fn runtime_routed_loop_fresh_iteration_waits_for_worker_turn_settlement() {
    for mode in ["--fork", "--new"] {
        let (mut service, parent_turn_id, worker_turn) = selected_routed_loop_with_parent(
            &format!("/loop {mode} --limit 3 inspect fresh iteration ordering"),
            crate::runtime::config::ShellMode::Native,
            true,
        );
        let pane = worker_turn.pane_id.clone();
        let pid = service.primary_pid_for_live_pane_process(&pane).unwrap();
        let token = mez_mux::process::process_start_token_for_pid(pid).unwrap();
        let loop_state = service.agent_loop_state(&pane).unwrap().clone();
        let first_session = service.agent_shell_store().get(&pane).unwrap().clone();

        service
            .emit_subagent_task_result_for_execution(
                &worker_turn,
                &routed_patch_execution(&worker_turn),
            )
            .unwrap();

        // The controller advanced the iteration, but the finished turn still
        // owns the running-turn slot, so no conversation switch happened yet.
        assert_eq!(service.agent_loop_state(&pane).unwrap().iteration, 2);
        let during = service.agent_shell_store().get(&pane).unwrap().clone();
        assert_eq!(
            during.running_turn_id.as_deref(),
            Some(worker_turn.turn_id.as_str()),
            "{mode}: terminal-result settlement must not release the running turn"
        );
        assert_eq!(
            during.session_id, first_session.session_id,
            "{mode}: no conversation rebind before authoritative settlement"
        );
        assert_eq!(
            service
                .routed_workflow_for_tests(&parent_turn_id)
                .and_then(|workflow| workflow.child_turn_id.clone()),
            Some(worker_turn.turn_id.clone()),
            "{mode}: a deferred iteration must not replace the routed child early"
        );

        // A duplicate terminal delivery must not advance the controller again or
        // replace the pending iteration.
        service
            .emit_subagent_task_result_for_execution(
                &worker_turn,
                &routed_patch_execution(&worker_turn),
            )
            .unwrap();
        assert_eq!(
            service.agent_loop_state(&pane).unwrap().iteration,
            2,
            "{mode}"
        );

        service
            .complete_running_agent_turn_and_start_ready(
                &worker_turn,
                AgentTurnState::Completed,
                "routed_loop_iteration_settled",
            )
            .unwrap();

        let workflow = service
            .routed_workflow_for_tests(&parent_turn_id)
            .expect("continued routed workflow should remain active");
        assert_eq!(
            workflow.phase,
            mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult,
            "{mode}: the continued iteration must keep the invoking parent waiting"
        );
        let second_turn_id = workflow
            .child_turn_id
            .clone()
            .expect("the continuation should schedule a second work turn");
        assert_ne!(second_turn_id, worker_turn.turn_id, "{mode}");
        let loop_turn = service.agent_loop_turn(&second_turn_id).unwrap().clone();
        assert_eq!(
            loop_turn.kind,
            crate::runtime::agent_state::RuntimeAgentLoopTurnKind::Work
        );
        assert_eq!(loop_turn.iteration, 2, "{mode}");
        assert_eq!(loop_turn.pane_id, pane, "{mode}");

        let session = service.agent_shell_store().get(&pane).unwrap().clone();
        assert_ne!(session.session_id, first_session.session_id, "{mode}");
        assert!(
            session.ephemeral,
            "{mode}: loop iterations stay runtime-only"
        );
        assert_eq!(
            session.running_turn_id.as_deref(),
            Some(second_turn_id.as_str()),
            "{mode}: the second iteration must run in the pinned worker"
        );
        if mode == "--fork" {
            assert_eq!(
                session
                    .ephemeral_transcript_source_conversation_id
                    .as_deref(),
                Some(loop_state.parent_conversation_id.as_str()),
                "fork iteration must retain the parent history source"
            );
            if let Some(lineage) = loop_state.parent_prompt_cache_lineage_id.as_deref() {
                assert_eq!(session.prompt_cache_lineage_id, lineage);
            }
        } else {
            assert!(
                session
                    .ephemeral_transcript_source_conversation_id
                    .is_none(),
                "new iteration must not inherit parent history"
            );
            assert_eq!(session.transcript_entries, 0);
        }
        assert_eq!(service.primary_pid_for_live_pane_process(&pane), Some(pid));
        assert_eq!(
            mez_mux::process::process_start_token_for_pid(pid),
            Some(token)
        );
        // A late duplicate of the settled predecessor must remain inert and
        // leave the running iteration intact.
        service
            .emit_subagent_task_result_for_execution(
                &worker_turn,
                &routed_patch_execution(&worker_turn),
            )
            .unwrap();
        assert_eq!(
            service.agent_loop_state(&pane).unwrap().iteration,
            2,
            "{mode}"
        );
        assert_eq!(
            service
                .routed_workflow_for_tests(&parent_turn_id)
                .and_then(|workflow| workflow.child_turn_id.as_deref()),
            Some(second_turn_id.as_str()),
            "{mode}: a late duplicate must not reschedule the iteration"
        );
        let pane_text = service
            .pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n");
        assert!(
            pane_text.contains("loop: continuing fresh iteration 2/3"),
            "{mode}: {pane_text}"
        );
        service.terminate_all_pane_processes().unwrap();
    }
}

/// Verifies the synchronous and asynchronous provider result owners both perform
/// the deferred fresh-iteration transition.
///
/// A successful iteration without the goal marker and a failed iteration with
/// the marker both require fresh work. A repeated terminal result is inert.
#[tokio::test(flavor = "current_thread")]
async fn runtime_routed_loop_fresh_iteration_settles_through_provider_application() {
    for (mode, asynchronous, terminal_state) in [
        ("--fork", false, AgentTurnState::Completed),
        ("--new", true, AgentTurnState::Completed),
        ("--fork", false, AgentTurnState::Failed),
        ("--new", true, AgentTurnState::Failed),
    ] {
        let (mut service, parent_turn_id, worker_turn) = selected_routed_loop_with_parent(
            &format!(
                "/loop {mode} --limit 3 --goal 'inspect the fixture goal' advance the iteration"
            ),
            crate::runtime::config::ShellMode::Native,
            true,
        );
        let pane = worker_turn.pane_id.clone();
        let pid = service.primary_pid_for_live_pane_process(&pane).unwrap();
        let token = mez_mux::process::process_start_token_for_pid(pid).unwrap();
        let profile = service
            .agent_turn_model_profile(&worker_turn.turn_id)
            .expect("routed worker profile should exist")
            .clone();
        let failed = terminal_state == AgentTurnState::Failed;
        let response = runtime_say_response_for_agent(
            &worker_turn.turn_id,
            &worker_turn.agent_id,
            if failed {
                "[loop goal: met]"
            } else {
                "the first iteration finished without the completion marker"
            },
            true,
        );
        let action_results = if failed {
            let action = &response.action_batch.as_ref().unwrap().actions[0];
            vec![
                mez_agent::ActionResult::failed(
                    &worker_turn,
                    action,
                    ActionStatus::Failed,
                    "fixture_action_failed",
                    "fixture could not finish the action",
                )
                .unwrap(),
            ]
        } else {
            Vec::new()
        };
        let execution = mez_agent::AgentTurnExecution {
            request: runtime_model_request_fixture_for_agent(
                &worker_turn.turn_id,
                &worker_turn.agent_id,
            ),
            response,
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: std::collections::BTreeMap::new(),
            action_results,
            final_turn: true,
            terminal_state,
        };
        let applied = if asynchronous {
            service
                .apply_agent_provider_execution_async_for_tests(
                    &worker_turn,
                    &profile,
                    execution.clone(),
                )
                .await
                .unwrap()
        } else {
            service
                .apply_agent_provider_execution(
                    &worker_turn,
                    &profile,
                    "runtime-batch",
                    execution.clone(),
                )
                .unwrap()
        };
        assert_eq!(applied.terminal_state, terminal_state);
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&worker_turn.turn_id)
                .unwrap()
                .state,
            terminal_state
        );
        let turn_count = service.agent_turn_ledger().turns().len();
        service
            .emit_subagent_task_result_for_execution(&worker_turn, &execution)
            .unwrap();
        assert_eq!(service.agent_turn_ledger().turns().len(), turn_count);

        let workflow = service
            .routed_workflow_for_tests(&parent_turn_id)
            .expect("goal-mode continuation should retain the routed workflow");
        assert_eq!(
            workflow.phase,
            mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult,
            "{mode}: the invoking parent must stay waiting for the next iteration"
        );
        let second_turn_id = workflow
            .child_turn_id
            .clone()
            .expect("provider application should schedule the second iteration");
        assert_ne!(second_turn_id, worker_turn.turn_id, "{mode}");
        assert_eq!(
            service.agent_loop_turn(&second_turn_id).unwrap().iteration,
            2,
            "{mode}"
        );
        assert_eq!(
            service
                .agent_shell_store()
                .get(&pane)
                .unwrap()
                .running_turn_id
                .as_deref(),
            Some(second_turn_id.as_str()),
            "{mode}: the second iteration must run in the pinned worker"
        );
        assert_eq!(service.primary_pid_for_live_pane_process(&pane), Some(pid));
        assert_eq!(
            mez_mux::process::process_start_token_for_pid(pid),
            Some(token)
        );
        service.terminate_all_pane_processes().unwrap();
    }
}

/// Verifies a routed child that terminates without an execution record resumes
/// the blocked parent through bounded failure recovery rather than false success.
#[test]
fn runtime_routed_child_missing_execution_recovers_parent() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 3 recover missing routed execution");

    service
        .complete_running_agent_turn_and_start_ready(
            &worker_turn,
            AgentTurnState::Completed,
            "routed_worker_missing_execution",
        )
        .unwrap();

    let workflow = service
        .routed_workflow_for_tests(&parent_turn_id)
        .expect("missing execution should retain routed recovery state");
    assert_eq!(
        workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::ReadyForErrorExplanation
    );
    assert!(
        workflow
            .diagnostic
            .as_deref()
            .is_some_and(|value| value.contains("completed without an execution record"))
    );
    assert!(
        service
            .pending_agent_provider_tasks()
            .iter()
            .any(|task| task.turn_id == parent_turn_id)
    );
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(!pane_text.contains("result committed: subagent task completed"));
}

/// Verifies a routed parent in a trusted project reacquires exact primary
/// authority before its continuation reaches provider planning. Missing cache
/// evidence queues the canonical project resolver instead of exposing
/// unresolved empty scopes to the classifier or Bubblewrap compiler.
#[test]
fn runtime_routed_parent_continuation_reacquires_trusted_project_authority() {
    let root = temp_root("runtime-routed-parent-primary-authority");
    let project_root = root.join("project");
    fs::create_dir_all(project_root.join(".git")).unwrap();
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 3 recover routed parent authority");
    service.set_agent_shell_mode_override("%1", Some(crate::runtime::config::ShellMode::Pane));
    let sandbox = crate::runtime::config::runtime_configured_permissions_from_config(
        &serde_json::json!({"permissions":{"sandbox":"bubblewrap"}}),
    )
    .unwrap()
    .sandbox;
    service.set_pane_sandbox_override_for_tests("%1", sandbox);
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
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
    service.set_pane_current_working_directory("%1".to_string(), project_root.clone());
    service.set_pane_environment_signature_for_tests(
        "%1",
        routed_path_resolution_environment(&project_root),
    );
    // The disposable sink supplies transport, not shell executable evidence.
    service.set_pane_process_executable_for_tests("%1", "/bin/sh");
    mark_test_pane_ready(&mut service, "%1");

    service
        .complete_running_agent_turn_and_start_ready(
            &worker_turn,
            AgentTurnState::Completed,
            "routed_worker_missing_execution",
        )
        .unwrap();
    let parent_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == parent_turn_id)
        .cloned()
        .unwrap();
    assert!(service.path_scopes_for_pane("%1").is_none());

    assert!(
        service
            .claim_configured_agent_provider_task(
                &AgentId::opaque(parent_turn.agent_id.clone()).unwrap(),
                &parent_turn.turn_id,
            )
            .unwrap()
            .is_none()
    );
    let transaction = service
        .running_shell_transactions_for_tests()
        .values()
        .find(|transaction| {
            matches!(
                transaction.kind,
                RunningShellTransactionKind::PathResolution { .. }
            )
        })
        .unwrap();
    let RunningShellTransactionKind::PathResolution {
        cache_key,
        waiters,
        budget_claimed: false,
    } = &transaction.kind
    else {
        unreachable!();
    };
    let expected = project_root.to_string_lossy().into_owned();
    assert_eq!(cache_key.request.read_scopes, vec![expected.clone()]);
    assert_eq!(cache_key.request.write_scopes, vec![expected]);
    assert!(cache_key.request.additional_paths.is_empty());
    assert!(waiters.is_empty());

    service.terminate_all_pane_processes().unwrap();
    fs::remove_dir_all(root).unwrap();
}

/// Verifies a pane-mode routed worker remains queued until its authenticated
/// POSIX startup admission and environment bootstrap complete.
#[test]
fn runtime_routed_worker_waits_for_agent_surface_startup() {
    let (mut service, parent_turn_id, worker_turn) = selected_routed_loop_with_mode(
        "/loop --limit 3 wait for routed agent surface",
        crate::runtime::config::ShellMode::Pane,
    );

    assert_eq!(worker_turn.state, AgentTurnState::Queued);
    assert_eq!(
        service.runtime_agent_surface_startup_phase_for_tests(&worker_turn.pane_id),
        Some("managed-admitting")
    );
    assert!(!service.agent_provider_task_is_pending(&worker_turn.turn_id));
    assert!(!service.pane_has_uncertified_foreign_shell_boundary(&worker_turn.pane_id));
    let token = service
        .posix_startup_token_for_tests(&worker_turn.pane_id)
        .unwrap()
        .to_string();
    assert_eq!(
        service
            .observe_managed_shell_protocol_event(
                &worker_turn.pane_id,
                mez_terminal::MANAGED_SHELL_PROTOCOL_VERSION,
                mez_terminal::ManagedShellAdapter::Posix,
                &token,
                &mez_terminal::ManagedShellProtocolEvent::AdapterAvailable { trigger: None },
            )
            .unwrap(),
        1
    );
    let (marker, bootstrap_turn_id) = service
        .running_shell_transactions_for_tests()
        .iter()
        .find_map(|(marker, transaction)| {
            (transaction.pane_id == worker_turn.pane_id
                && transaction.kind == RunningShellTransactionKind::Bootstrap)
                .then(|| (marker.clone(), transaction.turn_id.clone()))
        })
        .expect("admitted routed startup should own bootstrap");
    service
        .observe_agent_shell_transaction_start(
            &worker_turn.pane_id,
            &marker,
            &bootstrap_turn_id,
            &worker_turn.agent_id,
            &worker_turn.pane_id,
        )
        .unwrap();
    let output = "env\tos\tLinux\nenv\tarch\tx86_64\nenv\thost\ttest-host\nenv\tuser\ttest-user\nenv\tshell_path\t/bin/sh\nenv\tshell_class\tposix-sh\nenv\tpath\t/usr/bin:/bin\nenv\tcwd\t/tmp\nenv\tgit_repo\t0\nbootstrap\tcomplete\t1714500000\n";
    let transaction = service
        .running_shell_transactions_mut_for_tests()
        .get_mut(&marker)
        .unwrap();
    transaction.observed_output_bytes = output.len();
    transaction.observed_output_preview = output.to_string();
    service
        .observe_agent_shell_transaction_end(
            &worker_turn.pane_id,
            &marker,
            &bootstrap_turn_id,
            &worker_turn.agent_id,
            &worker_turn.pane_id,
            0,
        )
        .unwrap();

    assert_eq!(
        service.runtime_agent_surface_startup_phase_for_tests(&worker_turn.pane_id),
        Some("ready")
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == worker_turn.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Running)
    );
    assert!(service.agent_provider_task_is_pending(&worker_turn.turn_id));
    assert_eq!(
        service
            .routed_workflow_for_tests(&parent_turn_id)
            .map(|workflow| workflow.phase.clone()),
        Some(mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult)
    );

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies routed pane startup timeout fails the queued worker and releases
/// the parent workflow instead of leaving either side bootstrapping.
#[test]
fn runtime_routed_worker_startup_timeout_releases_parent() {
    let (mut service, parent_turn_id, worker_turn) = selected_routed_loop_with_mode(
        "/loop --limit 3 bound routed startup",
        crate::runtime::config::ShellMode::Pane,
    );

    assert_eq!(
        service
            .recover_expired_runtime_agent_surface_startups(u64::MAX)
            .unwrap(),
        1
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == worker_turn.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Failed)
    );
    assert!(!service.agent_provider_task_is_pending(&worker_turn.turn_id));
    assert_ne!(
        service
            .routed_workflow_for_tests(&parent_turn_id)
            .map(|workflow| workflow.phase.clone()),
        Some(mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult)
    );

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies malformed automatic-compaction completion fails a routed worker
/// through normal terminal settlement and advances its existing loop.
///
/// A provider completion without a usable summary previously discarded the
/// claimed compaction task and its resume turn id, leaving the worker running
/// and the routed parent blocked in `waiting` indefinitely. The failed summary
/// must not replace history or release the routed parent prematurely.
#[test]
fn runtime_routed_child_malformed_compaction_completion_advances_loop() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 3 recover malformed compaction completion");
    let model_profile = service
        .agent_turn_model_profile(&worker_turn.turn_id)
        .expect("worker profile should exist")
        .clone();
    let conversation_id = service
        .agent_shell_store()
        .get(&worker_turn.pane_id)
        .expect("worker shell should exist")
        .session_id
        .clone();
    service.claim_agent_compaction_task_state(
        worker_turn.pane_id.clone(),
        RuntimeAgentCompactionTask {
            budget_capture: None,
            source_owner: None,
            replay_source: None,
            task_generation: 0,
            compaction_epoch: 0,
            transport_retry_attempts: 0,
            transport_retry_delay_ms: None,
            pane_id: worker_turn.pane_id.clone(),
            conversation_id,
            source: "provider-output-limit".to_string(),
            transcript_entries: 1,
            summarized_entries: 1,
            model_profile_name: worker_turn.model_profile.clone(),
            model_profile,
            request: Some(runtime_model_request_fixture_for_agent(
                &worker_turn.turn_id,
                &worker_turn.agent_id,
            )),
            resume_turn_id: Some(worker_turn.turn_id.clone()),
            compaction_request_shape: None,
            accounting_origin: crate::storage::token_usage::AccountingOrigin::Unattributed,
        },
    );

    assert!(
        service
            .apply_agent_compaction_completed_event(
                &worker_turn.pane_id,
                runtime_test_compaction_response("")
            )
            .unwrap()
    );

    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == worker_turn.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Failed)
    );
    let workflow = service
        .routed_workflow_for_tests(&parent_turn_id)
        .expect("malformed compaction should retain routed recovery state");
    assert_eq!(
        workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult
    );
    let next = workflow.child_turn_id.as_deref().unwrap();
    assert_ne!(next, worker_turn.turn_id);
    assert_eq!(service.agent_loop_turn(next).unwrap().iteration, 2);
    let replacement = service.agent_turn_ledger().turn(next).unwrap();
    assert_eq!(replacement.agent_id, worker_turn.agent_id);
    assert_eq!(replacement.conversation_id, worker_turn.conversation_id);
    assert!(
        !service
            .pending_agent_provider_tasks()
            .iter()
            .any(|task| task.turn_id == parent_turn_id)
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies an automatic-compaction failure after summary parsing still fails
/// the routed worker and releases its blocked parent.
///
/// Removing the worker shell session after the task is claimed makes transcript
/// retention fail after the valid summary has already been parsed and stored.
/// Completion application must retain the resume turn id through that failure.
#[test]
fn runtime_routed_child_post_summary_compaction_failure_recovers_parent() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 3 recover post-summary compaction failure");
    let model_profile = service
        .agent_turn_model_profile(&worker_turn.turn_id)
        .expect("worker profile should exist")
        .clone();
    let conversation_id = service
        .agent_shell_store()
        .get(&worker_turn.pane_id)
        .expect("worker shell should exist")
        .session_id
        .clone();
    service.claim_agent_compaction_task_state(
        worker_turn.pane_id.clone(),
        RuntimeAgentCompactionTask {
            budget_capture: None,
            source_owner: None,
            replay_source: None,
            task_generation: 0,
            compaction_epoch: 0,
            transport_retry_attempts: 0,
            transport_retry_delay_ms: None,
            pane_id: worker_turn.pane_id.clone(),
            conversation_id,
            source: "provider-output-limit".to_string(),
            transcript_entries: 1,
            summarized_entries: 1,
            model_profile_name: worker_turn.model_profile.clone(),
            model_profile,
            request: Some(runtime_model_request_fixture_for_agent(
                &worker_turn.turn_id,
                &worker_turn.agent_id,
            )),
            resume_turn_id: Some(worker_turn.turn_id.clone()),
            compaction_request_shape: None,
            accounting_origin: crate::storage::token_usage::AccountingOrigin::Unattributed,
        },
    );
    service
        .agent_shell_store_mut()
        .remove_session(&worker_turn.pane_id);

    assert!(
        service
            .apply_agent_compaction_completed_event(
                &worker_turn.pane_id,
                runtime_test_compaction_response("valid compacted summary")
            )
            .unwrap()
    );

    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == worker_turn.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Failed)
    );
    let workflow = service
        .routed_workflow_for_tests(&parent_turn_id)
        .expect("post-summary failure should retain routed recovery state");
    assert_eq!(
        workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::ReadyForErrorExplanation
    );
    assert!(
        service
            .pending_agent_provider_tasks()
            .iter()
            .any(|task| task.turn_id == parent_turn_id)
    );
}

/// Verifies a failed joined descendant resumes its routed worker with context.
///
/// The outer routed workflow keeps waiting for the worker while the worker
/// model decides how to handle the descendant failure.
#[test]
fn runtime_routed_worker_joined_child_failure_recovers_parent() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 3 recover failed joined descendant");
    let primary = service
        .session
        .layout_owner_client_id()
        .cloned()
        .expect("primary should remain attached");
    let child_pane = service
        .session
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume(child_pane.as_str())
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(24, 5).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen(child_pane.to_string(), screen);
    let child_turn = service
        .start_agent_prompt_turn(child_pane.as_str(), "joined descendant")
        .unwrap();
    let child_turn_record = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == child_turn.turn_id)
        .cloned()
        .expect("joined descendant turn should be recorded");
    let spawn = runtime_spawn_agent_action("spawn-descendant", "joined descendant");
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(
            &worker_turn.turn_id,
            &worker_turn.agent_id,
        ),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "spawn joined descendant".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "delegate joined work".to_string(),

                actions: vec![spawn.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![mez_agent::ActionResult::running(
            &worker_turn,
            &spawn,
            vec!["waiting for joined descendant".to_string()],
            None,
        )],
        final_turn: false,
        terminal_state: AgentTurnState::Running,
    };
    service
        .agent_turn_executions_mut()
        .insert(worker_turn.turn_id.clone(), execution.clone());
    service
        .append_agent_execution_chronology(&worker_turn, &execution)
        .unwrap();
    service.insert_joined_subagent_dependency(
        child_turn.turn_id.clone(),
        JoinedSubagentDependency {
            parent_turn_id: worker_turn.turn_id.clone(),
            parent_action_id: spawn.id.clone(),
            child_turn_id: child_turn.turn_id.clone(),
            child_agent_id: child_turn.agent_id.clone(),
            child_display_name: Some("joined descendant".to_string()),
            budget_root: None,
        },
    );
    service.remove_pending_agent_provider_task(&worker_turn.turn_id);
    service
        .agent_scheduler_mut()
        .wait_running(&worker_turn.turn_id)
        .unwrap();
    service
        .agent_turn_ledger_mut()
        .finish_turn(&worker_turn.turn_id, AgentTurnState::Blocked)
        .unwrap();
    service.start_ready_agent_turns().unwrap();

    service
        .complete_running_agent_turn_and_start_ready(
            &child_turn_record,
            AgentTurnState::Failed,
            "joined_descendant_failed",
        )
        .unwrap();

    assert!(!service.has_joined_subagent_dependency(&child_turn.turn_id));
    assert!(
        !service
            .agent_scheduler()
            .waiting_turns()
            .any(|work| work.turn_id == worker_turn.turn_id),
        "routed worker must leave dependency-waiting scheduler state"
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == worker_turn.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Running)
    );
    let workflow = service
        .routed_workflow_for_tests(&parent_turn_id)
        .expect("routed workflow should remain active while the worker continues");
    assert_eq!(
        workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult
    );
    assert!(
        service
            .pending_agent_provider_tasks()
            .iter()
            .any(|task| task.turn_id == worker_turn.turn_id)
    );
    assert!(
        service
            .agent_turn_contexts()
            .get(&worker_turn.turn_id)
            .is_some_and(|context| context
                .blocks()
                .iter()
                .any(|block| { block.content.contains(r#""success":false"#) }))
    );
}

/// Verifies a routed worker retains sibling native-shell ownership while joined.
///
/// Provider batches may spawn several joined children and dispatch an independent
/// shell action together. The worker releases provider capacity and becomes
/// scheduler `Waiting` while those children run, but that dependency wait must
/// not invalidate the already-authorized native-shell action. After the shell
/// and every child settle, the routed worker must resume for model evaluation
/// instead of remaining visibly waiting forever.
#[test]
fn runtime_routed_worker_native_shell_survives_joined_child_wait() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 3 inspect with parallel descendants");
    service.configure_subagent_policy(4, 4, 3, 2, SubagentWaitPolicy::Join);
    service
        .agent_scheduler_mut()
        .set_max_concurrent_agents(4)
        .unwrap();
    let shell = mez_agent::AgentAction {
        id: "shell-with-descendants".to_string(),

        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Inspect alongside descendants.".to_string(),
            command: "printf routed-shell-result".to_string(),
            interactive: false,
            stateful: false,
            timeout_ms: None,
        },
    };
    let provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "spawn three descendants and inspect locally".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "collect parallel evidence".to_string(),

                actions: vec![
                    runtime_spawn_agent_action("spawn-one", "descendant one"),
                    runtime_spawn_agent_action("spawn-two", "descendant two"),
                    runtime_spawn_agent_action("spawn-three", "descendant three"),
                    shell,
                ],
            }),
            provider_transcript_events: Vec::new(),
        },
    };

    service
        .execute_agent_turn_with_provider(
            &worker_turn.turn_id,
            &provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    assert!(
        service
            .agent_scheduler()
            .waiting_turns()
            .any(|work| work.turn_id == worker_turn.turn_id)
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == worker_turn.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Blocked)
    );
    let descendants = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .filter(|turn| {
            service.subagent_task_parent(&turn.turn_id).as_deref()
                == Some(worker_turn.agent_id.as_str())
        })
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(descendants.len(), 3, "{descendants:#?}");
    for descendant in descendants {
        service
            .complete_running_agent_turn_and_start_ready(
                &descendant,
                AgentTurnState::Completed,
                "routed_descendant_completed",
            )
            .unwrap();
    }

    assert_eq!(service.joined_subagent_dependency_count(), 0);
    assert!(
        service
            .agent_scheduler()
            .waiting_turns()
            .any(|work| work.turn_id == worker_turn.turn_id)
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == worker_turn.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Blocked)
    );

    let dispatch = service
        .claim_native_shell_action(&worker_turn.turn_id, "shell-with-descendants")
        .unwrap()
        .expect("dependency-waiting worker must retain its native shell action");
    let outcome = crate::runtime::execute_native_shell_dispatch(dispatch);
    assert!(service.complete_native_shell_action(outcome).unwrap());

    assert!(
        !service
            .agent_scheduler()
            .waiting_turns()
            .any(|work| work.turn_id == worker_turn.turn_id)
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == worker_turn.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Running)
    );
    assert!(service.agent_provider_task_is_pending(&worker_turn.turn_id));
    assert_eq!(
        service
            .routed_workflow_for_tests(&parent_turn_id)
            .map(|workflow| workflow.phase.clone()),
        Some(mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult)
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies routed loop continuation queue failure terminates the controller
/// and resumes the blocked parent through one bounded explanation.
///
/// A failed iteration normally queues fresh work. If that queue step
/// fails after loop settlement, the runtime must not strand the routed parent,
/// retain stale loop indexes, or duplicate diagnostics when the old worker
/// result is observed again.
#[test]
fn runtime_routed_loop_continuation_queue_failure_recovers_once() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 3 implement routed queue recovery");
    service.fail_next_routed_loop_continuation_queue_for_tests();
    service.fail_next_routed_parent_continuation_trace_for_tests();
    let mut execution = routed_patch_execution(&worker_turn);
    execution.terminal_state = AgentTurnState::Failed;

    service
        .emit_subagent_task_result_for_execution(&worker_turn, &execution)
        .unwrap();
    service
        .complete_running_agent_turn_and_start_ready(
            &worker_turn,
            AgentTurnState::Failed,
            "routed_loop_continuation_queue_failure",
        )
        .unwrap();

    let workflow = service
        .routed_workflow_for_tests(&parent_turn_id)
        .expect("queue failure should retain routed recovery state");
    assert_eq!(
        workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::ReadyForErrorExplanation
    );
    assert!(workflow.error_explanation_attempted);
    assert!(
        workflow
            .diagnostic
            .as_deref()
            .is_some_and(|value| value.contains("continuation queue"))
    );
    assert!(service.agent_loop_state("%1").is_none());
    assert!(service.agent_loop_state(&worker_turn.pane_id).is_none());
    assert!(service.agent_loop_turns_for_tests().is_empty());
    assert!(
        service.find_pane_descriptor(&worker_turn.pane_id).is_none(),
        "a failed continuation must retire the finished worker pane in the settling pass"
    );
    assert!(
        service
            .pending_agent_provider_tasks()
            .iter()
            .any(|task| task.turn_id == parent_turn_id)
    );
    assert_eq!(
        service
            .agent_turn_contexts()
            .get(&parent_turn_id)
            .expect("parent context should remain available")
            .blocks()
            .iter()
            .filter(|block| {
                block.label == "routed workflow failure"
                    && block.content.contains("continuation queue")
            })
            .count(),
        1
    );

    service
        .emit_subagent_task_result_for_execution(&worker_turn, &execution)
        .unwrap();
    assert_eq!(
        service
            .agent_turn_contexts()
            .get(&parent_turn_id)
            .expect("parent context should remain available")
            .blocks()
            .iter()
            .filter(|block| block.label == "routed workflow failure")
            .count(),
        1
    );
}

/// The final failed iteration releases controller ownership and resumes the
/// routed parent through one response-only explanation.
#[test]
fn runtime_routed_loop_worker_failure_at_limit_terminates_controller() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 1 implement routed provider recovery");
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(
            &worker_turn.turn_id,
            &worker_turn.agent_id,
        ),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "provider request failed".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: None,
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: Vec::new(),
        final_turn: true,
        terminal_state: AgentTurnState::Failed,
    };

    service
        .emit_subagent_task_result_for_execution(&worker_turn, &execution)
        .unwrap();
    service
        .agent_scheduler_mut()
        .complete(&worker_turn.turn_id)
        .unwrap();
    service.start_ready_agent_turns().unwrap();

    let workflow = service
        .routed_workflow_for_tests(&parent_turn_id)
        .expect("provider failure should retain routed recovery state");
    assert_eq!(
        workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::ReadyForErrorExplanation
    );
    assert!(
        workflow
            .diagnostic
            .as_deref()
            .is_some_and(|value| value.contains("worker failed before handoff"))
    );
    assert!(service.agent_loop_state("%1").is_none());
    assert!(service.agent_loop_state(&worker_turn.pane_id).is_none());
    assert!(service.agent_loop_turns_for_tests().is_empty());
    assert_eq!(service.subagent_task_parent(&worker_turn.turn_id), None);
    assert!(
        service
            .pending_agent_provider_tasks()
            .iter()
            .any(|task| task.turn_id == parent_turn_id)
    );
}

/// An authorization or budget denial is terminal even with iterations left.
#[test]
fn runtime_routed_loop_provider_admission_denial_stops() {
    for error in [
        MezError::forbidden("fixture provider denied admission"),
        MezError::invalid_state("fixture credential rejected")
            .with_provider_failure_json(r#"{"status_code":401}"#),
        MezError::new(
            crate::error::MezErrorKind::BudgetSuspended,
            "fixture budget exhausted",
        ),
    ] {
        let (mut service, parent, worker) =
            selected_routed_loop("/loop --limit 3 inspect provider admission");
        let profile = service
            .agent_turn_model_profile(&worker.turn_id)
            .unwrap()
            .clone();
        service
            .fail_agent_turn_for_provider_error(&worker, &profile.provider, &profile, &error)
            .unwrap();
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&worker.turn_id)
                .unwrap()
                .state,
            AgentTurnState::Failed
        );
        assert!(!service.agent_loop_is_active("%1"));
        assert_eq!(
            service.routed_workflow_for_tests(&parent).unwrap().phase,
            mez_agent::routed_workflow::RoutedWorkflowPhase::ReadyForErrorExplanation
        );
        service.terminate_all_pane_processes().unwrap();
    }
}

/// Ordinary provider failures consume fresh iterations on the pinned worker;
/// only the exhausted loop may release the parent for an explanation.
#[test]
fn runtime_routed_loop_provider_failures_continue_to_limit() {
    let (mut service, parent_turn_id, mut worker) =
        selected_routed_loop("/loop --limit 3 inspect routed recovery");
    let profile = service
        .agent_turn_model_profile(&worker.turn_id)
        .unwrap()
        .clone();
    let loop_id = service.agent_loop_state("%1").unwrap().loop_id.clone();
    for iteration in 1..=3 {
        let prior = worker.clone();
        assert_eq!(
            service.agent_loop_turn(&prior.turn_id).unwrap().iteration,
            iteration
        );
        service
            .fail_agent_turn_for_provider_error(
                &prior,
                &profile.provider,
                &profile,
                &MezError::invalid_state("fixture provider unavailable"),
            )
            .unwrap();
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&prior.turn_id)
                .unwrap()
                .state,
            AgentTurnState::Failed
        );
        let workflow = service.routed_workflow_for_tests(&parent_turn_id).unwrap();
        if iteration < 3 {
            assert_eq!(
                workflow.phase,
                mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult
            );
            let next = workflow.child_turn_id.as_deref().unwrap();
            assert_ne!(next, prior.turn_id);
            worker = service.agent_turn_ledger().turn(next).unwrap().clone();
            assert_eq!(worker.agent_id, prior.agent_id);
            assert_eq!(worker.pane_id, prior.pane_id);
            let next_profile = service.agent_turn_model_profile(next).unwrap();
            assert_eq!(next_profile.provider, profile.provider);
            assert_eq!(next_profile.model, profile.model);
            assert_eq!(service.agent_loop_state("%1").unwrap().loop_id, loop_id);
        } else {
            assert_eq!(
                workflow.phase,
                mez_agent::routed_workflow::RoutedWorkflowPhase::ReadyForErrorExplanation
            );
            assert!(service.agent_loop_state("%1").is_none());
            assert!(service.agent_loop_turns_for_tests().is_empty());
        }
    }
}

/// Verifies a routed worker uses its configured profile identity for safe
/// fallback reporting instead of its synthetic ledger display label.
///
/// Routed workers display `routed:<model>` in their turn ledger, which is not
/// a configured provider profile. A provider failure must retain the original
/// error, settle through the routed workflow, and report only the configured
/// safe fallback rather than attempting to resolve that display label.
#[test]
fn runtime_routed_worker_provider_failure_uses_configured_fallback_profile() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 1 recover configured routed fallback");
    let primary_profile = service
        .provider_registry()
        .resolve_profile("default")
        .unwrap();
    let safe_profile = primary_profile.clone();
    service
        .integration
        .provider_registry_mut()
        .profiles
        .insert("safe".to_string(), safe_profile);
    service
        .integration
        .provider_registry_mut()
        .fallback_profiles
        .insert("default".to_string(), vec!["safe".to_string()]);

    let error = MezError::invalid_state("routed provider outage");
    service
        .fail_agent_turn_for_provider_error(
            &worker_turn,
            &primary_profile.provider,
            &primary_profile,
            &error,
        )
        .unwrap();

    let context = service.agent_turn_contexts().get(&parent_turn_id).unwrap();
    assert!(
        context
            .blocks()
            .iter()
            .any(|block| { block.content.contains("routed provider outage") })
    );
    assert!(
        context
            .blocks()
            .iter()
            .any(|block| { block.content.contains("safe_fallback_profiles: safe") })
    );
    assert!(
        service
            .agent_turn_executions()
            .get(&worker_turn.turn_id)
            .is_none()
    );
}

/// Verifies resumed shell dispatch presents a routed worker failure before
/// terminal settlement removes the worker pane.
///
/// Bubblewrap capability completion and other asynchronous preparation paths
/// resume through the stored-dispatch entry point. If dispatch fails, routed
/// settlement immediately closes the ephemeral worker pane. The result must
/// therefore reach the worker's agent presentation buffer before that close;
/// attempting presentation afterward used to escape as a fatal missing-pane
/// service error instead of releasing the parent for bounded explanation.
#[test]
fn runtime_routed_worker_stored_dispatch_failure_presents_before_pane_close() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 3 recover resumed shell dispatch");
    service.remove_pending_agent_provider_task(&worker_turn.turn_id);
    mark_test_pane_ready(&mut service, &worker_turn.pane_id);

    let action = mez_agent::AgentAction {
        id: "resumed-shell-dispatch".to_string(),

        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Inspect the worker directory.".to_string(),
            command: "pwd".to_string(),
            interactive: false,
            stateful: false,
            timeout_ms: None,
        },
    };
    let retained_evaluation = service
        .permission_policy_for_turn(&worker_turn)
        .evaluate_shell_command_structured("pwd");
    service.permission_policy_mut().add_rule(
        mez_agent::permissions::CommandRule::new(["pwd"], RuleDecision::Forbid, RuleMatch::Exact)
            .unwrap(),
    );
    let mut result = mez_agent::ActionResult::running(
        &worker_turn,
        &action,
        vec!["shell action retained for asynchronous dispatch".to_string()],
        None,
    );
    result.permission_evaluation = Some(Box::new(retained_evaluation));
    service.agent_turn_executions_mut().insert(
        worker_turn.turn_id.clone(),
        mez_agent::AgentTurnExecution {
            request: runtime_model_request_fixture_for_agent(
                &worker_turn.turn_id,
                &worker_turn.agent_id,
            ),
            response: mez_agent::ModelResponse {
                provider: "runtime-batch".to_string(),
                model: "test".to_string(),
                raw_text: "run pwd".to_string(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "exercise stored shell dispatch settlement".to_string(),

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

    let execution = service
        .dispatch_stored_running_shell_actions(&worker_turn.turn_id)
        .expect("stored dispatch failure should settle without targeting a removed pane")
        .expect("stored dispatch should return its terminal execution");

    assert_eq!(execution.terminal_state, AgentTurnState::Failed);
    assert_eq!(execution.action_results[0].status, ActionStatus::Failed);
    assert_eq!(
        execution.action_results[0]
            .error
            .as_ref()
            .map(|error| error.code.as_str()),
        Some("forbidden")
    );
    assert!(service.find_pane_descriptor(&worker_turn.pane_id).is_none());
    assert!(
        service
            .agent_shell_store()
            .get(&worker_turn.pane_id)
            .is_none()
    );
    assert_eq!(
        service
            .routed_workflow_for_tests(&parent_turn_id)
            .map(|workflow| workflow.phase.clone()),
        Some(mez_agent::routed_workflow::RoutedWorkflowPhase::ReadyForErrorExplanation)
    );
    assert!(
        service
            .pending_agent_provider_tasks()
            .iter()
            .any(|task| task.turn_id == parent_turn_id)
    );
}

/// Verifies a routed worker whose shell action is denied after a persistent
/// foreground-process block releases its parent for bounded error explanation.
#[test]
fn runtime_routed_worker_foreground_dispatch_block_recovers_parent() {
    let (mut service, parent_turn_id, worker_turn) =
        selected_routed_loop("/loop --limit 3 inspect foreground dispatch recovery");
    let action = mez_agent::AgentAction {
        id: "shell-blocked".to_string(),

        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Inspect the working directory.".to_string(),
            command: "pwd".to_string(),
            interactive: false,
            stateful: false,
            timeout_ms: None,
        },
    };
    let denied = mez_agent::ActionResult::failed(
        &worker_turn,
        &action,
        ActionStatus::Denied,
        "foreground_process_blocked_dispatch",
        "the foreground process remained active",
    )
    .unwrap();
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(
            &worker_turn.turn_id,
            &worker_turn.agent_id,
        ),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: "shell dispatch blocked".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "inspect with shell".to_string(),

                actions: vec![action],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![denied],
        final_turn: false,
        terminal_state: AgentTurnState::Failed,
    };

    service
        .emit_subagent_task_result_for_execution(&worker_turn, &execution)
        .unwrap();
    service
        .agent_scheduler_mut()
        .complete(&worker_turn.turn_id)
        .unwrap();
    service.start_ready_agent_turns().unwrap();

    let workflow = service
        .routed_workflow_for_tests(&parent_turn_id)
        .expect("foreground dispatch failure should retain recovery state");
    assert_eq!(
        workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::ReadyForErrorExplanation
    );
    assert!(
        service
            .pending_agent_provider_tasks()
            .iter()
            .any(|task| task.turn_id == parent_turn_id)
    );
}

/// Verifies routed `--fork` and `--new` loops restore the invoking parent at
/// their iteration limit while keeping worker attempts ephemeral and isolated.
///
/// Both modes are classified once, execute in the pinned worker, and then
/// hand off exactly once. Fork mode retains a transcript source while new mode
/// starts without one; neither may leave the parent bound to the attempt.
#[test]
fn runtime_routed_loop_fresh_modes_restore_parent_at_limit() {
    for (command, expects_source) in [
        ("/loop --fork --limit 1 inspect fork isolation", true),
        ("/loop --new --limit 1 inspect new isolation", false),
    ] {
        let (mut service, parent_turn_id, worker_turn) = selected_routed_loop(command);
        let parent_conversation_id = service
            .agent_loop_state(&worker_turn.pane_id)
            .expect("selected worker should own loop state")
            .parent_conversation_id
            .clone();
        let worker_session = service
            .agent_shell_store()
            .get(&worker_turn.pane_id)
            .expect("selected worker session should exist");
        assert!(worker_session.ephemeral);
        if expects_source {
            assert!(
                worker_session
                    .ephemeral_transcript_source_conversation_id
                    .is_some()
            );
        } else {
            let worker_context = service
                .agent_turn_contexts()
                .get(&worker_turn.turn_id)
                .expect("new-mode worker context should exist");
            assert!(!worker_context.blocks().iter().any(|block| {
                matches!(
                    block.source,
                    ContextSourceKind::TranscriptUser
                        | ContextSourceKind::TranscriptAssistant
                        | ContextSourceKind::TranscriptTool
                )
            }));
        }

        service
            .emit_subagent_task_result_for_execution(
                &worker_turn,
                &routed_patch_execution(&worker_turn),
            )
            .unwrap();

        assert_eq!(
            service
                .agent_shell_store()
                .get("%1")
                .expect("invoking parent session should remain available")
                .session_id,
            parent_conversation_id
        );
        assert!(service.agent_loop_state("%1").is_none());
        assert!(service.agent_loop_state(&worker_turn.pane_id).is_none());
        assert_eq!(
            service
                .routed_workflow_for_tests(&parent_turn_id)
                .expect("limit settlement should advance to handoff")
                .phase,
            mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForHandoff
        );
    }
}

/// Verifies routed selection recovery terminates cleanly without parent context.
///
/// Losing the complete parent context makes a model-authored explanation
/// impossible. Recovery must preserve the original setup diagnostic, fail the
/// parent through normal lifecycle cleanup, and avoid propagating a second
/// invalid-state error or leaving provider work queued.
#[test]
fn runtime_routed_selection_missing_parent_context_fails_cleanly() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
    screen.feed(b"ready\n");
    service.set_pane_screen("%1".to_string(), screen);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let prompt = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"routed-missing-context","method":"agent/shell/command","params":{"idempotency_key":"routed-missing-context","input":"implement this"}}"#,
        &primary,
    );
    assert!(prompt.contains(r#""state":"running""#), "{prompt}");
    let parent_profile = service
        .agent_turn_model_profile("turn-1")
        .expect("parent profile should exist")
        .clone();
    service.agent_turn_contexts_mut().remove("turn-1");
    let selection = AutoSizingRoutingSelection {
        selected_profile: parent_profile,
        selected_profile_name: "default".to_string(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        decision_summary: Some("large/high".to_string()),
        fallback: None,
    };
    let parent_agent = AgentId::opaque("agent-%1").unwrap();

    service
        .apply_routing_selected_transition(&parent_agent, "turn-1", selection)
        .unwrap();

    let parent_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .expect("parent turn should remain in the ledger");
    assert_eq!(parent_turn.state, mez_agent::AgentTurnState::Failed);
    assert!(service.pending_agent_provider_tasks().is_empty());
    assert!(service.routed_workflow_for_tests("turn-1").is_none());
    assert!(!service.has_active_routed_workflow("turn-1"));
}

/// Verifies routed child interruption supports repeated pane-local guidance.
///
/// Worker and handoff turns retain the same managed pane and workflow across
/// multiple stops. Only the final valid handoff resumes the parent and closes
/// the child, while parent cancellation remains terminal and late child
/// settlement cannot revive the workflow.
#[test]
fn runtime_routed_child_interruption_redirects_until_terminal_handoff() {
    let setup = || {
        let mut service = test_runtime_service();
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "primary".to_string(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: r#"
[agents]
default_provider = "runtime-batch"
default_model_profile = "default"
routing = true

[agents.auto_sizing]
router_model_profile = "router"
small_model_profile = "small"
medium_model_profile = "medium"
large_model_profile = "large"
allowed_reasoning_efforts = ["low", "medium", "high", "xhigh"]
fallback_policy = "use-default-profile"

[providers.runtime-batch]
kind = "openai"
models = ["gpt-router", "gpt-default", "gpt-5.3-codex", "gpt-5.4", "gpt-5.5"]
default_model = "gpt-default"

[model_profiles.default]
provider = "runtime-batch"
model = "gpt-default"
reasoning_profile = "medium"

[model_profiles.router]
provider = "runtime-batch"
model = "gpt-router"
reasoning_profile = "low"

[model_profiles.small]
provider = "runtime-batch"
model = "gpt-5.3-codex"
reasoning_profile = "medium"

[model_profiles.medium]
provider = "runtime-batch"
model = "gpt-5.4"
reasoning_profile = "medium"

[model_profiles.large]
provider = "runtime-batch"
model = "gpt-5.5"
reasoning_profile = "high"
"#
                .to_string(),
            }])
            .unwrap();
        let primary = service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        let mut screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 10).unwrap();
        screen.feed(b"ready\n");
        service.set_pane_screen("%1".to_string(), screen);
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        service
            .set_pane_sandbox_override_for_tests("%1", crate::runtime::SandboxConfig::PolicyOnly);
        let prompt = service.dispatch_runtime_control_body(
            r#"{"jsonrpc":"2.0","id":"routed-cancel","method":"agent/shell/command","params":{"idempotency_key":"routed-cancel","input":"implement this"}}"#,
            &primary,
        );
        assert!(prompt.contains(r#""state":"running""#), "{prompt}");
        let provider = RuntimeAutoSizingProvider {
            requests: RefCell::new(Vec::new()),
        };
        assert!(
            service
                .poll_agent_provider_tasks_with_provider(&provider, 1)
                .unwrap()
                .is_empty()
        );
        let child_turn_id = service
            .routed_workflow_for_tests("turn-1")
            .and_then(|workflow| workflow.child_turn_id.clone())
            .expect("routing should queue a managed worker");
        (service, primary, child_turn_id)
    };
    let completed_execution = |turn: &mez_agent::AgentTurnRecord, text: &str| {
        let action = mez_agent::AgentAction {
            id: format!("say-{}", turn.turn_id),

            payload: mez_agent::AgentActionPayload::Say {
                status: mez_agent::SayStatus::Final,
                text: text.to_string(),
                content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
            },
        };
        mez_agent::AgentTurnExecution {
            request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
            response: mez_agent::ModelResponse {
                provider: "runtime-batch".to_string(),
                model: "test".to_string(),
                raw_text: text.to_string(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: None,
                provider_transcript_events: Vec::new(),
            },
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: std::collections::BTreeMap::new(),
            action_results: vec![mez_agent::ActionResult::succeeded(
                turn,
                &action,
                vec![text.to_string()],
                None,
            )],
            final_turn: true,
            terminal_state: AgentTurnState::Completed,
        }
    };

    let (mut worker_service, _worker_primary, worker_turn_id) = setup();
    let worker_turn = worker_service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == worker_turn_id)
        .cloned()
        .expect("managed worker turn should exist");
    let worker_pane_id = worker_turn
        .agent_id
        .strip_prefix("agent-")
        .expect("managed child agent should identify its pane")
        .to_string();
    let worker_profile = worker_service
        .agent_turn_model_profile(&worker_turn.turn_id)
        .expect("managed worker profile should be pinned")
        .clone();
    worker_service
        .stop_agent_turn_for_pane(&worker_pane_id)
        .unwrap();
    let worker_workflow = worker_service
        .routed_workflow_for_tests("turn-1")
        .expect("interrupted worker should retain its parent workflow");
    assert_eq!(
        worker_workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult
    );
    assert!(!worker_workflow.error_explanation_attempted);
    assert!(worker_service.pending_agent_provider_tasks().is_empty());
    assert!(
        worker_service
            .find_pane_descriptor(&worker_pane_id)
            .is_some()
    );
    assert!(worker_service.has_subagent_authority_state(&worker_turn.agent_id));
    assert!(worker_service.interrupted_subagent_awaits_redirection(&worker_turn_id));

    let redirected = worker_service
        .start_agent_prompt_turn(&worker_pane_id, "continue with this guidance")
        .unwrap();
    assert_eq!(
        worker_service
            .routed_workflow_for_tests("turn-1")
            .and_then(|workflow| workflow.child_turn_id.as_deref()),
        Some(redirected.turn_id.as_str())
    );
    assert_eq!(
        worker_service.routed_parent_turn_id_for_child(&redirected.turn_id),
        Some("turn-1".to_string())
    );
    assert_eq!(
        worker_service.agent_turn_model_profile(&redirected.turn_id),
        Some(&worker_profile)
    );
    assert!(worker_service.agent_turn_routing_applied(&redirected.turn_id));
    assert!(
        worker_service
            .subagent_task_parent(&worker_turn_id)
            .is_none()
    );
    assert_eq!(
        worker_service.subagent_task_parent(&redirected.turn_id),
        Some("agent-%1".to_string())
    );

    worker_service
        .stop_agent_turn_for_pane(&worker_pane_id)
        .unwrap();
    let redirected_again = worker_service
        .start_agent_prompt_turn(&worker_pane_id, "continue after more guidance")
        .unwrap();
    let redirected_again_turn = worker_service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == redirected_again.turn_id)
        .cloned()
        .expect("second redirected worker turn should exist");
    assert_eq!(
        worker_service
            .routed_workflow_for_tests("turn-1")
            .and_then(|workflow| workflow.child_turn_id.as_deref()),
        Some(redirected_again.turn_id.as_str())
    );
    assert!(
        worker_service
            .subagent_task_parent(&redirected.turn_id)
            .is_none()
    );
    assert_eq!(
        worker_service.subagent_task_parent(&redirected_again.turn_id),
        Some("agent-%1".to_string())
    );

    let late_execution = completed_execution(&worker_turn, "late superseded worker result");
    assert!(
        worker_service
            .handle_routed_child_execution_result(&worker_turn, &late_execution)
            .unwrap()
    );
    assert_eq!(
        worker_service
            .routed_workflow_for_tests("turn-1")
            .and_then(|workflow| workflow.child_turn_id.as_deref()),
        Some(redirected_again.turn_id.as_str())
    );

    worker_service
        .apply_agent_provider_execution(
            &redirected_again_turn,
            &worker_profile,
            "runtime-batch",
            completed_execution(&redirected_again_turn, "guided worker completed"),
        )
        .unwrap();
    assert_eq!(
        worker_service
            .routed_workflow_for_tests("turn-1")
            .map(|workflow| workflow.phase.clone()),
        Some(mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForHandoff)
    );
    assert!(
        worker_service
            .find_pane_descriptor(&worker_pane_id)
            .is_some()
    );

    let (mut handoff_service, _handoff_primary, worker_turn_id) = setup();
    let worker_turn = handoff_service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == worker_turn_id)
        .cloned()
        .expect("managed worker turn should exist");
    let worker_pane_id = worker_turn
        .agent_id
        .strip_prefix("agent-")
        .expect("managed child agent should identify its pane")
        .to_string();
    let exact_result = "worker completed before handoff cancellation";
    let worker_profile = handoff_service
        .agent_turn_model_profile(&worker_turn.turn_id)
        .expect("managed worker profile should remain pinned")
        .clone();
    handoff_service
        .apply_agent_provider_execution(
            &worker_turn,
            &worker_profile,
            "runtime-batch",
            completed_execution(&worker_turn, exact_result),
        )
        .unwrap();
    let handoff_turn_id = handoff_service
        .routed_workflow_for_tests("turn-1")
        .and_then(|workflow| workflow.child_turn_id.clone())
        .expect("worker completion should queue a handoff turn");
    let _handoff_turn = handoff_service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == handoff_turn_id)
        .cloned()
        .expect("managed handoff turn should exist");
    handoff_service.start_ready_agent_turns().unwrap();
    assert_eq!(
        handoff_service
            .agent_shell_store()
            .get(&worker_pane_id)
            .and_then(|session| session.running_turn_id.as_deref()),
        Some(handoff_turn_id.as_str())
    );
    handoff_service
        .stop_agent_turn_for_pane(&worker_pane_id)
        .unwrap();
    let handoff_workflow = handoff_service
        .routed_workflow_for_tests("turn-1")
        .expect("interrupted handoff should retain the parent workflow");
    assert_eq!(
        handoff_workflow.phase,
        mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForHandoff
    );
    assert!(!handoff_workflow.error_explanation_attempted);
    assert!(handoff_service.pending_agent_provider_tasks().is_empty());
    assert!(
        handoff_service
            .find_pane_descriptor(&worker_pane_id)
            .is_some()
    );

    let redirected_handoff = handoff_service
        .start_agent_prompt_turn(&worker_pane_id, "include the validation evidence")
        .unwrap();
    let redirected_handoff_turn = handoff_service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == redirected_handoff.turn_id)
        .cloned()
        .expect("redirected handoff turn should exist");
    assert_eq!(
        redirected_handoff_turn.initial_capability,
        Some(mez_agent::AgentCapability::RespondOnly)
    );
    assert_eq!(
        handoff_service
            .agent_provider_request_control_for_turn(&redirected_handoff_turn)
            .expect("provider control should preserve the handoff action schema")
            .1,
        Some(mez_agent::ModelInteractionKind::RoutedHandoff)
    );
    assert_eq!(
        handoff_service
            .routed_workflow_for_tests("turn-1")
            .and_then(|workflow| workflow.child_turn_id.as_deref()),
        Some(redirected_handoff.turn_id.as_str())
    );
    assert!(
        handoff_service
            .subagent_task_parent(&handoff_turn_id)
            .is_none()
    );

    let valid_handoff = r#"{"version":1,"result_summary":"Guided routing fix complete","decisions":["preserve the routed workflow"],"evidence":["repeated interruption regression"],"changes":["transferred child ownership"],"validation":["focused test"],"assumptions":[],"unresolved_risks":[],"follow_up_context":[]}"#;
    handoff_service
        .apply_agent_provider_execution(
            &redirected_handoff_turn,
            &worker_profile,
            "runtime-batch",
            completed_execution(&redirected_handoff_turn, valid_handoff),
        )
        .unwrap();
    assert_eq!(
        handoff_service
            .routed_workflow_for_tests("turn-1")
            .map(|workflow| workflow.phase.clone()),
        Some(mez_agent::routed_workflow::RoutedWorkflowPhase::ReadyForPresentation)
    );
    assert_eq!(handoff_service.pending_agent_provider_tasks().len(), 1);
    assert!(
        handoff_service
            .find_pane_descriptor(&worker_pane_id)
            .is_none()
    );
    let parent_context = handoff_service
        .agent_turn_contexts()
        .get("turn-1")
        .expect("parent context should contain the final routed handoff");
    assert_eq!(
        parent_context
            .blocks()
            .iter()
            .filter(|block| {
                block.label == "routed worker exact final result" && block.content == exact_result
            })
            .count(),
        1
    );
    assert!(parent_context.blocks().iter().all(|block| {
        block.label != "routed workflow failure"
            && !block.content.contains("routed handoff was cancelled")
    }));

    let (mut parent_service, _parent_primary, child_turn_id) = setup();
    let child_turn = parent_service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == child_turn_id)
        .cloned()
        .expect("managed worker turn should exist before parent cancellation");
    parent_service
        .running_shell_transactions_mut_for_tests()
        .insert(
            "routed-interrupt".to_string(),
            RunningShellTransactionRef {
                turn_id: child_turn_id.clone(),
                kind: RunningShellTransactionKind::AgentAction {
                    action_id: "routed-interrupt".to_string(),
                },
                pane_id: child_turn.pane_id.clone(),
                command: "sleep 60".to_string(),
                started_at_unix_ms: 0,
                timeout_ms: None,
                pending_input_payload: None,
                observed_output_bytes: 0,
                observed_output_preview: String::new(),
                observed_output_truncated: false,
            },
        );
    parent_service.fail_next_pane_interrupt_write_for_tests();
    let cancellation_error = parent_service.stop_agent_turn_for_pane("%1").unwrap_err();
    assert!(
        cancellation_error
            .message()
            .contains("injected pane interrupt write failure")
    );
    assert_eq!(
        parent_service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == "turn-1")
            .map(|turn| turn.state),
        Some(AgentTurnState::Interrupted)
    );
    assert_eq!(
        parent_service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == child_turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Interrupted)
    );
    assert!(parent_service.routed_workflow_for_tests("turn-1").is_none());
    assert_eq!(parent_service.subagent_task_parent(&child_turn_id), None);
    assert!(parent_service.pending_agent_provider_tasks().is_empty());
    assert!(
        parent_service
            .running_shell_transactions_for_tests()
            .is_empty()
    );
    let late_execution = completed_execution(&child_turn, "late worker result");
    assert!(
        parent_service
            .handle_routed_child_execution_result(&child_turn, &late_execution)
            .unwrap()
    );
    assert!(
        parent_service
            .handle_routed_child_execution_result(&child_turn, &late_execution)
            .unwrap()
    );
    assert!(parent_service.pending_agent_provider_tasks().is_empty());
}
