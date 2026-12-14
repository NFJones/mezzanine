//! A real settled result survives fallible publication; uncertainty closes only
//! its original pass, retaining the first cause and independent publication error.

use super::*;

#[tokio::test]
async fn budget_metadata_close_does_not_offer_an_unclaimed_pane_hook() {
    Box::pin(qualify_close_without_hook(false, false, false)).await;
}

#[tokio::test]
async fn budget_metadata_close_cascade_does_not_offer_lifecycle_observers() {
    Box::pin(qualify_close_without_hook(true, false, false)).await;
}

#[tokio::test]
async fn budget_metadata_close_join_failure_does_not_offer_stop_observers() {
    Box::pin(qualify_close_without_hook(true, true, false)).await;
}

#[tokio::test]
async fn budget_metadata_close_nested_join_failure_does_not_offer_stop_observers() {
    Box::pin(qualify_close_without_hook(true, true, true)).await;
}

async fn qualify_close_without_hook(cascade: bool, joined_failure: bool, nested: bool) {
    use crate::host::async_runtime::AsyncRuntimeSessionActor;
    use crate::runtime::RuntimeSideEffect;

    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    // Recursive teardown can publish more than the fixture's default ten events.
    service.replace_event_log_for_tests(crate::protocol::event::EventLog::new(128, 4096).unwrap());
    let setup = parsed_execution(
        &dispatch,
        serde_json::json!([
            {"type":"spawn_agent","role":"default","lifetime":"persistent","objective":"Idle close fixture","task_prompt":""}
        ]),
        None,
    )
    .await;
    service.permission_policy_mut().set_approval_bypass(true);
    let turn = &dispatch.turn;
    let spawned = service
        .execute_spawn_action_for_turn(turn, &setup.response.action_batch.unwrap().actions[0])
        .unwrap();
    let data: serde_json::Value =
        serde_json::from_str(spawned.structured_content_json.as_deref().unwrap()).unwrap();
    let child = data["spawn"]["agent"]["id"].as_str().unwrap().to_owned();
    let child_pane = child.strip_prefix("agent-").unwrap();
    let cascade_target = if cascade {
        let wait = if joined_failure {
            crate::runtime::SubagentWaitPolicy::Join
        } else {
            crate::runtime::SubagentWaitPolicy::Detach
        };
        service.configure_subagent_policy(8, 8, 8, 8, wait);
        let mut active = turn.clone();
        active.turn_id = "close-fixture-active-child".into();
        active.pane_id = child_pane.to_owned();
        active.agent_id = child.clone();
        active.conversation_id = service
            .agent_shell_store()
            .get(child_pane)
            .unwrap()
            .session_id
            .clone();
        active.parent_turn_id = Some(turn.turn_id.clone());
        active.deadline_at_unix_millis = 0;
        service.start_agent_turn(active.clone()).unwrap();
        let membership = service
            .prepare_runtime_budget_membership(&active.turn_id)
            .unwrap()
            .unwrap();
        let membership = tokio::task::spawn_blocking(move || membership.execute())
            .await
            .unwrap();
        service.apply_runtime_budget_membership(membership).unwrap();
        assert!(service.runtime_budget_membership_is_ready(&active));
        let spawn = if joined_failure {
            serde_json::json!({"type":"spawn_agent","role":"default","lifetime":"task","task_prompt":"Joined close fixture"})
        } else {
            serde_json::json!({"type":"spawn_agent","role":"default","lifetime":"persistent","objective":"Idle descendant fixture","task_prompt":""})
        };
        let mut setup = parsed_execution(&dispatch, serde_json::json!([spawn]), None).await;
        let result = service
            .execute_spawn_action_for_turn(
                &active,
                &setup.response.action_batch.as_ref().unwrap().actions[0],
            )
            .unwrap();
        let data: serde_json::Value =
            serde_json::from_str(result.structured_content_json.as_deref().unwrap()).unwrap();
        let descendant = data["spawn"]["agent"]["id"].as_str().unwrap().to_owned();
        let mut closed_descendant = descendant;
        if joined_failure {
            let child_turn = data["child_turn_id"].as_str().unwrap();
            assert!(service.has_joined_subagent_dependency(child_turn));
            let leaf = service
                .agent_turn_ledger()
                .turn(child_turn)
                .unwrap()
                .clone();
            if leaf.state == mez_agent::AgentTurnState::Running
                && !service.agent_provider_task_is_owned(child_turn)
            {
                assert!(service.queue_agent_provider_task(child_turn));
            }
            if nested {
                let membership = service
                    .prepare_runtime_budget_membership(child_turn)
                    .unwrap()
                    .unwrap();
                let outcome = tokio::task::spawn_blocking(move || membership.execute())
                    .await
                    .unwrap();
                service.apply_runtime_budget_membership(outcome).unwrap();
                assert!(service.runtime_budget_membership_is_ready(&leaf));
                let mut intermediate_dispatch = dispatch.clone();
                intermediate_dispatch.turn = leaf.clone();
                let mut intermediate = parsed_execution(
                    &intermediate_dispatch,
                    serde_json::json!([
                        {"type":"spawn_agent","role":"default","lifetime":"task","task_prompt":"Leaf close fixture"},
                        {"type":"list_agents"}
                    ]),
                    None,
                ).await;
                let actions = &intermediate.response.action_batch.as_ref().unwrap().actions;
                intermediate.action_results[0] = service
                    .execute_spawn_action_for_turn(&leaf, &actions[0])
                    .unwrap();
                let spawned: serde_json::Value = serde_json::from_str(
                    intermediate.action_results[0]
                        .structured_content_json
                        .as_deref()
                        .unwrap(),
                )
                .unwrap();
                // The failed second join retires the intermediate's ordinary
                // cleanup edge. The leaf is the pane this cascade closes.
                closed_descendant = spawned["spawn"]["agent"]["id"].as_str().unwrap().to_owned();
                assert!(
                    service
                        .has_joined_subagent_dependency(spawned["child_turn_id"].as_str().unwrap())
                );
                // The live join remains in progress; resolving it exposes the
                // already-failed sibling and terminalizes this intermediate.
                intermediate.action_results[1] = mez_agent::ActionResult::failed(
                    &leaf,
                    &actions[1],
                    mez_agent::ActionStatus::Failed,
                    "fixture",
                    "original sibling failed",
                )
                .unwrap();
                assert!(service.agent_turn_contexts().contains_key(child_turn));
                assert!(
                    service.execution_waiting_for_live_joined_subagents(child_turn, &intermediate)
                );
                service
                    .append_agent_execution_chronology(&leaf, &intermediate)
                    .unwrap();
                service
                    .agent_turn_executions_mut()
                    .insert(child_turn.to_owned(), intermediate);
            }
            // Omit the synthetic intermediate turn's context so the real join
            // fails at result attachment, rather than at spawn or close.
            assert!(!service.agent_turn_contexts().contains_key(&active.turn_id));
            setup.action_results[0] = result;
            assert!(service.execution_waiting_for_live_joined_subagents(&active.turn_id, &setup));
            service
                .agent_turn_executions_mut()
                .insert(active.turn_id.clone(), setup);
        } else {
            // The detached descendant supplies no progress path for this turn.
            // Retain a pending provider offer without running a provider.
            assert!(service.queue_agent_provider_task(active.turn_id.clone()));
        }
        Some((active.turn_id, closed_descendant))
    } else {
        None
    };
    let mut layers = service.config_layers().to_vec();
    layers[0]
        .text
        .push_str("\n[hooks.close_fixture]\nevent=\"pane_close\"\nprogram=\"/bin/true\"\n");
    if cascade {
        assert!(layers[0].text.contains("shell_mode=\"native\""));
        layers[0].text = layers[0]
            .text
            .replace("shell_mode=\"native\"", "shell_mode=\"pane\"");
        layers[0]
            .text
            .push_str("\n[hooks.stop_fixture]\nevent=\"agent_turn_stop\"\nprogram=\"/bin/true\"\n");
        layers[0].text.push_str(
            "\n[hooks.focused_stop_fixture]\nevent=\"agent_turn_stop\"\nkind=\"focused_shell\"\ncommand=\"true\"\nagent_hook=true\n",
        );
    }
    service.replace_config_layers_async(layers).await.unwrap();
    if let Some((active, _)) = &cascade_target {
        service.clear_agent_shell_mode_override(child_pane);
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(active)
                .map(|turn| turn.state),
            Some(mez_agent::AgentTurnState::Running),
            "the fixture must still own a live turn when the close is issued"
        );
    }
    service.use_hook_effect_adapter();
    service.use_provider_settlement_effect_adapter();
    let execution = parsed_execution(
        &dispatch,
        serde_json::json!([{ "type":"close_agent", "agent_id":child }]),
        None,
    )
    .await;
    let agent = AgentId::opaque(turn.agent_id.clone()).unwrap();
    let primary = service.session().layout_owner_client_id().cloned().unwrap();
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let exercise = std::panic::AssertUnwindSafe(async {
            use crate::host::async_runtime::tests::actor_fixture::{
                drain_after_metadata, settle_startup_retention,
            };
            settle_startup_retention(&handle).await;
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: agent,
                turn_id: turn.turn_id.clone(),
                claim_generation: dispatch.claim_generation,
                execution: Box::new(execution),
            }));
            assert_eq!(
                handle.submit_runtime_events(batch).await.unwrap().applied,
                1
            );
            let work = drain_after_metadata(&handle)
                .await
                .into_iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::SettleAgentProviderPersistence { work }
                        if work.turn.turn_id == turn.turn_id && work.is_metadata_phase() =>
                    {
                        Some(work)
                    }
                    _ => None,
                })
                .expect("the original close must reach the actor writer");
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                handle.prepare_budget_persistence_work(work).await.unwrap()
            else {
                panic!("original close query missing");
            };
            let grant = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(grant.writer_claimed_for_tests());
            // The close is already claimed. No pane hook has a claim.
            policy(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Unlimited,
            )
            .await;
            assert!(
                handle
                    .finish_budget_persistence_work(grant)
                    .await
                    .unwrap()
                    .is_none()
            );
            let events: Vec<_> = handle
                .event_wakeups_for_client(primary, "budget-close-fixture".into(), 0, 128)
                .await
                .unwrap()
                .into_iter()
                .flat_map(|wake| wake.events)
                .collect();
            assert!(
                events.iter().any(|event| {
                    event.kind == crate::protocol::event::EventKind::PaneChanged
                        && serde_json::from_str::<serde_json::Value>(&event.payload).is_ok_and(
                            |value| {
                                value["pane_id"].as_str() == Some(child_pane)
                                    && value["state"] == "closed"
                            },
                        )
                }),
                "the claimed child close must be published before shutdown"
            );
            if joined_failure {
                let active = &cascade_target.as_ref().unwrap().0;
                assert!(
                        events.iter().any(|event| {
                            event.kind == crate::protocol::event::EventKind::AgentStatus
                                && serde_json::from_str::<serde_json::Value>(&event.payload)
                                    .is_ok_and(|value| {
                                        value["agent_prompt_turn"].as_str() == Some(active)
                                            && value["state"] == "failed"
                                            && value["subagent_task_result"] == "settlement_failed"
                                    })
                        }),
                        "the joined result refusal must be published before shutdown: {:?}",
                        events
                            .iter()
                            .filter(|event| event.kind
                                == crate::protocol::event::EventKind::AgentStatus)
                            .map(|event| &event.payload)
                            .collect::<Vec<_>>()
                    );
            }
            handle.drain_hook_side_effects(64).await.unwrap()
        })
        .catch_unwind()
        .await;
        handle.shutdown().await.unwrap();
        exercise
    };
    let (exercise, mut exit) = tokio::join!(Box::pin(control), Box::pin(actor.run()));
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    let closed = exit.service.persistent_subagent(&child).is_none();
    let focused_shell_offers = exit.service.focused_shell_hook_queue_len();
    let cascade_records = cascade_target.map(|(active, descendant)| {
        let events = exit
            .service
            .event_log()
            .unwrap()
            .replay_for(&crate::protocol::event::EventAudience::SessionView);
        let descendant_pane = descendant.strip_prefix("agent-").unwrap();
        let observed = |kind, key: &str, value: &str, state: &str| {
            events.iter().any(|event| {
                event.kind == kind
                    && serde_json::from_str::<serde_json::Value>(&event.payload).is_ok_and(
                        |payload| {
                            payload[key].as_str() == Some(value)
                                && payload["state"].as_str() == Some(state)
                        },
                    )
            })
        };
        let turn_state = exit
            .service
            .agent_turn_ledger()
            .turn(&active)
            .map(|turn| turn.state);
        let statuses: Vec<_> = events
            .iter()
            .filter(|event| {
                event.kind == crate::protocol::event::EventKind::AgentStatus
                    && (event.payload.contains(&active) || event.payload.contains(child_pane))
            })
            .map(|event| event.payload.clone())
            .collect();
        let records = (
            !exit.service.session().windows().iter().any(|window| {
                window
                    .panes()
                    .iter()
                    .any(|pane| pane.id.as_str() == descendant_pane)
            }),
            observed(
                crate::protocol::event::EventKind::PaneChanged,
                "pane_id",
                descendant_pane,
                "closed",
            ),
            observed(
                crate::protocol::event::EventKind::AgentStatus,
                "agent_prompt_turn",
                &active,
                "failed",
            ),
        );
        (records, turn_state, statuses)
    });
    exit.service.terminate_all_pane_processes().unwrap();
    drop((exit, handle, store));
    joined.unwrap().unwrap();
    root.cleanup();
    let hooks = exercise.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    assert!(closed, "the exact pre-crossing close still settles");
    assert_eq!(
        focused_shell_offers, 0,
        "no focused-shell stop hook was granted"
    );
    if let Some((records, state, statuses)) = cascade_records {
        assert_eq!(state, Some(mez_agent::AgentTurnState::Failed));
        assert_eq!(
            records,
            (true, true, true),
            "preserve descendant teardown and both lifecycle records: {state:?}; {statuses:?}"
        );
    }
    let observers: Vec<_> = hooks
        .iter()
        .filter_map(|effect| match effect {
            RuntimeSideEffect::RunProgramHook { plan, .. }
                if matches!(plan.hook_id.as_str(), "close_fixture" | "stop_fixture") =>
            {
                Some(plan.hook_id.as_str())
            }
            _ => None,
        })
        .collect();
    assert!(
        observers.is_empty(),
        "the close grant does not grant lifecycle observers: {observers:?}"
    );
}

#[tokio::test]
async fn budget_metadata_claim_close_publication_failure_preserves_actual_close() {
    Box::pin(qualify_close_publication_failure()).await;
}

async fn qualify_close_publication_failure() {
    let Prepared {
        mut service,
        dispatch,
        store,
        mut root,
        ..
    } = prepared_case(BudgetLimits::default()).await;
    let exercise = std::panic::AssertUnwindSafe(async {
        service.permission_policy_mut().set_approval_bypass(true);
        let turn = &dispatch.turn;
        let mut children = Vec::new();
        for ordinal in 0..2 {
            let spawned = service
                .execute_spawn_action_for_turn(
                    turn,
                    &mez_agent::AgentAction {
                        id: format!("publication-child-{ordinal}"),
                        payload: mez_agent::AgentActionPayload::SpawnAgent {
                            role: "default".into(),
                            placement: "new-window".into(),
                            cooperation_mode: "explore-only".into(),
                            read_scopes: None,
                            write_scopes: None,
                            session_mode: None,
                            size: None,
                            reasoning_effort: None,
                            lifetime: mez_agent::SubagentLifetime::Persistent,
                            objective: Some(format!("Idle publication fixture {ordinal}")),
                            task_prompt: String::new(),
                        },
                    },
                )
                .unwrap();
            let data: serde_json::Value =
                serde_json::from_str(spawned.structured_content_json.as_deref().unwrap()).unwrap();
            children.push(data["spawn"]["agent"]["id"].as_str().unwrap().to_owned());
        }
        let original = parsed_execution(
            &dispatch,
            serde_json::json!([
                {"type":"close_agent", "agent_id":children[0]},
                {"type":"close_agent", "agent_id":children[1]}
            ]),
            None,
        )
        .await;
        service
            .agent_turn_executions_mut()
            .insert(turn.turn_id.clone(), original.clone());
        let mut source = RuntimeSessionService::begin_metadata_effect_execution(
            turn.clone(),
            original.clone(),
            RuntimeMetadataEffectFamily::CloseAgents,
        );
        source.fail_metadata_for_tests(false, true);
        let RuntimeBudgetNativeClaimPreparation::Work(query) =
            service.prepare_budget_metadata_effect_claim(&source)
        else {
            panic!("original close query")
        };
        let claim = tokio::task::spawn_blocking(move || query.execute())
            .await
            .unwrap();
        assert!(claim.writer_claimed_for_tests());
        let error = service
            .apply_budget_metadata_effect_claim(&mut source, *claim)
            .unwrap_err();
        assert!(
            error
                .message()
                .contains("injected metadata publication failure")
        );
        let (first, publication) = source.failures();
        assert_eq!(first.unwrap().message(), error.message());
        assert_eq!(publication.unwrap().message(), error.message());
        assert!(service.persistent_subagent(&children[0]).is_none());
        assert!(service.persistent_subagent(&children[1]).is_some());
        let actual = &source.execution().action_results[0];
        assert_eq!(actual.status, mez_agent::ActionStatus::Succeeded);
        let data: serde_json::Value =
            serde_json::from_str(actual.structured_content_json.as_deref().unwrap()).unwrap();
        assert_eq!(data["closed"], true);
        assert_eq!(
            source.execution().action_results[1],
            original.action_results[1]
        );
        assert_eq!(service.agent_turn_executions()[&turn.turn_id], original);
        assert!(matches!(
            service.prepare_budget_metadata_effect_claim(&source),
            RuntimeBudgetNativeClaimPreparation::Refused
        ));
        assert_eq!(
            service.execute_next_metadata_effect(&mut source).unwrap(),
            0
        );
        assert!(service.persistent_subagent(&children[1]).is_some());
    })
    .catch_unwind()
    .await;
    service.terminate_all_pane_processes().unwrap();
    drop((service, dispatch, store));
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn budget_metadata_claim_retains_result_and_both_error_causes() {
    for mcp in [false, true] {
        for (after_result, publication) in [(true, false), (false, true), (true, true)] {
            let Prepared {
                mut service,
                dispatch,
                store,
                mut root,
                ..
            } = prepared_case(BudgetLimits::default()).await;
            let exercise = std::panic::AssertUnwindSafe(async {
                let original = execution(&dispatch, mcp).await;
                let turn = &dispatch.turn.turn_id;
                service
                    .agent_turn_executions_mut()
                    .insert(turn.clone(), original.clone());
                let mut source = RuntimeSessionService::begin_metadata_effect_execution(
                    dispatch.turn.clone(),
                    original.clone(),
                    family(mcp),
                );
                source.fail_metadata_for_tests(after_result, publication);
                let RuntimeBudgetNativeClaimPreparation::Work(query) =
                    service.prepare_budget_metadata_effect_claim(&source)
                else {
                    panic!("original query")
                };
                let claim = tokio::task::spawn_blocking(move || query.execute())
                    .await
                    .unwrap();
                assert!(claim.writer_claimed_for_tests());
                let error = service
                    .apply_budget_metadata_effect_claim(&mut source, *claim)
                    .unwrap_err();
                assert!(error.message().contains(if after_result {
                    "post-result"
                } else {
                    "publication"
                }));
                let (first, secondary) = source.failures();
                assert_eq!(first.unwrap().kind(), error.kind());
                assert_eq!(first.unwrap().message(), error.message());
                assert_eq!(secondary.is_some(), publication);
                if let Some(secondary) = secondary {
                    assert!(secondary.message().contains("publication"));
                }
                assert_eq!(
                    source.execution().action_results[0].status,
                    if mcp {
                        mez_agent::ActionStatus::Failed
                    } else {
                        mez_agent::ActionStatus::Succeeded
                    }
                );
                assert_eq!(
                    source.execution().action_results[1],
                    original.action_results[1]
                );
                assert_eq!(source.execution().request, original.request);
                assert_eq!(source.execution().response, original.response);
                assert_eq!(
                    service.agent_turn_executions()[turn],
                    if publication {
                        original.clone()
                    } else {
                        source.execution().clone()
                    }
                );
                let settled = source.execution().clone();
                assert_eq!(
                    service.execute_next_metadata_effect(&mut source).unwrap(),
                    0
                );
                assert!(matches!(
                    service.prepare_budget_metadata_effect_claim(&source),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
                assert_eq!(source.execution(), &settled);
                assert_eq!(source.failures().0.unwrap().message(), error.message());
            })
            .catch_unwind()
            .await;
            service.terminate_all_pane_processes().unwrap();
            drop((service, dispatch, store));
            root.cleanup();
            if let Err(panic) = exercise {
                std::panic::resume_unwind(panic);
            }
        }
    }
}

#[tokio::test]
async fn budget_metadata_claim_initial_failure_and_executor_error_never_reopen() {
    for initially_failed in [false, true] {
        let Prepared {
            mut service,
            dispatch,
            store,
            mut root,
            ..
        } = prepared_case(BudgetLimits::default()).await;
        let exercise = std::panic::AssertUnwindSafe(async {
            let mut original = execution(&dispatch, false).await;
            if initially_failed {
                original.terminal_state = AgentTurnState::Failed;
            } else {
                // Preserve the real parsed mapping, then exercise the actual
                // executor's argument refusal rather than a fabricated result.
                let mez_agent::AgentActionPayload::ListAgents { scope, .. } =
                    &mut original.response.action_batch.as_mut().unwrap().actions[0].payload
                else {
                    unreachable!()
                };
                *scope = Some("invalid-fixture-scope".into());
            }
            let turn = &dispatch.turn.turn_id;
            service
                .agent_turn_executions_mut()
                .insert(turn.clone(), original.clone());
            let mut source = RuntimeSessionService::begin_metadata_effect_execution(
                dispatch.turn.clone(),
                original.clone(),
                family(false),
            );
            if initially_failed {
                assert!(matches!(
                    service.prepare_budget_metadata_effect_claim(&source),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
                assert_eq!(
                    service.execute_next_metadata_effect(&mut source).unwrap(),
                    0
                );
                assert!(source.failures().0.is_none());
                assert!(source.failures().1.is_none());
            } else {
                let RuntimeBudgetNativeClaimPreparation::Work(query) =
                    service.prepare_budget_metadata_effect_claim(&source)
                else {
                    panic!("original query")
                };
                let claim = tokio::task::spawn_blocking(move || query.execute())
                    .await
                    .unwrap();
                let error = service
                    .apply_budget_metadata_effect_claim(&mut source, *claim)
                    .unwrap_err();
                assert_eq!(error.kind(), crate::error::MezErrorKind::InvalidArgs);
                assert_eq!(source.failures().0.unwrap().kind(), error.kind());
                assert_eq!(source.failures().0.unwrap().message(), error.message());
                assert!(matches!(
                    service.prepare_budget_metadata_effect_claim(&source),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
                assert_eq!(
                    service.execute_next_metadata_effect(&mut source).unwrap(),
                    0
                );
            }
            assert_eq!(source.execution(), &original);
            assert_eq!(service.agent_turn_executions()[turn], original);
        })
        .catch_unwind()
        .await;
        service.terminate_all_pane_processes().unwrap();
        drop((service, dispatch, store));
        root.cleanup();
        if let Err(panic) = exercise {
            std::panic::resume_unwind(panic);
        }
    }
}
