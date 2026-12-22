//! Terminal diagnostic provenance survives distinct real lifecycle boundaries.
//! Counters describe the original operation; missing source cannot fabricate
//! observations or grant another request. No model network is contacted.

use super::*;

fn queued_source(manual: bool) -> (RuntimeSessionService, AgentTranscriptStore, String) {
    queued_source_with_service(test_runtime_service(), manual)
}

fn queued_source_with_service(
    service: RuntimeSessionService,
    manual: bool,
) -> (RuntimeSessionService, AgentTranscriptStore, String) {
    let (mut service, store, turn) = replay_observed::queued_with_service(service);
    if manual {
        service.cancel_current_agent_compaction_task("%1");
        crate::test_support::compaction_source::complete_task(
            &mut service,
            &turn,
            "actual foreground completion",
            mez_agent::ProviderApiCompatibility::OpenAiResponses,
        );
        let primary = service.session.layout_owner_client_id().unwrap().clone();
        let command = service
            .execute_agent_shell_command(&primary, "/compact")
            .unwrap();
        assert!(command.contains("state=queued"), "{command}");
    }
    service.set_auth_store(crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&store.root().join("diagnostics-auth")),
    ));
    (service, store, turn)
}

fn visible(service: &RuntimeSessionService) -> String {
    service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("")
        .split_whitespace()
        .collect()
}

fn assert_facts(service: &RuntimeSessionService, generation: u64, calls: &str, depth: &str) {
    let text = visible(service);
    for expected in [
        "Auxiliarycompaction:".to_owned(),
        "phase=".to_owned(),
        "operation=".to_owned(),
        format!("dispatch={generation};"),
        format!("model_calls={calls};"),
        format!("serial_depth={depth};"),
        "elapsed_seconds=".to_owned(),
    ] {
        assert!(text.contains(&expected), "missing {expected}");
    }
}

/// A genuine admitted dispatch remains held across logical deadline expiry.
/// Both automatic and idle manual paths must expose original counters, while
/// expense custody survives until the actual adapter is destroyed and settled.
#[test]
fn runtime_compaction_failure_diagnostics_cover_auto_and_manual_expiry() {
    for manual in [false, true] {
        let (mut service, _, _) = queued_source(manual);
        let generation = service
            .pending_agent_compaction_task_generation("%1")
            .unwrap();
        let dispatch = service
            .claim_agent_compaction_task("%1", generation)
            .unwrap()
            .unwrap();
        assert!(
            service
                .expire_claimed_agent_compaction_task("%1", generation)
                .unwrap()
        );
        assert!(!service.agent_is_compacting("%1"));
        assert!(service.retains_compaction_expense_for_tests("%1", generation));
        assert_facts(&service, generation, "0", "0");
        drop(dispatch);
        assert!(
            !service
                .apply_agent_compaction_transition(
                    crate::test_support::compaction_source::model_result_event(
                        "%1",
                        generation,
                        Err(MezError::invalid_state("expired dispatch retired")),
                    ),
                )
                .unwrap()
                .applied
        );
        assert!(!service.retains_compaction_expense_for_tests("%1", generation));
    }
}

/// Both known and malformed worker error kinds preserve one actual invocation
/// and once-only known expense. Manual errors expose the same bounded facts
/// without inventing an ordinary turn or accepting any response as a summary.
#[test]
fn runtime_compaction_failure_diagnostics_cover_manual_and_unknown_worker_errors() {
    for manual in [false, true] {
        for unknown_kind in [false, true] {
            let (mut service, store, turn) = queued_source(manual);
            let generation = service
                .pending_agent_compaction_task_generation("%1")
                .unwrap();
            let dispatch = service
                .claim_agent_compaction_task("%1", generation)
                .unwrap()
                .unwrap();
            let conversation = dispatch.task.conversation_id.clone();
            let key = mez_agent::ModelTokenUsageKey::new("runtime-batch", "test");
            let before = service
                .agent_token_usage_for_conversation(&conversation)
                .get(&key)
                .copied()
                .unwrap_or_default();
            let (result, requests) = crate::test_support::compaction_source::execute_wave(
                &service,
                &dispatch.task,
                Err(
                    MezError::new(crate::MezErrorKind::Forbidden, "offline request refused")
                        .with_provider_incurred_usage(mez_agent::ModelTokenUsage {
                            input_tokens: 17,
                            output_tokens: 3,
                            ..Default::default()
                        }),
                ),
            );
            assert_eq!(requests.len(), 1);
            assert!(result.is_err());
            let mut event = crate::test_support::compaction_source::model_result_event(
                "%1", generation, result,
            );
            if unknown_kind {
                let crate::runtime::AgentCompactionEvent::Failed { kind, .. } = &mut event else {
                    panic!("original failed inference result");
                };
                *kind = "unsupported-fixture-kind".into();
            }
            drop(dispatch);
            assert!(
                service
                    .apply_agent_compaction_transition(event.clone())
                    .unwrap()
                    .applied
            );
            assert_facts(&service, generation, "1", "1");
            let after = service.agent_token_usage_for_conversation(&conversation);
            let charged = after.get(&key).copied().unwrap_or_default();
            assert_eq!(charged.input_tokens, before.input_tokens + 17);
            assert_eq!(charged.output_tokens, before.output_tokens + 3);
            assert!(
                !service
                    .apply_agent_compaction_transition(event)
                    .unwrap()
                    .applied
            );
            assert_eq!(
                service.agent_token_usage_for_conversation(&conversation),
                after
            );
            assert!(!service.agent_is_compacting("%1"));
            assert!(service.pending_agent_provider_tasks().is_empty());
            assert!(store.compaction_epoch(&conversation).unwrap().is_none());
            assert_eq!(
                service.agent_turn_ledger().turn(&turn).unwrap().state,
                if manual {
                    AgentTurnState::Completed
                } else {
                    AgentTurnState::Failed
                }
            );
        }
    }
}

/// A failed manual compaction must settle even if prompt admission is blocked.
#[test]
fn runtime_failed_compaction_keeps_blocked_steering_local() {
    let (mut service, store, _) = queued_source(true);
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    let accepted = service
        .execute_agent_shell_command(&primary, "retain this steering prompt")
        .unwrap();
    assert!(
        accepted.contains("\"command\":\"compacting\""),
        "{accepted}"
    );
    let original = service.take_agent_compaction_steering("%1");
    assert_eq!(original.len(), 1);
    let receipt = original[0].receipt.clone();
    service.restore_agent_compaction_steering("%1", original);
    let generation = service
        .pending_agent_compaction_task_generation("%1")
        .unwrap();
    let dispatch = service
        .claim_agent_compaction_task("%1", generation)
        .unwrap()
        .unwrap();
    let conversation = dispatch.task.conversation_id.clone();
    let usage_key = mez_agent::ModelTokenUsageKey::new("runtime-batch", "test");
    let before = service
        .agent_token_usage_for_conversation(&conversation)
        .get(&usage_key)
        .copied()
        .unwrap_or_default();
    let (result, requests) = crate::test_support::compaction_source::execute_wave(
        &service,
        &dispatch.task,
        Err(
            MezError::new(crate::MezErrorKind::Forbidden, "offline compactor refused")
                .with_provider_incurred_usage(mez_agent::ModelTokenUsage {
                    input_tokens: 17,
                    output_tokens: 3,
                    ..Default::default()
                }),
        ),
    );
    assert_eq!(requests.len(), 1);
    assert!(result.is_err());
    let event =
        crate::test_support::compaction_source::model_result_event("%1", generation, result);
    drop(dispatch);
    let mut layers = service.config_layers().to_vec();
    layers[0].text.push_str("\n[hooks.first_observer]\nevent = 'user_prompt_submit'\nprogram = '/bin/true'\non_failure = 'warn'\n[hooks.steering_guard]\nevent = 'user_prompt_submit'\nprogram = '/bin/false'\non_failure = 'block'\n");
    service.replace_config_layers(layers).unwrap();
    service.use_hook_effect_adapter();

    let mut service_and_result = Box::pin(qualify_failed_compaction_ingress(service, event));
    let (mut service, applied, duplicate, hook_dispatches) =
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(service_and_result.as_mut());
    assert!(!service.agent_is_compacting("%1"));
    assert!(service.pending_agent_provider_tasks().is_empty());
    assert!(store.compaction_epoch(&conversation).unwrap().is_none());
    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    assert!(service.take_agent_compaction_steering("%1").is_empty());
    let retained = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].id, receipt.id);
    assert_eq!(retained[0].acceptance_order, receipt.acceptance_order);
    assert_eq!(retained[0].occurrence, receipt.occurrence);
    assert_eq!(retained[0].display, receipt.display);
    assert_eq!(
        retained[0].status,
        mez_agent::transcript::SteeringRecoveryStatus::NotSent
    );
    let charged = service.agent_token_usage_for_conversation(&conversation)[&usage_key];
    assert_eq!(charged.input_tokens, before.input_tokens + 17);
    assert_eq!(charged.output_tokens, before.output_tokens + 3);
    assert!(visible(&service).contains("steeringretained,notsubmitted:"));
    assert_eq!(
        hook_dispatches, 2,
        "the observer and blocking guard each dispatch once"
    );
    assert_eq!(
        applied.expect("steering refusal escaped compaction settlement"),
        1
    );
    assert_eq!(duplicate.unwrap(), 0);
}

#[tokio::test]
async fn retained_steering_keeps_its_owner_while_project_trust_is_pending() {
    qualify_retained_trust_wake(false, false, false, false).await;
}

#[tokio::test]
async fn retained_steering_requires_joined_trust_audit_before_waking() {
    qualify_retained_trust_wake(true, false, false, false).await;
}

#[tokio::test]
async fn retained_steering_stays_held_after_trust_audit_write_failure() {
    qualify_retained_trust_wake(true, true, false, false).await;
}

/// Stop cancels the wake, not the operator evidence for the original audit.
#[tokio::test]
async fn retained_steering_stop_keeps_failed_trust_audit_diagnostic() {
    qualify_retained_trust_wake(true, true, false, true).await;
}

#[tokio::test]
async fn retained_steering_requires_fresh_trust_publication_after_audit_refusal() {
    qualify_retained_trust_wake(true, false, true, false).await;
}

/// Physical acceptance of the audit does not revive steering cancelled before join.
#[tokio::test]
async fn retained_steering_stop_fences_joined_trust_audit() {
    qualify_retained_trust_wake(true, false, false, true).await;
}

/// Releasing capacity is the only wake after the joined audit. One shared
/// publication must not spend a sibling's right to prepare its own history.
#[tokio::test(flavor = "current_thread")]
async fn retained_trust_wakes_both_panes_on_slot_release() {
    use crate::host::async_runtime::AsyncRuntimeSessionActor;
    use crate::host::terminal::TerminalClientLoopConfig;
    use crate::runtime::{PersistenceEvent, RuntimeEvent, RuntimeEventBatch, RuntimeSideEffect};
    use crate::security::audit::{AuditAppendStatus, AuditConfig, AuditLog};
    use mez_mux::{
        layout::{Size, SplitDirection},
        presentation::ClientViewRole,
    };
    use std::{sync::Arc, time::Duration};
    use tokio::sync::Notify;

    let (mut service, store, _) = queued_source(true);
    service.cancel_current_agent_compaction_task("%1");
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    let second = service
        .session_mut_for_tests()
        .split_active_pane(&primary, SplitDirection::Vertical)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume(second.as_str())
        .unwrap();
    let project = store.root().join("shared-trust");
    let overlay = project.join(".mezzanine");
    std::fs::create_dir_all(&overlay).unwrap();
    std::fs::create_dir(project.join(".git")).unwrap();
    std::fs::write(
        overlay.join("config.toml"),
        format!(
            "version = {}\n[history]\nlines = 700\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    service.set_project_trust_store(Default::default(), None);
    for pane in ["%1", second.as_str()] {
        service.set_pane_current_working_directory(pane, project.clone());
        let cid = service
            .agent_shell_store()
            .get(pane)
            .unwrap()
            .session_id
            .clone();
        service
            .queue_agent_compaction_steering(
                pane,
                primary.clone(),
                cid,
                service.agent_compaction_epoch(pane),
                format!("prompt {pane}"),
                format!("prompt {pane}"),
            )
            .unwrap();
        assert!(!service.resume_agent_compaction_steering(pane).unwrap());
        assert!(
            service.retained_steering_trust_audit_pending(pane),
            "{pane}: {:?}",
            service.pane_screen(pane).unwrap().normal_content_lines()
        );
    }
    service.use_audit_effect_adapter();
    service.set_audit_log(AuditLog::new(AuditConfig {
        enabled: true,
        required: true,
        hash_chain: false,
        path: store.root().join("shared-audit.jsonl"),
    }));
    let request = serde_json::json!({"jsonrpc":"2.0", "id":"trust", "method":"project/trust/decide",
        "params":{"project_root":project,"decision":"trust","idempotency_key":"shared-trust"}});
    let reply = service.dispatch_runtime_control_body(&request.to_string(), &primary);
    assert!(reply.contains(r#""state":"trusted""#), "{reply}");
    let effects = service.drain_audit_persistence_transition().side_effects;
    let [RuntimeSideEffect::PersistTrackedAuditLog { work }] = effects.as_slice() else {
        panic!("expected one audit");
    };
    let receipt = work.receipt().unwrap();
    service.use_agent_source_preparation_adapter();
    assert!(matches!(
        work.execute_owned().await.unwrap(),
        (AuditAppendStatus::Accepted, true)
    ));
    // A config-only generation change must discard just the stale read. The
    // joined audit must still wake both original panes without a second write.
    let permit = service.reserve_agent_source_preparation().unwrap();
    let read = service
        .begin_retained_trust_observation("%1", &receipt)
        .unwrap()
        .observe();
    service.session.advance_config_generation();
    assert!(
        service
            .complete_retained_trust_observation("%1", &receipt, Ok(read), permit)
            .unwrap()
            .is_none()
    );
    let mut occupied: Vec<_> = (0..8)
        .map(|_| service.reserve_agent_source_preparation().unwrap())
        .collect();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    service.set_prompt_history_preparation_probe_for_tests(started.clone(), release.clone());
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let client = async {
        let event = RuntimeEvent::Persistence(PersistenceEvent::AuditAppendObserved { receipt });
        handle
            .submit_runtime_events(RuntimeEventBatch {
                events: vec![event.clone(), event],
            })
            .await
            .unwrap();
        handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(120, 30).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap();
        assert!(
            handle
                .pending_agent_provider_tasks()
                .await
                .unwrap()
                .is_empty()
        );
        drop(occupied.pop().unwrap());
        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(5), started.notified())
                .await
                .expect("idle actor must transfer the released slot to each history worker");
            release.notify_one();
        }
        let tasks = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let tasks = handle.pending_agent_provider_tasks().await.unwrap();
                if tasks.len() >= 2 {
                    break tasks;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(tasks.len(), 2);
        assert_ne!(tasks[0].agent_id, tasks[1].agent_id);
        handle.shutdown().await.unwrap();
    };
    let ((), exit) = tokio::join!(Box::pin(client), actor.run());
    drop(occupied);
    let _slots: Vec<_> = (0..8)
        .map(|_| exit.service.reserve_agent_source_preparation().unwrap())
        .collect();
    std::fs::remove_dir_all(store.root()).unwrap();
}

async fn qualify_retained_trust_wake(
    deferred_audit: bool,
    fail_audit: bool,
    refuse_audit: bool,
    stop_before_join: bool,
) {
    use crate::security::audit::{AuditConfig, AuditLog};

    let (mut service, store, _) = queued_source(true);
    let mut layers = service.config_layers().to_vec();
    layers[0]
        .text
        .push_str("\n[terminal]\nagent_log_timestamps = false\n");
    service.replace_config_layers(layers).unwrap();
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    let accepted = service
        .execute_agent_shell_command(&primary, "wait for this trust decision")
        .unwrap();
    assert!(
        accepted.contains("\"command\":\"compacting\""),
        "{accepted}"
    );
    let original = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(original.len(), 1);

    service.cancel_current_agent_compaction_task("%1");
    let project = store.root().join("trust-pending-project");
    let overlay = project.join(".mezzanine");
    std::fs::create_dir_all(&overlay).unwrap();
    std::fs::write(
        overlay.join("config.toml"),
        format!(
            "version = {}\n[history]\nlines = 700\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
    service.set_project_trust_store(Default::default(), None);
    service.set_pane_current_working_directory("%1", project.clone());

    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    assert!(visible(&service).contains("projecttrustdecisionpending"));
    assert_eq!(
        service.steering_presentation_receipts("%1").unwrap(),
        original
    );
    assert!(
        service
            .take_pending_agent_prompt_history_for_tests()
            .is_empty()
    );
    // Removing the pending overlay is not an authorized trust publication.
    // Resume must not take the batch and discard the original trust hold.
    let config = overlay.join("config.toml");
    let original_config = std::fs::read(&config).unwrap();
    std::fs::remove_file(&config).unwrap();
    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    assert_eq!(
        service.steering_presentation_receipts("%1").unwrap(),
        original
    );
    assert!(
        service
            .take_pending_agent_prompt_history_for_tests()
            .is_empty()
    );
    std::fs::write(config, original_config).unwrap();
    let conversation = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let epoch = service.agent_compaction_epoch("%1");

    let audit_path = store.root().join("retained-trust-audit.jsonl");
    if deferred_audit {
        service.use_audit_effect_adapter();
        service.set_audit_log(AuditLog::new(AuditConfig {
            enabled: !refuse_audit,
            path: audit_path.clone(),
            hash_chain: false,
            required: true,
        }));
    }
    let root = crate::security::project::discover_project_root(&overlay);
    let mut request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "trust",
        "method": "project/trust/decide",
        "params": {
            "project_root": root,
            "decision": "trust",
            "idempotency_key": "trust-retained-steering",
        },
    });
    if refuse_audit {
        let refused = service.dispatch_runtime_control_body(&request.to_string(), &primary);
        assert!(
            refused.contains("audit logging is required but disabled"),
            "{refused}"
        );
        assert!(
            service
                .drain_audit_persistence_transition()
                .side_effects
                .is_empty()
        );
        assert!(!service.resume_agent_compaction_steering("%1").unwrap());
        assert!(
            service
                .take_pending_agent_prompt_history_for_tests()
                .is_empty()
        );
        assert_eq!(
            service.steering_presentation_receipts("%1").unwrap(),
            original
        );

        service.set_audit_log(AuditLog::new(AuditConfig {
            enabled: true,
            path: audit_path.clone(),
            hash_chain: false,
            required: true,
        }));
        assert!(!service.resume_agent_compaction_steering("%1").unwrap());
        request["params"]["idempotency_key"] = "fresh-trust-retained-steering".into();
    }
    let trust = service.dispatch_runtime_control_body(&request.to_string(), &primary);
    assert!(trust.contains(r#""state":"trusted""#), "{trust}");
    let mut observed = None;
    if deferred_audit {
        use crate::runtime::{PersistenceEvent, RuntimeSideEffect};
        use crate::security::audit::AuditAppendStatus;
        let effects = service.drain_audit_persistence_transition().side_effects;
        let [RuntimeSideEffect::PersistTrackedAuditLog { work }] = effects.as_slice() else {
            panic!("expected exactly one tracked trust audit effect");
        };
        let receipt = work.receipt().unwrap();
        let observation = PersistenceEvent::AuditAppendObserved {
            receipt: receipt.clone(),
        };
        assert!(!service.resume_agent_compaction_steering("%1").unwrap());
        if fail_audit {
            // The decision committed in memory; fail its exact deferred write
            // independently of test UID, without touching the real audit store.
            if stop_before_join {
                let stopped = service
                    .execute_agent_shell_command(&primary, "/stop")
                    .unwrap();
                assert!(stopped.contains("steering_cancelled=true"), "{stopped}");
            }
            service.replace_event_log_for_tests(
                crate::protocol::event::EventLog::new(16, 8192).unwrap(),
            );
            std::fs::create_dir(&audit_path).unwrap();
            let (AuditAppendStatus::ReturnedFailure(error), true) =
                work.execute_owned().await.unwrap()
            else {
                panic!("expected the original audit worker to return a write failure");
            };
            service
                .apply_persistence_transition(observation.clone())
                .unwrap();
            use crate::protocol::event::{EventAudience, EventKind};
            let events = service
                .event_log()
                .unwrap()
                .replay_for(&EventAudience::SessionView);
            assert!(
                events.iter().any(|event| {
                    event.kind == EventKind::Diagnostic
                        && serde_json::from_str::<serde_json::Value>(&event.payload).is_ok_and(
                            |row| {
                                row["target"] == "audit_log"
                                    && row["path"].as_str() == audit_path.to_str()
                                    && row["state"] == "failed"
                                    && row["error"] == error.message()
                            },
                        )
                }),
                "missing diagnostic for the original audit failure: {events:?}"
            );
            let after_failure = visible(&service);
            assert!(
                after_failure.contains("steeringretained,notsubmitted"),
                "{after_failure}"
            );
            service.apply_persistence_transition(observation).unwrap();
            assert_eq!(visible(&service), after_failure);
            assert!(!service.resume_agent_compaction_steering("%1").unwrap());
            assert!(
                service
                    .take_pending_agent_prompt_history_for_tests()
                    .is_empty()
            );
            let mut expected = original;
            if stop_before_join {
                expected[0].status = mez_agent::transcript::SteeringRecoveryStatus::NotSent;
            }
            assert_eq!(
                service.steering_presentation_receipts("%1").unwrap(),
                expected
            );
            return;
        }
        work.run_before_join_for_tests().await;
        assert!(matches!(receipt.status(), AuditAppendStatus::Accepted));
        assert!(!receipt.worker_joined());
        service
            .apply_persistence_transition(observation.clone())
            .unwrap();
        assert!(
            service
                .take_pending_agent_prompt_history_for_tests()
                .is_empty()
        );
        assert!(!service.resume_agent_compaction_steering("%1").unwrap());

        if stop_before_join {
            let stopped = service
                .execute_agent_shell_command(&primary, "/stop")
                .unwrap();
            assert!(stopped.contains("steering_cancelled=true"), "{stopped}");
        }
        // An unrelated publication doesn't supersede this trust decision.
        service.session.advance_config_generation();
        assert!(matches!(
            work.execute_owned().await.unwrap(),
            (AuditAppendStatus::Accepted, true)
        ));
        service
            .apply_persistence_transition(observation.clone())
            .unwrap();
        if stop_before_join {
            service.apply_persistence_transition(observation).unwrap();
            assert!(
                service
                    .take_pending_agent_prompt_history_for_tests()
                    .is_empty()
            );
            let mut expected = original;
            expected[0].status = mez_agent::transcript::SteeringRecoveryStatus::NotSent;
            assert_eq!(
                service.steering_presentation_receipts("%1").unwrap(),
                expected
            );
            return;
        }
        observed = Some(observation);
    }
    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    let dispatches = service.take_pending_agent_prompt_history_for_tests();
    let [dispatch] = dispatches.as_slice() else {
        panic!("expected one history dispatch, got {}", dispatches.len());
    };
    assert_eq!(dispatch.primary_client_id, primary);
    assert_eq!(dispatch.pane_id, "%1");
    assert_eq!(dispatch.conversation_id, conversation);
    assert_eq!(dispatch.compaction_epoch, epoch);
    assert_eq!(dispatch.prompt, "wait for this trust decision");
    assert_eq!(dispatch.steering_receipts.len(), 1);
    assert_eq!(dispatch.steering_receipts[0].id, original[0].id);
    if let Some(observation) = observed {
        service.apply_persistence_transition(observation).unwrap();
        assert!(
            service
                .take_pending_agent_prompt_history_for_tests()
                .is_empty()
        );
    }
}

/// Capacity refusal must preserve the original queue without entering submit
/// hooks. An explicit later admission transfers the same ordered receipts.
#[test]
fn retained_steering_waits_for_history_capacity_before_submit_hooks() {
    let (mut service, _, _) = queued_source(true);
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    let mut layers = service.config_layers().to_vec();
    layers[0].text.push_str("\n[hooks.capacity_observer]\nevent = 'user_prompt_submit'\nprogram = '/bin/true'\non_failure = 'warn'\n");
    service.replace_config_layers(layers).unwrap();
    service.use_hook_effect_adapter();
    for prompt in ["first retained input", "second retained input"] {
        let accepted = service
            .execute_agent_shell_command(&primary, prompt)
            .unwrap();
        assert!(
            accepted.contains("\"command\":\"compacting\""),
            "{accepted}"
        );
    }
    let original = service.take_agent_compaction_steering("%1");
    assert_eq!(original.len(), 2);
    let receipts: Vec<_> = original.iter().map(|entry| entry.receipt.clone()).collect();
    service.restore_agent_compaction_steering("%1", original);
    service.cancel_current_agent_compaction_task("%1");

    service.use_agent_source_preparation_adapter();
    let mut slots: Vec<_> = (0..8)
        .map(|_| service.reserve_agent_source_preparation().unwrap())
        .collect();

    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    let diagnostic = visible(&service).replace('│', "");
    assert!(
        diagnostic.contains("agentsourcepreparationcapacityunavailable"),
        "{}",
        diagnostic
            .chars()
            .rev()
            .take(360)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>()
    );
    assert!(!service.agent_command_is_active("%1"));
    assert!(
        service
            .take_pending_agent_prompt_history_for_tests()
            .is_empty()
    );
    assert!(
        service
            .drain_program_hook_transition()
            .side_effects
            .is_empty()
    );
    let held = service.take_agent_compaction_steering("%1");
    assert_eq!(
        held.iter().map(|entry| &entry.receipt).collect::<Vec<_>>(),
        receipts.iter().collect::<Vec<_>>()
    );
    service.restore_agent_compaction_steering("%1", held);

    drop(slots.pop().unwrap());
    assert!(
        service
            .take_pending_agent_prompt_history_for_tests()
            .is_empty()
    );
    assert!(service.resume_agent_compaction_steering("%1").unwrap());
    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    let mut work = service.take_pending_agent_history_preparations();
    assert_eq!(work.len(), 1);
    let crate::runtime::RuntimeAgentHistoryPreparationDispatch::PromptOverlay(mut overlay) =
        work.pop().unwrap()
    else {
        panic!("expected an overlay before submit hooks");
    };
    assert!(
        service
            .drain_program_hook_transition()
            .side_effects
            .is_empty()
    );
    assert!(service.claim_agent_prompt_overlay_preparation(&overlay));
    let claim = service
        .issue_prompt_worker_claim(
            &overlay.pane_id,
            &overlay.conversation_id,
            overlay.claim_generation,
            &overlay.primary_client_id,
            overlay.history_epoch.take(),
        )
        .unwrap();
    let outcome = overlay
        .work
        .take()
        .unwrap()
        .execute()
        .map(|prepared| prepared.observe_for_adoption());
    overlay.worker_receipt = claim.commit(outcome.as_ref().is_ok_and(|work| work.admits_prompt()));
    assert!(
        service
            .complete_agent_prompt_overlay_preparation(*overlay, outcome)
            .unwrap()
    );
    let dispatches = service.take_pending_agent_prompt_history_for_tests();
    let [dispatch] = dispatches.as_slice() else {
        panic!("expected one history dispatch, got {}", dispatches.len());
    };
    assert_eq!(dispatch.steering_receipts, receipts);
    assert_eq!(
        dispatch.prompt,
        "first retained input\n\nsecond retained input"
    );
    assert_eq!(
        service.drain_program_hook_transition().side_effects.len(),
        1
    );
    assert!(service.reserve_agent_source_preparation().is_err());
}

/// Revocation after the worker has committed does not make the original
/// retained input eligible for a second submission.
#[test]
fn retained_steering_revoked_overlay_does_not_requeue() {
    let (mut service, _, _) = queued_source(true);
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    service
        .execute_agent_shell_command(&primary, "steering with a revoked overlay")
        .unwrap();
    let mut expected = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(expected.len(), 1);
    expected[0].status = mez_agent::transcript::SteeringRecoveryStatus::NotSent;
    service.cancel_current_agent_compaction_task("%1");
    service.use_agent_source_preparation_adapter();
    assert!(service.resume_agent_compaction_steering("%1").unwrap());

    let mut queued = service.take_pending_agent_history_preparations();
    assert_eq!(queued.len(), 1);
    let crate::runtime::RuntimeAgentHistoryPreparationDispatch::PromptOverlay(mut dispatch) =
        queued.pop().unwrap()
    else {
        panic!("expected a retained prompt overlay");
    };
    assert!(service.claim_agent_prompt_overlay_preparation(&dispatch));
    let claim = service
        .issue_prompt_worker_claim(
            &dispatch.pane_id,
            &dispatch.conversation_id,
            dispatch.claim_generation,
            &dispatch.primary_client_id,
            dispatch.history_epoch.take(),
        )
        .unwrap();
    let work = dispatch.work.take().unwrap();
    let (prepared, receipt) = std::thread::spawn(move || {
        let prepared = work.execute().unwrap().observe_for_adoption();
        assert!(prepared.admits_prompt());
        (prepared, claim.commit(true).unwrap())
    })
    .join()
    .unwrap();
    dispatch.worker_receipt = Some(receipt);
    service.agent.revoke_prompt_worker_for_pane("%1");
    let result = service.complete_agent_prompt_overlay_preparation(*dispatch, Ok(prepared));
    assert!(!matches!(result, Ok(true)));
    assert!(!service.agent_command_is_active("%1"));
    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    assert!(service.take_pending_agent_history_preparations().is_empty());
    assert!(service.pending_agent_provider_tasks().is_empty());
    assert_eq!(
        service.steering_presentation_receipts("%1").unwrap(),
        expected
    );
}

/// A shared trust read failure must settle the original input. A malformed
/// local overlay is a pre-hook hold and must not consume that input.
#[test]
fn retained_steering_distinguishes_trust_failure_from_local_overlay_refusal() {
    use crate::security::project::{ProjectTrustStore, TrustDecision};

    for corrupt_trust in [false, true] {
        let (mut service, store, _) = queued_source(true);
        let project = store.root().join("retained-policy-failure");
        let overlay = project.join(".mezzanine/config.toml");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
        let trust_path = project.join("trust.json");
        let mut trust = ProjectTrustStore::default();
        trust
            .decide(project.to_path_buf(), TrustDecision::Trusted, None)
            .unwrap();
        trust.save_to_file(&trust_path).unwrap();
        service.set_project_trust_store(trust, Some(trust_path.clone()));
        service.set_pane_current_working_directory("%1", project.to_path_buf());
        let primary = service.session.layout_owner_client_id().unwrap().clone();
        service
            .execute_agent_shell_command(&primary, "steering with changed policy inputs")
            .unwrap();
        let mut expected = service.steering_presentation_receipts("%1").unwrap();
        assert_eq!(expected.len(), 1);
        service.cancel_current_agent_compaction_task("%1");
        service.use_agent_source_preparation_adapter();
        assert!(service.resume_agent_compaction_steering("%1").unwrap());
        let mut queued = service.take_pending_agent_history_preparations();
        assert_eq!(queued.len(), 1);
        let crate::runtime::RuntimeAgentHistoryPreparationDispatch::PromptOverlay(mut dispatch) =
            queued.pop().unwrap()
        else {
            panic!("expected a retained prompt overlay");
        };
        assert!(service.claim_agent_prompt_overlay_preparation(&dispatch));
        let claim = service
            .issue_prompt_worker_claim(
                &dispatch.pane_id,
                &dispatch.conversation_id,
                dispatch.claim_generation,
                &dispatch.primary_client_id,
                dispatch.history_epoch.take(),
            )
            .unwrap();
        std::fs::write(
            if corrupt_trust { &trust_path } else { &overlay },
            "[unterminated\n",
        )
        .unwrap();
        let work = dispatch.work.take().unwrap();
        let (prepared, receipt) = std::thread::spawn(move || {
            let prepared = work.execute().unwrap().observe_for_adoption();
            assert!(!prepared.admits_prompt());
            (prepared, claim.commit(false).unwrap())
        })
        .join()
        .unwrap();
        dispatch.worker_receipt = Some(receipt);
        let result = service.complete_agent_prompt_overlay_preparation(*dispatch, Ok(prepared));
        assert!(!service.agent_command_is_active("%1"));
        assert!(service.take_pending_agent_history_preparations().is_empty());
        assert!(
            service
                .drain_program_hook_transition()
                .side_effects
                .is_empty()
        );
        assert!(service.pending_agent_provider_tasks().is_empty());
        if corrupt_trust {
            assert!(
                result
                    .unwrap_err()
                    .message()
                    .contains("failed to reload project trust")
            );
            expected[0].status = mez_agent::transcript::SteeringRecoveryStatus::NotSent;
            assert!(service.take_agent_compaction_steering("%1").is_empty());
        } else {
            assert!(result.unwrap());
            let held = service.take_agent_compaction_steering("%1");
            assert_eq!(held.len(), 1);
            assert_eq!(held[0].receipt.id, expected[0].id);
            service.restore_agent_compaction_steering("%1", held);
        }
        assert_eq!(
            service.steering_presentation_receipts("%1").unwrap(),
            expected
        );
    }
}

/// A different command on the pane must prevent hook entry, not cause the
/// same retained input to dispatch the observer again when the pane frees up.
#[test]
fn retained_steering_waits_for_pane_claim_before_submit_hooks() {
    let (mut service, _, _) = queued_source(true);
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    let accepted = service
        .execute_agent_shell_command(&primary, "steering behind a pane command")
        .unwrap();
    assert!(
        accepted.contains("\"command\":\"compacting\""),
        "{accepted}"
    );
    let original = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(original.len(), 1);
    service.cancel_current_agent_compaction_task("%1");

    let mut layers = service.config_layers().to_vec();
    layers[0].text.push_str("\n[hooks.pane_observer]\nevent = 'user_prompt_submit'\nprogram = '/bin/true'\non_failure = 'warn'\n");
    service.replace_config_layers(layers).unwrap();
    service.use_hook_effect_adapter();
    let conversation = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let busy = service
        .begin_agent_command_claim("%1", &conversation)
        .unwrap();

    let refused = service.resume_agent_compaction_steering("%1");
    assert!(
        service
            .drain_program_hook_transition()
            .side_effects
            .is_empty()
    );
    assert!(!refused.unwrap());
    assert!(
        service
            .agent
            .agent_command_is_queued("%1", &conversation, busy)
    );
    assert!(
        service
            .take_pending_agent_prompt_history_for_tests()
            .is_empty()
    );
    assert_eq!(
        service.steering_presentation_receipts("%1").unwrap(),
        original
    );

    assert!(
        service
            .agent
            .cancel_matching_agent_command("%1", &conversation, busy)
    );
    assert!(service.resume_agent_compaction_steering("%1").unwrap());
    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    let dispatches = service.take_pending_agent_prompt_history_for_tests();
    let [dispatch] = dispatches.as_slice() else {
        panic!("expected one history dispatch, got {}", dispatches.len());
    };
    assert_eq!(dispatch.steering_receipts[0].id, original[0].id);
    assert_eq!(dispatch.prompt, "steering behind a pane command");
    assert_eq!(
        service.drain_program_hook_transition().side_effects.len(),
        1
    );
}

/// Human pause inhibits retained prompt admission, not just provider claims.
#[test]
fn retained_steering_does_not_dispatch_submit_hooks_while_paused() {
    let (mut service, _, _) = queued_source(true);
    // This fixture has no process to authenticate as a live pane root.
    service.session.set_pane_live_state("%1", false).unwrap();
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    let accepted = service
        .execute_agent_shell_command(&primary, "hold this steering during pause")
        .unwrap();
    assert!(
        accepted.contains("\"command\":\"compacting\""),
        "{accepted}"
    );
    let original = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(original.len(), 1);

    let mut layers = service.config_layers().to_vec();
    layers[0].text.push_str("\n[hooks.pause_observer]\nevent = 'user_prompt_submit'\nprogram = '/bin/true'\non_failure = 'warn'\n");
    service.replace_config_layers(layers).unwrap();
    service.use_hook_effect_adapter();
    let target = service
        .capture_agent_lifecycle_target(&primary, "%1")
        .unwrap();
    let pause = service
        .pause_agent_lifecycle_target(&primary, &target)
        .unwrap();
    service.cancel_current_agent_compaction_task("%1");
    assert!(service.agent_is_human_paused("%1"));
    let admitted = service.resume_agent_compaction_steering("%1").unwrap();
    assert!(
        service
            .drain_program_hook_transition()
            .side_effects
            .is_empty()
    );
    assert!(!admitted);
    assert!(!service.agent_command_is_active("%1"));
    assert_eq!(
        service.steering_presentation_receipts("%1").unwrap(),
        original
    );

    let other = service
        .attach_primary("other", true, Size::new(80, 24).unwrap(), 121)
        .unwrap();
    let other_target = service
        .capture_agent_lifecycle_target(&other, "%1")
        .unwrap();
    assert!(
        service
            .resume_agent_lifecycle_target(&other, &other_target, pause)
            .unwrap()
    );
    assert!(
        service
            .drain_program_hook_transition()
            .side_effects
            .is_empty()
    );
    assert!(
        service
            .take_pending_agent_prompt_history_for_tests()
            .is_empty()
    );
    assert_eq!(
        service.steering_presentation_receipts("%1").unwrap(),
        original
    );

    let pause = service
        .pause_agent_lifecycle_target(&primary, &target)
        .unwrap();
    assert!(
        service
            .resume_agent_lifecycle_target(&primary, &target, pause)
            .unwrap()
    );
    assert!(
        !service
            .resume_agent_lifecycle_target(&primary, &target, pause)
            .unwrap()
    );
    let dispatches = service.take_pending_agent_prompt_history_for_tests();
    let [dispatch] = dispatches.as_slice() else {
        panic!("expected one history dispatch, got {}", dispatches.len());
    };
    assert_eq!(dispatch.steering_receipts[0].id, original[0].id);
    assert_eq!(dispatch.prompt, "hold this steering during pause");
    assert_eq!(
        service.drain_program_hook_transition().side_effects.len(),
        1
    );
}

/// Pause must invalidate an issued read even if Resume clears the gate
/// before that worker returns. The accepted occurrence remains NotSent.
#[test]
fn retained_steering_pause_fences_issued_history_after_resume() {
    let (mut service, _, _) = queued_source(true);
    service.session.set_pane_live_state("%1", false).unwrap();
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    service
        .execute_agent_shell_command(&primary, "steering before issued pause")
        .unwrap();
    let original = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(original.len(), 1);
    service.cancel_current_agent_compaction_task("%1");
    assert!(service.resume_agent_compaction_steering("%1").unwrap());
    let mut work = service.take_pending_agent_prompt_history_for_tests();
    assert_eq!(work.len(), 1);
    let mut dispatch = work.pop().unwrap();
    assert!(service.claim_agent_prompt_history_preparation(&dispatch));

    let target = service
        .capture_agent_lifecycle_target(&primary, "%1")
        .unwrap();
    let pause = service
        .pause_agent_lifecycle_target(&primary, &target)
        .unwrap();
    assert!(
        service
            .resume_agent_lifecycle_target(&primary, &target, pause)
            .unwrap()
    );
    let history = crate::runtime::execute_runtime_agent_prompt_history_work(std::mem::take(
        &mut dispatch.history_work,
    ));
    assert!(
        !service
            .complete_agent_prompt_history_preparation(&dispatch, history)
            .unwrap()
    );
    assert!(!service.agent_command_is_active("%1"));
    assert!(!service.agent_shell_pane_has_active_turn("%1"));
    let settled = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].id, original[0].id);
    assert_eq!(
        settled[0].status,
        mez_agent::transcript::SteeringRecoveryStatus::NotSent
    );
}

/// A replacement primary must not launch hooks on behalf of detached input.
#[test]
fn retained_steering_does_not_offer_detached_submission() {
    let (mut service, _, _) = queued_source(true);
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    service
        .execute_agent_shell_command(&primary, "steering before detach")
        .unwrap();
    let original = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(original.len(), 1);
    service
        .detach_primary(&primary, Size::new(80, 24).unwrap())
        .unwrap();
    service
        .attach_primary("replacement", true, Size::new(80, 24).unwrap(), 121)
        .unwrap();
    service.cancel_current_agent_compaction_task("%1");
    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    assert!(
        service
            .take_pending_agent_prompt_history_for_tests()
            .is_empty()
    );
    assert!(!service.agent_command_is_active("%1"));
    let settled = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].id, original[0].id);
    assert_eq!(
        settled[0].status,
        mez_agent::transcript::SteeringRecoveryStatus::NotSent
    );
}

/// Two attached submitters cannot lend each other authority for one batch.
#[test]
fn retained_steering_does_not_offer_mixed_submission() {
    let (mut service, _, _) = queued_source(true);
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    let other = service
        .attach_primary("other", true, Size::new(80, 24).unwrap(), 121)
        .unwrap();
    for (client, input) in [(&primary, "first owner"), (&other, "second owner")] {
        let accepted = service.execute_agent_shell_command(client, input).unwrap();
        assert!(
            accepted.contains("\"command\":\"compacting\""),
            "{accepted}"
        );
    }
    let mut expected = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(expected.len(), 2);
    for entry in &mut expected {
        entry.status = mez_agent::transcript::SteeringRecoveryStatus::NotSent;
    }
    let mut layers = service.config_layers().to_vec();
    layers[0].text.push_str("\n[hooks.mixed_observer]\nevent = 'user_prompt_submit'\nprogram = '/bin/true'\non_failure = 'warn'\n");
    service.replace_config_layers(layers).unwrap();
    service.use_hook_effect_adapter();
    service.cancel_current_agent_compaction_task("%1");

    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    assert!(
        service
            .drain_program_hook_transition()
            .side_effects
            .is_empty()
    );
    assert!(
        service
            .take_pending_agent_prompt_history_for_tests()
            .is_empty()
    );
    assert_eq!(
        service.steering_presentation_receipts("%1").unwrap(),
        expected
    );
}

/// Browser Resume must dispatch the original history without a later input.
#[tokio::test(flavor = "current_thread")]
async fn retained_steering_browser_resume_starts_the_history_worker() {
    Box::pin(qualify_browser_resume(
        false, false, false, false, false, false, false,
    ))
    .await;
}

/// The adapter must execute a blocking submit hook before resuming history.
#[tokio::test(flavor = "current_thread")]
async fn retained_steering_browser_resume_waits_for_blocking_hook() {
    Box::pin(qualify_browser_resume(
        true, false, false, false, false, false, false,
    ))
    .await;
}

/// Repair alone does not enqueue a second submission; the original client's
/// Resume revalidates the overlay before entering the original submit hook.
#[tokio::test(flavor = "current_thread")]
async fn retained_steering_browser_resume_after_overlay_repair() {
    Box::pin(qualify_browser_resume(
        true, false, false, false, true, false, false,
    ))
    .await;
}

/// A held offer is not authority to spawn after a second browser Pause.
#[tokio::test(flavor = "current_thread")]
async fn retained_steering_browser_pause_revokes_held_hook() {
    Box::pin(qualify_browser_resume(
        true, true, false, false, false, false, false,
    ))
    .await;
}

/// A grant cannot be consumed after Pause invalidates its exact prompt owner.
#[tokio::test(flavor = "current_thread")]
async fn retained_steering_browser_pause_revokes_granted_hook() {
    Box::pin(qualify_browser_resume(
        true, true, true, false, false, false, false,
    ))
    .await;
}

/// Dropping the worker before it consumes its grant retires the original claim.
#[tokio::test(flavor = "current_thread")]
async fn retained_steering_browser_retires_dropped_grant() {
    Box::pin(qualify_browser_resume(
        true, false, true, true, false, false, false,
    ))
    .await;
}

/// Revoked required audit takes precedence over a now-stale prompt owner.
#[tokio::test(flavor = "current_thread")]
async fn retained_steering_held_hook_keeps_audit_launch_refusal() {
    Box::pin(qualify_browser_resume(
        true, false, false, false, false, true, false,
    ))
    .await;
}

/// A later history refusal is too late to prevent the original hook launch.
#[tokio::test(flavor = "current_thread")]
async fn retained_steering_held_hook_refuses_retargeted_overlay() {
    Box::pin(qualify_browser_resume(
        true, false, false, false, false, false, true,
    ))
    .await;
}

/// A granted hook may still be waiting to spawn at direct actor shutdown.
#[tokio::test(flavor = "current_thread")]
async fn retained_steering_shutdown_revokes_granted_hook() {
    Box::pin(qualify_browser_resume(
        true, false, true, false, false, false, false,
    ))
    .await;
}

async fn qualify_browser_resume(
    blocking_hook: bool,
    pause_again: bool,
    hold_after_grant: bool,
    drop_after_grant: bool,
    repair_overlay: bool,
    revoke_audit: bool,
    retarget_overlay: bool,
) {
    use crate::host::async_runtime::{
        AsyncRuntimeSessionActor, AsyncRuntimeSideEffectServiceConfig,
        run_async_hook_side_effect_service, run_async_hook_worker_with_held_grant_for_tests,
        run_async_hook_worker_with_held_offer_for_tests,
    };
    use crate::host::terminal::{AttachedTerminalClientStepPlan, TerminalClientLoopAction};
    use std::{sync::Arc, time::Duration};
    use tokio::sync::{Notify, oneshot};

    let shutdown_at_grant = hold_after_grant && !pause_again && !drop_after_grant;
    let mut service = test_runtime_service();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let (mut service, store, _) = queued_source_with_service(service, true);
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    let accepted = service
        .execute_agent_shell_command(&primary, "original paused steering")
        .unwrap();
    assert!(
        accepted.contains("\"command\":\"compacting\""),
        "{accepted}"
    );
    let original = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(original.len(), 1);
    if repair_overlay {
        service.cancel_current_agent_compaction_task("%1");
        let project = store.root().join("browser-overlay-repair");
        let overlay = project.join(".mezzanine/config.toml");
        std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
        std::fs::write(&overlay, "[unterminated\n").unwrap();
        service.set_pane_current_working_directory("%1", project);
        assert!(!service.resume_agent_compaction_steering("%1").unwrap());
        assert!(visible(&service).contains("steeringretained,notsubmitted:"));
        assert_eq!(
            service.steering_presentation_receipts("%1").unwrap(),
            original
        );
        std::fs::remove_file(overlay).unwrap();
    }
    let target = service
        .capture_agent_lifecycle_target(&primary, "%1")
        .unwrap();
    if !repair_overlay {
        service
            .pause_agent_lifecycle_target(&primary, &target)
            .unwrap();
        service.cancel_current_agent_compaction_task("%1");
        assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    }
    let marker = store.root().join("browser-submit-hook-count");
    let config = store.root().join("browser-hook-config.toml");
    let mut revoked = None;
    if blocking_hook {
        let mut layers = service.config_layers().to_vec();
        layers[0].text.push_str(&format!(
            "\n[hooks.browser_submit]\nevent = 'user_prompt_submit'\nprogram = '/bin/sh'\nargs = ['-c', 'printf x >> \"$1\"', 'hook', {}]\non_failure = 'block'\n",
            serde_json::to_string(&marker).unwrap(),
        ));
        if revoke_audit {
            let audit = store.root().join("browser-hook-audit.jsonl");
            layers[0].text.push_str(&format!(
                "\n[audit]\nenabled=true\nrequired=true\npath={}\n",
                serde_json::to_string(&audit).unwrap(),
            ));
            layers[0].path = Some(config.clone());
            std::fs::write(&config, &layers[0].text).unwrap();
            revoked = Some(layers[0].text.replace(
                "enabled=true\nrequired=true",
                "enabled=false\nrequired=true",
            ));
        }
        service.replace_config_layers(layers).unwrap();
    }
    let overlay_alias = retarget_overlay.then(|| {
        use crate::security::project::{ProjectTrustStore, TrustDecision};

        let project = store.root().join("browser-overlay-alias");
        let directory = project.join(".mezzanine");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::create_dir_all(&directory).unwrap();
        let text = format!(
            "version = {}\n[history]\nlines = 700\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        );
        for name in ["first.toml", "second.toml"] {
            std::fs::write(directory.join(name), &text).unwrap();
        }
        let alias = directory.join("config.toml");
        std::os::unix::fs::symlink("first.toml", &alias).unwrap();
        let mut trust = ProjectTrustStore::default();
        trust
            .decide_with_client(project.clone(), TrustDecision::Trusted, None, None)
            .unwrap();
        service.set_project_trust_store(trust, None);
        service.set_pane_current_working_directory("%1", project);
        alias
    });
    service
        .execute_attached_display_command(&primary, "list-agents")
        .unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    service.set_prompt_history_preparation_probe_for_tests(started.clone(), release.clone());
    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let client = async {
        let send = |bytes: &'static [u8]| async {
            handle
                .apply_attached_terminal_step_plan(
                    primary.clone(),
                    AttachedTerminalClientStepPlan {
                        actions: vec![TerminalClientLoopAction::ForwardToPane(bytes.to_vec())],
                        output_lines: Vec::new(),
                        output_line_style_spans: Vec::new(),
                        input_hangup: false,
                        output_hangup: false,
                        error_roles: Vec::new(),
                    },
                )
                .await
                .unwrap();
        };
        send(b"/agent-%1\r").await;
        if repair_overlay {
            // An overlay refusal does not itself install a human pause.
            for pause in [false, true] {
                if pause {
                    send(b"p").await;
                }
                let report = run_async_hook_side_effect_service(
                    &handle,
                    AsyncRuntimeSideEffectServiceConfig {
                        max_polls: 1,
                        drain_limit: 1,
                        idle_interval: Duration::from_millis(1),
                    },
                    |_, _| false,
                )
                .await
                .unwrap();
                assert_eq!(report.drained, 0, "only Resume can offer the hook");
            }
        }
        send(b"p").await;
        let hook_report = if drop_after_grant {
            let (held, observe) = oneshot::channel();
            let (_release, proceed) = oneshot::channel();
            {
                let worker =
                    run_async_hook_worker_with_held_grant_for_tests(&handle, held, proceed);
                tokio::pin!(worker);
                tokio::select! {
                    grant = tokio::time::timeout(Duration::from_secs(5), observe) => {
                        grant.unwrap().expect("retained hook must receive a grant");
                    }
                    result = &mut worker => panic!("worker finished before the grant barrier: {result:?}"),
                }
            }
            // A fresh worker poll observes non-issuance on the original claim.
            Some(
                run_async_hook_side_effect_service(
                    &handle,
                    AsyncRuntimeSideEffectServiceConfig {
                        max_polls: 1,
                        drain_limit: 1,
                        idle_interval: Duration::from_millis(1),
                    },
                    |_, _| false,
                )
                .await,
            )
        } else if blocking_hook {
            let (held, observe) = oneshot::channel();
            let (resume, proceed) = oneshot::channel();
            let verify_held = async {
                tokio::time::timeout(Duration::from_secs(5), observe)
                    .await
                    .unwrap()
                    .expect("blocking hook offer");
                assert!(
                    handle
                        .pending_agent_provider_tasks()
                        .await
                        .unwrap()
                        .is_empty()
                );
                assert!(
                    tokio::time::timeout(Duration::from_millis(20), started.notified())
                        .await
                        .is_err()
                );
                if pause_again {
                    send(b"p").await;
                }
                if let Some(alias) = &overlay_alias {
                    std::fs::remove_file(alias).unwrap();
                    std::os::unix::fs::symlink("second.toml", alias).unwrap();
                }
                if let Some(revoked) = &revoked {
                    use crate::control::{
                        ControlConnectionState, decode_control_frame, encode_control_body,
                    };
                    std::fs::write(&config, revoked).unwrap();
                    let reload = handle
                        .handle_control_input_for_connection_with_snapshots(
                            encode_control_body(r#"{"jsonrpc":"2.0","id":"retained-reload","method":"config/reload","params":{"idempotency_key":"revoke-retained-hook-audit"}}"#),
                            4096,
                            ControlConnectionState::trusted_existing_client(primary.clone()),
                            crate::storage::snapshot::SnapshotRepository::new(store.root().join("snapshots")),
                        )
                        .await
                        .unwrap();
                    let (body, _) = decode_control_frame(&reload.output, 4096).unwrap();
                    assert!(
                        body.contains("audit logging is required but disabled")
                            || body.contains(r#""operation":"reload""#),
                        "{body}"
                    );
                }
                if shutdown_at_grant {
                    handle.shutdown().await.unwrap();
                }
                resume.send(()).unwrap();
            };
            let run_hook = async {
                if hold_after_grant {
                    run_async_hook_worker_with_held_grant_for_tests(&handle, held, proceed).await
                } else {
                    run_async_hook_worker_with_held_offer_for_tests(&handle, held, proceed).await
                }
            };
            let (report, ()) = tokio::join!(run_hook, verify_held);
            Some(report)
        } else {
            None
        };
        let observed = tokio::time::timeout(
            if pause_again
                || drop_after_grant
                || revoke_audit
                || retarget_overlay
                || shutdown_at_grant
            {
                Duration::from_millis(20)
            } else {
                Duration::from_secs(5)
            },
            started.notified(),
        )
        .await;
        let before_release = handle.pending_agent_provider_tasks().await;
        release.notify_one();
        let pending = if observed.is_ok() {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let tasks = handle.pending_agent_provider_tasks().await.unwrap();
                    if !tasks.is_empty() {
                        break tasks;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .ok()
        } else {
            None
        };
        if !shutdown_at_grant {
            handle.shutdown().await.unwrap();
        }
        (hook_report, observed, before_release, pending)
    };
    let ((hook_report, observed, before_release, pending), mut exit) =
        tokio::join!(Box::pin(client), actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
    let marker_bytes = blocking_hook.then(|| std::fs::read(&marker));
    std::fs::remove_dir_all(store.root()).unwrap();
    if shutdown_at_grant {
        assert!(!exit.service.agent_command_is_active("%1"));
        assert!(exit.service.pending_agent_provider_tasks().is_empty());
        assert!(observed.is_err());
        assert_eq!(
            marker_bytes.unwrap().unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        let mut expected = original;
        expected[0].status = mez_agent::transcript::SteeringRecoveryStatus::NotSent;
        assert_eq!(
            exit.service.steering_presentation_receipts("%1").unwrap(),
            expected
        );
        let _slots: Vec<_> = (0..8)
            .map(|_| exit.service.reserve_agent_source_preparation().unwrap())
            .collect();
        return;
    }
    if revoke_audit {
        let report = hook_report.unwrap().unwrap();
        assert_eq!((report.drained, report.completed, report.failed), (1, 0, 1));
        assert_eq!((report.submitted_events, report.applied_events), (1, 0));
        assert!(
            matches!(exit.service.refused_program_hook_for_test(), Some(crate::runtime::AsyncHookEvent::ProgramLaunchRefused { receipt }) if !receipt.is_adopted())
        );
        assert_eq!(
            marker_bytes.unwrap().unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(observed.is_err());
        assert!(before_release.unwrap().is_empty());
        return;
    }
    if pause_again || drop_after_grant || retarget_overlay {
        assert_eq!(exit.service.agent_is_human_paused("%1"), pause_again);
        let report = hook_report.unwrap().unwrap();
        assert_eq!(report.drained, u64::from(!drop_after_grant));
        assert_eq!(report.completed, 0);
        assert_eq!(report.submitted_events, usize::from(!drop_after_grant));
        assert_eq!(
            marker_bytes.unwrap().unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(observed.is_err());
        assert!(before_release.unwrap().is_empty());
        let mut expected = original;
        expected[0].status = mez_agent::transcript::SteeringRecoveryStatus::NotSent;
        assert_eq!(
            exit.service.steering_presentation_receipts("%1").unwrap(),
            expected
        );
        return;
    }
    assert!(
        !exit.service.agent_is_human_paused("%1"),
        "browser did not clear Pause: {:?}",
        exit.service
            .primary_display_overlay()
            .and_then(|overlay| overlay.lines.first())
    );
    if let Some(report) = hook_report {
        let report = report.unwrap();
        assert_eq!(report.drained, 1, "blocking submit hook was not offered");
        assert_eq!(report.completed, 1);
        assert_eq!(report.applied_events, 1);
        assert_eq!(marker_bytes.unwrap().unwrap(), b"x");
    }
    observed.expect("browser Resume did not dispatch the retained history worker");
    assert!(before_release.unwrap().is_empty());
    let pending = pending.expect("history worker did not admit the retained prompt");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].pane_id, "%1");
    let turn = exit
        .service
        .agent_turn_ledger()
        .turn(&pending[0].turn_id)
        .unwrap();
    assert_eq!(turn.conversation_id, target.conversation_id);
    let receipts = exit
        .service
        .steering_receipts_for_tests(&pending[0].turn_id);
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].id, original[0].id);
    assert_eq!(receipts[0].input, "original paused steering");
}

/// A diagnostic failure after a real submit hook must not requeue the input.
#[test]
fn retained_steering_does_not_replay_after_hook_diagnostic_failure() {
    let (mut service, store, _) = queued_source(true);
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    let accepted = service
        .execute_agent_shell_command(&primary, "retain the original input")
        .unwrap();
    assert!(
        accepted.contains("\"command\":\"compacting\""),
        "{accepted}"
    );
    let original = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(original.len(), 1);
    service.cancel_current_agent_compaction_task("%1");

    let marker = store.root().join("retained-submit-hook-count");
    let mut layers = service.config_layers().to_vec();
    layers[0].text.push_str(&format!(
        "\n[hooks.counted_submit]\nevent = 'user_prompt_submit'\nprogram = '/bin/sh'\nargs = ['-c', 'printf x >> \"$1\"; exit 1', 'hook', {}]\non_failure = 'block'\n",
        serde_json::to_string(&marker).unwrap(),
    ));
    service.replace_config_layers(layers).unwrap();
    service.replace_event_log_for_tests(crate::protocol::event::EventLog::new(16, 1).unwrap());
    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    assert_eq!(std::fs::read(&marker).unwrap(), b"x");
    assert!(!service.agent_command_is_active("%1"));

    service.replace_event_log_for_tests(crate::protocol::event::EventLog::new(16, 8192).unwrap());
    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    assert_eq!(std::fs::read(&marker).unwrap(), b"x");
    assert!(
        service
            .take_pending_agent_prompt_history_for_tests()
            .is_empty()
    );
    let mut expected = original;
    expected[0].status = mez_agent::transcript::SteeringRecoveryStatus::NotSent;
    assert_eq!(
        service.steering_presentation_receipts("%1").unwrap(),
        expected
    );
    std::fs::remove_file(marker).unwrap();
}

#[test]
fn retained_steering_keeps_its_owner_when_project_overlay_is_refused() {
    let (mut service, store, _) = queued_source(true);
    let primary = service.session.layout_owner_client_id().unwrap().clone();
    let accepted = service
        .execute_agent_shell_command(&primary, "hold for overlay repair")
        .unwrap();
    assert!(
        accepted.contains("\"command\":\"compacting\""),
        "{accepted}"
    );
    let original = service.steering_presentation_receipts("%1").unwrap();
    assert_eq!(original.len(), 1);
    service.cancel_current_agent_compaction_task("%1");

    let project = store.root().join("refused-overlay-project");
    let overlay = project.join(".mezzanine");
    std::fs::create_dir_all(&overlay).unwrap();
    std::fs::write(overlay.join("config.toml"), "[unterminated\n").unwrap();
    service.set_pane_current_working_directory("%1", project);

    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    assert_eq!(
        service.steering_presentation_receipts("%1").unwrap(),
        original
    );
    assert!(visible(&service).contains("steeringretained,notsubmitted:"));
    assert!(
        service
            .take_pending_agent_prompt_history_for_tests()
            .is_empty()
    );

    let stopped = service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    assert!(stopped.contains("steering_cancelled=true"), "{stopped}");
    std::fs::remove_file(overlay.join("config.toml")).unwrap();
    assert!(!service.resume_agent_compaction_steering("%1").unwrap());
    let mut expected = original;
    expected[0].status = mez_agent::transcript::SteeringRecoveryStatus::NotSent;
    assert_eq!(
        service.steering_presentation_receipts("%1").unwrap(),
        expected
    );
}

async fn qualify_failed_compaction_ingress(
    service: RuntimeSessionService,
    event: crate::runtime::AgentCompactionEvent,
) -> (
    RuntimeSessionService,
    crate::Result<usize>,
    crate::Result<usize>,
    usize,
) {
    use crate::host::async_runtime::{
        AsyncRuntimeSessionActor, AsyncRuntimeSideEffectServiceConfig,
        run_async_hook_side_effect_service,
    };
    use crate::host::terminal::TerminalClientLoopConfig;
    use crate::runtime::{RuntimeEvent, RuntimeEventBatch};
    use mez_mux::{layout::Size, presentation::ClientViewRole};

    let (handle, actor) = AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
    let client = async {
        let mut first = RuntimeEventBatch::new();
        first.push(RuntimeEvent::AgentCompaction(event.clone()));
        let applied = handle
            .submit_runtime_events(first)
            .await
            .map(|report| report.applied);
        let mut repeated = RuntimeEventBatch::new();
        repeated.push(RuntimeEvent::AgentCompaction(event));
        let duplicate = handle
            .submit_runtime_events(repeated)
            .await
            .map(|report| report.applied);
        let settled = std::cell::Cell::new(false);
        let drive_hooks = run_async_hook_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                drain_limit: 8,
                idle_interval: std::time::Duration::from_millis(5),
                ..Default::default()
            },
            |_, _| settled.get(),
        );
        // Applying the final program result only queues the policy observation.
        // Observe refusal from the joined continuation before ending the actor.
        let observe_settlement = async {
            loop {
                let view = handle
                    .render_client_view(
                        ClientViewRole::Primary,
                        Size::new(100, 30).unwrap(),
                        TerminalClientLoopConfig::default(),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                let text: String = view
                    .lines
                    .iter()
                    .flat_map(|line| line.split_whitespace())
                    .collect();
                if text.contains("steeringretained,notsubmitted:") {
                    settled.set(true);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        let hooks = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (hooks, ()) = tokio::try_join!(drive_hooks, async {
                observe_settlement.await;
                Ok(())
            })?;
            Ok::<_, MezError>(hooks)
        })
        .await
        .expect("blocking hook continuation did not settle before shutdown")
        .unwrap();
        assert_eq!(hooks.completed, 2);
        assert_eq!(hooks.failed, 0, "both programs must return a result");
        assert_eq!(hooks.applied_events, 2);
        handle.shutdown().await.unwrap();
        (applied, duplicate, hooks.drained as usize)
    };
    let ((applied, duplicate, hook_dispatches), exit) = tokio::join!(client, actor.run());
    (exit.service, applied, duplicate, hook_dispatches)
}

/// A failed concrete invocation retains its count across supervised backoff;
/// refusing the retry's timer cannot erase the original operation diagnostics.
#[test]
fn runtime_compaction_failure_diagnostics_survive_retry_timer_refusal() {
    let (mut service, _, _) = replay_observed::queued();
    let calls = run_runtime_test_compaction_wave(
        &mut service,
        "%1",
        Err(MezError::new(
            crate::MezErrorKind::Io,
            "offline transport failed",
        )),
    );
    assert_eq!(calls.len(), 1);
    let generation = service
        .pending_agent_compaction_task_generation("%1")
        .unwrap();
    assert!(
        service
            .agent_compaction_retry_delay("%1", generation)
            .is_some()
    );
    assert!(
        service
            .fail_agent_compaction_retry_admission("%1", generation)
            .unwrap()
    );
    assert!(!service.agent_is_compacting("%1"));
    assert_facts(&service, generation, "1", "1");
}

/// Internal source loss refuses before credentials. The surviving task identity
/// supplies operation/dispatch observations; missing model counters stay unknown.
#[test]
fn runtime_compaction_failure_diagnostics_mark_lost_source_counters_unknown() {
    let (mut service, _, _) = replay_observed::queued();
    let mut task = service.take_pending_agent_compaction_task("%1").unwrap();
    task.replay_source = None;
    service.queue_agent_compaction_task(task);
    let generation = service
        .pending_agent_compaction_task_generation("%1")
        .unwrap();
    let error = service
        .claim_agent_compaction_task("%1", generation)
        .expect_err("missing source cannot construct a worker");
    assert!(error.message().contains("source"));
    assert!(!service.agent_is_compacting("%1"));
    assert_facts(&service, generation, "unknown", "unknown");
    assert!(visible(&service).contains("phase=unavailable"));
}
