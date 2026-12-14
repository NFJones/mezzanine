//! Shared-root admission across a parent’s original offers and its enrolled child.

use super::*;
use crate::host::async_runtime::client::provider_service::budget_admission::BudgetRequestAdmission;
use crate::storage::token_usage::budget::receipts::BudgetSettlementState;

/// The original spawn can allocate after a later policy crossing, but its
/// writer claim is not authority to run fresh pane or window observers.
#[tokio::test]
async fn budget_claimed_spawn_does_not_offer_unclaimed_creation_hooks() {
    Box::pin(qualify_spawn_creation_hooks(None)).await;
}

/// A child prompt is not a new authorization for an executable submit hook.
#[tokio::test]
async fn budget_claimed_spawn_does_not_offer_unclaimed_child_submit_hook() {
    Box::pin(qualify_spawn_creation_hooks(Some("warn"))).await;
}

/// Refusing executable hook admission must not silently satisfy a blocking hook.
#[tokio::test]
async fn budget_claimed_spawn_fails_closed_for_blocking_child_submit_hook() {
    Box::pin(qualify_spawn_creation_hooks(Some("block"))).await;
}

async fn qualify_spawn_creation_hooks(submit_policy: Option<&str>) {
    use crate::host::async_runtime::AsyncRuntimeSessionActor;

    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let turn = &dispatch.turn;
    let mut layers = service.config_layers().to_vec();
    layers[0].text.push_str(
        "\n[hooks.spawn_pane_fixture]\nevent=\"pane_create\"\nprogram=\"/bin/true\"\n\n[hooks.spawn_window_fixture]\nevent=\"window_create\"\nprogram=\"/bin/true\"\n",
    );
    if let Some(policy) = submit_policy {
        assert!(layers[0].text.contains("shell_mode=\"native\""));
        layers[0].text = layers[0]
            .text
            .replace("shell_mode=\"native\"", "shell_mode=\"pane\"");
        layers[0].text.push_str(&format!(
            "\n[hooks.spawn_submit_fixture]\nevent=\"user_prompt_submit\"\nprogram=\"/bin/true\"\non_failure=\"{policy}\"\n",
        ));
    }
    service.replace_config_layers_async(layers).await.unwrap();
    if submit_policy.is_some() {
        service.clear_agent_shell_mode_override("%1");
    }
    service.use_hook_effect_adapter();
    service.use_provider_settlement_effect_adapter();
    service.permission_policy_mut().set_approval_bypass(true);
    let execution = parsed_execution(
        &dispatch,
        serde_json::json!([{
            "type":"spawn_agent", "role":"default", "placement":"new-window",
            "lifetime":"persistent", "objective":"Observe original allocation",
            "task_prompt": if submit_policy.is_some() { "Inspect a local fixture" } else { "" }
        }]),
        None,
    )
    .await;
    let agent_id = AgentId::opaque(turn.agent_id.clone()).unwrap();
    let (handle, mut actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let history = actor.retain_history_workers_for_tests();
    let control = async {
        let observed = std::panic::AssertUnwindSafe(async {
            use crate::host::async_runtime::tests::actor_fixture::{
                drain_after_metadata, settle_startup_retention,
            };
            settle_startup_retention(&handle).await;
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id,
                turn_id: turn.turn_id.clone(),
                claim_generation: dispatch.claim_generation,
                execution: Box::new(execution),
            }));
            assert_eq!(
                handle.submit_runtime_events(batch).await.unwrap().applied,
                1
            );
            let spawn = drain_after_metadata(&handle)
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
                .expect("original spawn writer offer");
            let RuntimeBudgetNativeClaimPreparation::Work(query) =
                handle.prepare_budget_persistence_work(spawn).await.unwrap()
            else {
                panic!("original spawn query missing");
            };
            let grant = tokio::task::spawn_blocking(move || query.execute())
                .await
                .unwrap();
            assert!(grant.writer_claimed_for_tests());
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
            handle.drain_hook_side_effects(64).await.unwrap()
        })
        .catch_unwind()
        .await;
        handle.shutdown().await.unwrap();
        observed
    };
    let (observed, mut exit) = tokio::join!(Box::pin(control), Box::pin(actor.run()));
    let joined = tokio::time::timeout(Duration::from_secs(10), history.join()).await;
    let panes = exit
        .service
        .session()
        .windows()
        .iter()
        .map(|window| window.panes().len())
        .sum::<usize>();
    let child_turns = exit
        .service
        .agent_turn_ledger()
        .turns()
        .iter()
        .filter(|record| record.agent_id != turn.agent_id)
        .count();
    exit.service.terminate_all_pane_processes().unwrap();
    // Join selector refreshes before removing the fixture's catalog directory.
    exit.service.clear_agent_prompt_inputs();
    drop((exit, handle, store));
    joined.unwrap().unwrap();
    root.cleanup();

    let effects = observed.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    assert_eq!(panes, if submit_policy == Some("block") { 1 } else { 2 });
    assert_eq!(child_turns, usize::from(submit_policy == Some("warn")));
    let observers: Vec<_> = effects
        .iter()
        .filter_map(|effect| match effect {
            RuntimeSideEffect::RunProgramHook { plan, .. }
                if matches!(
                    plan.hook_id.as_str(),
                    "spawn_pane_fixture" | "spawn_window_fixture" | "spawn_submit_fixture"
                ) =>
            {
                Some(plan.hook_id.as_str())
            }
            _ => None,
        })
        .collect();
    assert!(
        observers.is_empty(),
        "the spawn grant does not grant creation or submit observers: {observers:?}"
    );
}

/// A parent observation applies to the enrolled child without consuming its
/// pending provider task. A durable lift observed by the parent releases it.
#[tokio::test]
async fn budget_parent_observation_holds_and_releases_original_child_claim() {
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    service.use_provider_settlement_effect_adapter();
    service.permission_policy_mut().set_approval_bypass(true);
    let exercise = Box::pin(
        std::panic::AssertUnwindSafe(async {
            let parent = &dispatch.turn;
            service.remove_claimed_agent_provider_task(&parent.turn_id);
            let execution = parsed_execution(
                &dispatch,
                serde_json::json!([
                    {"type":"spawn_agent","role":"default","task_prompt":"Finish the child fixture"}
                ]),
                None,
            )
            .await;
            Box::pin(service.apply_agent_provider_execution_async_for_tests(
                parent,
                &dispatch.model_profile,
                execution,
            ))
            .await
            .unwrap();
            let offer = service
                .drain_provider_settlement_transition()
                .side_effects
                .into_iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::SettleAgentProviderPersistence { work }
                        if work.turn.turn_id == parent.turn_id && work.is_actor_phase() =>
                    {
                        Some(work)
                    }
                    _ => None,
                })
                .expect("original spawn offer");
            let RuntimeBudgetNativeClaimPreparation::Work(work) =
                service.prepare_budget_metadata_phase(&offer)
            else {
                panic!("expected an original spawn writer");
            };
            let grant = tokio::task::spawn_blocking(move || work.execute())
                .await
                .unwrap();
            assert!(grant.writer_claimed_for_tests());
            assert!(
                Box::pin(service.finish_budget_inline_phase(*grant))
                    .await
                    .unwrap()
            );
            let child = service
                .agent_turn_ledger()
                .turns()
                .iter()
                .find(|turn| service.has_joined_subagent_dependency(&turn.turn_id))
                .expect("original joined child")
                .clone();
            assert_ne!(child.conversation_id, parent.conversation_id);
            let agent = AgentId::opaque(child.agent_id.clone()).unwrap();
            let preparation = service.prepare_agent_provider_work(&child.turn_id).unwrap();
            let prepared = Box::pin(RuntimeSessionService::execute_agent_provider_preparation(
                preparation,
            ))
            .await;
            service.apply_agent_provider_preparation(prepared).unwrap();
            assert!(service.runtime_budget_membership_is_ready(&child));
            let (child_member, _) = store
                .budget_membership(&child.conversation_id)
                .unwrap()
                .unwrap();
            assert_eq!(child_member.root, member.root);
            assert_eq!(child_member.namespace, member.namespace);
            assert!(
                service
                    .ready_agent_provider_turn(&agent, &child.turn_id)
                    .unwrap()
                    .is_some()
            );
            assert!(service.agent_provider_task_is_pending(&child.turn_id));

            for limit in [TokenLimit::Limited(0), TokenLimit::Unlimited] {
                policy(&store, &member, limit, TokenLimit::Unlimited).await;
                let read = service
                    .prepare_budget_activity_read(&parent.turn_id)
                    .unwrap()
                    .unwrap();
                let read = tokio::task::spawn_blocking(move || read.execute())
                    .await
                    .unwrap();
                assert!(service.apply_budget_activity_read(*read));
                assert!(service.has_joined_subagent_dependency(&child.turn_id));
                if limit == TokenLimit::Limited(0) {
                    assert!(
                        service.budget_activity_has_only_numeric_hold_for_tests(&parent.turn_id)
                    );
                    assert!(
                        service.budget_activity_has_only_numeric_hold_for_tests(&child.turn_id)
                    );
                    assert!(
                        service
                            .claim_configured_agent_provider_task(&agent, &child.turn_id)
                            .unwrap()
                            .is_none()
                    );
                    assert!(service.agent_provider_task_is_pending(&child.turn_id));
                } else {
                    assert!(
                        service.budget_activity_observed_unlimited_input_for_tests(&parent.turn_id)
                    );
                    assert!(
                        service.budget_activity_observed_unlimited_input_for_tests(&child.turn_id)
                    );
                    let offered = service
                        .claim_configured_agent_provider_task(&agent, &child.turn_id)
                        .unwrap()
                        .expect("original child claim after durable lift");
                    assert_eq!(offered.turn.turn_id, child.turn_id);
                    assert_eq!(offered.turn.conversation_id, child.conversation_id);
                    assert!(!service.agent_provider_task_is_pending(&child.turn_id));
                    assert!(
                        service
                            .claim_configured_agent_provider_task(&agent, &child.turn_id)
                            .unwrap()
                            .is_none()
                    );
                }
            }
        })
        .catch_unwind(),
    )
    .await;
    service.terminate_all_pane_processes().unwrap();
    drop((service, dispatch, store));
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
}

/// The child crosses the unchanged limit through its original provider receipt.
/// The parent metadata offer reaches the durable writer while the join is live;
/// this does not rely on a local actor observation or qualify provider scheduling.
#[tokio::test]
async fn budget_child_terminal_expense_refuses_original_parent_metadata_writer() {
    let limits = BudgetLimits {
        input: TokenLimit::Limited(11),
        output: TokenLimit::Limited(20),
    };
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(limits).await;
    service.use_provider_settlement_effect_adapter();
    service.permission_policy_mut().set_approval_bypass(true);
    let exercise = Box::pin(
        std::panic::AssertUnwindSafe(async {
            let parent = &dispatch.turn;
            service.remove_claimed_agent_provider_task(&parent.turn_id);
            let execution = parsed_execution(
                &dispatch,
                serde_json::json!([
                    {"type":"spawn_agent","role":"default","task_prompt":"Finish the child fixture"},
                    {"type":"spawn_agent","role":"default","lifetime":"persistent","objective":"Idle sibling fixture","task_prompt":""}
                ]),
                None,
            )
            .await;
            Box::pin(service.apply_agent_provider_execution_async_for_tests(
                parent,
                &dispatch.model_profile,
                execution,
            ))
            .await
            .unwrap();
            let take_offer = |service: &mut RuntimeSessionService| {
                let mut offers = service
                    .drain_provider_settlement_transition()
                    .side_effects
                    .into_iter()
                    .filter_map(|effect| match effect {
                        RuntimeSideEffect::SettleAgentProviderPersistence { work }
                            if work.turn.turn_id == parent.turn_id && work.is_actor_phase() =>
                        {
                            Some(work)
                        }
                        _ => None,
                    });
                let work = offers.next().expect("original parent metadata offer");
                assert!(offers.next().is_none());
                work
            };
            let spawn = take_offer(&mut service);
            let RuntimeBudgetNativeClaimPreparation::Work(work) =
                service.prepare_budget_metadata_phase(&spawn)
            else {
                panic!("expected an original spawn writer");
            };
            let grant = tokio::task::spawn_blocking(move || work.execute()).await.unwrap();
            assert!(grant.writer_claimed_for_tests());
            assert!(Box::pin(service.finish_budget_inline_phase(*grant)).await.unwrap());
            let sibling = take_offer(&mut service);
            let child = service
                .agent_turn_ledger()
                .turns()
                .iter()
                .find(|turn| service.has_joined_subagent_dependency(&turn.turn_id))
                .expect("original joined child")
                .clone();
            let preparation = service.prepare_agent_provider_work(&child.turn_id).unwrap();
            let prepared = Box::pin(RuntimeSessionService::execute_agent_provider_preparation(
                preparation,
            ))
            .await;
            service.apply_agent_provider_preparation(prepared).unwrap();
            assert!(service.runtime_budget_membership_is_ready(&child));
            let agent = AgentId::opaque(child.agent_id.clone()).unwrap();
            let child_dispatch = service
                .claim_configured_agent_provider_task(&agent, &child.turn_id)
                .unwrap()
                .expect("original child provider claim");
            service.record_claimed_agent_provider_task(&child_dispatch, 7, 30_000).unwrap();
            let owner = child_dispatch.budget_owner.as_ref().unwrap();
            assert_eq!(owner.member.conversation, child.conversation_id);
            assert_ne!(owner.member.conversation, member.conversation);
            assert_eq!(owner.member.root, member.root);
            assert_eq!(owner.member.namespace, member.namespace);
            assert_eq!(store.budget_membership(&child.conversation_id).unwrap().unwrap().0, owner.member);
            assert_eq!(store.budget_account(&member.root).unwrap().known, UsageTotals::default());
            let settled = settle_child_expense(&child_dispatch).await;
            assert_eq!(settled.known, UsageTotals { input: 11, output: 3 });
            assert_eq!(settled.limits, Some(limits));
            assert_eq!(settled.state(), BudgetSettlementState::Exhausted { input: true, output: false });
            assert_eq!(store.budget_account(&member.root).unwrap().known, settled.known);
            assert_eq!(rows(&store, "budget_receipts"), 2);
            assert!(service.has_joined_subagent_dependency(&child.turn_id));
            assert!(!service.budget_activity_has_only_numeric_hold_for_tests(&parent.turn_id));

            let RuntimeBudgetNativeClaimPreparation::Work(work) = service.prepare_budget_metadata_phase(&sibling) else {
                panic!("the live join must not prevent the original sibling writer from running");
            };
            let denied = tokio::task::spawn_blocking(move || work.execute()).await.unwrap();
            assert!(denied.writer_numerically_denied_for_tests());
            assert!(!Box::pin(service.finish_budget_inline_phase(*denied)).await.unwrap());
            assert_eq!(service.agent_turn_executions()[&parent.turn_id].action_results, sibling.execution.action_results);
            assert!(service.budget_activity_has_only_numeric_hold_for_tests(&parent.turn_id));
            assert!(service.has_joined_subagent_dependency(&child.turn_id));

            let root_key = (member.namespace.clone(), member.root.as_str().to_owned());
            assert!(service.budget_joined_result_pending_for_tests(&root_key));
            for _ in 0..2 {
                let work = service.prepare_budget_activity_read(&parent.turn_id).unwrap().unwrap();
                let read = tokio::task::spawn_blocking(move || work.execute()).await.unwrap();
                assert!(service.apply_budget_activity_read(*read));
            }
            let notice = format!(
                "sessiontokenbudgetdraining;root{};originaljoinedtaskresultsettlementpending",
                root_key.1
            );
            let screen: String = service
                .pane_screen(&parent.pane_id)
                .unwrap()
                .normal_content_lines()
                .join("\n")
                .chars()
                .filter(|ch| !ch.is_whitespace() && *ch != '│')
                .collect();
            assert_eq!(screen.matches(&notice).count(), 1, "{screen}");

            policy(&store, &member, TokenLimit::Limited(12), limits.output).await;
            let RuntimeBudgetNativeClaimPreparation::Work(work) = service.prepare_budget_metadata_phase(&sibling) else {
                panic!("the original sibling offer must survive refusal");
            };
            let grant = tokio::task::spawn_blocking(move || work.execute()).await.unwrap();
            assert!(grant.writer_claimed_for_tests());
            assert!(Box::pin(service.finish_budget_inline_phase(*grant)).await.unwrap());
            let actual = &service.agent_turn_executions()[&parent.turn_id].action_results;
            assert_eq!(actual[0], sibling.execution.action_results[0]);
            assert_eq!(actual[1].action_id, sibling.execution.action_results[1].action_id);
            assert_eq!(actual[1].status, mez_agent::ActionStatus::Succeeded);
            assert!(service.has_joined_subagent_dependency(&child.turn_id));
            assert!(matches!(service.prepare_budget_metadata_phase(&sibling), RuntimeBudgetNativeClaimPreparation::Refused));
            assert_eq!(store.budget_account(&member.root).unwrap().known, settled.known);
            assert_eq!(rows(&store, "budget_receipts"), 2);
        })
        .catch_unwind(),
    )
    .await;
    service.terminate_all_pane_processes().unwrap();
    drop((service, dispatch, store));
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
}

async fn settle_child_expense(
    dispatch: &RuntimeAgentProviderDispatch,
) -> crate::storage::token_usage::budget::receipts::BudgetReceiptSettlement {
    let owner = dispatch.budget_owner.as_ref().unwrap();
    let source = Arc::new(BudgetRequestAdmission::new(owner.clone()));
    checkpoint_child_expense(dispatch, &source, None).await
}

async fn checkpoint_child_expense(
    dispatch: &RuntimeAgentProviderDispatch,
    source: &Arc<BudgetRequestAdmission>,
    handle: Option<&AsyncRuntimeSessionHandle>,
) -> crate::storage::token_usage::budget::receipts::BudgetReceiptSettlement {
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = OpenAiCompatibleChatCompletionsProvider::without_auth(Transport {
        usage: serde_json::json!({"prompt_tokens":11,"completion_tokens":3,"total_tokens":14}),
        calls: calls.clone(),
    })
    .unwrap()
    .with_provider_id("local-chat")
    .unwrap()
    .with_streaming_options_for_test(false)
    .unwrap();
    let request = crate::integrations::agent::context::assemble_model_request(
        &dispatch.model_profile,
        provider.api_compatibility(),
        &dispatch.turn,
        dispatch.context.durable(),
    )
    .unwrap();
    let pending = PendingProviderWireObservations::default();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    let observer = ProviderWireRequestObserver::new(
        &dispatch.turn.conversation_id,
        &dispatch.turn.pane_id,
        sender,
    )
    .with_claim_generation(if handle.is_some() {
        dispatch.claim_generation
    } else {
        7
    })
    .with_pending_observations(pending.clone())
    .with_budget_receipt_source(source.clone())
    .unwrap();
    let observed =
        ObservedAsyncModelProvider::new(&provider, &observer, ProviderRequestPurpose::Execution);
    let mut call = Box::pin(tokio::task::unconstrained(
        observed.send_request_async(&request),
    ));
    let observation = tokio::select! {
        biased;
        result = &mut call => panic!("exchange returned before checkpoint: {result:?}"),
        observation = receiver.recv() => observation.unwrap(),
    };
    assert!(source.completed_receipt().unwrap().is_none());
    if let Some(handle) = handle {
        submit_pending_provider_observation(handle, &pending, observation)
            .await
            .unwrap();
    } else {
        // The writer test deliberately isolates the durable claim from actor ACK.
        pending.checkpoint(&observation).await.unwrap();
        pending.acknowledge(&observation.request_id);
    }
    call.await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    source
        .completed_receipt()
        .unwrap()
        .expect("child terminal retirement")
        .commit_owner()
        .observe_settlement()
        .await
        .unwrap()
        .unwrap()
}

/// A completion wait must fence the already-eligible parent claim without
/// requiring another effect writer to discover the crossing first.
#[tokio::test]
async fn budget_parked_child_completion_holds_parent_provider_offer() {
    Box::pin(qualify_parked_child_completion(false, false)).await;
}

#[tokio::test]
async fn budget_parked_child_completion_hold_survives_old_parent_read() {
    Box::pin(qualify_parked_child_completion(true, false)).await;
}

#[tokio::test]
async fn budget_parked_child_completion_publishes_late_crossing() {
    Box::pin(qualify_parked_child_completion(false, true)).await;
}

async fn qualify_parked_child_completion(delay_parent_read: bool, late_crossing: bool) {
    use crate::host::async_runtime::AsyncRuntimeSessionActor;
    use crate::runtime::{RuntimeTimerKind, SubagentWaitPolicy};

    let limits = BudgetLimits {
        input: TokenLimit::Limited(11),
        output: TokenLimit::Limited(20),
    };
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(limits).await;
    let parent = dispatch.turn.clone();
    let parent_agent = AgentId::opaque(parent.agent_id.clone()).unwrap();
    service.use_provider_settlement_effect_adapter();
    service.permission_policy_mut().set_approval_bypass(true);
    service.configure_subagent_policy(8, 8, 8, 8, SubagentWaitPolicy::Detach);
    service.remove_claimed_agent_provider_task(&parent.turn_id);
    let execution = parsed_execution(
        &dispatch,
        serde_json::json!([
            {"type":"spawn_agent","role":"default","task_prompt":"Finish the detached fixture"}
        ]),
        None,
    )
    .await;
    Box::pin(service.apply_agent_provider_execution_async_for_tests(
        &parent,
        &dispatch.model_profile,
        execution,
    ))
    .await
    .unwrap();
    let spawn = service
        .drain_provider_settlement_transition()
        .side_effects
        .into_iter()
        .find_map(|effect| match effect {
            RuntimeSideEffect::SettleAgentProviderPersistence { work }
                if work.turn.turn_id == parent.turn_id && work.is_actor_phase() =>
            {
                Some(work)
            }
            _ => None,
        })
        .expect("original parent spawn offer");
    let RuntimeBudgetNativeClaimPreparation::Work(work) =
        service.prepare_budget_metadata_phase(&spawn)
    else {
        panic!("original parent spawn writer unavailable");
    };
    let grant = tokio::task::spawn_blocking(move || work.execute())
        .await
        .unwrap();
    assert!(grant.writer_claimed_for_tests());
    assert!(
        Box::pin(service.finish_budget_inline_phase(*grant))
            .await
            .unwrap()
    );
    let child = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id != parent.turn_id)
        .expect("original detached child")
        .clone();
    assert!(!service.has_joined_subagent_dependency(&child.turn_id));
    assert!(
        service
            .ready_agent_provider_turn(&parent_agent, &parent.turn_id)
            .unwrap()
            .is_some(),
        "parent must already own an eligible continuation before the crossing"
    );

    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let control = async {
        let exercise = std::panic::AssertUnwindSafe(async {
            let agent = AgentId::opaque(child.agent_id.clone()).unwrap();
            let child_dispatch = handle.claim_configured_agent_provider_task(agent, child.turn_id.clone())
                .await.unwrap().expect("original child provider claim");
            let owner = child_dispatch.budget_owner.as_ref().unwrap();
            assert_eq!(owner.member.conversation, child.conversation_id);
            assert_ne!(owner.member.conversation, member.conversation);
            assert_eq!(owner.member.root, member.root);
            assert_eq!(owner.member.namespace, member.namespace);
            assert_eq!(store.budget_membership(&child.conversation_id).unwrap().unwrap().0, owner.member);
            let generation = child_dispatch.claim_generation;
            let source = BudgetRequestAdmission::new(owner.clone())
                .with_waiter(handle.clone(), Default::default());
            let source = Arc::new(if late_crossing {
                source.with_unavailable_first_completion_observation()
            } else {
                source
            });
            let old_read = if delay_parent_read {
                let crate::runtime::RuntimeBudgetActivityPreparation::Read(work) = handle
                    .prepare_budget_activity_for_turn(&parent.turn_id).await.unwrap()
                else {
                    panic!("original parent root reader unavailable");
                };
                Some(tokio::task::spawn_blocking(move || work.execute()).await.unwrap())
            } else {
                None
            };
            let settled = checkpoint_child_expense(&child_dispatch, &source, Some(&handle)).await;
            assert_eq!(settled.known, UsageTotals { input: 11, output: 3 });
            assert_eq!(settled.limits, Some(limits));
            assert_eq!(settled.state(), BudgetSettlementState::Exhausted { input: true, output: false });
            let mut completion = Box::pin(source.wait_for_completion(&child.agent_id, &child.turn_id, generation));
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let timers = tokio::select! {
                        result = &mut completion => panic!("child completion escaped before lift: {result:?}"),
                        timers = handle.drain_timer_side_effects(64) => timers.unwrap(),
                    };
                    if timers.iter().any(|effect| matches!(effect,
                        RuntimeSideEffect::CancelTimer { key } if key.kind == RuntimeTimerKind::ProviderClaim
                            && key.owner_id == child.turn_id && key.generation == generation
                    )) {
                        break;
                    }
                }
            }).await.expect("original child completion did not park");
            if let Some(old_read) = old_read {
                assert!(handle.apply_budget_activity_read_for_tests(old_read).await.unwrap());
            }
            if late_crossing {
                // Poll only the local projection: no activity read or other
                // writer is allowed to discover the crossing for the waiter.
                tokio::time::timeout(Duration::from_secs(8), async {
                    tokio::select! {
                        result = &mut completion => panic!("child completion escaped: {result:?}"),
                        () = async {
                            while !handle.budget_activity_has_only_numeric_hold_for_tests(&parent.turn_id).await.unwrap() {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        } => {}
                    }
                }).await.expect("same parked completion did not publish its late crossing");
            }
            assert!(handle.claim_configured_agent_provider_task(parent_agent.clone(), parent.turn_id.clone())
                .await.unwrap().is_none(), "parent consumed a provider offer after child settlement at equality");
            assert!(handle.budget_activity_has_only_numeric_hold_for_tests(&parent.turn_id).await.unwrap());

            policy(&store, &member, TokenLimit::Limited(12), limits.output).await;
            handle.refresh_held_provider_budget_activity().await.unwrap();
            let resumed = handle.claim_configured_agent_provider_task(parent_agent.clone(), parent.turn_id.clone())
                .await.unwrap().expect("original parent offer after lift");
            assert_eq!(resumed.turn.turn_id, parent.turn_id);
            assert_eq!(resumed.turn.conversation_id, parent.conversation_id);
            assert!(handle.claim_configured_agent_provider_task(parent_agent, parent.turn_id.clone())
                .await.unwrap().is_none());
            tokio::time::timeout(Duration::from_secs(8), completion).await.unwrap().unwrap();
            assert_eq!(store.budget_account(&member.root).unwrap().known, settled.known);
            assert_eq!(rows(&store, "budget_receipts"), 2);
        }).catch_unwind().await;
        handle.shutdown().await.unwrap();
        exercise
    };
    let (exercise, mut exit) = tokio::join!(Box::pin(control), Box::pin(actor.run()));
    exit.service.terminate_all_pane_processes().unwrap();
    drop((exit, dispatch, store));
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn budget_spawn_join_settles_during_sibling_hold() {
    Box::pin(qualify_join_during_hold(Next::Spawn, false, false)).await;
}

#[tokio::test]
async fn budget_spawn_resume_supersedes_only_unissued_sibling() {
    for child_still_live in [false, true] {
        Box::pin(qualify_join_during_hold(
            Next::Spawn,
            true,
            child_still_live,
        ))
        .await;
    }
}

#[tokio::test]
async fn budget_spawn_failed_prefix_keeps_pending_sibling_after_join() {
    Box::pin(qualify_join_during_hold(Next::AfterFailure, false, false)).await;
}

#[tokio::test]
async fn budget_spawn_resume_preserves_issued_macro_send() {
    for next in [
        Next::MacroAndSpawn,
        Next::MacroSettlesFirst,
        Next::LoopAndSpawn,
    ] {
        Box::pin(qualify_join_during_hold(next, true, true)).await;
    }
}

#[tokio::test]
async fn budget_spawn_join_preserves_held_close_and_config() {
    for next in [Next::Close, Next::Config] {
        Box::pin(qualify_join_during_hold(next, false, false)).await;
    }
}

#[tokio::test]
async fn budget_terminal_child_cleanup_does_not_offer_close_observers() {
    Box::pin(qualify_join_during_hold(Next::TerminalClose, false, false)).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    Spawn,
    MacroAndSpawn,
    MacroSettlesFirst,
    LoopAndSpawn,
    AfterFailure,
    Close,
    Config,
    TerminalClose,
}

async fn qualify_join_during_hold(next: Next, resume: bool, resume_before_join: bool) {
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    service.use_provider_settlement_effect_adapter();
    service.permission_policy_mut().set_approval_bypass(true);
    let exercise = std::panic::AssertUnwindSafe(async {
        let parent = &dispatch.turn;
        service.remove_claimed_agent_provider_task(&parent.turn_id);
        assert_eq!(service.subagent_wait_policy(), crate::runtime::SubagentWaitPolicy::Join);
        let mut actions = vec![serde_json::json!({"type":"spawn_agent","role":"default","task_prompt":"Finish the first fixture task"})];
        if next == Next::TerminalClose {
            let mut layers = service.config_layers().to_vec();
            layers[0].text.push_str(
                "\n[hooks.terminal_child_pane]\nevent=\"pane_close\"\nprogram=\"/bin/true\"\n\n[hooks.terminal_child_window]\nevent=\"window_close\"\nprogram=\"/bin/true\"\n",
            );
            service.replace_config_layers_async(layers).await.unwrap();
            service.use_hook_effect_adapter();
            actions[0]["placement"] = "new-window".into();
        }
        let mut close_target = None;
        let config_path = root.0.as_ref().unwrap().join("config.toml");
        let mixed = matches!(next, Next::MacroAndSpawn | Next::MacroSettlesFirst | Next::LoopAndSpawn);
        let loop_send = next == Next::LoopAndSpawn;
        if loop_send {
            let mut layers = service.config_layers().to_vec();
            assert!(layers[0].text.contains("shell_mode=\"native\""));
            layers[0].text = layers[0].text.replace("shell_mode=\"native\"", "shell_mode=\"pane\"");
            layers[0].text.push_str(
                "\n[hooks.macro_loop_submit_fixture]\nevent=\"user_prompt_submit\"\nprogram=\"/bin/true\"\n",
            );
            service.replace_config_layers_async(layers).await.unwrap();
            service.clear_agent_shell_mode_override("%1");
            service.use_hook_effect_adapter();
        }
        let spawn_slot = usize::from(mixed);
        if mixed {
            let setup = parsed_execution(&dispatch, serde_json::json!([
                {"type":"spawn_agent","role":"default","lifetime":"persistent","objective":"Macro send target","task_prompt":""}
            ]), None).await;
            let action = &setup.response.action_batch.as_ref().unwrap().actions[0];
            let spawned = service.execute_spawn_action_for_turn(parent, action).unwrap();
            let data: serde_json::Value = serde_json::from_str(spawned.structured_content_json.as_deref().unwrap()).unwrap();
            let id = data["spawn"]["agent"]["id"].as_str().unwrap();
            service.register_macro_managed_subagent(id, &parent.turn_id, &parent.agent_id, "mixed-resume");
            let payload = if loop_send { "/loop --limit 1 Finish the macro fixture task" } else { "Finish the macro fixture task" };
            actions.insert(0, serde_json::json!({"type":"send_message","recipient":format!("agent:{id}"),"scope":"session","content_type":"text/plain; charset=utf-8","payload":payload}));
        }
        match next {
            Next::Close => {
                let setup = parsed_execution(&dispatch, serde_json::json!([
                    {"type":"spawn_agent","role":"default","lifetime":"persistent","objective":"Existing close target","task_prompt":""}
                ]), None).await;
                let action = &setup.response.action_batch.as_ref().unwrap().actions[0];
                let spawned = service.execute_spawn_action_for_turn(parent, action).unwrap();
                let data: serde_json::Value = serde_json::from_str(spawned.structured_content_json.as_deref().unwrap()).unwrap();
                let target = data["spawn"]["agent"]["id"].as_str().unwrap().to_owned();
                actions.push(serde_json::json!({"type":"close_agent","agent_id":target}));
                close_target = Some(target);
            }
            Next::Config => {
                service.set_config_root(root.0.as_ref().unwrap().clone());
                let mut layers = service.config_layers().to_vec();
                layers[0].scope = crate::config::ConfigScope::Primary;
                layers[0].path = Some(config_path.clone());
                std::fs::write(&config_path, &layers[0].text).unwrap();
                service.replace_config_layers_async(layers).await.unwrap();
                actions.push(serde_json::json!({"type":"config_change","setting_path":"history.lines","operation":"set","value":"17"}));
            }
            Next::AfterFailure | Next::Spawn | Next::MacroAndSpawn | Next::MacroSettlesFirst | Next::LoopAndSpawn | Next::TerminalClose => {
                if next == Next::AfterFailure {
                    actions.push(serde_json::json!({"type":"spawn_agent","role":"missing-fixture-role","task_prompt":"Unallocatable fixture"}));
                }
                actions.push(serde_json::json!({"type":"spawn_agent","role":"default","lifetime":"persistent","objective":"Idle sibling fixture","task_prompt":""}));
            }
        }
        let last = actions.len() - 1;
        let response = parsed_execution(&dispatch, serde_json::Value::Array(actions), None).await;
        Box::pin(service.apply_agent_provider_execution_async_for_tests(
            parent, &dispatch.model_profile, response,
        )).await.unwrap();
        let take_offer = |service: &mut RuntimeSessionService| {
            let mut offers = service.drain_provider_settlement_transition().side_effects.into_iter().filter_map(|effect| match effect {
                RuntimeSideEffect::SettleAgentProviderPersistence { work }
                    if work.turn.turn_id == parent.turn_id && work.is_actor_phase() => Some(work),
                _ => None,
            });
            let work = offers.next().expect("one original spawn offer");
            assert!(offers.next().is_none());
            work
        };
        if mixed {
            let send = take_offer(&mut service);
            let RuntimeBudgetNativeClaimPreparation::Work(query) = service.prepare_budget_metadata_phase(&send) else { panic!("macro send query") };
            let grant = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
            assert!(grant.writer_claimed_for_tests());
            if loop_send {
                policy(&store, &member, TokenLimit::Limited(0), TokenLimit::Unlimited).await;
            }
            assert!(Box::pin(service.finish_budget_inline_phase(*grant)).await.unwrap());
            if loop_send {
                assert!(
                    !service.drain_program_hook_transition().side_effects.iter().any(|effect| matches!(effect,
                        RuntimeSideEffect::RunProgramHook { plan, .. } if plan.hook_id == "macro_loop_submit_fixture"
                    )),
                    "a claimed macro send cannot start an independent loop submit hook"
                );
                policy(&store, &member, TokenLimit::Unlimited, TokenLimit::Unlimited).await;
            }
        }
        let first = take_offer(&mut service);
        let RuntimeBudgetNativeClaimPreparation::Work(query) = service.prepare_budget_metadata_phase(&first) else { panic!("first spawn query") };
        let grant = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
        assert!(grant.writer_claimed_for_tests());
        if next != Next::AfterFailure {
            policy(&store, &member, TokenLimit::Limited(0), TokenLimit::Unlimited).await;
        }
        assert!(Box::pin(service.finish_budget_inline_phase(*grant)).await.unwrap());
        if next == Next::AfterFailure {
            let rejected = take_offer(&mut service);
            let RuntimeBudgetNativeClaimPreparation::Work(query) = service.prepare_budget_metadata_phase(&rejected) else { panic!("failed spawn query") };
            let grant = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
            assert!(grant.writer_claimed_for_tests());
            assert!(Box::pin(service.finish_budget_inline_phase(*grant)).await.unwrap());
            policy(&store, &member, TokenLimit::Limited(0), TokenLimit::Unlimited).await;
        }
        let sibling = take_offer(&mut service);
        if next == Next::AfterFailure {
            assert_eq!(sibling.execution.action_results[1].status, mez_agent::ActionStatus::Failed);
        }
        assert_eq!(sibling.is_config_phase(), next == Next::Config);
        let prepare = |service: &mut RuntimeSessionService| {
            if sibling.is_config_phase() {
                service.prepare_budget_config_phase(&sibling)
            } else {
                service.prepare_budget_metadata_phase(&sibling)
            }
        };
        let original_join: serde_json::Value = serde_json::from_str(sibling.execution.action_results[spawn_slot].structured_content_json.as_deref().unwrap()).unwrap();
        assert_eq!(original_join["join_state"], "waiting");
        let child_id = original_join["child_turn_id"].as_str().unwrap();
        assert!(service.has_joined_subagent_dependency(child_id));
        let RuntimeBudgetNativeClaimPreparation::Work(query) = prepare(&mut service) else { panic!("original sibling query") };
        let denied = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
        assert!(denied.writer_numerically_denied_for_tests());
        assert!(!Box::pin(service.finish_budget_inline_phase(*denied)).await.unwrap());
        let mut before_resume = sibling.execution.action_results[..last].to_vec();
        if next == Next::MacroSettlesFirst {
            before_resume[0] = settle_macro_child(&mut service, &dispatch, &sibling.execution.action_results[0], false).await;
        }
        if resume_before_join {
            let primary = service.session().layout_owner_client_id().unwrap().clone();
            let target = service.capture_agent_lifecycle_target(&primary, &parent.pane_id).unwrap();
            let generation = service.pause_agent_lifecycle_target(&primary, &target).unwrap();
            assert!(service.resume_agent_lifecycle_target(&primary, &target, generation).unwrap());
            let execution = &service.agent_turn_executions()[&parent.turn_id];
            assert_eq!(execution.action_results[..last], before_resume);
            assert_eq!(execution.action_results[last].status, mez_agent::ActionStatus::Cancelled);
            assert!(service.has_joined_subagent_dependency(child_id));
            assert!(matches!(prepare(&mut service), RuntimeBudgetNativeClaimPreparation::Refused));
            assert!(!service.agent_provider_task_is_pending(&parent.turn_id));
        }
        let child = service.agent_turn_ledger().turn(child_id).unwrap().clone();
        let mut child_dispatch = dispatch.clone();
        child_dispatch.turn = child.clone();
        let mut finished = parsed_execution(&child_dispatch, serde_json::json!([
            {"type":"say","status":"final","content_type":"text/plain; charset=utf-8","text":"ORIGINAL_CHILD_FINISHED"}
        ]), None).await;
        let say = &finished.response.action_batch.as_ref().unwrap().actions[0];
        finished.action_results[0] = mez_agent::ActionResult::succeeded(
            &child, say, vec!["ORIGINAL_CHILD_FINISHED".into()], None,
        );
        finished.terminal_state = AgentTurnState::Completed;
        finished.final_turn = true;
        service.emit_subagent_task_result_for_execution(&child, &finished).unwrap();
        assert!(!service.has_joined_subagent_dependency(child_id));
        let settled = service.agent_turn_executions()[&parent.turn_id].action_results[spawn_slot].clone();
        assert_eq!(settled.status, mez_agent::ActionStatus::Succeeded);
        assert!(settled.structured_content_json.as_deref().unwrap().contains("ORIGINAL_CHILD_FINISHED"));
        if next == Next::TerminalClose {
            let pane_exists = |service: &RuntimeSessionService| {
                service.session().windows().iter().flat_map(|window| window.panes()).any(|pane| pane.id.as_str() == child.pane_id)
            };
            assert!(pane_exists(&service));
            service.finish_agent_turn(&child.pane_id, child_id, AgentTurnState::Completed).unwrap();
            assert!(!pane_exists(&service));
            let effects = service.drain_program_hook_transition().side_effects;
            assert!(
                !effects.iter().any(|effect| matches!(effect,
                    RuntimeSideEffect::RunProgramHook { plan, .. }
                        if matches!(plan.hook_id.as_str(), "terminal_child_pane" | "terminal_child_window")
                )),
                "terminal child settlement must not offer an unclaimed close observer"
            );
        }
        if resume_before_join {
            if mixed && next != Next::MacroSettlesFirst {
                assert!(!service.agent_provider_task_is_pending(&parent.turn_id));
                settle_macro_child(&mut service, &dispatch, &sibling.execution.action_results[0], loop_send).await;
            }
            assert_eq!(service.agent_turn_executions()[&parent.turn_id].action_results[last].status, mez_agent::ActionStatus::Cancelled);
            assert!(!service.agent_provider_task_is_pending(&parent.turn_id));
            policy(&store, &member, TokenLimit::Unlimited, TokenLimit::Unlimited).await;
            let read = service.prepare_budget_activity_read(&parent.turn_id).unwrap().unwrap();
            let read = tokio::task::spawn_blocking(move || read.execute()).await.unwrap();
            assert!(service.apply_budget_activity_read(*read));
            service.start_ready_agent_turns().unwrap();
            assert_eq!(service.pending_agent_provider_tasks().iter().filter(|task| task.turn_id == parent.turn_id).count(), 1);
            return;
        }
        assert_eq!(service.agent_turn_executions()[&parent.turn_id].action_results[last], sibling.execution.action_results[last]);
        assert!(service.agent_turn_is_running(&parent.turn_id), "the active response still owns settlement");
        assert!(!service.agent_provider_task_is_pending(&parent.turn_id));
        if let Some(target) = &close_target {
            assert!(service.persistent_subagent(target).is_some());
        }
        if resume {
            let primary = service.session().layout_owner_client_id().unwrap().clone();
            let target = service.capture_agent_lifecycle_target(&primary, &parent.pane_id).unwrap();
            let generation = service.pause_agent_lifecycle_target(&primary, &target).unwrap();
            assert_eq!(service.agent_human_pause_status(&parent.pane_id), Some("paused"));
            assert!(service.resume_agent_lifecycle_target(&primary, &target, generation).unwrap());
            let execution = &service.agent_turn_executions()[&parent.turn_id];
            assert_eq!(execution.action_results[0], settled);
            assert_eq!(execution.action_results[1].status, mez_agent::ActionStatus::Cancelled);
            assert!(matches!(service.prepare_budget_metadata_phase(&sibling), RuntimeBudgetNativeClaimPreparation::Refused));
            return;
        }
        policy(&store, &member, TokenLimit::Unlimited, TokenLimit::Unlimited).await;
        let RuntimeBudgetNativeClaimPreparation::Work(query) = prepare(&mut service) else { panic!("joined result must not replace original sibling claim") };
        let grant = tokio::task::spawn_blocking(move || query.execute()).await.unwrap();
        assert!(grant.writer_claimed_for_tests());
        assert!(Box::pin(service.finish_budget_inline_phase(*grant)).await.unwrap());
        assert!(matches!(prepare(&mut service), RuntimeBudgetNativeClaimPreparation::Refused));
        if next == Next::AfterFailure {
            let id = &parent.turn_id;
            assert_eq!(service.pending_agent_provider_tasks().iter().filter(|task| &task.turn_id == id).count(), 1);
            assert!(service.provider_failure_cause_for_tests(id).is_none());
            let (prepared, _) = service.prepare_agent_turn_model_context(
                service.agent_turn_ledger().turn(id).unwrap(),
                service.agent_turn_contexts()[id].clone(),
                &service.mcp_registry().prompt_summary(),
                &dispatch.model_profile,
            ).unwrap();
            let projected = prepared.to_agent_context();
            for evidence in ["ORIGINAL_CHILD_FINISHED", "missing-fixture-role", "subagent spawn accepted"] {
                assert!(projected.blocks().iter().any(|block| block.content.contains(evidence)), "missing correction evidence: {evidence}");
            }
            return;
        }
        let execution = &service.agent_turn_executions()[&parent.turn_id];
        assert_eq!(execution.action_results[0], settled);
        assert_eq!(execution.action_results[last].status, mez_agent::ActionStatus::Succeeded);
        if let Some(target) = &close_target {
            assert!(service.persistent_subagent(target).is_none());
        }
        if next == Next::Config {
            assert!(std::fs::read_to_string(&config_path).unwrap().contains("lines = 17"));
        }
    }).catch_unwind().await;
    service.terminate_all_pane_processes().unwrap();
    drop((service, dispatch, store));
    root.cleanup();
    if let Err(panic) = exercise {
        std::panic::resume_unwind(panic);
    }
}

async fn settle_macro_child(
    service: &mut RuntimeSessionService,
    dispatch: &RuntimeAgentProviderDispatch,
    original: &mez_agent::ActionResult,
    loop_send: bool,
) -> mez_agent::ActionResult {
    let data: serde_json::Value =
        serde_json::from_str(original.structured_content_json.as_deref().unwrap()).unwrap();
    assert_eq!(data["join_policy"], "macro_step");
    let id = data["child_turn_id"].as_str().unwrap();
    assert_eq!(service.has_joined_subagent_dependency(id), !loop_send);
    let child = service.agent_turn_ledger().turn(id).unwrap().clone();
    if loop_send {
        let completion = service
            .agent_loop_state(&child.pane_id)
            .unwrap()
            .completion
            .as_ref()
            .unwrap();
        assert_eq!(completion.parent_action_id, original.action_id);
        assert_eq!(completion.child_turn_id, id);
    }
    let mut child_dispatch = dispatch.clone();
    child_dispatch.turn = child.clone();
    let mut finished = parsed_execution(&child_dispatch, serde_json::json!([
        {"type":"say","status":"final","content_type":"text/plain; charset=utf-8","text":"MACRO_CHILD_FINISHED"}
    ]), None).await;
    let say = &finished.response.action_batch.as_ref().unwrap().actions[0];
    finished.action_results[0] =
        mez_agent::ActionResult::succeeded(&child, say, vec!["MACRO_CHILD_FINISHED".into()], None);
    finished.terminal_state = AgentTurnState::Completed;
    finished.final_turn = true;
    service
        .emit_subagent_task_result_for_execution(&child, &finished)
        .unwrap();
    assert!(!service.has_joined_subagent_dependency(id));
    if loop_send {
        assert!(service.agent_loop_state(&child.pane_id).is_none());
    }
    let result = &service.agent_turn_executions()[&dispatch.turn.turn_id].action_results[0];
    assert_eq!(result.status, mez_agent::ActionStatus::Succeeded);
    assert!(
        result
            .structured_content_json
            .as_deref()
            .unwrap()
            .contains("MACRO_CHILD_FINISHED")
    );
    result.clone()
}
