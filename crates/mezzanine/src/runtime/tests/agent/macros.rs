//! Runtime tests for agent macros behavior.

use super::*;
use mez_agent::AutoSizingRoutingSelection;

mod shared;

/// Verifies `/list-macros` displays the effective pane macro catalog with the
/// same `#macro` invocation syntax accepted by explicit macro prompts. This
/// gives users a discoverable way to inspect configured prompt workflows before
/// invoking one.
#[test]
fn runtime_agent_shell_list_macros_displays_effective_catalog() {
    let config_root = temp_root("runtime-list-macros");
    let macro_dir = config_root.join("macros/release-check");
    fs::create_dir_all(&macro_dir).unwrap();
    fs::write(
        macro_dir.join("MACRO.md"),
        "---\nname: release-check\ndescription: Release readiness workflow\n---\n\n# Macro: release-check\n\n## Steps\n\n1. Inspect release notes.\n2. Summarize release blockers.\n",
    )
    .unwrap();
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(config_root);

    let response = service
        .execute_agent_shell_command(&primary, "/list-macros")
        .unwrap();
    assert!(
        response.contains(r#""body":null"#),
        "the deferred lane acknowledges /list-macros before its catalog read: {response}"
    );
    let response = service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .expect("the deferred /list-macros lane applies its catalog display");

    assert!(response.contains("## Macros"), "{response}");
    assert!(response.contains("Start a prompt with `#`"), "{response}");
    assert!(
        response.contains("`#<macro-name> [additional context]`"),
        "{response}"
    );
    assert!(
        response.contains("| `#release-check` | user | 2 | Release readiness workflow |"),
        "{response}"
    );
}

/// Verifies unknown `#macro` prompt submissions fail before starting provider
/// work and point users to `/list-macros` for discovery.
///
/// Macro execution is implemented by later runtime orchestration work, but the
/// UX layer should already reject misspelled or unavailable macro names instead
/// of treating them as ordinary free-form prompts.
#[test]
fn runtime_agent_shell_unknown_macro_prompt_reports_list_macros_guidance() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(temp_root("runtime-unknown-macro"));

    let response = service
        .execute_agent_shell_command(&primary, "#missing-macro do the work")
        .unwrap();

    assert!(
        response.contains("agent macro error: unknown macro `#missing-macro`"),
        "{response}"
    );
    assert!(response.contains("/list-macros"), "{response}");
    assert!(service.agent_turn_ledger().turns().is_empty());
}

/// Verifies a known `#macro` prompt starts runtime orchestration instead of
/// falling through as an ordinary user prompt. The macro run should create one
/// persistent macro-managed child and give the parent turn the ordered steps,
/// user context, and child recipient needed to drive the sequence.
#[test]
fn runtime_agent_shell_known_macro_prompt_starts_orchestration() {
    let config_root = temp_root("runtime-known-macro");
    let macro_dir = config_root.join("macros/release-check");
    fs::create_dir_all(&macro_dir).unwrap();
    fs::write(
        macro_dir.join("MACRO.md"),
        "---\nname: release-check\ndescription: Release readiness workflow\n---\n\n# Macro: release-check\n\n## Steps\n\n1. /loop inspect release notes for the requested version.\n2. Summarize release blockers.\n",
    )
    .unwrap();
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 40).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(config_root);

    let response = service
        .execute_agent_shell_command(&primary, "#release-check for v1.2")
        .unwrap();

    assert!(response.contains(r#""kind":"turn_started""#), "{response}");
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        pane_text.contains("user> /loop inspect release notes for the requested version."),
        "{pane_text}"
    );
    let step_index = pane_text
        .find("macro release-check (1/2): dispatched to agent-%")
        .expect("parent transcript should include the first macro dispatch status");
    let prompt_index = pane_text
        .find("user> /loop inspect release notes for the requested version.")
        .expect("parent transcript should include the first macro prompt line");
    assert!(step_index < prompt_index, "{pane_text}");
    assert!(
        pane_text.contains("macro release-check: started; 2 steps; worker agent-%"),
        "{pane_text}"
    );
    let macro_children = service.macro_managed_subagent_ids();
    assert_eq!(macro_children.len(), 1, "{macro_children:?}");
    let child_agent_id = &macro_children[0];
    assert!(child_agent_id.starts_with("agent-%"), "{child_agent_id}");
    let child_pane_id = child_agent_id
        .strip_prefix("agent-")
        .expect("macro child agent should identify its pane");
    let loop_state = service
        .agent_loop_state(child_pane_id)
        .expect("macro /loop step should start a loop controller in the child pane");
    assert_eq!(
        loop_state.original_prompt,
        "inspect release notes for the requested version.\n\nUser additional context for this macro invocation:\nfor v1.2"
    );
    let loop_turn_id = service
        .agent_loop_turns_for_tests()
        .iter()
        .find(|(_, loop_turn)| loop_turn.pane_id == child_pane_id)
        .map(|(turn_id, _)| turn_id)
        .expect("macro /loop step should start its first loop-owned work turn");
    let completion = loop_state
        .completion
        .as_ref()
        .expect("macro step should join the logical loop controller result");
    assert_eq!(completion.child_agent_id, *child_agent_id);
    assert!(!service.has_joined_subagent_dependency(loop_turn_id));
    let parent_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.agent_id == "agent-%1")
        .cloned()
        .expect("parent macro orchestration turn should exist");
    let macro_run = service
        .macro_run_for_tests(parent_turn.turn_id.as_str())
        .expect("macro run state should be keyed by parent turn");
    assert_eq!(macro_run.run_id, parent_turn.turn_id);
    assert_eq!(macro_run.parent_turn_id, parent_turn.turn_id);
    assert_eq!(macro_run.parent_agent_id, parent_turn.agent_id);
    assert_eq!(macro_run.parent_pane_id, "%1");
    assert_eq!(macro_run.child_agent_id, *child_agent_id);
    assert_eq!(macro_run.macro_name, "release-check");
    assert_eq!(macro_run.macro_description, "Release readiness workflow");
    assert_eq!(macro_run.invocation_prompt, "#release-check for v1.2");
    assert_eq!(macro_run.invocation_context.as_deref(), Some("for v1.2"));
    assert_eq!(macro_run.current_step, 0);
    assert_eq!(macro_run.steps.len(), 2);
    assert_eq!(macro_run.steps[0].index, 0);
    assert_eq!(
        macro_run.steps[0].scripted_prompt,
        "/loop inspect release notes for the requested version."
    );
    assert_eq!(macro_run.steps[1].index, 1);
    assert_eq!(
        macro_run.steps[1].scripted_prompt,
        "Summarize release blockers."
    );
    let orchestration_context = service
        .agent_turn_contexts()
        .values()
        .map(|context| {
            context
                .blocks()
                .iter()
                .map(|block| block.content.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .find(|content| content.contains("Agent macro invocation: #release-check"))
        .expect("macro orchestration context should exist");
    assert!(
        orchestration_context.contains(&format!(
            "Persistent subagent recipient: agent:{child_agent_id}"
        )),
        "{orchestration_context}"
    );
    assert!(
        orchestration_context.contains("Step 1 has already been sent to the persistent subagent by the runtime; wait for that result before judging whether to continue."),
        "{orchestration_context}"
    );
    assert!(
        orchestration_context.contains(&format!("The runtime submits every later macro step to `agent:{child_agent_id}` after a valid structured judge decision.")),
        "{orchestration_context}"
    );
    assert!(
        orchestration_context.contains("Judge each completed step with one outcome: continue, continue_with_adapted_prompt, stop_failure, or finish_success"),
        "{orchestration_context}"
    );
    assert!(
        orchestration_context.contains("User additional context:\nfor v1.2"),
        "{orchestration_context}"
    );
    assert!(
        orchestration_context.contains("1. /loop inspect release notes for the requested version."),
        "{orchestration_context}"
    );
    assert!(
        orchestration_context.contains("slash commands such as /loop remain valid"),
        "{orchestration_context}"
    );

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a routed `/loop` macro step retains its controller join in place.
///
/// A macro child is already a spawned subagent, so routing must preserve its
/// turn identity and selected profile. The terminal loop result must settle the
/// macro step exactly once without creating a nested routed-worker workflow.
#[test]
fn runtime_agent_macro_routed_loop_resolves_after_in_place_execution() {
    let config_root = temp_root("runtime-macro-routed-loop-terminal-join");
    let macro_dir = config_root.join("macros/release-check");
    fs::create_dir_all(&macro_dir).unwrap();
    fs::write(
        macro_dir.join("MACRO.md"),
        "---\nname: release-check\ndescription: Release readiness workflow\n---\n\n# Macro: release-check\n\n## Steps\n\n1. /loop --limit 1 inspect release notes.\n",
    )
    .unwrap();
    let mut service = test_runtime_service();
    service.set_agent_default_shell_mode(crate::runtime::config::ShellMode::Native);
    service
        .agent_scheduler_mut()
        .set_max_concurrent_agents(1)
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 40).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(config_root);
    service
        .execute_agent_shell_command(&primary, "#release-check")
        .unwrap();
    let macro_parent_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.agent_id == "agent-%1")
        .cloned()
        .expect("parent macro orchestration turn should exist");
    let routed_parent_turn_id = service
        .agent_loop_turns_for_tests()
        .keys()
        .next()
        .cloned()
        .expect("macro loop should create its first work turn");
    let routed_parent_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == routed_parent_turn_id)
        .cloned()
        .expect("routed parent loop turn should exist");
    let worker_profile = service
        .agent_turn_model_profile(&routed_parent_turn_id)
        .expect("routed parent profile should exist")
        .clone();
    service
        .apply_routing_selected_transition(
            &AgentId::opaque(routed_parent_turn.agent_id.clone()).unwrap(),
            &routed_parent_turn_id,
            AutoSizingRoutingSelection {
                selected_profile: worker_profile,
                selected_profile_name: "default".to_string(),
                routing_token_usage_by_model: std::collections::BTreeMap::new(),
                decision_summary: None,
                fallback: None,
            },
        )
        .unwrap();
    let completed_say_execution = |turn: &mez_agent::AgentTurnRecord, text: &str| {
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
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "return the routed result".to_string(),

                    actions: vec![action.clone()],
                }),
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
    assert!(service.agent_turn_routing_applied(&routed_parent_turn_id));
    assert!(
        service
            .routed_workflow_for_tests(&routed_parent_turn_id)
            .is_none()
    );
    let completion = completed_say_execution(&routed_parent_turn, "release notes inspected");

    service
        .emit_subagent_task_result_for_execution(&routed_parent_turn, &completion)
        .unwrap();

    let task_result = service
        .macro_run_for_tests(&macro_parent_turn.turn_id)
        .expect("macro run should advance to judge")
        .steps[0]
        .task_result
        .as_ref()
        .expect("terminal in-place execution should settle the macro step");
    assert!(task_result.success);
    assert!(task_result.output.contains("release notes inspected"));
    assert!(service.has_macro_managed_subagent(&routed_parent_turn.agent_id));
    assert!(!service.has_pending_terminal_subagent_pane_close(&routed_parent_turn.pane_id));
    assert!(
        service
            .find_pane_descriptor(&routed_parent_turn.pane_id)
            .is_some()
    );
    service
        .emit_subagent_task_result_for_execution(&routed_parent_turn, &completion)
        .unwrap();
    assert_eq!(
        service
            .macro_run_for_tests(&macro_parent_turn.turn_id)
            .expect("macro run should remain active")
            .steps
            .iter()
            .filter(|step| step.task_result.is_some())
            .count(),
        1
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a completed macro step asks the main model for a structured judge
/// decision and lets the runtime dispatch the next scripted step itself. This
/// protects harness-owned continuation from regressing to a parent MAAP
/// `send_message` requirement after the first child step finishes.
#[test]
fn runtime_agent_macro_judge_dispatches_next_step_after_child_result() {
    macro_judge_next_step_fixture(MacroJudgeFixture::Unbudgeted);
}

/// The accounted reducer retains its decision at zero. Only a fresh writer
/// claim after a durable lift can admit the original second child step.
#[test]
fn runtime_budget_macro_judge_does_not_dispatch_without_effect_claim() {
    macro_judge_next_step_fixture(MacroJudgeFixture::BudgetedContinue);
}

#[test]
fn runtime_budget_macro_judge_can_stop_without_a_new_effect_claim() {
    macro_judge_next_step_fixture(MacroJudgeFixture::BudgetedStop);
}

#[test]
fn runtime_budget_macro_judge_grant_cannot_restart_a_stopped_run() {
    macro_judge_next_step_fixture(MacroJudgeFixture::StopBeforeHandoff);
}

#[derive(Clone, Copy)]
enum MacroJudgeFixture {
    Unbudgeted,
    BudgetedContinue,
    BudgetedStop,
    StopBeforeHandoff,
}

fn macro_judge_next_step_fixture(case: MacroJudgeFixture) {
    let config_root = temp_root("runtime-macro-judge-next-step");
    let macro_dir = config_root.join("macros/release-check");
    fs::create_dir_all(&macro_dir).unwrap();
    fs::write(
        macro_dir.join("MACRO.md"),
        "---\nname: release-check\ndescription: Release readiness workflow\n---\n\n# Macro: release-check\n\n## Steps\n\n1. Inspect release notes.\n2. Summarize release blockers.\n",
    )
    .unwrap();
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 40).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(config_root);

    let response = service
        .execute_agent_shell_command(&primary, "#release-check for v1.2")
        .unwrap();
    assert!(response.contains(r#""kind":"turn_started""#), "{response}");
    let parent_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.agent_id == "agent-%1")
        .cloned()
        .expect("parent macro orchestration turn should exist");
    let first_child_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.cooperation_mode.as_deref() == Some("macro-step"))
        .cloned()
        .expect("first runtime-owned macro step should create a child turn");
    let child_agent = AgentId::opaque(first_child_turn.agent_id.clone()).unwrap();
    let registered = service
        .message_service()
        .discover_agents_filtered_session_wide(None, None, None, None, None, &[]);
    assert_eq!(
        service
            .message_service()
            .registered_identity(&child_agent)
            .and_then(|identity| identity.objective.as_deref()),
        Some("Inspect release notes."),
        "{registered:?}"
    );

    service
        .agent_turn_ledger_mut()
        .finish_turn(&first_child_turn.turn_id, AgentTurnState::Completed)
        .unwrap();
    service
        .emit_subagent_task_result_for_state(&first_child_turn, AgentTurnState::Completed)
        .unwrap();
    assert_eq!(
        service.macro_judge_step_index_for_turn(&parent_turn.turn_id),
        Some(0)
    );

    assert!(
        service
            .find_pane_descriptor(&first_child_turn.pane_id)
            .is_some()
    );
    assert!(
        service
            .agent_shell_store()
            .get(&first_child_turn.pane_id)
            .is_some()
    );
    assert!(service.has_subagent_lineage(&first_child_turn.agent_id));
    assert!(service.has_subagent_scope_declaration(&first_child_turn.agent_id));
    assert!(service.has_macro_managed_subagent(&first_child_turn.agent_id));
    assert!(!service.has_pending_terminal_subagent_pane_close(&first_child_turn.pane_id));

    let stopping = matches!(case, MacroJudgeFixture::BudgetedStop);
    let judge_provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: if stopping {
                r#"{"outcome":"stop_failure","step_success":false,"rationale":"step one failed review","adapted_prompt":null,"user_message":"Need revised release notes"}"#
            } else {
                r#"{"outcome":"continue","step_success":true,"rationale":"step one satisfied its intent","adapted_prompt":null,"user_message":null}"#
            }.to_owned(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: None,
            provider_transcript_events: Vec::new(),
        },
    };
    if !matches!(case, MacroJudgeFixture::Unbudgeted) {
        use crate::runtime::RuntimeBudgetNativeClaimPreparation;
        use crate::storage::token_usage::TokenUsageStore;
        use crate::storage::token_usage::budget::operations::BudgetPolicyOperation;
        use crate::storage::token_usage::budget::policy_projection::{
            BudgetConfigPolicy, BudgetPolicyPublication,
        };
        use mez_agent::token_budget::{BudgetOverride, BudgetReceiptId, TokenLimit};
        use std::os::unix::fs::PermissionsExt;

        let ledger_root = temp_root("macro-judge-budget-ledger");
        fs::set_permissions(&ledger_root, fs::Permissions::from_mode(0o700)).unwrap();
        let store = TokenUsageStore::new(ledger_root.join("usage.sqlite"));
        store.initialize(1).unwrap();
        service.set_token_usage_store(store.clone());
        service.set_agent_transcript_store(crate::storage::transcript::AgentTranscriptStore::new(
            ledger_root.join("transcripts"),
        ));
        let profile = runtime_model_profile("runtime-batch", "test");
        let request = service
            .macro_judge_request_for_turn(&parent_turn, &profile, 0)
            .unwrap();
        let parent_agent = AgentId::opaque(parent_turn.agent_id.clone()).unwrap();
        service.set_agent_turn_model_profile(&parent_turn.turn_id, profile);
        service.enable_runtime_budget_membership_for_tests();
        service.use_provider_settlement_effect_adapter();
        let execution = mez_agent::AgentTurnExecution {
            request,
            response: judge_provider.response,
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: Default::default(),
            action_results: Vec::new(),
            // The auxiliary request finished; its parent macro has not.
            final_turn: false,
            terminal_state: AgentTurnState::Running,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let id = &parent_turn.turn_id;
            let membership = service
                .prepare_runtime_budget_membership(id)
                .unwrap()
                .unwrap();
            let outcome = tokio::task::spawn_blocking(move || membership.execute())
                .await
                .unwrap();
            service.apply_runtime_budget_membership(outcome).unwrap();
            let (member, _) = store
                .budget_membership(&parent_turn.conversation_id)
                .unwrap()
                .unwrap();
            let publication = BudgetPolicyPublication {
                namespace: member.namespace.clone(),
                id: BudgetReceiptId::new("macro-policy").unwrap(),
                expected_revision: 0,
                previous_digest: "a".repeat(64),
                proposed: BudgetConfigPolicy {
                    source: "primary".into(),
                    digest: "b".repeat(64),
                    limits: Default::default(),
                },
                supersedes: None,
            };
            let writer = store.clone();
            tokio::task::spawn_blocking(move || {
                writer
                    .begin_budget_policy_publication(&publication)
                    .unwrap();
                writer
                    .reconcile_budget_policy_publication(&publication, &publication.proposed.digest)
                    .unwrap();
            })
            .await
            .unwrap();
            let set_limit = |id: &str, limit| {
                let op = BudgetPolicyOperation {
                    id: id.to_owned(),
                    namespace: member.namespace.clone(),
                    root: member.root.clone(),
                    input: Some(BudgetOverride::Explicit(limit)),
                    output: None,
                };
                let writer = store.clone();
                tokio::task::spawn_blocking(move || writer.commit_budget_policy(&op))
            };
            let step_count = |service: &RuntimeSessionService| {
                service
                    .agent_turn_ledger()
                    .turns()
                    .iter()
                    .filter(|turn| turn.cooperation_mode.as_deref() == Some("macro-step"))
                    .count()
            };
            set_limit("macro-zero", TokenLimit::Limited(0))
                .await
                .unwrap()
                .unwrap();
            let applied = Box::pin(service.apply_accounted_provider_completed_transition(
                &parent_agent,
                id,
                execution,
            ))
            .await
            .unwrap();
            assert!(applied.applied);
            assert_eq!(
                step_count(&service),
                1,
                "judge completion issued without a writer claim"
            );
            let effects = service.drain_provider_settlement_transition().side_effects;
            if stopping {
                assert!(service.macro_run_for_tests(id).is_none());
                assert_eq!(
                    service.agent_turn_ledger().turn(id).unwrap().state,
                    AgentTurnState::Failed
                );
                assert!(!service.has_macro_managed_subagent(&first_child_turn.agent_id));
                assert!(!effects.iter().any(|effect| matches!(effect,
                    crate::runtime::RuntimeSideEffect::SettleAgentProviderPersistence { work }
                        if work.turn.turn_id == *id && work.is_metadata_phase()
                )));
                return;
            }
            let [crate::runtime::RuntimeSideEffect::SettleAgentProviderPersistence { work }] =
                effects.as_slice()
            else {
                panic!("expected the original judge writer offer");
            };
            assert_eq!(&work.turn.turn_id, id);
            assert!(work.is_metadata_phase());
            let retained = service.macro_run_for_tests(id).unwrap();
            assert!(retained.steps[0].task_result.as_ref().unwrap().success);
            assert!(retained.steps[0].judgment.is_none());
            assert!(!service.has_joined_subagent_dependency(&first_child_turn.turn_id));
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_persistence_claim(work)
            else {
                panic!("original judge writer query missing");
            };
            let denied = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(denied.writer_numerically_denied_for_tests());
            assert!(
                !Box::pin(service.finish_budget_inline_phase(*denied))
                    .await
                    .unwrap()
            );
            assert_eq!(step_count(&service), 1);
            assert_eq!(service.macro_judge_step_index_for_turn(id), Some(0));

            set_limit("macro-lift", TokenLimit::Unlimited)
                .await
                .unwrap()
                .unwrap();
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                service.prepare_budget_persistence_claim(work)
            else {
                panic!("held judge decision did not qualify for a fresh writer observation");
            };
            let granted = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(granted.writer_claimed_for_tests());
            assert_eq!(
                step_count(&service),
                1,
                "a joined grant alone must not admit the child"
            );
            if matches!(case, MacroJudgeFixture::StopBeforeHandoff) {
                service
                    .stop_agent_turn_for_pane(&parent_turn.pane_id)
                    .unwrap();
                assert!(
                    !Box::pin(service.finish_budget_inline_phase(*granted))
                        .await
                        .unwrap()
                );
                assert_eq!(step_count(&service), 1);
                assert_eq!(
                    service.agent_turn_ledger().turn(id).unwrap().state,
                    AgentTurnState::Interrupted
                );
                assert!(matches!(
                    service.prepare_budget_persistence_claim(work),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
                return;
            }
            assert!(
                Box::pin(service.finish_budget_inline_phase(*granted))
                    .await
                    .unwrap()
            );
            assert_eq!(step_count(&service), 2);
            let run = service.macro_run_for_tests(id).unwrap();
            assert_eq!(
                run.steps[1].submitted_prompt.as_deref(),
                Some("Summarize release blockers.")
            );
            assert!(matches!(
                service.prepare_budget_persistence_claim(work),
                RuntimeBudgetNativeClaimPreparation::Refused
            ));
        });
        service.terminate_all_pane_processes().unwrap();
        drop((service, store, runtime));
        fs::remove_dir_all(&ledger_root).unwrap();
        assert!(!ledger_root.exists());
        return;
    }
    service
        .execute_agent_turn_with_provider(
            &parent_turn.turn_id,
            &judge_provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    let macro_run = service
        .macro_run_for_tests(parent_turn.turn_id.as_str())
        .expect("macro should continue after a valid judge decision");
    assert_eq!(macro_run.current_step, 1);
    assert!(macro_run.steps[0].task_result.as_ref().unwrap().success);
    assert_eq!(
        macro_run.steps[0].judgment.as_ref().unwrap().outcome,
        mez_agent::MacroJudgeOutcome::Continue
    );
    assert_eq!(
        macro_run.steps[1].submitted_prompt.as_deref(),
        Some("Summarize release blockers.")
    );
    let second_child_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| {
            turn.cooperation_mode.as_deref() == Some("macro-step")
                && turn.turn_id != first_child_turn.turn_id
        })
        .expect("judge continuation should dispatch the next child step");
    assert_eq!(
        second_child_turn.parent_turn_id.as_deref(),
        Some(parent_turn.turn_id.as_str())
    );
    assert_eq!(second_child_turn.agent_id, first_child_turn.agent_id);
    assert_eq!(second_child_turn.pane_id, first_child_turn.pane_id);
    assert!(service.has_joined_subagent_dependency(&second_child_turn.turn_id));
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        pane_text.contains("user> Summarize release blockers."),
        "{pane_text}"
    );
    let step_index = pane_text
        .find("macro release-check (2/2): judge continued; dispatched to agent-%")
        .expect("parent transcript should include the continued macro dispatch status");
    let prompt_index = pane_text
        .find("user> Summarize release blockers.")
        .expect("parent transcript should include the continued macro prompt line");
    assert!(step_index < prompt_index, "{pane_text}");
    assert!(
        pane_text.contains("macro release-check (1/2): result received; evaluating"),
        "{pane_text}"
    );

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a failed macro step remains available for judge evaluation.
///
/// A child task failure is context, not an immediate parent failure. The macro
/// parent resumes its judge request while retaining the persistent worker, its
/// authority, and its pane so the judge can retry, continue, or stop the run.
#[test]
fn runtime_agent_macro_failed_step_waits_for_judge_and_retains_worker() {
    let config_root = temp_root("runtime-macro-failed-step-waits-for-judge");
    let macro_dir = config_root.join("macros/release-check");
    fs::create_dir_all(&macro_dir).unwrap();
    fs::write(
        macro_dir.join("MACRO.md"),
        "---\nname: release-check\ndescription: Release readiness workflow\n---\n\n# Macro: release-check\n\n## Steps\n\n1. Inspect release notes.\n2. Summarize release blockers.\n",
    )
    .unwrap();
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 40).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(config_root);

    service
        .execute_agent_shell_command(&primary, "#release-check for v1.2")
        .unwrap();
    let parent_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.agent_id == "agent-%1")
        .cloned()
        .expect("parent macro orchestration turn should exist");
    let child_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.cooperation_mode.as_deref() == Some("macro-step"))
        .cloned()
        .expect("runtime-owned macro step should create a child turn");

    service
        .complete_running_agent_turn_and_start_ready(
            &child_turn,
            AgentTurnState::Failed,
            "macro_step_failed",
        )
        .unwrap();

    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == parent_turn.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Running)
    );
    assert_eq!(
        service.macro_judge_step_index_for_turn(&parent_turn.turn_id),
        Some(0)
    );
    let failed_task_result = service
        .macro_run_for_tests(parent_turn.turn_id.as_str())
        .and_then(|run| run.steps[0].task_result.as_ref())
        .expect("failed child result should remain available to the judge");
    assert!(!failed_task_result.success);
    assert!(service.agent_provider_task_is_pending(&parent_turn.turn_id));
    assert!(service.has_macro_managed_subagent(&child_turn.agent_id));
    assert!(service.has_subagent_lineage(&child_turn.agent_id));
    assert!(service.has_subagent_scope_declaration(&child_turn.agent_id));
    assert!(service.find_pane_descriptor(&child_turn.pane_id).is_some());
    assert!(
        service
            .agent_shell_store()
            .get(&child_turn.pane_id)
            .is_some()
    );
    assert!(!service.has_pending_terminal_subagent_pane_close(&child_turn.pane_id));
    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| turn.cooperation_mode.as_deref() == Some("macro-step"))
            .count(),
        1
    );

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a recoverable macro judge retry decision resubmits the same
/// scripted step to the persistent macro subagent without advancing. This
/// protects incomplete-but-fixable subagent output from forcing macro failure
/// or incorrectly continuing to a later scripted step.
#[test]
fn runtime_agent_macro_judge_retries_current_step_after_child_result() {
    let config_root = temp_root("runtime-macro-judge-retry-current-step");
    let macro_dir = config_root.join("macros/release-check");
    fs::create_dir_all(&macro_dir).unwrap();
    fs::write(
        macro_dir.join("MACRO.md"),
        "---\nname: release-check\ndescription: Release readiness workflow\n---\n\n# Macro: release-check\n\n## Steps\n\n1. Inspect release notes.\n2. Summarize release blockers.\n",
    )
    .unwrap();
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 40).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(config_root);

    let response = service
        .execute_agent_shell_command(&primary, "#release-check for v1.2")
        .unwrap();
    assert!(response.contains(r#""kind":"turn_started""#), "{response}");
    let parent_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.agent_id == "agent-%1")
        .cloned()
        .expect("parent macro orchestration turn should exist");
    let first_child_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.cooperation_mode.as_deref() == Some("macro-step"))
        .cloned()
        .expect("first runtime-owned macro step should create a child turn");

    service
        .agent_turn_ledger_mut()
        .finish_turn(&first_child_turn.turn_id, AgentTurnState::Failed)
        .unwrap();
    service
        .emit_subagent_task_result_for_state(&first_child_turn, AgentTurnState::Failed)
        .unwrap();
    assert_eq!(
        service.macro_judge_step_index_for_turn(&parent_turn.turn_id),
        Some(0)
    );
    let failed_task_result = service
        .macro_run_for_tests(parent_turn.turn_id.as_str())
        .and_then(|run| run.steps[0].task_result.as_ref())
        .expect("failed child result should reach the macro judge");
    assert!(!failed_task_result.success);
    assert!(service.agent_provider_task_is_pending(&parent_turn.turn_id));

    let judge_provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: r#"{"outcome":"retry_current_step","step_success":false,"rationale":"subagent asked for clarification but can retry with a direct prompt","adapted_prompt":"Inspect release notes directly and list blockers.","user_message":null}"#
                .to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: None,
            provider_transcript_events: Vec::new(),
        },
    };
    service
        .execute_agent_turn_with_provider(
            &parent_turn.turn_id,
            &judge_provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    let macro_run = service
        .macro_run_for_tests(parent_turn.turn_id.as_str())
        .expect("macro should remain active after retrying a recoverable step");
    assert_eq!(macro_run.current_step, 0);
    assert_eq!(
        macro_run.steps[0].submitted_prompt.as_deref(),
        Some("Inspect release notes directly and list blockers.")
    );
    assert!(macro_run.steps[0].task_result.is_none());
    assert!(macro_run.steps[0].judgment.is_none());
    assert!(macro_run.steps[1].submitted_prompt.is_none());
    let retry_child_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| {
            turn.cooperation_mode.as_deref() == Some("macro-step")
                && turn.turn_id != first_child_turn.turn_id
        })
        .expect("judge retry should dispatch another child turn for the current step");
    assert_eq!(
        retry_child_turn.parent_turn_id.as_deref(),
        Some(parent_turn.turn_id.as_str())
    );
    assert!(service.has_joined_subagent_dependency(&retry_child_turn.turn_id));
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        pane_text.contains("user> Inspect release notes directly and list blockers."),
        "{pane_text}"
    );
    assert!(
        pane_text.contains("macro release-check (1/2): judge requested retry attempt 2:"),
        "{pane_text}"
    );

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a macro judge stop-failure decision after a successful child result
/// fully fails the parent turn and closes the persistent macro subagent.
///
/// Child `task_result.success` only reports transport-level task completion. The
/// macro judge can still reject the returned content semantically; that failure
/// path must tear down the macro-managed child and finish the parent shell turn
/// instead of leaving the parent failed only in the ledger with a live subagent.
#[test]
fn runtime_agent_macro_judge_stop_failure_closes_successful_child_subagent() {
    let config_root = temp_root("runtime-macro-judge-stop-failure-closes-child");
    let macro_dir = config_root.join("macros/release-check");
    fs::create_dir_all(&macro_dir).unwrap();
    fs::write(
        macro_dir.join("MACRO.md"),
        "---\nname: release-check\ndescription: Release readiness workflow\n---\n\n# Macro: release-check\n\n## Steps\n\n1. Inspect release notes.\n2. Summarize release blockers.\n",
    )
    .unwrap();
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 40).unwrap(), 120)
        .unwrap();
    // The accepted pane-mode parent has no native process yet; successful
    // local delegation must still retain its genuine child cleanup obligation.
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(config_root);

    let response = service
        .execute_agent_shell_command(&primary, "#release-check for v1.2")
        .unwrap();
    assert!(response.contains(r#""kind":"turn_started""#), "{response}");
    let parent_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.agent_id == "agent-%1")
        .cloned()
        .expect("parent macro orchestration turn should exist");
    let first_child_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.cooperation_mode.as_deref() == Some("macro-step"))
        .cloned()
        .expect("first runtime-owned macro step should create a child turn");
    let child_agent_id = first_child_turn.agent_id.clone();
    let child_pane_id = first_child_turn.pane_id.clone();

    let child_pid = service
        .primary_pid_for_live_pane_process(&child_pane_id)
        .unwrap();
    let child_token = mez_mux::process::process_start_token_for_pid(child_pid).unwrap();
    service
        .complete_running_agent_turn_and_start_ready(
            &first_child_turn,
            AgentTurnState::Completed,
            "generated macro child completed",
        )
        .unwrap();
    assert_eq!(
        service.macro_judge_step_index_for_turn(&parent_turn.turn_id),
        Some(0)
    );

    let judge_provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: r#"{"outcome":"stop_failure","step_success":false,"rationale":"child asked for clarification instead of inspecting","adapted_prompt":null,"user_message":"the subagent did not perform the requested inspection"}"#
                .to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: None,
            provider_transcript_events: Vec::new(),
        },
    };
    service
        .execute_agent_turn_with_provider(
            &parent_turn.turn_id,
            &judge_provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == parent_turn.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Failed)
    );
    assert!(
        service
            .agent_shell_store()
            .get("%1")
            .is_some_and(|session| {
                session.running_turn_id.as_deref() != Some(parent_turn.turn_id.as_str())
            })
    );
    assert!(!service.has_macro_run(parent_turn.turn_id.as_str()));
    assert!(!service.has_macro_managed_subagent(&child_agent_id));
    assert_ne!(
        mez_mux::process::process_start_token_for_pid(child_pid),
        Some(child_token)
    );
    assert!(!service.has_subagent_lineage(&child_agent_id));
    assert!(!service.has_subagent_scope_declaration(&child_agent_id));
    assert!(service.agent_shell_store().get(&child_pane_id).is_none());
    assert!(
        service
            .session()
            .windows()
            .iter()
            .flat_map(|window| window.panes())
            .all(|pane| pane.id.as_str() != child_pane_id)
    );
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        pane_text.contains("macro release-check (1/2): stopped: the subagent did not perform the requested inspection"),
        "{pane_text}"
    );
    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a final-step macro judge finish-success decision closes the
/// persistent macro subagent and completes the parent shell turn.
///
/// Successful macro completion must use the same terminal lifecycle cleanup as
/// other finished parent turns so the runtime does not leave the controlling
/// turn running or the persistent child pane alive after the last scripted
/// step succeeds.
#[test]
fn runtime_agent_macro_judge_finish_success_closes_child_subagent_and_completes_parent_turn() {
    let config_root = temp_root("runtime-macro-judge-finish-success-closes-child");
    let macro_dir = config_root.join("macros/release-check");
    fs::create_dir_all(&macro_dir).unwrap();
    fs::write(
        macro_dir.join("MACRO.md"),
        "---\nname: release-check\ndescription: Release readiness workflow\n---\n\n# Macro: release-check\n\n## Steps\n\n1. Inspect release notes.\n",
    )
    .unwrap();
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(120, 40).unwrap(), 120)
        .unwrap();
    // The accepted pane-mode parent has no native process yet; successful
    // local delegation must still retain its genuine child cleanup obligation.
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_config_root(config_root);

    let response = service
        .execute_agent_shell_command(&primary, "#release-check for v1.2")
        .unwrap();
    assert!(response.contains(r#""kind":"turn_started""#), "{response}");
    let parent_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.agent_id == "agent-%1")
        .cloned()
        .expect("parent macro orchestration turn should exist");
    let child_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.cooperation_mode.as_deref() == Some("macro-step"))
        .cloned()
        .expect("final runtime-owned macro step should create a child turn");
    let child_agent_id = child_turn.agent_id.clone();
    let child_pane_id = child_turn.pane_id.clone();

    let child_pid = service
        .primary_pid_for_live_pane_process(&child_pane_id)
        .unwrap();
    let child_token = mez_mux::process::process_start_token_for_pid(child_pid).unwrap();
    service
        .complete_running_agent_turn_and_start_ready(
            &child_turn,
            AgentTurnState::Completed,
            "generated macro child completed",
        )
        .unwrap();
    assert_eq!(
        service.macro_judge_step_index_for_turn(&parent_turn.turn_id),
        Some(0)
    );

    let judge_provider = RuntimeBatchProvider {
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".to_string(),
            model: "test".to_string(),
            raw_text: r#"{"outcome":"finish_success","step_success":true,"rationale":"the only scripted step completed successfully","adapted_prompt":null,"user_message":null}"#
                .to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: None,
            provider_transcript_events: Vec::new(),
        },
    };
    service
        .execute_agent_turn_with_provider(
            &parent_turn.turn_id,
            &judge_provider,
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();

    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == parent_turn.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Completed)
    );
    assert!(
        service
            .agent_shell_store()
            .get("%1")
            .is_some_and(|session| {
                session.running_turn_id.as_deref() != Some(parent_turn.turn_id.as_str())
            })
    );
    assert!(!service.has_macro_run(parent_turn.turn_id.as_str()));
    assert!(!service.has_macro_managed_subagent(&child_agent_id));
    assert_ne!(
        mez_mux::process::process_start_token_for_pid(child_pid),
        Some(child_token)
    );
    assert!(!service.has_subagent_lineage(&child_agent_id));
    assert!(!service.has_subagent_scope_declaration(&child_agent_id));
    assert!(service.agent_shell_store().get(&child_pane_id).is_none());
    assert!(
        service
            .session()
            .windows()
            .iter()
            .flat_map(|window| window.panes())
            .all(|pane| pane.id.as_str() != child_pane_id)
    );
    let pane_text = service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        pane_text.contains("macro release-check (1/1): completed"),
        "{pane_text}"
    );

    service.terminate_all_pane_processes().unwrap();
}

/// Verifies a joined child failure without a shell binding resumes its parent.
///
/// Child cleanup can report failure without a live child shell. The parent must
/// retain that result as context and leave dependency waiting for provider
/// continuation instead of failing with the child.
#[test]
fn runtime_joined_child_failure_without_shell_session_settles_parent() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(90, 30).unwrap(), 120)
        .unwrap();
    let child_pane = service
        .session
        .split_active_pane(&primary, SplitDirection::Horizontal)
        .unwrap();
    for pane in ["%1", child_pane.as_str()] {
        service
            .agent_shell_store_mut()
            .enter_or_resume(pane)
            .unwrap();
        let mut screen = TerminalScreen::new(Size::new(24, 5).unwrap(), 10).unwrap();
        screen.feed(b"ready\n");
        service.set_pane_screen(pane.to_string(), screen);
    }

    let parent = service
        .start_agent_prompt_turn("%1", "parent macro")
        .unwrap();
    let child = service
        .start_agent_prompt_turn(child_pane.as_str(), "macro step")
        .unwrap();
    let parent_turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == parent.turn_id)
        .cloned()
        .unwrap();
    let action = mez_agent::AgentAction {
        id: "macro-step-1".to_string(),

        payload: mez_agent::AgentActionPayload::SendMessage {
            expect_reply: false,
            recipient: format!("agent:{}", child.agent_id),
            scope: None,
            content_type: "text/plain; charset=utf-8".to_string(),
            payload: "step one".to_string(),
            correlation_id: None,
        },
    };
    service.agent_turn_executions_mut().insert(
        parent.turn_id.clone(),
        mez_agent::AgentTurnExecution {
            request: runtime_model_request_fixture_for_agent(&parent.turn_id, &parent.agent_id),
            response: mez_agent::ModelResponse {
                provider: "runtime-batch".to_string(),
                model: "test".to_string(),
                raw_text: "send macro step".to_string(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "test macro action batch".to_string(),

                    actions: vec![action.clone()],
                }),
                provider_transcript_events: Vec::new(),
            },
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: std::collections::BTreeMap::new(),
            action_results: vec![mez_agent::ActionResult::running(
                &parent_turn,
                &action,
                vec!["waiting for macro step".to_string()],
                None,
            )],
            final_turn: false,
            terminal_state: AgentTurnState::Running,
        },
    );
    let parent_execution = service
        .agent_turn_executions()
        .get(&parent.turn_id)
        .unwrap()
        .clone();
    service
        .append_agent_execution_chronology(&parent_turn, &parent_execution)
        .unwrap();
    service.insert_joined_subagent_dependency(
        child.turn_id.clone(),
        JoinedSubagentDependency {
            parent_turn_id: parent.turn_id.clone(),
            parent_action_id: "macro-step-1".to_string(),
            child_turn_id: child.turn_id.clone(),
            child_agent_id: child.agent_id.clone(),
            child_display_name: Some("macro child".to_string()),
            budget_root: None,
        },
    );
    service.remove_pending_agent_provider_task(&parent.turn_id);
    service
        .agent_scheduler_mut()
        .wait_running(&parent.turn_id)
        .unwrap();
    service
        .agent_turn_ledger_mut()
        .finish_turn(&parent.turn_id, AgentTurnState::Blocked)
        .unwrap();

    let child_record = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == child.turn_id)
        .cloned()
        .unwrap();
    service
        .finish_agent_turn_without_shell_session(&child_record, AgentTurnState::Failed)
        .unwrap();

    assert!(!service.has_joined_subagent_dependency(&child.turn_id));
    assert!(service.agent_provider_task_is_pending(&parent.turn_id));
    let execution = service
        .agent_turn_executions()
        .get(&parent.turn_id)
        .expect("parent execution should remain available for continuation");
    let result = execution.action_results.first().unwrap();
    assert_eq!(result.status, mez_agent::ActionStatus::Succeeded);
    assert!(
        result
            .structured_content_json
            .as_deref()
            .is_some_and(|content| content.contains(r#""success":false"#))
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == parent.turn_id)
            .map(|turn| turn.state),
        Some(AgentTurnState::Running)
    );
}
