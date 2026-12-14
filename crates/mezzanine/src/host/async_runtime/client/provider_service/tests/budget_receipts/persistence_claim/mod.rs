//! Real parsed persistence response -> actor-owned phase -> native accounting
//! writer -> exact actor transfer -> SQLite action. Production remains disabled;
//! these regressions qualify the staged port, not fair root-wide release.

mod archive;
mod mixed_backoff;
mod observers;
mod policy_notice;
#[cfg(target_os = "linux")]
mod reader_loss;

use super::*;
use crate::host::async_runtime::AsyncRuntimeSessionActor;
use crate::runtime::{RuntimeAgentProviderPersistenceWork, RuntimeBudgetNativeClaimPreparation};
use futures_util::FutureExt;
use mez_agent::token_budget::{BudgetOverride, TokenLimit};

async fn execution(dispatch: &RuntimeAgentProviderDispatch) -> mez_agent::AgentTurnExecution {
    let body = serde_json::json!({"rationale":"original persistence","actions":[
        {"type":"memory_store","kind":"fact","scope":"global","keywords":["fixture"],"content":"Generated budget persistence fact.","expires_in_days":1},
        {"type":"issue_add","kind":"task","title":"Generated budget persistence issue","depends_on":[]}
    ]}).to_string();
    let provider = OpenAiCompatibleChatCompletionsProvider::without_auth(
        super::activity_service::NativeResponse(body),
    )
    .unwrap()
    .with_provider_id("local-chat")
    .unwrap();
    let mut request = crate::integrations::agent::context::assemble_model_request(
        &dispatch.model_profile,
        provider.api_compatibility(),
        &dispatch.turn,
        dispatch.context.durable(),
    )
    .unwrap();
    request.memory_actions_enabled = true;
    let response = provider.send_request_async(&request).await.unwrap();
    let action_results = response
        .action_batch
        .as_ref()
        .unwrap()
        .actions
        .iter()
        .map(|action| mez_agent::ActionResult::running(&dispatch.turn, action, Vec::new(), None))
        .collect();
    mez_agent::AgentTurnExecution {
        request,
        latest_response_usage: response.usage,
        response,
        routing_token_usage_by_model: Default::default(),
        action_results,
        final_turn: false,
        terminal_state: AgentTurnState::Running,
    }
}

async fn limit(
    store: &TokenUsageStore,
    member: &BudgetMembership,
    input: TokenLimit,
    output: TokenLimit,
) {
    let operation = crate::storage::token_usage::budget::operations::BudgetPolicyOperation {
        id: crate::storage::token_usage::new_token_usage_event_id(),
        namespace: member.namespace.clone(),
        root: member.root.clone(),
        input: Some(BudgetOverride::Explicit(input)),
        output: Some(BudgetOverride::Explicit(output)),
    };
    let store = store.clone();
    tokio::task::spawn_blocking(move || store.commit_budget_policy(&operation))
        .await
        .unwrap()
        .unwrap();
}

fn next(service: &mut RuntimeSessionService) -> Box<RuntimeAgentProviderPersistenceWork> {
    service
        .drain_provider_settlement_transition()
        .side_effects
        .into_iter()
        .find_map(|effect| match effect {
            RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
            _ => None,
        })
        .expect("original persistence phase")
}

async fn writer(
    service: &mut RuntimeSessionService,
    work: &RuntimeAgentProviderPersistenceWork,
) -> Box<crate::runtime::RuntimeBudgetNativeClaimWork> {
    let RuntimeBudgetNativeClaimPreparation::Work(claim) =
        service.prepare_budget_persistence_claim(work)
    else {
        panic!("expected sealed original writer work");
    };
    claim
}

/// A real writer denial must preserve whole-turn time as well as the response
/// timer. The next query is active work; merely starting it ends exclusion.
#[tokio::test]
async fn budget_persistence_numeric_hold_preserves_whole_turn_deadline() {
    qualify_whole_turn_hold(false).await;
    qualify_whole_turn_hold(true).await;
}

async fn qualify_whole_turn_hold(human_overlap: bool) {
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    service.set_config_root(root.0.as_ref().unwrap().clone());
    service.use_provider_settlement_effect_adapter();
    let result = std::panic::AssertUnwindSafe(async {
        let response = execution(&dispatch).await;
        service
            .apply_agent_provider_execution_async_for_tests(
                &dispatch.turn,
                &dispatch.model_profile,
                response,
            )
            .await
            .unwrap();
        let first = next(&mut service);
        let turn = &dispatch.turn.turn_id;
        let original = service
            .agent_turn_ledger()
            .turn(turn)
            .unwrap()
            .deadline_at_unix_millis;
        assert_ne!(original, 0);
        limit(
            &store,
            &member,
            TokenLimit::Limited(0),
            TokenLimit::Unlimited,
        )
        .await;
        let claim = writer(&mut service, &first).await;
        let denied = tokio::task::spawn_blocking(move || claim.execute())
            .await
            .unwrap();
        assert!(service.finish_budget_persistence_claim(*denied).is_none());
        assert!(service.budget_persistence_is_numerically_held(turn));
        let started = crate::runtime::current_unix_millis();
        tokio::time::sleep(Duration::from_millis(30)).await;
        if human_overlap {
            service.remove_claimed_agent_provider_task(turn);
            let primary = service
                .session()
                .clients()
                .iter()
                .find(|client| service.session().is_attached_primary(&client.id))
                .unwrap()
                .id
                .clone();
            let target = service
                .capture_agent_lifecycle_target(&primary, "%1")
                .unwrap();
            let generation = service
                .pause_agent_lifecycle_target(&primary, &target)
                .unwrap();
            assert_eq!(service.agent_human_pause_status("%1"), Some("paused"));
            service
                .resume_agent_turn_deadline(turn, crate::runtime::current_unix_millis())
                .unwrap();
            assert_eq!(
                service
                    .agent_turn_ledger()
                    .turn(turn)
                    .unwrap()
                    .deadline_at_unix_millis,
                original
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
            let target = service
                .capture_agent_lifecycle_target(&primary, "%1")
                .unwrap();
            let earliest_resume = crate::runtime::current_unix_millis();
            assert!(
                service
                    .resume_agent_lifecycle_target(&primary, &target, generation)
                    .unwrap()
            );
            // Human Resume does not lift numeric policy. Fair admission still
            // owns the inactive interval until a real latest-policy read.
            assert_eq!(
                service
                    .agent_turn_ledger()
                    .turn(turn)
                    .unwrap()
                    .deadline_at_unix_millis,
                original
            );
            limit(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            let read = service.prepare_budget_activity_read(turn).unwrap().unwrap();
            let read = tokio::task::spawn_blocking(move || read.execute())
                .await
                .unwrap();
            assert!(service.apply_budget_activity_read(*read));
            service.start_ready_agent_turns().unwrap();
            let resumed = service
                .agent_turn_ledger()
                .turn(turn)
                .unwrap()
                .deadline_at_unix_millis;
            assert!(resumed >= original + earliest_resume.saturating_sub(started));
            service
                .resume_agent_turn_deadline(turn, crate::runtime::current_unix_millis() + 1000)
                .unwrap();
            assert_eq!(
                service
                    .agent_turn_ledger()
                    .turn(turn)
                    .unwrap()
                    .deadline_at_unix_millis,
                resumed,
                "overlapping holds must credit their shared interval only once"
            );
            assert!(first.issuance.withdrawn());
            assert!(!root.0.as_ref().unwrap().join("memory.sqlite").exists());
            return;
        }
        // This ordinary competing wake must not end the numeric hold.
        service
            .resume_agent_turn_deadline(turn, crate::runtime::current_unix_millis())
            .unwrap();
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(turn)
                .unwrap()
                .deadline_at_unix_millis,
            original
        );
        let earliest_query = crate::runtime::current_unix_millis();
        let query = writer(&mut service, &first).await;
        let extended = service
            .agent_turn_ledger()
            .turn(turn)
            .unwrap()
            .deadline_at_unix_millis;
        assert!(
            extended >= original + earliest_query.saturating_sub(started),
            "numeric hold consumed whole-turn time: original={original}, extended={extended}"
        );
        assert!(!service.budget_persistence_is_numerically_held(turn));
        drop(query);
        // Query cancellation cannot create another inactive interval or grant.
        service
            .resume_agent_turn_deadline(turn, crate::runtime::current_unix_millis() + 1000)
            .unwrap();
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(turn)
                .unwrap()
                .deadline_at_unix_millis,
            extended
        );
        assert!(first.issuance.unclaimed());
        assert!(!root.0.as_ref().unwrap().join("memory.sqlite").exists());
        limit(
            &store,
            &member,
            TokenLimit::Unlimited,
            TokenLimit::Unlimited,
        )
        .await;
        let claim = writer(&mut service, &first).await;
        let claim = tokio::task::spawn_blocking(move || claim.execute())
            .await
            .unwrap();
        let granted = service.finish_budget_persistence_claim(*claim).unwrap();
        let outcome = tokio::task::spawn_blocking(move || {
            crate::runtime::execute_agent_provider_persistence_work(*granted)
        })
        .await
        .unwrap()
        .unwrap();
        service
            .apply_agent_provider_persistence_settled_transition(outcome)
            .await
            .unwrap();
        let successor = next(&mut service);
        assert_eq!(
            successor.turn.deadline_at_unix_millis, extended,
            "settlement reused the captured pre-hold deadline"
        );
        // A later denial cannot revive an allowance that was already spent.
        let expired = crate::runtime::current_unix_millis() - 1;
        service
            .agent_turn_ledger_mut()
            .set_turn_deadline(turn, expired)
            .unwrap();
        limit(
            &store,
            &member,
            TokenLimit::Limited(0),
            TokenLimit::Unlimited,
        )
        .await;
        let claim = writer(&mut service, &successor).await;
        let claim = tokio::task::spawn_blocking(move || claim.execute())
            .await
            .unwrap();
        assert!(service.finish_budget_persistence_claim(*claim).is_none());
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(writer(&mut service, &successor).await);
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(turn)
                .unwrap()
                .deadline_at_unix_millis,
            expired
        );
    })
    .catch_unwind()
    .await;
    service.terminate_all_pane_processes().unwrap();
    drop((service, dispatch, store));
    root.cleanup();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// Without the worker grant guard, the first direct cloned delivery writes
/// memory and consumes issuance before any native writer claim (RED oracle).
#[tokio::test]
async fn budget_persistence_writer_orders_each_original_action_and_retains_inputs() {
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let original_root = root.0.as_ref().unwrap().clone();
    service.set_config_root(original_root.clone());
    service.use_provider_settlement_effect_adapter();
    let result = std::panic::AssertUnwindSafe(async {
        let response = execution(&dispatch).await;
        service
            .apply_agent_provider_execution_async_for_tests(
                &dispatch.turn,
                &dispatch.model_profile,
                response,
            )
            .await
            .unwrap();
        let first = next(&mut service);
        assert!(first.budget_claim.is_some());
        assert!(crate::runtime::execute_agent_provider_persistence_work(*first.clone()).is_err());
        assert!(first.issuance.unclaimed());
        assert!(!original_root.join("memory.sqlite").exists());
        let claim = writer(&mut service, &first).await;
        // A snapshot and a second observer cannot authorize this same phase.
        assert!(matches!(
            service.prepare_budget_persistence_claim(&first),
            RuntimeBudgetNativeClaimPreparation::Refused
        ));
        let claim = tokio::task::spawn_blocking(move || claim.execute())
            .await
            .unwrap();
        // A later crossing does not revoke an already writer-claimed effect.
        limit(
            &store,
            &member,
            TokenLimit::Limited(0),
            TokenLimit::Unlimited,
        )
        .await;
        let granted = service.finish_budget_persistence_claim(*claim).unwrap();
        assert_eq!(granted, first);
        let outcome = tokio::task::spawn_blocking(move || {
            crate::runtime::execute_agent_provider_persistence_work(*granted)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(outcome.memory_results.len(), 1);
        assert!(outcome.issue_results.is_empty());
        assert!(
            crate::runtime::execute_agent_provider_persistence_work(*first)
                .unwrap()
                .duplicate_delivery
        );
        service
            .apply_agent_provider_persistence_settled_transition(outcome)
            .await
            .unwrap();
        let remaining = next(&mut service);
        let generation = remaining.generation;
        let query_freshness = remaining.issue_query_freshness.clone();
        // Original captured repositories and settings survive live replacement.
        let changed = original_root.join("changed-config");
        service.set_config_root(changed.clone());
        let claim = writer(&mut service, &remaining).await;
        let claim = tokio::task::spawn_blocking(move || claim.execute())
            .await
            .unwrap();
        assert!(service.finish_budget_persistence_claim(*claim).is_none());
        assert!(remaining.issuance.unclaimed());
        assert!(!original_root.join("issues.sqlite").exists());
        assert_eq!(
            service.agent_provider_persistence_generation(&dispatch.turn.turn_id),
            Some(generation)
        );
        assert!(service.budget_persistence_recovery_needed());
        assert_eq!(
            service.reoffer_budget_persistence_work(),
            0,
            "bounded retry backoff"
        );
        // Removing only one exceeded dimension remains denied under current totals.
        limit(
            &store,
            &member,
            TokenLimit::Unlimited,
            TokenLimit::Limited(0),
        )
        .await;
        let claim = writer(&mut service, &remaining).await;
        let claim = tokio::task::spawn_blocking(move || claim.execute())
            .await
            .unwrap();
        assert!(service.finish_budget_persistence_claim(*claim).is_none());
        limit(
            &store,
            &member,
            TokenLimit::Unlimited,
            TokenLimit::Unlimited,
        )
        .await;
        let claim = writer(&mut service, &remaining).await;
        let claim = tokio::task::spawn_blocking(move || claim.execute())
            .await
            .unwrap();
        let granted = service.finish_budget_persistence_claim(*claim).unwrap();
        assert_eq!(granted.issue_query_freshness, query_freshness);
        assert_eq!(
            granted.issue_store.as_ref().unwrap().path(),
            original_root.join("issues.sqlite")
        );
        let outcome = tokio::task::spawn_blocking(move || {
            crate::runtime::execute_agent_provider_persistence_work(*granted)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(outcome.issue_results.len(), 1);
        assert!(!changed.join("issues.sqlite").exists());
        let db = rusqlite::Connection::open_with_flags(
            original_root.join("issues.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM issues", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    })
    .catch_unwind()
    .await;
    service.terminate_all_pane_processes().unwrap();
    drop((service, dispatch, store));
    root.cleanup();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// A writer grant is not executor issuance. Stop withdraws an unclaimed
/// phase, but must preserve the original root of an already issued phase.
#[tokio::test]
async fn budget_persistence_activity_pin_requires_original_executor_issuance() {
    for issued in [false, true] {
        Box::pin(qualify_stopped_sqlite_pin(issued, false, false)).await;
    }
}

/// A successful issued result may settle without an append only with explicit
/// no-save policy. A panic after the write retains the original uncertainty.
#[tokio::test]
async fn budget_persistence_ephemeral_stop_retires_only_confirmed_success() {
    for panic_after_write in [true, false] {
        Box::pin(qualify_stopped_sqlite_pin(true, true, panic_after_write)).await;
    }
}

async fn qualify_stopped_sqlite_pin(issued: bool, ephemeral: bool, panic_after_write: bool) {
    {
        let Prepared {
            mut service,
            dispatch,
            store,
            member,
            mut root,
        } = prepared_case(BudgetLimits::default()).await;
        let path = root.0.as_ref().unwrap().clone();
        let primary = service
            .session()
            .clients()
            .iter()
            .find(|client| service.session().is_attached_primary(&client.id))
            .unwrap()
            .id
            .clone();
        service.set_config_root(path.clone());
        service.use_provider_settlement_effect_adapter();
        // Deliberately omit turn history so a required archive cannot mask the
        // persistence pin. Budget membership still uses its real repositories.
        if ephemeral {
            service.set_ephemeral_turn_history_for_tests(dispatch.turn.turn_id.clone());
        } else {
            service.set_storeless_turn_history_for_tests(dispatch.turn.turn_id.clone());
        }
        let checks = std::panic::AssertUnwindSafe(async {
            assert_eq!(
                service.agent_turn_transcript_is_ephemeral(&dispatch.turn),
                ephemeral
            );
            let response = execution(&dispatch).await;
            service
                .apply_agent_provider_execution_async_for_tests(
                    &dispatch.turn,
                    &dispatch.model_profile,
                    response,
                )
                .await
                .unwrap();
            let first = next(&mut service);
            let claim = writer(&mut service, &first).await;
            let claim = tokio::task::spawn_blocking(move || claim.execute())
                .await
                .unwrap();
            let mut granted = service.finish_budget_persistence_claim(*claim).unwrap();
            assert!(first.issuance.unclaimed());
            let outcome = if issued {
                granted.panic_at_effect_for_tests = panic_after_write.then_some(true);
                let outcome = tokio::task::spawn_blocking(move || {
                    crate::runtime::execute_agent_provider_persistence_work(*granted)
                })
                .await
                .unwrap()
                .unwrap();
                assert!(first.issuance.claimed());
                assert_eq!(outcome.execution_failure.is_some(), panic_after_write);
                if panic_after_write {
                    assert!(outcome.memory_results.is_empty());
                } else {
                    assert_eq!(outcome.memory_results.len(), 1);
                    assert_eq!(
                        outcome.memory_results[0].1.status,
                        mez_agent::ActionStatus::Succeeded
                    );
                }
                let db = rusqlite::Connection::open_with_flags(
                    path.join("memory.sqlite"),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .unwrap();
                assert_eq!(
                    db.query_row("SELECT COUNT(*) FROM memory_records", [], |row| row
                        .get::<_, i64>(0))
                        .unwrap(),
                    1
                );
                Some(outcome)
            } else {
                drop(granted);
                None
            };
            service
                .execute_agent_shell_command(&primary, "/stop")
                .unwrap();
            assert_eq!(
                service.agent_provider_persistence_generation(&dispatch.turn.turn_id),
                None
            );
            assert_eq!(first.issuance.withdrawn(), !issued);
            limit(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Unlimited,
            )
            .await;
            for _ in 0..2 {
                let read = service
                    .prepare_budget_activity_read(&dispatch.turn.turn_id)
                    .unwrap()
                    .unwrap();
                let outcome = tokio::task::spawn_blocking(move || read.execute())
                    .await
                    .unwrap();
                assert!(service.apply_budget_activity_read(*outcome));
            }
            assert!(
                service.budget_activity_has_only_numeric_hold_for_tests(&dispatch.turn.turn_id)
            );
            let view = service
                .render_client_view(
                    mez_mux::presentation::ClientViewRole::Primary,
                    mez_mux::layout::Size::new(160, 60).unwrap(),
                    &crate::host::terminal::TerminalClientLoopConfig::default(),
                )
                .unwrap()
                .unwrap();
            let notice = format!(
                "session token budget draining; root {}; original SQLite action settlement pending",
                member.root.as_str()
            );
            let rendered = view.lines.join("\n");
            let normalized = rendered
                .split_whitespace()
                .filter(|word| *word != "│")
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(
                normalized.matches(&notice).count(),
                usize::from(issued),
                "{rendered}"
            );
            drop(service.fill_budget_activity_metadata_for_tests(false));
            let retained = service.sweep_budget_activity_without_membership_for_tests(&member);
            if let Some(outcome) = outcome {
                assert!(!service.retained_persistence_outcome_matches_for_tests(&outcome));
                // The same turn and generation are not sufficient: only the
                // original executor's issuance allocation can populate the slot.
                let mut foreign = outcome.clone();
                foreign.issuance = Default::default();
                assert!(foreign.issuance.claim());
                let transition = service
                    .apply_agent_provider_persistence_settled_transition(foreign.clone())
                    .await
                    .unwrap();
                assert!(!transition.applied && transition.side_effects.is_empty());
                assert!(!service.retained_persistence_outcome_matches_for_tests(&foreign));
                assert!(service.sweep_budget_activity_without_membership_for_tests(&member));
                let remains_pending = !ephemeral || panic_after_write;
                let transition = service
                    .apply_agent_provider_persistence_settled_transition(outcome.clone())
                    .await
                    .unwrap();
                assert!(!transition.applied, "Stop must reject live adoption");
                assert!(transition.side_effects.is_empty());
                assert_eq!(
                    service.retained_persistence_outcome_matches_for_tests(&outcome),
                    remains_pending
                );
                let duplicate = service
                    .apply_agent_provider_persistence_settled_transition(outcome.clone())
                    .await
                    .unwrap();
                assert!(!duplicate.applied && duplicate.side_effects.is_empty());
                assert_eq!(
                    service.retained_persistence_outcome_matches_for_tests(&outcome),
                    remains_pending
                );
                assert_eq!(
                    service.sweep_budget_activity_without_membership_for_tests(&member),
                    remains_pending
                );
                assert_eq!(
                    service.agent_provider_persistence_generation(&dispatch.turn.turn_id),
                    None,
                    "late delivery must not install a successor generation"
                );
                assert!(
                    !service
                        .drain_provider_settlement_transition()
                        .side_effects
                        .iter()
                        .any(|effect| matches!(effect,
                            RuntimeSideEffect::SettleAgentProviderPersistence { work }
                                if work.turn.turn_id == dispatch.turn.turn_id
                        )),
                    "late delivery must not queue a successor phase"
                );
                assert!(!path.join("issues.sqlite").exists());
            } else {
                assert!(!path.join("memory.sqlite").exists());
            }
            assert_eq!(
                retained, issued,
                "only the original issued SQLite phase may pin this root"
            );
        })
        .catch_unwind()
        .await;
        service.terminate_all_pane_processes().unwrap();
        drop((service, dispatch, store));
        root.cleanup();
        if let Err(panic) = checks {
            std::panic::resume_unwind(panic);
        }
    }
}

/// Dropped writer work/results, capture/join faults, human Pause, Stop and
/// conversation replacement never convert an unissued phase into an effect.
#[tokio::test]
async fn budget_persistence_claim_drop_and_owner_changes_do_not_issue_effects() {
    for mode in [
        "drop-work",
        "drop-claim",
        "panic",
        "capture",
        "pause",
        "stop",
        "rebind",
    ] {
        let Prepared {
            mut service,
            dispatch,
            store,
            member: _,
            mut root,
        } = prepared_case(BudgetLimits::default()).await;
        let original_root = root.0.as_ref().unwrap().clone();
        let primary = service
            .session()
            .clients()
            .iter()
            .find(|client| service.session().is_attached_primary(&client.id))
            .unwrap()
            .id
            .clone();
        service.set_config_root(original_root.clone());
        service.use_provider_settlement_effect_adapter();
        let result = std::panic::AssertUnwindSafe(async {
            let response = execution(&dispatch).await;
            service
                .apply_agent_provider_execution_async_for_tests(
                    &dispatch.turn,
                    &dispatch.model_profile,
                    response,
                )
                .await
                .unwrap();
            let first = next(&mut service);
            if mode == "capture" {
                service.inject_budget_activity_fault(dispatch.turn.turn_id.clone(), false);
                assert!(matches!(
                    service.prepare_budget_persistence_claim(&first),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
            } else {
                if mode == "panic" {
                    service.inject_budget_activity_fault(dispatch.turn.turn_id.clone(), true);
                }
                let work = writer(&mut service, &first).await;
                if mode == "drop-work" {
                    drop(work);
                } else {
                    let failure = work.failure_capture();
                    let joined = tokio::task::spawn_blocking(move || work.execute()).await;
                    if mode == "panic" {
                        assert!(joined.is_err());
                        assert!(service.fail_budget_activity_read(failure));
                    } else {
                        let claim = joined.unwrap();
                        if mode == "drop-claim" {
                            drop(claim);
                        } else {
                            match mode {
                                "pause" => {
                                    let primary = service
                                        .session()
                                        .clients()
                                        .iter()
                                        .find(|client| {
                                            service.session().is_attached_primary(&client.id)
                                        })
                                        .unwrap()
                                        .id
                                        .clone();
                                    let target = service
                                        .capture_agent_lifecycle_target(&primary, "%1")
                                        .unwrap();
                                    service
                                        .pause_agent_lifecycle_target(&primary, &target)
                                        .unwrap();
                                }
                                "stop" => {
                                    service
                                        .execute_agent_shell_command(&primary, "/stop")
                                        .unwrap();
                                }
                                "rebind" => {
                                    service
                                        .agent_shell_store_mut()
                                        .finish_turn("%1", &dispatch.turn.turn_id)
                                        .unwrap();
                                    service
                                        .agent_shell_store_mut()
                                        .bind_conversation(
                                            "%1",
                                            "budget-persistence-replacement",
                                            0,
                                        )
                                        .unwrap();
                                }
                                _ => unreachable!(),
                            }
                            assert!(
                                service.finish_budget_persistence_claim(*claim).is_none(),
                                "mode={mode}"
                            );
                        }
                    }
                }
            }
            assert!(!original_root.join("memory.sqlite").exists(), "mode={mode}");
            assert!(!original_root.join("issues.sqlite").exists(), "mode={mode}");
            if matches!(mode, "drop-work" | "drop-claim" | "panic" | "capture") {
                assert!(first.issuance.unclaimed());
                let work = writer(&mut service, &first).await;
                let claim = tokio::task::spawn_blocking(move || work.execute())
                    .await
                    .unwrap();
                assert_eq!(
                    service.finish_budget_persistence_claim(*claim).unwrap(),
                    first
                );
                // Withdrawal still wins before the original blocking executor,
                // even after budget permission was transferred to the actor.
                service
                    .execute_agent_shell_command(&primary, "/stop")
                    .unwrap();
                assert!(
                    crate::runtime::execute_agent_provider_persistence_work(*first)
                        .unwrap()
                        .withdrawn_delivery
                );
            } else {
                assert!(matches!(
                    service.prepare_budget_persistence_claim(&first),
                    RuntimeBudgetNativeClaimPreparation::Refused
                ));
            }
            assert!(!original_root.join("memory.sqlite").exists());
        })
        .catch_unwind()
        .await;
        service.terminate_all_pane_processes().unwrap();
        drop((service, dispatch, store));
        root.cleanup();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
}

/// A positive nonwriting persistence hold is not an issued effect. Human
/// Resume must supersede its unissued suffix while preserving the real prefix.
#[tokio::test]
async fn budget_persistence_human_resume_supersedes_only_unissued_suffix() {
    for (pause_after_writer, settled_prefix, older_cache) in [
        (false, false, false),
        (true, false, false),
        (false, false, true),
        (true, false, true),
        (false, true, false),
        (true, true, false),
    ] {
        let Prepared {
            mut service,
            dispatch,
            store,
            member,
            mut root,
        } = prepared_case(BudgetLimits::default()).await;
        let original_root = root.0.as_ref().unwrap().clone();
        service.set_config_root(original_root.clone());
        service.use_provider_settlement_effect_adapter();
        let primary = service
            .session()
            .clients()
            .iter()
            .find(|client| service.session().is_attached_primary(&client.id))
            .unwrap()
            .id
            .clone();
        let result = std::panic::AssertUnwindSafe(async {
            // The direct result-application port omits the enclosing provider
            // event's claim removal; retire that original provider claim here.
            service.remove_claimed_agent_provider_task(&dispatch.turn.turn_id);
            let response = execution(&dispatch).await;
            service
                .apply_agent_provider_execution_async_for_tests(
                    &dispatch.turn,
                    &dispatch.model_profile,
                    response,
                )
                .await
                .unwrap();
            let first = next(&mut service);
            let suffix = if settled_prefix {
                let claim = writer(&mut service, &first).await;
                let claim = tokio::task::spawn_blocking(move || claim.execute())
                    .await
                    .unwrap();
                let first = service.finish_budget_persistence_claim(*claim).unwrap();
                let outcome = tokio::task::spawn_blocking(move || {
                    crate::runtime::execute_agent_provider_persistence_work(*first)
                })
                .await
                .unwrap()
                .unwrap();
                service
                    .apply_agent_provider_persistence_settled_transition(outcome)
                    .await
                    .unwrap();
                next(&mut service)
            } else {
                assert!(
                    !service
                        .agent_turn_executions()
                        .contains_key(&dispatch.turn.turn_id),
                    "first response must not rely on manually seeded live execution"
                );
                first
            };
            if older_cache {
                // Deliberately stale cache control, not another issued effect.
                // The held response, rather than this turn-key collision, owns
                // the exact action identities that Resume must cancel.
                let mut old = suffix.execution.clone();
                old.response.raw_text = "older cached response".into();
                for action in &mut old.response.action_batch.as_mut().unwrap().actions {
                    action.id = format!("older-{}", action.id);
                }
                for result in &mut old.action_results {
                    result.action_id = format!("older-{}", result.action_id);
                }
                service
                    .agent_turn_executions_mut()
                    .insert(dispatch.turn.turn_id.clone(), old);
            }
            if !pause_after_writer {
                limit(
                    &store,
                    &member,
                    TokenLimit::Limited(0),
                    TokenLimit::Unlimited,
                )
                .await;
            }
            let work = writer(&mut service, &suffix).await;
            let claim = tokio::task::spawn_blocking(move || work.execute())
                .await
                .unwrap();
            let target = service
                .capture_agent_lifecycle_target(&primary, "%1")
                .unwrap();
            let generation = service
                .pause_agent_lifecycle_target(&primary, &target)
                .unwrap();
            assert_eq!(service.agent_human_pause_status("%1"), Some("pausing"));
            assert!(
                service
                    .resume_agent_lifecycle_target(&primary, &target, generation)
                    .is_err(),
                "an uncollected original writer result still owns progress"
            );
            assert!(service.finish_budget_persistence_claim(*claim).is_none());
            assert!(suffix.issuance.unclaimed());
            assert!(!original_root.join("issues.sqlite").exists());
            assert_eq!(service.agent_human_pause_status("%1"), Some("paused"));
            let target = service
                .capture_agent_lifecycle_target(&primary, "%1")
                .unwrap();
            assert!(
                service
                    .resume_agent_lifecycle_target(&primary, &target, generation)
                    .unwrap()
            );
            assert!(
                service
                    .agent_provider_persistence_generation(&dispatch.turn.turn_id)
                    .is_none()
            );
            assert!(suffix.issuance.withdrawn());
            let execution = &service.agent_turn_executions()[&dispatch.turn.turn_id];
            assert_eq!(
                execution.response.raw_text,
                suffix.execution.response.raw_text
            );
            assert!(
                execution
                    .action_results
                    .iter()
                    .zip(&suffix.execution.action_results)
                    .all(|(cancelled, original)| cancelled.action_id == original.action_id)
            );
            assert_eq!(
                execution.action_results[0].status,
                if settled_prefix {
                    mez_agent::ActionStatus::Succeeded
                } else {
                    mez_agent::ActionStatus::Cancelled
                }
            );
            assert_eq!(
                execution.action_results[1].status,
                mez_agent::ActionStatus::Cancelled
            );
            let context = &service.agent_turn_contexts()[&dispatch.turn.turn_id];
            let observed: Vec<_> = context
                .chronology()
                .iter()
                .filter(|event| event.block().source == mez_agent::ContextSourceKind::ActionResult)
                .map(|event| event.block().label.clone())
                .collect();
            let expected: Vec<_> = execution
                .action_results
                .iter()
                .map(|result| format!("action result {}", result.action_id))
                .collect();
            assert_eq!(
                observed, expected,
                "Resume must publish original prefix before cancelled suffix exactly once"
            );
            let request = crate::integrations::agent::context::assemble_model_request(
                &dispatch.model_profile,
                mez_agent::ProviderApiCompatibility::OpenAiChatCompletions,
                &dispatch.turn,
                context,
            )
            .unwrap();
            let carried: Vec<_> = request
                .messages
                .iter()
                .filter(|message| message.source == mez_agent::ContextSourceKind::ActionResult)
                .map(|message| message.content.as_str())
                .collect();
            assert_eq!(
                carried.len(),
                2,
                "next request must retain both original results"
            );
            assert!(
                crate::runtime::execute_agent_provider_persistence_work(*suffix)
                    .unwrap()
                    .withdrawn_delivery
            );
            limit(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            assert_eq!(service.reoffer_budget_persistence_work(), 0);
            assert_eq!(original_root.join("memory.sqlite").exists(), settled_prefix);
            assert!(!original_root.join("issues.sqlite").exists());
        })
        .catch_unwind()
        .await;
        service.terminate_all_pane_processes().unwrap();
        drop((service, dispatch, store));
        root.cleanup();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
}

/// The real serialized service must process an essential checked append while
/// the same drain contains an exhausted root's unissued optional action phase.
#[tokio::test]
async fn budget_persistence_serialized_service_keeps_essential_transcript_available() {
    use crate::host::async_runtime::{
        AsyncRuntimeSideEffectServiceConfig, run_async_persistence_side_effect_service,
    };
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let original_root = root.0.as_ref().unwrap().clone();
    service.set_config_root(original_root.clone());
    service.use_provider_settlement_effect_adapter();
    let response = execution(&dispatch).await;
    service
        .apply_agent_provider_execution_async_for_tests(
            &dispatch.turn,
            &dispatch.model_profile,
            response,
        )
        .await
        .unwrap();
    let generation = service
        .agent_provider_persistence_generation(&dispatch.turn.turn_id)
        .unwrap();
    let transcript = crate::storage::transcript::AgentTranscriptStore::new(
        original_root.join("essential-transcript"),
    );
    let rows = vec![TranscriptEntry {
        conversation_id: "original-essential-receipt".into(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::Assistant,
        turn_id: "original-essential-turn".into(),
        agent_id: "agent-%1".into(),
        pane_id: "%1".into(),
        content: "Generated essential settlement fixture".into(),
    }];
    let batch =
        crate::storage::transcript::TranscriptAppendBatch::owned_rows(rows.clone()).unwrap();
    service.queue_transcript_for_tests(RuntimeSideEffect::PersistTranscriptEntries {
        store: transcript.clone(),
        path: transcript.transcript_path(batch.conversation_id()).unwrap(),
        batch,
    });
    limit(
        &store,
        &member,
        TokenLimit::Limited(0),
        TokenLimit::Unlimited,
    )
    .await;
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let control = async {
        let result = std::panic::AssertUnwindSafe(async {
            let report = tokio::time::timeout(
                Duration::from_secs(10),
                run_async_persistence_side_effect_service(
                    &handle,
                    AsyncRuntimeSideEffectServiceConfig {
                        max_polls: 8,
                        drain_limit: 128,
                        idle_interval: Duration::from_millis(1),
                    },
                    |_, _| false,
                ),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(report.failed, 0);
            assert!(report.completed >= 2 && report.bytes_written > 0);
            assert_eq!(
                transcript.inspect("original-essential-receipt").unwrap(),
                rows
            );
            assert!(!original_root.join("memory.sqlite").exists());
            assert!(!original_root.join("issues.sqlite").exists());
            assert!(
                handle
                    .agent_turn_is_running(&dispatch.turn.turn_id)
                    .await
                    .unwrap()
            );
        })
        .catch_unwind()
        .await;
        handle.shutdown().await.unwrap();
        result
    };
    let (result, mut exit) = tokio::join!(control, actor.run());
    let retained = exit
        .service
        .agent_provider_persistence_generation(&dispatch.turn.turn_id);
    exit.service.terminate_all_pane_processes().unwrap();
    drop((exit, handle, dispatch, store, transcript));
    root.cleanup();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
    assert_eq!(retained, Some(generation));
}

/// Exercises real actor request/worker ports, including held work returning the
/// serialized lane rather than waiting for a policy change inside that lane.
#[tokio::test]
async fn budget_persistence_actor_claim_refuses_then_transfers_original_work_once() {
    // Keep the actor-driving scenario out of the Tokio test wrapper's poll
    // frame. This does not change thread-stack limits or runtime scheduling.
    Box::pin(qualify_actor_claim(false, false)).await;
    Box::pin(qualify_actor_claim(true, false)).await;
    Box::pin(qualify_actor_claim(true, true)).await;
}

async fn qualify_actor_claim(expire: bool, replace: bool) {
    let Prepared {
        mut service,
        dispatch,
        store,
        member,
        mut root,
    } = prepared_case(BudgetLimits::default()).await;
    let original_root = root.0.as_ref().unwrap().clone();
    service.set_config_root(original_root.clone());
    let response = execution(&dispatch).await;
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let control = async {
        let result = std::panic::AssertUnwindSafe(async {
            use crate::host::async_runtime::tests::actor_fixture::{
                drain_after_metadata, settle_startup_retention,
            };
            settle_startup_retention(&handle).await;
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap(),
                turn_id: dispatch.turn.turn_id.clone(),
                claim_generation: dispatch.claim_generation,
                execution: Box::new(response),
            }));
            assert_eq!(
                handle.submit_runtime_events(batch).await.unwrap().applied,
                1
            );
            let first = drain_after_metadata(&handle)
                .await
                .into_iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                    _ => None,
                })
                .expect("actor-generated original persistence phase");
            limit(
                &store,
                &member,
                TokenLimit::Limited(0),
                TokenLimit::Unlimited,
            )
            .await;
            assert!(
                handle
                    .claim_budget_persistence_work(first.clone())
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(first.issuance.unclaimed());
            assert!(!original_root.join("memory.sqlite").exists());
            assert!(
                handle
                    .agent_turn_is_running(&dispatch.turn.turn_id)
                    .await
                    .unwrap()
            );
            // No new user prompt or provider request: the existing actor idle
            // timer owes exactly one original reoffer after its bounded delay.
            // This fixture owns no external timer service; deliver the exact
            // emitted token after its real bounded delay, not a fabricated key.
            let timers = handle.drain_timer_side_effects(128).await.unwrap();
            let original_deadline = timers
                .iter()
                .find_map(|effect| match effect {
                    RuntimeSideEffect::ScheduleTimerAt { key, deadline }
                        if key.kind == crate::runtime::RuntimeTimerKind::ProviderPersistence =>
                    {
                        Some((key.clone(), *deadline))
                    }
                    _ => None,
                })
                .expect("original persistence deadline");
            let idle_key = timers
                .into_iter()
                .filter_map(|effect| match effect {
                    RuntimeSideEffect::ScheduleTimer { key, .. }
                        if key.kind == crate::runtime::RuntimeTimerKind::IdleCleanup =>
                    {
                        Some(key)
                    }
                    _ => None,
                })
                .last()
                .expect("held phase must schedule idle recovery");
            tokio::time::sleep(Duration::from_millis(1100)).await;
            let mut timer = RuntimeEventBatch::new();
            timer.push(RuntimeEvent::Timer(crate::runtime::TimerEvent {
                key: idle_key,
                now_ms: 0,
            }));
            assert_eq!(
                handle.submit_runtime_events(timer).await.unwrap().applied,
                1
            );
            let reoffered: Vec<_> = drain_after_metadata(&handle)
                .await
                .into_iter()
                .filter_map(|effect| match effect {
                    RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                    _ => None,
                })
                .collect();
            assert!(
                reoffered.len() == 1 && reoffered[0] == first,
                "exact original reoffer missing"
            );
            let reoffer_timers = handle.drain_timer_side_effects(128).await.unwrap();
            assert!(
                reoffer_timers.iter().all(|effect| match effect {
                    RuntimeSideEffect::ScheduleTimerAt { key, deadline }
                        if key.kind == crate::runtime::RuntimeTimerKind::ProviderPersistence =>
                        (key, deadline) == (&original_deadline.0, &original_deadline.1),
                    RuntimeSideEffect::CancelTimer { key } => key != &original_deadline.0,
                    _ => true,
                }),
                "reoffer must retain original generation and absolute deadline"
            );
            assert!(
                handle
                    .drain_persistence_side_effects(128)
                    .await
                    .unwrap()
                    .into_iter()
                    .all(|effect| !matches!(
                        effect,
                        RuntimeSideEffect::SettleAgentProviderPersistence { .. }
                    ))
            );
            if expire {
                // Exact timer-adapter callback boundary: no synthetic key or
                // replacement allowance. A proven numeric hold must retain the
                // original unissued source even if its old callback arrives.
                // Advance only Tokio's actor clock, not native binding/lease or
                // real writer clocks. This is not wall-clock driver proof.
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(121)).await;
                if replace {
                    handle
                        .replace_persistence_binding_for_tests(
                            dispatch.turn.pane_id.clone(),
                            "replacement-persistence-conversation".into(),
                        )
                        .await
                        .unwrap();
                }
                let mut timer = RuntimeEventBatch::new();
                timer.push(RuntimeEvent::Timer(crate::runtime::TimerEvent {
                    key: original_deadline.0.clone(),
                    now_ms: 0,
                }));
                assert_eq!(
                    handle.submit_runtime_events(timer).await.unwrap().applied,
                    0
                );
                assert!(
                    handle
                        .agent_turn_is_running(&dispatch.turn.turn_id)
                        .await
                        .unwrap()
                );
                assert!(first.issuance.unclaimed());
                if replace {
                    // Ownership loss ends exclusion, but does not mint a fresh
                    // allowance or mutate the replacement. The remaining active
                    // interval expires at the SAME original callback owner.
                    tokio::time::advance(Duration::from_secs(121)).await;
                    let mut timer = RuntimeEventBatch::new();
                    timer.push(RuntimeEvent::Timer(crate::runtime::TimerEvent {
                        key: original_deadline.0.clone(),
                        now_ms: 0,
                    }));
                    assert_eq!(
                        handle.submit_runtime_events(timer).await.unwrap().applied,
                        0
                    );
                    assert!(
                        !handle
                            .agent_turn_is_running(&dispatch.turn.turn_id)
                            .await
                            .unwrap()
                    );
                    assert!(first.issuance.withdrawn());
                    assert!(!original_root.join("memory.sqlite").exists());
                    tokio::time::resume();
                    return;
                }
                assert!(
                    handle
                        .claim_budget_persistence_work(first.clone())
                        .await
                        .unwrap()
                        .is_none()
                );
                assert!(!original_root.join("memory.sqlite").exists());
            }
            limit(
                &store,
                &member,
                TokenLimit::Unlimited,
                TokenLimit::Unlimited,
            )
            .await;
            let granted = handle
                .claim_budget_persistence_work(first.clone())
                .await
                .unwrap()
                .unwrap();
            assert!(
                first == granted,
                "grant must return the exact original Work"
            );
            if expire {
                // A callback queued before the hold cannot shorten the now
                // extended active deadline, even after writer transfer.
                let mut timer = RuntimeEventBatch::new();
                timer.push(RuntimeEvent::Timer(crate::runtime::TimerEvent {
                    key: original_deadline.0.clone(),
                    now_ms: 0,
                }));
                assert_eq!(
                    handle.submit_runtime_events(timer).await.unwrap().applied,
                    0
                );
            }
            let outcome =
                crate::host::async_runtime::side_effects::settle_agent_provider_persistence(
                    granted,
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(outcome.memory_results.len(), 1);
            assert!(
                handle
                    .claim_budget_persistence_work(first)
                    .await
                    .unwrap()
                    .is_none()
            );
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::AgentProvider(
                AgentProviderEvent::PersistenceSettled {
                    outcome: Box::new(outcome),
                },
            ));
            assert_eq!(
                handle.submit_runtime_events(batch).await.unwrap().applied,
                1
            );
            if expire {
                let successor = handle
                    .drain_timer_side_effects(128)
                    .await
                    .unwrap()
                    .into_iter()
                    .filter_map(|effect| match effect {
                        RuntimeSideEffect::ScheduleTimerAt { key, deadline }
                            if key.kind
                                == crate::runtime::RuntimeTimerKind::ProviderPersistence
                                && key.generation != original_deadline.0.generation =>
                        {
                            Some((key, deadline))
                        }
                        _ => None,
                    })
                    .last()
                    .expect("next phase shares original active allowance");
                assert!(successor.1 >= original_deadline.1 + Duration::from_secs(121));
                tokio::time::advance(Duration::from_secs(121)).await;
                let mut timer = RuntimeEventBatch::new();
                timer.push(RuntimeEvent::Timer(crate::runtime::TimerEvent {
                    key: successor.0,
                    now_ms: 0,
                }));
                assert_eq!(
                    handle.submit_runtime_events(timer).await.unwrap().applied,
                    1
                );
                assert!(
                    !handle
                        .agent_turn_is_running(&dispatch.turn.turn_id)
                        .await
                        .unwrap()
                );
                assert!(original_root.join("memory.sqlite").exists());
                assert!(!original_root.join("issues.sqlite").exists());
                tokio::time::resume();
            } else {
                let successor = drain_after_metadata(&handle)
                    .await
                    .into_iter()
                    .find_map(|effect| match effect {
                        RuntimeSideEffect::SettleAgentProviderPersistence { work } => Some(work),
                        _ => None,
                    })
                    .expect("next original issue phase");
                assert!(
                    successor.turn.deadline_at_unix_millis
                        >= dispatch.turn.deadline_at_unix_millis + 1000,
                    "running actor lost numeric-held whole-turn time"
                );
            }
        })
        .catch_unwind()
        .await;
        handle.shutdown().await.unwrap();
        result
    };
    let (result, mut exit) = tokio::join!(control, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
    if replace && result.is_ok() {
        assert_eq!(
            exit.service
                .agent_provider_persistence_generation(&dispatch.turn.turn_id),
            None
        );
        assert_eq!(
            exit.service
                .agent_shell_store()
                .get(&dispatch.turn.pane_id)
                .unwrap()
                .session_id,
            "replacement-persistence-conversation"
        );
    }
    drop((exit, handle, dispatch, store));
    root.cleanup();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
