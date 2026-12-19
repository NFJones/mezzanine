//! Original semantic-source custody before physical worker issuance.
//!
//! These are controller metadata and actual lower reservation controls, not disk
//! durability or provider-claim proofs. Actor tests separately run real planning,
//! private SQLite and worker joins. No accepted fact is fabricated here.

use super::super::fixtures::messaging_test_execution;
use super::*;

/// Captures one genuinely planned allowed action in its original chronology.
/// Only unissued admission/cancellation is exercised by this metadata fixture.
fn queued(
    tracked: bool,
) -> (
    RuntimeSessionService,
    AgentTurnRecord,
    crate::runtime::agent::RuntimeMessageActionSource,
    mez_core::ids::ClientId,
) {
    let (mut service, parent, peer, primary) = fixture_with_primary();
    service.enable_stored_message_actions().unwrap();
    let action = AgentAction {
        id: "queued-source".into(),
        payload: AgentActionPayload::SendMessage {
            recipient: format!("agent:{}", peer.agent_id),
            scope: Some("session".into()),
            content_type: "text/plain; charset=utf-8".into(),
            payload: "original metadata-only source".into(),
            correlation_id: None,
            expect_reply: tracked,
        },
    };
    let planned = mez_agent::plan_action_result(
        &parent,
        &action,
        mez_agent::ActionPlanningInput {
            approval_policy: mez_agent::ApprovalPolicy::AutoAllow,
            message_rule_decision: Some(mez_agent::permissions::RuleDecision::Allow),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(planned.status, ActionStatus::Running);
    let mut execution =
        messaging_test_execution(&parent, &action, planned, AgentTurnState::Running);
    service
        .append_agent_execution_chronology(&parent, &execution)
        .unwrap();
    service
        .execute_running_message_actions_for_turn(&parent, &mut execution)
        .unwrap();
    let source = service.pending_stored_message_actions().pop().unwrap();
    (service, parent, source, primary)
}

/// Prepared originals cannot be called rejected before their exact cancellation.
/// Re-selection retains semantic permission but allocates a new preparation; an
/// old cancelled capability cannot cancel its replacement or free its budget.
#[test]
fn native_message_source_preparation_reselection_requires_exact_allocation() {
    for tracked in [false, true] {
        let (mut service, _, source, _) = queued(tracked);
        let first = service
            .prepare_stored_message_action(&source, current_unix_millis())
            .unwrap();
        assert!(service.message_service().has_unpublished_acceptance());
        assert!(
            service
                .reject_queued_stored_message_action(
                    &source,
                    mez_agent::messaging::MessageError::invalid_state("not absence")
                )
                .is_err()
        );
        service.cancel_stored_message_preparation(&first).unwrap();
        assert!(!service.message_service().has_unpublished_acceptance());
        let second = service
            .prepare_stored_message_action(&source, current_unix_millis())
            .unwrap();
        let usage = service.tracked_message_request_usage();
        assert!(service.cancel_stored_message_preparation(&first).is_err());
        assert_eq!(service.tracked_message_request_usage(), usage);
        assert!(service.message_service().has_unpublished_acceptance());
        service.cancel_stored_message_preparation(&second).unwrap();
        assert!(!service.message_service().has_unpublished_acceptance());
    }
}

/// A trusted project-authority change cannot move an unissued original grant to
/// the new sender binding even when its public ID and numeric floor are stable.
/// No lower occurrence or receiver input is admitted by this rejected selection.
#[test]
fn native_message_source_rejects_sender_authority_rebinding_before_selection() {
    let (mut service, parent, source, _) = queued(true);
    let sender = AgentId::opaque(parent.agent_id.clone()).unwrap();
    service
        .message_service_mut()
        .rebind_agent_project_scope(
            &sender,
            Some(
                mez_agent::messaging::ProjectScopeId::from_canonical_root_bytes(
                    b"/different/source-project",
                ),
            ),
        )
        .unwrap();
    assert!(
        service
            .prepare_stored_message_action(&source, current_unix_millis())
            .is_err()
    );
    assert!(!service.message_service().has_unpublished_acceptance());
    assert_eq!(service.tracked_message_request_usage(), ((0, 0, 0), 0));
}

/// Snapshot replacement must fence queued semantics before any lower reservation.
/// Real Stop cancels both a queued source and a prepared never-issued original;
/// no private capability or lower charge may survive as replacement authority.
#[test]
fn native_message_source_restore_fence_precedes_reservation_and_stop_cancels_prepared() {
    for prepared in [false, true] {
        let (mut service, parent, source, primary) = queued(true);
        let admission = prepared.then(|| {
            service
                .prepare_stored_message_action(&source, current_unix_millis())
                .unwrap()
        });
        let before = service.message_service().snapshot_state().unwrap();
        assert!(
            service
                .retire_runtime_message_transfers_for_restore()
                .is_err()
        );
        assert_eq!(service.message_service().snapshot_state().unwrap(), before);
        service
            .execute_agent_shell_command(&primary, "/stop")
            .unwrap();
        assert!(!service.message_service().has_unpublished_acceptance());
        assert!(service.pending_stored_message_actions().is_empty());
        assert_eq!(service.tracked_message_request_usage(), ((0, 0, 0), 0));
        if let Some(admission) = admission {
            assert!(
                service
                    .cancel_stored_message_preparation(&admission)
                    .is_err()
            );
        }
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&parent.turn_id)
                .unwrap()
                .state,
            AgentTurnState::Interrupted
        );
    }
}

/// Keep both lanes eligible for two bursts. Real waiting turns supply the
/// reverse edges; copying their correlation onto bulk mail grants no priority.
/// Observe actual lower acceptance, not the order of a readiness query.
#[test]
fn native_message_mixed_pressure_admits_bulk_every_fourth_acceptance() {
    let (mut service, responder, _, primary) = fixture_with_primary();
    service.configure_agent_scheduler_limit(10).unwrap();
    service.enable_message_pressure_admission();
    let mut questions = Vec::new();
    for index in 2..=8 {
        let pane = format!("%{index}");
        service.session.new_window(&primary, &pane, true).unwrap();
        service.session.set_pane_live_state(&pane, false).unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume(&pane)
            .unwrap();
        service
            .set_pane_approval_policy_override(&pane, Some(mez_agent::ApprovalPolicy::AutoAllow));
        let started = service
            .start_agent_prompt_turn(&pane, "request an answer")
            .unwrap();
        let requester = service
            .agent_turn_ledger()
            .turn(&started.turn_id)
            .unwrap()
            .clone();
        let id = send(&mut service, &requester, &responder.agent_id, true);
        wait(&mut service, &requester, &id, None);
        questions.push((requester.agent_id, id));
    }
    let mut destinations = Vec::new();
    for _ in 0..2 {
        let bulk = service
            .message_service_mut()
            .register_agent(None, None, "bulk", vec![]);
        destinations.push((bulk.agent_id.to_string(), questions[0].1.clone()));
    }
    destinations.extend(questions.into_iter().rev());
    let actions = destinations
        .into_iter()
        .enumerate()
        .map(|(index, (target, id))| AgentAction {
            id: format!("action-{}", index + 1),
            payload: AgentActionPayload::SendMessage {
                recipient: format!("agent:{target}"),
                scope: Some("session".into()),
                content_type: "text/plain; charset=utf-8".into(),
                payload: if index < 2 { "bulk" } else { "reply" }.into(),
                correlation_id: Some(id),
                expect_reply: false,
            },
        })
        .collect::<Vec<_>>();
    service.enable_stored_message_actions().unwrap();
    let queued = service
        .execute_agent_turn_with_provider(
            &responder.turn_id,
            &RuntimeBatchProvider {
                response: mez_agent::ModelResponse {
                    provider: "runtime-batch".into(),
                    model: "test".into(),
                    raw_text: "mixed admission".into(),
                    usage: Default::default(),
                    latest_request_usage: None,
                    quota_usage: Default::default(),
                    action_batch: Some(mez_agent::MaapBatch {
                        rationale: "answer waiting peers and send ordinary work".into(),
                        actions,
                    }),
                    provider_transcript_events: vec![],
                },
            },
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();
    assert_eq!(queued.action_results.len(), 9);
    assert_eq!(service.staged_message_count_for_tests(), 9);
    let mut order = Vec::new();
    for remaining in (1..=9).rev() {
        let sequence = service.message_service().next_message_sequence();
        let sources = service.pending_stored_message_actions();
        assert_eq!(sources.len(), remaining);
        let source = &sources[0];
        let admission = service
            .prepare_stored_message_action(source, current_unix_millis())
            .unwrap();
        let mut commit = None;
        service
            .start_stored_message_action(&admission, None, |messages, ticket, requests| {
                assert!(requests.is_none());
                let write = messages.begin_acceptance_write(ticket)?;
                let mez_agent::messaging::MessageAcceptanceWriteOutcome::Committed(fact) =
                    write.persist(&mut Commit)
                else {
                    panic!("test port refused the selected original")
                };
                commit = Some(fact);
                Ok(())
            })
            .unwrap();
        let fact = commit.unwrap();
        service
            .adopt_stored_message_action(&admission, |messages, _| {
                Ok(messages.publish_acceptance(&fact)?.0)
            })
            .unwrap();
        let state = service.message_service().snapshot_state().unwrap();
        assert_eq!(state.next_sequence, sequence + 1);
        // The acceptance index is sorted by ID, not by commit order.
        let latest = state.retained_messages.last().unwrap();
        assert_eq!(latest.sequence, sequence);
        order.push(latest.envelope.payload.clone());
    }
    assert_eq!(
        order,
        [
            "reply", "reply", "reply", "bulk", "reply", "reply", "reply", "bulk", "reply"
        ]
    );
}

/// A prepare-stage hard capacity refusal cannot loop on an expired waiter
/// deadline. It returns typed provably-unaccepted capacity feedback and records
/// the spent pressure decision for the same release generation.
#[test]
fn native_message_hard_prepare_capacity_refusal_is_bounded_and_typed() {
    let (mut service, parent, peer, _) =
        fixture_with_primary_pending_limits(Some(mez_agent::messaging::PendingDeliveryLimits {
            messages: 8,
            payload_bytes: 16,
            recipient_obligations: 8,
            per_recipient: 4,
            auxiliary_bytes: 16 * 1024,
        }));
    service.shorten_pressure_deadline_for_tests();
    service.enable_message_pressure_admission();
    service.enable_stored_message_actions().unwrap();
    let action = AgentAction {
        id: "hard-limit-source".into(),
        payload: AgentActionPayload::SendMessage {
            recipient: format!("agent:{}", peer.agent_id),
            scope: Some("session".into()),
            content_type: "text/plain; charset=utf-8".into(),
            payload: "payload larger than the pending hard limit".into(),
            correlation_id: None,
            expect_reply: false,
        },
    };
    let planned = mez_agent::plan_action_result(
        &parent,
        &action,
        mez_agent::ActionPlanningInput {
            approval_policy: mez_agent::ApprovalPolicy::AutoAllow,
            message_rule_decision: Some(mez_agent::permissions::RuleDecision::Allow),
            ..Default::default()
        },
    )
    .unwrap();
    let mut execution =
        messaging_test_execution(&parent, &action, planned, AgentTurnState::Running);
    service
        .append_agent_execution_chronology(&parent, &execution)
        .unwrap();
    service
        .execute_running_message_actions_for_turn(&parent, &mut execution)
        .unwrap();
    let source = service.pending_stored_message_actions().pop().unwrap();
    assert!(
        service
            .select_stored_message_action(&source, current_unix_millis())
            .unwrap()
            .is_none(),
        "first hard-limit refusal parks one bounded pressure waiter"
    );
    std::thread::sleep(std::time::Duration::from_millis(150));
    let error = match service.select_stored_message_action(&source, current_unix_millis()) {
        Err(error) => error,
        Ok(_) => panic!("expired hard-limit waiter must refuse with capacity"),
    };
    assert!(
        error.is_message_capacity(),
        "expired hard-limit waiter must return typed capacity feedback"
    );
    assert!(service.current_pressure_decision_spent_for_tests(&parent.turn_id));
    let error = match service.select_stored_message_action(&source, current_unix_millis()) {
        Err(error) => error,
        Ok(_) => panic!("spent pressure decision must remain bounded"),
    };
    assert!(error.is_message_capacity());
    service
        .reject_queued_stored_message_action(
            &source,
            mez_agent::messaging::MessageError::new(
                mez_agent::messaging::MessageErrorKind::Capacity,
                "payload exceeds pending hard capacity",
            ),
        )
        .unwrap();
}

/// A readiness sweep never materializes an unbounded list of queued senders.
/// Rotation still considers the bounded eligible set before exposing 16.
#[test]
fn native_message_admission_sweep_exposes_at_most_sixteen_candidates() {
    let (mut service, parent, _, _) = fixture_with_primary();
    service.configure_agent_scheduler_limit(20).unwrap();
    service.enable_stored_message_actions().unwrap();
    let destinations = (0..18)
        .map(|index| {
            service
                .message_service_mut()
                .register_agent(None, None, format!("sweep-{index}"), vec![])
                .agent_id
                .to_string()
        })
        .collect::<Vec<_>>();
    let actions = destinations
        .into_iter()
        .enumerate()
        .map(|(index, target)| AgentAction {
            id: format!("sweep-action-{}", index + 1),
            payload: AgentActionPayload::SendMessage {
                recipient: format!("agent:{target}"),
                scope: Some("session".into()),
                content_type: "text/plain; charset=utf-8".into(),
                payload: "bounded candidate".into(),
                correlation_id: None,
                expect_reply: false,
            },
        })
        .collect::<Vec<_>>();
    let queued = service
        .execute_agent_turn_with_provider(
            &parent.turn_id,
            &RuntimeBatchProvider {
                response: mez_agent::ModelResponse {
                    provider: "runtime-batch".into(),
                    model: "test".into(),
                    raw_text: "bounded admission sweep".into(),
                    usage: Default::default(),
                    latest_request_usage: None,
                    quota_usage: Default::default(),
                    action_batch: Some(mez_agent::MaapBatch {
                        rationale: "fill the bounded admission candidate set".into(),
                        actions,
                    }),
                    provider_transcript_events: vec![],
                },
            },
            runtime_model_profile("runtime-batch", "test"),
        )
        .unwrap();
    assert_eq!(queued.action_results.len(), 18);
    assert_eq!(service.staged_message_count_for_tests(), 18);
    let candidates = service.pending_stored_message_actions();
    assert_eq!(candidates.len(), 16);
    assert_eq!(
        candidates
            .iter()
            .map(|source| format!("{source:?}"))
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        16
    );
}

/// A recoverable metadata budget is admission pressure, not a terminal
/// transport failure. The exact original stays owned until a real recipient
/// commit releases enough capacity.
#[test]
fn native_message_metadata_pressure_parks_and_recovers_original() {
    let (mut service, parent, peer, _) =
        fixture_with_primary_pending_limits(Some(mez_agent::messaging::PendingDeliveryLimits {
            messages: 8,
            payload_bytes: 16 * 1024,
            recipient_obligations: 8,
            per_recipient: 4,
            auxiliary_bytes: 4_500,
        }));
    service.enable_message_pressure_admission();
    let now = current_unix_millis();
    let filler_sender =
        service
            .message_service_mut()
            .register_agent(None, None, "metadata-filler-sender", vec![]);
    let filler_target =
        service
            .message_service_mut()
            .register_agent(None, None, "metadata-filler-target", vec![]);
    service
        .message_service_mut()
        .subscribe(&filler_target.agent_id)
        .unwrap();
    service
        .message_service_mut()
        .accept_at_with_scope(
            &filler_sender.agent_id,
            Envelope {
                protocol: "mmp/1",
                id: "metadata-filler".into(),
                message_type: "send".into(),
                time: format!("runtime:{now}"),
                sender: filler_sender.clone(),
                recipient: mez_agent::messaging::Recipient::Agent(filler_target.agent_id.clone()),
                correlation_id: None,
                ttl_ms: None,
                content_type: "text/plain; charset=utf-8".into(),
                payload: "hold metadata capacity".into(),
                extension_fields: vec![],
            },
            MessageScope::Session,
            now,
        )
        .unwrap();
    service.enable_stored_message_actions().unwrap();
    let execution = execute(
        &mut service,
        &parent,
        AgentAction {
            id: "blocked-metadata-send".into(),
            payload: AgentActionPayload::SendMessage {
                expect_reply: false,
                recipient: format!("agent:{}", peer.agent_id),
                scope: Some("session".into()),
                content_type: "text/plain; charset=utf-8".into(),
                payload: "second authorized action body".into(),
                correlation_id: None,
            },
        },
    );
    assert_eq!(execution.action_results[0].status, ActionStatus::Running);
    let source = service.pending_stored_message_actions().pop().unwrap();
    assert!(
        service
            .select_stored_message_action(&source, current_unix_millis())
            .unwrap()
            .is_none(),
        "metadata pressure must retain the original as pending admission"
    );
    assert!(service.has_pending_stored_message_actions());
    let selected = service
        .message_service_mut()
        .receive_subscribed(&filler_target.agent_id, current_unix_millis(), 10)
        .unwrap();
    assert_eq!(selected.messages.len(), 1);
    let sequence = selected.messages[0].sequence;
    service
        .message_service_mut()
        .advance_subscription(&filler_target.agent_id, sequence)
        .unwrap();
    let admission = service
        .select_stored_message_action(&source, current_unix_millis())
        .unwrap()
        .expect("parked original must be admissible after capacity returns");
    service
        .cancel_stored_message_preparation(&admission)
        .unwrap();
    service
        .cancel_queued_stored_message_actions(Some(&parent.turn_id))
        .unwrap();
    service.terminate_all_pane_processes().unwrap();
}

/// Synchronous lower port for admission ordering, not a disk durability proof.
struct Commit;
impl mez_agent::messaging::MessageAcceptanceStore for Commit {
    fn commit(
        &mut self,
        _: &mez_agent::messaging::MessageAcceptanceWrite,
    ) -> std::result::Result<(), mez_agent::messaging::MessageAcceptanceStoreError> {
        Ok(())
    }
}

/// A completed original keeps its exact wake when scheduler admission is full,
/// then reacquires capacity without repeating acceptance when the limit changes.
/// This controlled lower port exercises scheduler ownership only; the separate
/// actor tests prove the actual SQLite commit and worker lifecycle.
#[test]
fn native_message_source_keeps_original_continuation_when_ready_queue_is_full() {
    use mez_agent::messaging::MessageAcceptanceWriteOutcome;

    let (mut service, parent, source, _) = queued(false);
    service
        .agent_scheduler_mut()
        .wait_running(&parent.turn_id)
        .unwrap();
    service
        .agent_turn_ledger_mut()
        .finish_turn(&parent.turn_id, AgentTurnState::Blocked)
        .unwrap();
    service
        .configure_agent_scheduler_queue_limits(1, 1)
        .unwrap();
    let admission = service
        .prepare_stored_message_action(&source, current_unix_millis())
        .unwrap();
    let mut commit = None;
    service
        .start_stored_message_action(&admission, None, |messages, ticket, requests| {
            assert!(requests.is_none());
            let write = messages.begin_acceptance_write(ticket)?;
            let MessageAcceptanceWriteOutcome::Committed(fact) = write.persist(&mut Commit) else {
                panic!("lower test port must qualify the original")
            };
            commit = Some(fact);
            Ok(())
        })
        .unwrap();
    let fact = commit.unwrap();
    service
        .adopt_stored_message_action(&admission, |messages, _| {
            Ok(messages.publish_acceptance(&fact)?.0)
        })
        .unwrap();
    service.project_stored_message_action(&source).unwrap();
    assert!(service.stored_message_continuation_needs_wake());
    service.recover_stored_message_continuations().unwrap();
    assert!(service.stored_message_continuation_needs_wake());
    assert!(
        service
            .agent_scheduler()
            .waiting_turns()
            .any(|work| work.turn_id == parent.turn_id)
    );
    let accepted = service
        .message_service()
        .snapshot_state()
        .unwrap()
        .accepted_messages
        .len();
    service
        .configure_agent_scheduler_queue_limits(1000, 1024 * 1024)
        .unwrap();
    service.recover_stored_message_continuations().unwrap();
    assert!(!service.stored_message_continuation_needs_wake());
    assert!(
        !service
            .agent_scheduler()
            .waiting_turns()
            .any(|work| work.turn_id == parent.turn_id)
    );
    service
        .adopt_stored_message_action(&admission, |_, _| panic!("recovery must not republish"))
        .unwrap();
    assert_eq!(
        service
            .message_service()
            .snapshot_state()
            .unwrap()
            .accepted_messages
            .len(),
        accepted
    );
}
