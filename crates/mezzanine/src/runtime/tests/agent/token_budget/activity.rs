//! Real activated memberships and native reads project one root's inhibition.
//! Physical provider-to-native claim coverage lives in budget_receipts.

use super::*;
use crate::storage::token_usage::budget::operations::BudgetPolicyOperation;
use crate::storage::token_usage::budget::policy_projection::{
    BudgetConfigPolicy, BudgetPolicyPublication,
};
use mez_agent::token_budget::{BudgetLimits, BudgetOverride, BudgetReceiptId, TokenLimit};

async fn prepare(scene: &mut Scene, turn: &AgentTurnRecord) {
    let work = scene
        .service
        .prepare_agent_provider_work(&turn.turn_id)
        .unwrap();
    let outcome = RuntimeSessionService::execute_agent_provider_preparation(work).await;
    scene
        .service
        .apply_agent_provider_preparation(outcome)
        .unwrap();
    assert!(scene.service.runtime_budget_membership_is_ready(turn));
}

async fn policy(scene: &Scene, limits: BudgetLimits) {
    let store = scene.store.clone();
    tokio::task::spawn_blocking(move || {
        let projection = store.budget_policy_projection().unwrap();
        let op = BudgetPolicyPublication {
            namespace: projection.namespace,
            id: BudgetReceiptId::new(crate::storage::token_usage::new_token_usage_event_id())
                .unwrap(),
            expected_revision: projection.revision,
            previous_digest: projection
                .committed
                .as_ref()
                .map_or_else(|| "a".repeat(64), |p| p.digest.clone()),
            proposed: BudgetConfigPolicy {
                source: "primary".into(),
                digest: format!("{:064x}", projection.revision + 1),
                limits,
            },
            supersedes: None,
        };
        store.begin_budget_policy_publication(&op).unwrap();
        store
            .reconcile_budget_policy_publication(&op, &op.proposed.digest)
            .unwrap();
    })
    .await
    .unwrap();
}

async fn observe(scene: &mut Scene, turn: &AgentTurnRecord) {
    let work = scene
        .service
        .prepare_budget_activity_read(&turn.turn_id)
        .unwrap()
        .unwrap();
    let read = tokio::task::spawn_blocking(move || work.execute())
        .await
        .unwrap();
    assert!(scene.service.apply_budget_activity_read(*read));
}

/// An inert PTY sink exercises wrapper transfer without executing the command.
/// Staged pane actions lack a writer claim, even after a sufficient edit;
/// ordinary pane mode continues to transfer the same valid command.
#[tokio::test]
async fn runtime_budget_exhausted_pane_shell_cannot_transfer_unclaimed_action() {
    Box::pin(qualify_pane_shell_transfer(true)).await;
    Box::pin(qualify_pane_shell_transfer(false)).await;
}

async fn qualify_pane_shell_transfer(staged: bool) {
    let mut scene = Scene::new();
    scene
        .service
        .attach_primary("primary", true, Size::new(120, 30).unwrap(), 120)
        .unwrap();
    scene
        .service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    mark_test_pane_ready(&mut scene.service, "%1");
    scene
        .service
        .permission_policy_mut()
        .set_approval_bypass(true);
    let turn = if staged {
        let turn = scene.start();
        prepare(&mut scene, &turn).await;
        policy(
            &scene,
            BudgetLimits {
                input: TokenLimit::Limited(0),
                output: TokenLimit::Unlimited,
            },
        )
        .await;
        observe(&mut scene, &turn).await;
        turn
    } else {
        let started = scene
            .service
            .start_agent_prompt_turn("%1", "ordinary pane transfer control")
            .unwrap();
        scene
            .service
            .agent_turn_ledger()
            .turn(&started.turn_id)
            .unwrap()
            .clone()
    };
    let action = mez_agent::AgentAction {
        id: "budget-pane-shell".into(),
        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Harmless pane budget fixture".into(),
            command: "pwd".into(),
            interactive: false,
            stateful: false,
            timeout_ms: None,
        },
    };
    let dispatch = |scene: &mut Scene| {
        let transferred = scene
            .service
            .dispatch_shell_action_to_pane_for_tests(&turn, &action, "pwd", None)
            .unwrap();
        let registered = !scene
            .service
            .running_shell_transactions_for_tests()
            .is_empty();
        (transferred, registered)
    };
    let first = dispatch(&mut scene);
    let after_lift = if staged && first == (false, false) {
        policy(&scene, BudgetLimits::default()).await;
        observe(&mut scene, &turn).await;
        Some(dispatch(&mut scene))
    } else {
        None
    };
    drop(scene);
    if staged {
        assert_eq!(first, (false, false), "exhausted pane transfer was issued");
        assert_eq!(
            after_lift,
            Some((false, false)),
            "policy lift is not a grant"
        );
    } else {
        assert_eq!(first, (true, true), "ordinary pane transfer changed");
    }
}

#[tokio::test]
async fn runtime_budget_deferred_pane_shell_does_not_schedule_recovery_after_lift() {
    let mut scene = Scene::new();
    let turn = scene.start();
    prepare(&mut scene, &turn).await;
    policy(
        &scene,
        BudgetLimits {
            input: TokenLimit::Limited(0),
            output: TokenLimit::Unlimited,
        },
    )
    .await;
    observe(&mut scene, &turn).await;
    let action = mez_agent::AgentAction {
        id: "retained-pane-shell".into(),
        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Inspect fixture working directory".into(),
            command: "pwd".into(),
            interactive: false,
            stateful: false,
            timeout_ms: None,
        },
    };
    let execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".into(),
            model: "test".into(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "Retain original pane action".into(),
                actions: vec![action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results: vec![mez_agent::ActionResult::running(
            &turn,
            &action,
            Vec::new(),
            None,
        )],
        final_turn: false,
        terminal_state: AgentTurnState::Running,
    };
    scene
        .service
        .agent_turn_executions_mut()
        .insert(turn.turn_id.clone(), execution.clone());
    policy(&scene, BudgetLimits::default()).await;
    observe(&mut scene, &turn).await;
    scene
        .service
        .remove_pending_agent_provider_task(&turn.turn_id);
    let timer = scene
        .service
        .stranded_agent_shell_dispatch_recovery_timer_needed();
    let recovered = scene
        .service
        .recover_stranded_agent_shell_dispatches()
        .unwrap();
    let recovered_again = scene
        .service
        .recover_stranded_agent_shell_dispatches()
        .unwrap();
    let offered = scene.service.agent_provider_task_is_pending(&turn.turn_id);
    let retained = scene.service.agent_turn_executions().get(&turn.turn_id) == Some(&execution);
    let pending = scene
        .service
        .execution_has_pending_shell_dispatch(&turn.turn_id, &execution);
    let transaction = !scene
        .service
        .running_shell_transactions_for_tests()
        .is_empty();
    drop(scene);
    assert!(
        !timer,
        "deferred pane action armed the shell recovery timer"
    );
    assert_eq!((recovered, recovered_again), (0, 0));
    assert!(!offered && !transaction);
    assert!(retained && pending);
}

/// Actual delegated construction, not copied IDs, shares root inhibition.
/// Independent root B keeps its ordinary provider preparation/claim available.
#[tokio::test]
async fn runtime_budget_activity_same_root_descendant_and_independent_claims() {
    let mut scene = Scene::new();
    let primary = scene
        .service
        .attach_primary("primary", true, Size::new(120, 30).unwrap(), 120)
        .unwrap();
    scene
        .service
        .configure_subagent_policy(8, 8, 8, 8, SubagentWaitPolicy::Detach);
    let parent = scene.start();
    prepare(&mut scene, &parent).await;
    policy(&scene, BudgetLimits::default()).await;
    let member = scene
        .store
        .budget_membership(&parent.conversation_id)
        .unwrap()
        .unwrap()
        .0;
    scene.service.stop_agent_turn_for_pane("%1").unwrap();
    let response = scene
        .service
        .spawn_runtime_subagent_session_owned(
            SubagentSpawnRequest {
                parent_agent_id: parent.agent_id.clone(),
                requested_role: "worker".into(),
                placement: "new-pane".into(),
                cooperation_mode: CooperationMode::ExploreOnly,
                cooperation_mode_defaulted: false,
                read_scopes: Vec::new(),
                read_scopes_defaulted: false,
                write_scopes: Vec::new(),
                write_scopes_defaulted: false,
                session_mode: mez_agent::SubagentSessionMode::New,
                initial_model_size: None,
                initial_reasoning_effort: None,
                task_prompt: "qualify root activity inhibition".into(),
                explicit_user_approval: false,
                skip_initial_turn: false,
            },
            RuntimeSubagentPlacement::NewPane {
                direction: SplitDirection::Vertical,
                select: false,
            },
        )
        .unwrap();
    let response: serde_json::Value = serde_json::from_str(&response).unwrap();
    let child = scene
        .service
        .agent_turn_ledger()
        .turn(response["turn"]["id"].as_str().unwrap())
        .unwrap()
        .clone();
    super::descendants::ready_child(&mut scene, &child.pane_id);
    prepare(&mut scene, &child).await;
    assert_eq!(
        scene
            .store
            .budget_membership(&child.conversation_id)
            .unwrap()
            .unwrap()
            .0
            .root,
        member.root
    );

    let pane = scene
        .service
        .session
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    scene
        .service
        .agent_shell_store_mut()
        .enter_or_resume(pane.as_str())
        .unwrap();
    scene.service.set_pane_environment_signature_for_tests(
        pane.as_str(),
        test_environment_signature(scene._root.as_ref()),
    );
    mark_test_pane_ready(&mut scene.service, pane.as_str());
    let started = scene
        .service
        .start_agent_prompt_turn(pane.as_str(), "independent root control")
        .unwrap();
    let independent = scene
        .service
        .agent_turn_ledger()
        .turn(&started.turn_id)
        .unwrap()
        .clone();
    prepare(&mut scene, &independent).await;
    assert_ne!(
        scene
            .store
            .budget_membership(&independent.conversation_id)
            .unwrap()
            .unwrap()
            .0
            .root,
        member.root
    );
    let change = BudgetPolicyOperation {
        id: "activity-zero".into(),
        namespace: member.namespace,
        root: member.root.clone(),
        input: Some(BudgetOverride::Explicit(
            mez_agent::token_budget::TokenLimit::Limited(0),
        )),
        output: Some(BudgetOverride::Explicit(
            mez_agent::token_budget::TokenLimit::Limited(0),
        )),
    };
    let store = scene.store.clone();
    tokio::task::spawn_blocking(move || store.commit_budget_policy(&change))
        .await
        .unwrap()
        .unwrap();
    observe(&mut scene, &parent).await;
    assert!(scene.service.budget_activity_inhibits_turn(&child.turn_id));
    assert!(
        scene
            .service
            .ready_agent_provider_turn(
                &AgentId::opaque(child.agent_id.clone()).unwrap(),
                &child.turn_id
            )
            .unwrap()
            .is_none()
    );
    // Detached projection metadata must not become a lifetime-root cap. The
    // parent/child inhibition remains live while independent B is captured.
    drop(scene.service.fill_budget_activity_metadata_for_tests(false));
    observe(&mut scene, &independent).await;
    assert_eq!(scene.service.budget_activity_metadata_count_for_tests(), 2);
    assert!(scene.service.budget_activity_inhibits_turn(&child.turn_id));
    let independent_dispatch = scene
        .service
        .claim_configured_agent_provider_task(
            &AgentId::opaque(independent.agent_id.clone()).unwrap(),
            &independent.turn_id,
        )
        .unwrap()
        .unwrap();
    assert_ne!(
        independent_dispatch
            .budget_owner
            .as_ref()
            .unwrap()
            .member
            .root,
        member.root
    );
    drop(independent_dispatch);
    scene
        .service
        .stop_agent_turn_for_pane(pane.as_str())
        .unwrap();
    scene
        .service
        .stop_agent_turn_for_pane(&child.pane_id)
        .unwrap();
}

/// A lost observer cannot replace a live read. Missing policy and a real SQL
/// read failure remain operational holds, not an invented successful zero read.
#[tokio::test]
async fn runtime_budget_activity_coalesces_cancelled_reads_and_recovers_original_store() {
    let mut scene = Scene::new();
    let turn = scene.start();
    prepare(&mut scene, &turn).await;
    let work = scene
        .service
        .prepare_budget_activity_read(&turn.turn_id)
        .unwrap()
        .unwrap();
    assert!(
        scene
            .service
            .prepare_budget_activity_read(&turn.turn_id)
            .unwrap()
            .is_none()
    );
    drop(work);
    assert!(scene.service.budget_activity_inhibits_turn(&turn.turn_id));
    observe(&mut scene, &turn).await;
    assert!(
        scene.service.budget_activity_inhibits_turn(&turn.turn_id),
        "uninitialized is not unlimited"
    );
    policy(&scene, BudgetLimits::default()).await;
    observe(&mut scene, &turn).await;
    assert!(!scene.service.budget_activity_inhibits_turn(&turn.turn_id));
    let connection = rusqlite::Connection::open(scene.store.path()).unwrap();
    let original: String = connection
        .query_row(
            "SELECT body FROM budget_policy_projection WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    connection
        .execute(
            "UPDATE budget_policy_projection SET body='{}' WHERE singleton=1",
            [],
        )
        .unwrap();
    observe(&mut scene, &turn).await;
    assert!(scene.service.budget_activity_inhibits_turn(&turn.turn_id));
    assert!(
        scene
            .service
            .ready_agent_provider_turn(
                &AgentId::opaque(turn.agent_id.clone()).unwrap(),
                &turn.turn_id
            )
            .unwrap()
            .is_none()
    );
    connection
        .execute(
            "UPDATE budget_policy_projection SET body=?1 WHERE singleton=1",
            [&original],
        )
        .unwrap();
    drop(connection);
    observe(&mut scene, &turn).await;
    assert!(!scene.service.budget_activity_inhibits_turn(&turn.turn_id));
    assert_eq!(
        scene
            .store
            .budget_membership(&turn.conversation_id)
            .unwrap()
            .unwrap()
            .1,
        BudgetMembershipState::Active
    );
}

/// A fully read old account is still not authority to project into a new human
/// conversation. The genuine departure invalidates the captured allocation.
#[tokio::test]
async fn runtime_budget_activity_rebind_refuses_original_read_without_new_root_wake() {
    let mut scene = Scene::new();
    let primary = scene
        .service
        .attach_primary("primary", true, Size::new(120, 30).unwrap(), 120)
        .unwrap();
    let turn = scene.start();
    prepare(&mut scene, &turn).await;
    policy(&scene, BudgetLimits::default()).await;
    let work = scene
        .service
        .prepare_budget_activity_read(&turn.turn_id)
        .unwrap()
        .unwrap();
    let read = tokio::task::spawn_blocking(move || work.execute())
        .await
        .unwrap();
    scene.service.stop_agent_turn_for_pane("%1").unwrap();
    scene
        .service
        .execute_agent_shell_command(&primary, "/new")
        .unwrap();
    assert_ne!(
        scene
            .service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .session_id,
        turn.conversation_id
    );
    assert!(!scene.service.apply_budget_activity_read(*read));
    let replacement = scene.start();
    assert!(
        !scene
            .service
            .budget_activity_inhibits_turn(&replacement.turn_id)
    );
}

/// Reclamation cannot drop a live original query merely because actual human
/// departure and membership pressure removed its old actor capture. This holds
/// unexecuted Work, not a claim of physical-reader retirement or effect custody.
#[tokio::test]
async fn runtime_budget_activity_pressure_retains_original_query_until_drop() {
    let mut scene = Scene::new();
    let primary = scene
        .service
        .attach_primary("primary", true, Size::new(120, 30).unwrap(), 120)
        .unwrap();
    let original = scene.start();
    prepare(&mut scene, &original).await;
    policy(&scene, BudgetLimits::default()).await;
    let work = scene
        .service
        .prepare_budget_activity_read(&original.turn_id)
        .unwrap()
        .unwrap();
    scene.service.stop_agent_turn_for_pane("%1").unwrap();
    scene
        .service
        .fill_runtime_budget_captures_for_tests(&original.conversation_id, false);
    scene
        .service
        .execute_agent_shell_command(&primary, "/new")
        .unwrap();
    let next = scene.start();
    prepare(&mut scene, &next).await;
    assert_eq!(scene.service.runtime_budget_capture_count_for_tests(), 1);
    drop(scene.service.fill_budget_activity_metadata_for_tests(false));
    observe(&mut scene, &next).await;
    assert_eq!(scene.service.budget_activity_metadata_count_for_tests(), 2);
    // The old result cannot adopt through the removed original capture.
    let read = tokio::task::spawn_blocking(move || work.execute())
        .await
        .unwrap();
    assert!(!scene.service.apply_budget_activity_read(*read));
    scene.service.stop_agent_turn_for_pane("%1").unwrap();
    scene
        .service
        .execute_agent_shell_command(&primary, "/new")
        .unwrap();
    let third = scene.start();
    prepare(&mut scene, &third).await;
    drop(scene.service.fill_budget_activity_metadata_for_tests(false));
    observe(&mut scene, &third).await;
    // The released original is gone; the two retained membership roots remain.
    assert_eq!(scene.service.budget_activity_metadata_count_for_tests(), 2);
    scene.service.stop_agent_turn_for_pane("%1").unwrap();
}

/// Synthetic live-query tokens exercise the fixed metadata bound, not physical
/// reader retirement. The actual current claim owner must refuse locally, then
/// recover only observation capacity; an exhausted numeric policy still holds.
#[tokio::test]
async fn runtime_budget_activity_pressure_refuses_live_queries_then_recovers() {
    let mut scene = Scene::new();
    let turn = scene.start();
    prepare(&mut scene, &turn).await;
    policy(
        &scene,
        BudgetLimits {
            input: TokenLimit::limited(0).unwrap(),
            output: TokenLimit::Unlimited,
        },
    )
    .await;
    let tokens = scene.service.fill_budget_activity_metadata_for_tests(true);
    assert_eq!(
        scene.service.budget_activity_metadata_count_for_tests(),
        4096
    );
    assert!(matches!(
        scene.service.prepare_budget_activity_claim(&turn.turn_id),
        crate::runtime::RuntimeBudgetActivityPreparation::Refused
    ));
    assert!(scene.service.budget_activity_inhibits_turn(&turn.turn_id));
    assert_eq!(
        scene.service.budget_activity_metadata_count_for_tests(),
        4096
    );
    drop(tokens);
    observe(&mut scene, &turn).await;
    assert_eq!(scene.service.budget_activity_metadata_count_for_tests(), 1);
    assert!(scene.service.budget_activity_inhibits_turn(&turn.turn_id));
    scene.service.stop_agent_turn_for_pane("%1").unwrap();
}

#[tokio::test]
async fn runtime_budget_root_report_waits_for_native_worker_join_before_quiescence() {
    let mut scene = Scene::new();
    let turn = scene.start();
    prepare(&mut scene, &turn).await;
    policy(&scene, BudgetLimits::default()).await;
    observe(&mut scene, &turn).await;
    let member = scene
        .store
        .budget_membership(&turn.conversation_id)
        .unwrap()
        .unwrap()
        .0;
    let root = (member.namespace.clone(), member.root.as_str().to_owned());
    let join = crate::runtime::RuntimeNativeShellJoinWitness::default();
    assert!(join.register_host());
    assert!(join.claim_handle());
    scene
        .service
        .track_native_shell_join_for_tests(&root, join.clone());
    policy(
        &scene,
        BudgetLimits {
            input: TokenLimit::Limited(0),
            output: TokenLimit::Unlimited,
        },
    )
    .await;
    observe(&mut scene, &turn).await;
    let report = scene
        .service
        .runtime_budget_root_report(&root)
        .expect("active exhausted root report");
    assert_eq!(
        report.state,
        crate::runtime::RuntimeBudgetRootState::BudgetExhaustedDraining
    );
    assert!(report.pending_components.contains(&"native shell"));
    assert!(report.exhausted_input && !report.exhausted_output);
    assert!(report.limits.is_some());
    assert!(report.coverage.input_complete && report.coverage.output_complete);
    let screen = |service: &RuntimeSessionService| -> String {
        service
            .pane_screen(&turn.pane_id)
            .unwrap()
            .normal_content_lines()
            .join("\n")
            .chars()
            .filter(|ch| !ch.is_whitespace() && *ch != '│')
            .collect()
    };
    let text = screen(&scene.service);
    assert_eq!(
        text.matches("BudgetExhausted/Draining").count(),
        1,
        "{text}"
    );
    scene.service.refresh_budget_drain_transition_notices();
    assert_eq!(
        screen(&scene.service)
            .matches("BudgetExhausted/Draining")
            .count(),
        1
    );
    scene
        .service
        .inject_budget_activity_fault(turn.turn_id.clone(), false);
    assert!(matches!(
        scene.service.prepare_budget_activity_claim(&turn.turn_id),
        crate::runtime::RuntimeBudgetActivityPreparation::Refused
    ));
    scene.service.refresh_budget_drain_transition_notices();
    assert_eq!(
        scene
            .service
            .runtime_budget_root_report(&root)
            .unwrap()
            .state,
        crate::runtime::RuntimeBudgetRootState::OperationalHold
    );
    observe(&mut scene, &turn).await;
    let text = screen(&scene.service);
    assert_eq!(
        text.matches("BudgetExhausted/Draining").count(),
        1,
        "transient operational hold duplicated the drain transition: {text}"
    );
    // The worker join witness is the last issued obligation: until the host
    // observes retirement, quiescence must remain false.
    assert!(
        !scene
            .service
            .runtime_budget_root_report(&root)
            .unwrap()
            .is_quiescent()
    );
    join.observe_joined(true);
    scene.service.refresh_budget_drain_transition_notices();
    let report = scene
        .service
        .runtime_budget_root_report(&root)
        .expect("settled exhausted root report");
    assert_eq!(
        report.state,
        crate::runtime::RuntimeBudgetRootState::BudgetExhaustedQuiescent
    );
    assert!(report.is_quiescent());
    assert!(report.pending_components.is_empty());
    let text = screen(&scene.service);
    assert_eq!(
        text.matches("BudgetExhausted/Quiescent").count(),
        1,
        "{text}"
    );
    assert_eq!(
        text.matches("BudgetExhausted/Draining").count(),
        1,
        "{text}"
    );
    scene.service.refresh_budget_drain_transition_notices();
    assert_eq!(
        screen(&scene.service)
            .matches("BudgetExhausted/Quiescent")
            .count(),
        1
    );
}

#[tokio::test]
async fn runtime_budget_root_report_capture_failure_is_an_operational_hold() {
    let mut scene = Scene::new();
    let turn = scene.start();
    prepare(&mut scene, &turn).await;
    policy(
        &scene,
        BudgetLimits {
            input: TokenLimit::Limited(0),
            output: TokenLimit::Unlimited,
        },
    )
    .await;
    observe(&mut scene, &turn).await;
    let member = scene
        .store
        .budget_membership(&turn.conversation_id)
        .unwrap()
        .unwrap()
        .0;
    let root = (member.namespace.clone(), member.root.as_str().to_owned());
    assert!(
        scene
            .service
            .runtime_budget_root_report(&root)
            .unwrap()
            .is_quiescent()
    );
    scene
        .service
        .inject_budget_activity_fault(turn.turn_id.clone(), false);
    assert!(matches!(
        scene.service.prepare_budget_activity_claim(&turn.turn_id),
        crate::runtime::RuntimeBudgetActivityPreparation::Refused
    ));
    let report = scene.service.runtime_budget_root_report(&root).unwrap();
    assert_eq!(
        report.state,
        crate::runtime::RuntimeBudgetRootState::OperationalHold
    );
    assert!(!report.is_quiescent());
    scene.service.stop_agent_turn_for_pane("%1").unwrap();
}

#[tokio::test]
async fn runtime_budget_root_report_keeps_newer_incomplete_crossing_coverage() {
    let mut scene = Scene::new();
    let turn = scene.start();
    prepare(&mut scene, &turn).await;
    policy(
        &scene,
        BudgetLimits {
            input: TokenLimit::Limited(0),
            output: TokenLimit::Unlimited,
        },
    )
    .await;
    observe(&mut scene, &turn).await;
    let (member, _) = scene
        .store
        .budget_membership(&turn.conversation_id)
        .unwrap()
        .unwrap();
    let mut crossing = fixture_crossing(&member);
    crossing.coverage.output_complete = false;
    scene
        .service
        .project_budget_completion_crossing_for_tests(&member, &crossing);
    let root = (member.namespace.clone(), member.root.as_str().to_owned());
    let report = scene.service.runtime_budget_root_report(&root).unwrap();
    assert!(report.coverage.input_complete);
    assert!(!report.coverage.output_complete);
    assert_eq!(report.known.input, 11);
    assert_eq!(report.known.output, 3);
    let mut complete = fixture_crossing(&member);
    complete.revisions.accounting = 3;
    scene
        .service
        .project_budget_completion_crossing_for_tests(&member, &complete);
    let report = scene.service.runtime_budget_root_report(&root).unwrap();
    assert!(report.coverage.input_complete && report.coverage.output_complete);
    scene.service.stop_agent_turn_for_pane("%1").unwrap();
}

#[tokio::test]
async fn runtime_budget_root_report_counts_durable_unsettled_attempts() {
    use crate::storage::token_usage::budget::receipts::{BudgetAttempt, BudgetAttemptPurpose};
    let mut scene = Scene::new();
    let turn = scene.start();
    prepare(&mut scene, &turn).await;
    let (member, _) = scene
        .store
        .budget_membership(&turn.conversation_id)
        .unwrap()
        .unwrap();
    let attempt = BudgetAttempt {
        namespace: member.namespace.clone(),
        id: mez_agent::token_budget::BudgetAttemptId::new("root-outstanding-attempt").unwrap(),
        root: member.root.clone(),
        conversation: turn.conversation_id.clone(),
        model: mez_agent::ModelTokenUsageKey::new("fake", "offline"),
        purpose: BudgetAttemptPurpose::Execution,
        reporting_origin: None,
    };
    scene.store.register_budget_attempt(&attempt).unwrap();
    policy(
        &scene,
        BudgetLimits {
            input: TokenLimit::Limited(0),
            output: TokenLimit::Unlimited,
        },
    )
    .await;
    observe(&mut scene, &turn).await;
    let root = (member.namespace.clone(), member.root.as_str().to_owned());
    let report = scene.service.runtime_budget_root_report(&root).unwrap();
    assert_eq!(
        report.state,
        crate::runtime::RuntimeBudgetRootState::BudgetExhaustedDraining
    );
    assert!(report.root_outstanding);
    assert_eq!(report.outstanding_attempts, 1);
    assert!(report.pending_components.contains(&"provider accounting"));
    scene.service.stop_agent_turn_for_pane("%1").unwrap();
}

/// Synthetic receipt evidence exercises projection only. The connected child
/// tests establish that the actor qualifies actual receipts before projecting.
#[tokio::test]
async fn runtime_budget_completion_crossing_preserves_reader_capacity() {
    let mut scene = Scene::new();
    let turn = scene.start();
    prepare(&mut scene, &turn).await;
    let tokens = scene.service.fill_budget_activity_metadata_for_tests(true);
    assert_eq!(tokens.len(), 4096);
    project_fixture_crossing(&mut scene, &turn);
    assert!(
        scene
            .service
            .budget_activity_has_only_numeric_hold_for_tests(&turn.turn_id)
    );
    assert_eq!(
        scene.service.budget_activity_metadata_count_for_tests(),
        4096
    );
    assert!(matches!(
        scene.service.prepare_budget_activity_claim(&turn.turn_id),
        crate::runtime::RuntimeBudgetActivityPreparation::Refused
    ));
    drop(tokens);
    scene.service.stop_agent_turn_for_pane("%1").unwrap();
}

#[tokio::test]
async fn runtime_budget_completion_crossing_preserves_unavailable_policy() {
    let mut scene = Scene::new();
    let turn = scene.start();
    prepare(&mut scene, &turn).await;
    // No global projection has been committed. Adopt the real reader's
    // unavailable state before injecting an independent numeric floor.
    observe(&mut scene, &turn).await;
    assert!(scene.service.budget_activity_inhibits_turn(&turn.turn_id));
    assert!(
        !scene
            .service
            .budget_activity_has_only_numeric_hold_for_tests(&turn.turn_id)
    );
    project_fixture_crossing(&mut scene, &turn);
    assert!(scene.service.budget_activity_inhibits_turn(&turn.turn_id));
    assert!(
        !scene
            .service
            .budget_activity_has_only_numeric_hold_for_tests(&turn.turn_id)
    );
    scene.service.stop_agent_turn_for_pane("%1").unwrap();
}

#[tokio::test]
async fn runtime_budget_completion_crossing_retains_unresolved_inherited_root() {
    let mut scene = Scene::new();
    let turn = scene.start();
    prepare(&mut scene, &turn).await;
    project_fixture_crossing(&mut scene, &turn);
    let (member, _) = scene
        .store
        .budget_membership(&turn.conversation_id)
        .unwrap()
        .unwrap();
    let observed = scene
        .service
        .with_crossing_pressure_for_tests(&member, |service, other| {
            let before = service.budget_activity_has_only_numeric_hold_for_tests(&turn.turn_id);
            service.project_budget_completion_crossing_for_tests(other, &fixture_crossing(other));
            (
                before,
                service.budget_completion_crossing_count_for_tests(),
                service.budget_activity_has_only_numeric_hold_for_tests(&turn.turn_id),
            )
        });
    scene.service.stop_agent_turn_for_pane("%1").unwrap();
    assert_eq!(observed, (true, 2, true));
}

fn project_fixture_crossing(scene: &mut Scene, turn: &AgentTurnRecord) {
    let (member, _) = scene
        .store
        .budget_membership(&turn.conversation_id)
        .unwrap()
        .unwrap();
    scene
        .service
        .project_budget_completion_crossing_for_tests(&member, &fixture_crossing(&member));
}

fn fixture_crossing(
    member: &crate::storage::token_usage::budget::membership::BudgetMembership,
) -> crate::storage::token_usage::budget::receipts::BudgetReceiptSettlement {
    use crate::storage::token_usage::budget::admission::BudgetAdmissionRevisions;
    use crate::storage::token_usage::budget::receipts::{
        BudgetReceiptOutcome, BudgetReceiptSettlement,
    };
    use mez_agent::token_budget::UsageTotals;

    let known = UsageTotals {
        input: 11,
        output: 3,
    };
    BudgetReceiptSettlement {
        receipt: BudgetReceiptOutcome {
            receipt: BudgetReceiptId::new("fixture-crossing").unwrap(),
            root: member.root.clone(),
            known,
            accounting_revision: 2,
            reporting: None,
        },
        known,
        coverage: mez_agent::token_budget::UsageCoverage {
            input_complete: true,
            output_complete: true,
        },
        revisions: BudgetAdmissionRevisions {
            projection: 1,
            root_policy: 1,
            accounting: 2,
        },
        limits: Some(BudgetLimits {
            input: TokenLimit::Limited(11),
            output: TokenLimit::Unlimited,
        }),
    }
}
