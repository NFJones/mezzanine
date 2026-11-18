//! Configuration effect boundaries for subsequent writer-ordered admission.
//! These tests use the real persistence/control path, not budget permission.

use super::*;

struct RetainedRoot(PathBuf);

impl Drop for RetainedRoot {
    fn drop(&mut self) {
        if self.0.exists() {
            eprintln!("retained config-step fixture: {}", self.0.display());
        }
    }
}

fn with_config_step_fixture(
    test: impl FnOnce(&mut RuntimeSessionService, &mez_agent::AgentTurnRecord, &PathBuf),
) {
    let root = std::env::temp_dir().join(format!(
        "mez-config-step-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    fs::create_dir(&root).unwrap();
    let retained = RetainedRoot(root.clone());
    let mut service = test_runtime_service();
    service.set_config_root(root.clone());
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.permission_policy_mut().set_approval_bypass(true);
    let turn = mez_agent::AgentTurnRecord {
        turn_id: "config-step".into(),
        conversation_id: "conversation-1".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        trigger: mez_agent::AgentTurnTrigger::UserPrompt,
        started_at_unix_seconds: 200,
        deadline_at_unix_millis: 0,
        policy_profile: "default".into(),
        model_profile: "default".into(),
        parent_turn_id: None,
        cooperation_mode: None,
        initial_capability: None,
        state: AgentTurnState::Running,
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        test(&mut service, &turn, &root)
    }));
    service.terminate_all_pane_processes().unwrap();
    drop(service);
    fs::remove_dir_all(&root).unwrap();
    assert!(!root.exists());
    drop(retained);
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

fn config_action(id: &str, path: &str, value: &str) -> mez_agent::AgentAction {
    mez_agent::AgentAction {
        id: id.into(),
        payload: mez_agent::AgentActionPayload::ConfigChange {
            setting_path: path.into(),
            operation: "set".into(),
            value: Some(value.into()),
        },
    }
}

fn execution(
    turn: &mez_agent::AgentTurnRecord,
    actions: Vec<mez_agent::AgentAction>,
) -> mez_agent::AgentTurnExecution {
    mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture(&turn.turn_id),
        action_results: actions
            .iter()
            .map(|action| mez_agent::ActionResult::running(turn, action, Vec::new(), None))
            .collect(),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".into(),
            model: "test".into(),
            raw_text: "original config steps".into(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "config steps".into(),
                actions,
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        final_turn: false,
        terminal_state: AgentTurnState::Running,
    }
}

/// Enabled accounting must refuse before even creating a default config file.
/// The direct scalar port is also used by approved blocked actions.
#[test]
fn runtime_config_change_ungranted_effect_cannot_create_config_path() {
    for theme in [false, true] {
        with_config_step_fixture(|service, turn, root| {
            service.enable_runtime_budget_membership_for_tests();
            let actions = if theme {
                vec![
                    config_action("first", "theme.aliases.primary", "#112233"),
                    config_action("second", "theme.aliases.secondary", "#445566"),
                ]
            } else {
                vec![config_action("first", "history.lines", "7")]
            };
            let mut pass = RuntimeSessionService::begin_config_effect_execution(
                turn.clone(),
                execution(turn, actions.clone()),
            );
            let original = pass.execution().clone();
            assert!(
                service.execute_next_config_effect(&mut pass).is_err(),
                "ungranted config effect executed"
            );
            assert_eq!(pass.execution(), &original);
            let controller = service.session().layout_owner_client_id().unwrap().clone();
            assert!(
                service
                    .execute_config_change_action_for_turn(
                        turn,
                        &actions[0],
                        &controller,
                        "approved",
                    )
                    .is_err()
            );
            assert!(!root.join("config.toml").exists());
        });
    }
}

#[test]
fn runtime_config_change_single_effect_preserves_unissued_suffix() {
    with_config_step_fixture(|service, turn, root| {
        let mut source = execution(
            turn,
            vec![
                config_action("first", "history.lines", "7"),
                config_action("second", "history.lines", "9"),
            ],
        );
        let original = source.clone();
        assert!(!root.join("config.toml").exists());
        assert_eq!(
            service
                .execute_config_change_effects_for_turn(turn, &mut source, true)
                .unwrap(),
            1
        );
        assert_eq!(source.action_results[0].status, ActionStatus::Succeeded);
        assert_eq!(source.action_results[1], original.action_results[1]);
        assert_eq!(source.request, original.request);
        assert_eq!(source.response, original.response);
        assert_eq!(service.terminal_history_limit(), 7);
        assert!(
            fs::read_to_string(root.join("config.toml"))
                .unwrap()
                .contains("lines = 7")
        );
        let first = source.action_results[0].clone();
        assert_eq!(
            service
                .execute_config_change_effects_for_turn(turn, &mut source, true)
                .unwrap(),
            1
        );
        assert_eq!(source.action_results[0], first);
        assert_eq!(source.action_results[1].status, ActionStatus::Succeeded);
        assert_eq!(service.terminal_history_limit(), 9);
        let settled = source.clone();
        let bytes = fs::read(root.join("config.toml")).unwrap();
        assert_eq!(
            service
                .execute_config_change_effects_for_turn(turn, &mut source, true)
                .unwrap(),
            0
        );
        assert_eq!(source, settled);
        assert_eq!(fs::read(root.join("config.toml")).unwrap(), bytes);
    });
}

#[test]
fn runtime_config_change_single_effect_keeps_theme_batch_atomic() {
    with_config_step_fixture(|service, turn, root| {
        let mut source = execution(
            turn,
            vec![
                config_action("primary", "theme.aliases.primary", "#112233"),
                config_action("secondary", "theme.aliases.secondary", "#445566"),
            ],
        );
        let events = |service: &RuntimeSessionService| {
            service
                .event_log()
                .unwrap()
                .replay_for(&EventAudience::AllPrimaries)
                .into_iter()
                .filter(|event| event.kind == EventKind::ConfigChanged)
                .count()
        };
        let before = events(service);
        assert_eq!(
            service
                .execute_config_change_effects_for_turn(turn, &mut source, true)
                .unwrap(),
            2
        );
        assert!(
            source
                .action_results
                .iter()
                .all(|result| result.status == ActionStatus::Succeeded)
        );
        assert_eq!(events(service), before + 1);
        let text = fs::read_to_string(root.join("config.toml")).unwrap();
        assert!(
            text.contains("#112233") && text.contains("#445566"),
            "{text}"
        );
        for result in &source.action_results {
            let report: serde_json::Value =
                serde_json::from_str(result.structured_content_json.as_deref().unwrap()).unwrap();
            assert_eq!(report["persistent_batch"]["mutation_count"], 2);
        }
    });
}

/// The legacy full drain and an owned bounded pass both attempt later siblings
/// after an ordinary failed result. Each bounded call attempts only one effect.
#[test]
fn runtime_config_change_effect_limit_preserves_failure_boundary() {
    for single in [false, true] {
        with_config_step_fixture(|service, turn, _| {
            let mut source = execution(
                turn,
                vec![
                    config_action("invalid", "history.lines", "not-an-integer"),
                    config_action("later", "history.lines", "7"),
                ],
            );
            let original = source.clone();
            let later = source.action_results[1].clone();
            if single {
                let mut pass =
                    RuntimeSessionService::begin_config_effect_execution(turn.clone(), source);
                assert_eq!(service.execute_next_config_effect(&mut pass).unwrap(), 1);
                assert_eq!(
                    pass.execution().action_results[0].status,
                    ActionStatus::Failed
                );
                assert_eq!(pass.execution().terminal_state, AgentTurnState::Failed);
                assert_eq!(pass.execution().action_results[1], later);
                assert_ne!(service.terminal_history_limit(), 7);
                assert_eq!(
                    service.execute_next_config_effect(&mut pass).unwrap(),
                    1,
                    "the original config family must retain its untouched sibling"
                );
                assert_eq!(pass.execution().terminal_state, AgentTurnState::Failed);
                let settled = pass.execution().clone();
                assert_eq!(service.execute_next_config_effect(&mut pass).unwrap(), 0);
                assert_eq!(pass.execution(), &settled);
                source = pass.into_execution();
            } else {
                assert_eq!(
                    service
                        .execute_running_config_change_actions_for_turn(turn, &mut source)
                        .unwrap(),
                    2
                );
            }
            assert_eq!(source.action_results[0].status, ActionStatus::Failed);
            assert_eq!(source.action_results[1].status, ActionStatus::Succeeded);
            assert_eq!(source.terminal_state, AgentTurnState::Failed);
            assert_eq!(source.request, original.request);
            assert_eq!(source.response, original.response);
            assert_eq!(service.terminal_history_limit(), 7);
        });
    }
}

/// A fresh owner cannot reenter a family that was already ineligible, even
/// when a config result is still Running after an earlier family's failure.
#[test]
fn runtime_config_change_owned_pass_does_not_reopen_failed_execution() {
    with_config_step_fixture(|service, turn, root| {
        let mut source = execution(turn, vec![config_action("later", "history.lines", "7")]);
        source.terminal_state = AgentTurnState::Failed;
        let original = source.clone();
        let mut pass = RuntimeSessionService::begin_config_effect_execution(turn.clone(), source);
        assert_eq!(service.execute_next_config_effect(&mut pass).unwrap(), 0);
        assert_eq!(pass.into_execution(), original);
        assert!(!root.join("config.toml").exists());
    });
}

/// Selecting a scalar at entry must keep later themes scalar as well. Conversely
/// an initially all-theme pass retains its one persisted group/reload.
#[test]
fn runtime_config_change_owned_pass_preserves_original_grouping() {
    for scalar_prefix in [false, true] {
        with_config_step_fixture(|service, turn, _| {
            let mut actions = vec![];
            if scalar_prefix {
                actions.push(config_action("scalar", "history.lines", "7"));
            }
            actions.extend([
                config_action("primary", "theme.aliases.primary", "#112233"),
                config_action("secondary", "theme.aliases.secondary", "#445566"),
            ]);
            let mut pass = RuntimeSessionService::begin_config_effect_execution(
                turn.clone(),
                execution(turn, actions),
            );
            if scalar_prefix {
                assert_eq!(service.execute_next_config_effect(&mut pass).unwrap(), 1);
                assert_eq!(service.execute_next_config_effect(&mut pass).unwrap(), 1);
                assert_eq!(
                    pass.execution().action_results[2].status,
                    ActionStatus::Running
                );
                assert_eq!(service.execute_next_config_effect(&mut pass).unwrap(), 1);
            } else {
                assert_eq!(service.execute_next_config_effect(&mut pass).unwrap(), 2);
            }
            assert_eq!(service.execute_next_config_effect(&mut pass).unwrap(), 0);
            assert!(
                pass.execution()
                    .action_results
                    .iter()
                    .all(|r| r.status == ActionStatus::Succeeded)
            );
        });
    }
}

/// A returned executor error is not a retryable action failure. Keep the exact
/// source, close the original pass, and never infer permission for its suffix.
#[test]
fn runtime_config_change_owned_pass_closes_after_executor_error() {
    with_config_step_fixture(|service, turn, root| {
        let mut source = execution(turn, vec![config_action("later", "history.lines", "7")]);
        source
            .response
            .action_batch
            .as_mut()
            .unwrap()
            .actions
            .clear();
        let original = source.clone();
        let mut pass = RuntimeSessionService::begin_config_effect_execution(turn.clone(), source);
        assert!(service.execute_next_config_effect(&mut pass).is_err());
        assert_eq!(pass.execution(), &original);
        assert_eq!(service.execute_next_config_effect(&mut pass).unwrap(), 0);
        assert_eq!(pass.into_execution(), original);
        assert!(!root.join("config.toml").exists());
    });
}
