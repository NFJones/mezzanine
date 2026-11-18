//! Config resumption must enroll a finite persistence lease before Work leaves
//! the actor. These owner-port controls do not execute provider or pane workers.

use super::super::*;

struct RetainedRoot(std::path::PathBuf);
impl Drop for RetainedRoot {
    fn drop(&mut self) {
        if self.0.exists() {
            eprintln!("retained config deadline fixture: {}", self.0.display());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn config_continuation_deadline_preserves_allowance_and_refuses_capacity() {
    for case in [
        "pressure",
        "inherited",
        "spent",
        "later_cleanup",
        "later_cleanup_fresh",
    ] {
        let (mut actor, id, primary) =
            super::provider_source_handoff::pending_provider_at_capacity();
        let history = actor.retain_history_workers_for_tests();
        actor.drain_timer_side_effects(64).unwrap();
        actor
            .service
            .permission_policy_mut()
            .set_approval_bypass(true);
        let root = std::env::temp_dir().join(format!(
            "mez-config-deadline-{}",
            crate::storage::token_usage::new_token_usage_event_id()
        ));
        std::fs::create_dir(&root).unwrap();
        let _guard = RetainedRoot(root.clone());
        // Keep the fixture's authored provider layer across the config write;
        // loading defaults here would legitimately retire its original turn.
        std::fs::write(root.join("config.toml"), "[agents]\ndefault_provider = \"runtime-batch\"\ndefault_model_profile = \"default\"\nshell_mode = \"pane\"\n[providers.runtime-batch]\nkind = \"openai\"\nmodels = [\"test\"]\ndefault_model = \"test\"\n[model_profiles.default]\nprovider = \"runtime-batch\"\nmodel = \"test\"\n[permissions]\napproval_policy = \"ask\"\nsandbox = \"policy-only\"\n").unwrap();
        actor.service.set_config_root(root.clone());
        let task = actor.service.pending_agent_provider_tasks()[0].clone();
        assert!(actor.service.agent_turn_ledger().turn_is_running(&id));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        actor
            .service
            .agent_turn_ledger_mut()
            .set_turn_deadline(&id, now + 600_000)
            .unwrap();
        let turn = actor.service.agent_turn_ledger().turn(&id).unwrap().clone();
        let actions = vec![
            mez_agent::AgentAction {
                id: "config".into(),
                payload: mez_agent::AgentActionPayload::ConfigChange {
                    setting_path: "history.lines".into(),
                    operation: "set".into(),
                    value: Some("7".into()),
                },
            },
            mez_agent::AgentAction {
                id: "issue".into(),
                payload: mez_agent::AgentActionPayload::IssueAdd {
                    kind: "task".into(),
                    state: None,
                    priority: None,
                    title: "unissued".into(),
                    body: None,
                    notes: None,
                    depends_on: Vec::new(),
                },
            },
        ];
        let execution = mez_agent::AgentTurnExecution {
            request: mez_agent::ModelRequest {
                provider: task.model_profile.provider.clone(),
                model: task.model_profile.model.clone(),
                model_capabilities: Default::default(),
                max_input_tokens: None,
                reasoning_effort: None,
                thinking_enabled: None,
                latency_preference: None,
                prompt_cache_retention: None,
                max_output_tokens: None,
                temperature: None,
                stop: None,
                prompt_cache_session_id: None,
                prompt_cache_lineage_id: None,
                turn_id: id.clone(),
                agent_id: turn.agent_id.clone(),
                available_mcp_tools: Vec::new(),
                memory_actions_enabled: false,
                issue_actions_enabled: true,
                interaction_kind: mez_agent::ModelInteractionKind::ActionExecution,
                allowed_actions: mez_agent::AllowedActionSet::all_enabled(),
                messages: Vec::new().into(),
            },
            response: mez_agent::ModelResponse {
                provider: task.model_profile.provider.clone(),
                model: task.model_profile.model.clone(),
                raw_text: "config before issue".into(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "deadline custody".into(),
                    actions: actions.clone(),
                }),
                provider_transcript_events: Vec::new(),
            },
            action_results: actions
                .iter()
                .map(|action| mez_agent::ActionResult::running(&turn, action, Vec::new(), None))
                .collect(),
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: Default::default(),
            final_turn: false,
            terminal_state: mez_agent::AgentTurnState::Running,
        };
        actor.service.remove_pending_agent_provider_task(&id);
        actor
            .service
            .detach_primary(&primary, Size::new(80, 24).unwrap())
            .unwrap();
        let second_id = format!("{id}-stale");
        if case.starts_with("later_cleanup") {
            let mut second = turn.clone();
            second.turn_id = second_id.clone();
            second.agent_id = "agent-later-cleanup".into();
            actor
                .service
                .agent_turn_ledger_mut()
                .start_turn(second.clone())
                .unwrap();
            let context = actor
                .service
                .agent_turn_contexts()
                .get(&id)
                .unwrap()
                .clone();
            actor
                .service
                .agent_turn_contexts_mut()
                .insert(second_id.clone(), context);
            let mut source = execution.clone();
            source.request.turn_id = second_id.clone();
            source.request.agent_id = second.agent_id.clone();
            source.action_results = actions
                .iter()
                .map(|action| mez_agent::ActionResult::running(&second, action, Vec::new(), None))
                .collect();
            actor
                .service
                .apply_agent_provider_execution_async_for_tests(
                    &second,
                    &task.model_profile,
                    source,
                )
                .await
                .unwrap();
            actor
                .service
                .agent_turn_ledger_mut()
                .finish_turn(&second_id, mez_agent::AgentTurnState::Blocked)
                .unwrap();
            actor
                .service
                .fail_retained_config_cleanup_for_tests(&second_id);
        }
        actor
            .service
            .apply_agent_provider_execution_async_for_tests(&turn, &task.model_profile, execution)
            .await
            .unwrap();
        assert!(actor.service.retained_config_continuation_owns_turn(&id));
        let key = RuntimeTimerKey::new(RuntimeTimerKind::ProviderPersistence, &id, 999);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        if !matches!(case, "pressure" | "later_cleanup_fresh") {
            // Tracker-level predecessor clock: no fork result or worker claim
            // is fabricated. Exercise both cancellation routes across the gap.
            actor
                .queue_runtime_side_effects(vec![RuntimeSideEffect::ScheduleTimerAt {
                    key: key.clone(),
                    deadline,
                }])
                .unwrap();
            actor.drain_timer_side_effects(64).unwrap();
            let cancel = actor.provider_persistence_cancel_timer_side_effects(&id, 999);
            actor.queue_runtime_side_effects(cancel).unwrap();
            actor.drain_timer_side_effects(64).unwrap();
            assert_eq!(actor.timers.provider_persistence[&id].deadline, deadline);
            tokio::time::advance(std::time::Duration::from_secs(if case == "spent" {
                121
            } else {
                30
            }))
            .await;
            assert!(
                !actor
                    .apply_runtime_timer_event(TimerEvent { key, now_ms: 1 })
                    .unwrap()
                    .applied
            );
            assert_eq!(actor.timers.provider_persistence[&id].deadline, deadline);
        }
        actor
            .service
            .attach_primary("reattach", true, Size::new(80, 24).unwrap(), 10)
            .unwrap();
        if case == "pressure" {
            let occupied = 1 + actor.committed_side_effect_overshoot();
            actor
                .admit_committed_side_effects(
                    (0..occupied)
                        .map(|n| RuntimeSideEffect::ScheduleTimer {
                            key: RuntimeTimerKey::new(
                                RuntimeTimerKind::PanePipeHealth,
                                format!("pressure-{n}"),
                                1,
                            ),
                            delay_ms: 60_000,
                        })
                        .collect(),
                )
                .unwrap();
        }
        let resumed = actor.resume_actor_config_continuations().await;
        if case.starts_with("later_cleanup") {
            assert!(
                resumed
                    .unwrap_err()
                    .message()
                    .contains("injected retained config cleanup failure")
            );
            assert!(
                actor
                    .service
                    .retained_config_continuation_owns_turn(&second_id)
            );
        } else {
            assert!(resumed.unwrap().applied, "{case}: suffix did not resume");
        }
        actor.queue_fitting_deferred_service_side_effects().unwrap();
        let work = actor
            .drain_persistence_side_effects(64)
            .unwrap()
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::SettleAgentProviderPersistence { work }
                    if work.turn.turn_id == id =>
                {
                    Some(work)
                }
                _ => None,
            });
        if matches!(case, "inherited" | "later_cleanup" | "later_cleanup_fresh") {
            assert!(
                work.is_some(),
                "remaining original allowance permits one phase: {:?}",
                actor
                    .service
                    .agent_turn_executions()
                    .get(&id)
                    .map(|value| (&value.terminal_state, &value.action_results))
            );
            let work = work.unwrap();
            assert_eq!(actor.timers.provider_persistence[&id].deadline, deadline);
            assert_eq!(
                actor.timers.provider_persistence[&id].key.generation,
                work.generation
            );
            assert_eq!(
                work.execution.action_results[0].status,
                mez_agent::ActionStatus::Succeeded
            );
        } else {
            assert!(
                work.is_none(),
                "{case}: no work without an admitted finite lease"
            );
            assert!(
                actor
                    .service
                    .agent_provider_persistence_generation(&id)
                    .is_none()
            );
            assert!(!actor.timers.provider_persistence.contains_key(&id));
        }
        // No provider, pane process, or persistence executor is started. Join
        // any original history helpers before deleting the generated root.
        drop(actor);
        tokio::time::timeout(std::time::Duration::from_secs(10), history.join())
            .await
            .unwrap()
            .unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(!root.exists());
    }
}
