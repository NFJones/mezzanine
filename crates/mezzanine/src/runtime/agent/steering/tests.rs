//! Ordinary receipt identity and settlement regressions using real runtime ingress.

use super::*;

/// Recovery count and byte limits may age historical evidence out, but cannot
/// drop a newly admitted or not-sent live occurrence before its first display
/// and durable publication. Reconciliation must install its exact identity once.
#[test]
fn steering_receipts_live_settlement_survives_recovery_history_pressure() {
    use mez_agent::transcript::{SteeringRecoveryReceipt, SteeringRecoveryStatus};
    for bytes in [false, true] {
        for admitted in [false, true] {
            let (mut service, turn) = fixture();
            let history = if bytes {
                vec![SteeringRecoveryReceipt {
                    occurrence: Default::default(),
                    id: "old-large".into(),
                    acceptance_order: 1,
                    turn_id: None,
                    event_sequence: None,
                    display: "x".repeat(mez_agent::transcript::STEERING_RECOVERY_BYTES),
                    status: SteeringRecoveryStatus::NotSent,
                }]
            } else {
                (1..=128)
                    .map(|order| SteeringRecoveryReceipt {
                        occurrence: Default::default(),
                        id: format!("old-{order}"),
                        acceptance_order: order,
                        turn_id: None,
                        event_sequence: None,
                        display: "older evidence".into(),
                        status: SteeringRecoveryStatus::NotSent,
                    })
                    .collect()
            };
            service
                .restore_steering_recovery("%1", &turn.conversation_id, &history)
                .unwrap();
            // These older occurrences have already been displayed on this surface.
            service
                .install_replayed_steering_receipt_ids(
                    "%1",
                    &turn.conversation_id,
                    history.iter().map(|entry| entry.id.clone()).collect(),
                )
                .unwrap();
            let root = std::env::temp_dir().join(format!(
                "mez-steering-pressure-{}",
                crate::storage::token_usage::new_token_usage_event_id()
            ));
            let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
            service.set_agent_transcript_store(store.clone());
            service.presentation.occurrence_clock_millis = Some(Some(1234));
            service
                .inject_agent_steering_with_display("%1", "fresh input", "fresh display")
                .unwrap();
            let occurrence = service.steering_receipts_for_tests(&turn.turn_id)[0].clone();
            assert_eq!(occurrence.occurrence.unix_millis, Some(1234));
            service.presentation.occurrence_clock_millis = Some(Some(9000));
            if admitted {
                service
                    .agent
                    .steering_receipts
                    .get_mut(&turn.turn_id)
                    .unwrap()
                    .admit(7, &BTreeSet::from([occurrence.sequence]));
                service.request_steering_presentation("%1");
            } else {
                service.settle_steering_receipts(&turn.turn_id);
            }
            service.request_steering_presentation("%1");
            let text = service
                .agent_pane_screen("%1")
                .unwrap()
                .normal_content_lines()
                .join("\n");
            assert_eq!(text.matches("fresh display").count(), 1, "{text}");
            assert!(!text.contains("[pending]"), "{text}");
            let writes = service
                .drain_transcript_persistence_transition()
                .side_effects;
            let mut published = 0;
            for effect in writes {
                if let crate::runtime::RuntimeSideEffect::PersistSteeringPresentation {
                    entry,
                    ..
                } = effect
                {
                    let source = crate::storage::transcript::steering::Source::decode(
                        entry.source_text.as_deref().unwrap(),
                    )
                    .unwrap();
                    if source.receipt.id == occurrence.id {
                        assert_eq!(source.receipt.occurrence, occurrence.occurrence);
                        assert_eq!(
                            entry.presentation.as_ref().unwrap().occurrence,
                            occurrence.occurrence
                        );
                        published += 1;
                        store.append_presentation_many(&[*entry]).unwrap();
                    }
                }
            }
            assert_eq!(published, 1);
            assert_eq!(
                store
                    .inspect_presentation(&turn.conversation_id)
                    .unwrap()
                    .iter()
                    .filter(|entry| entry.source_content_type.as_deref()
                        == Some(crate::storage::transcript::steering::CONTENT_TYPE))
                    .filter(
                        |entry| crate::storage::transcript::steering::Source::decode(
                            entry.source_text.as_deref().unwrap()
                        )
                        .unwrap()
                        .receipt
                        .id == occurrence.id
                    )
                    .count(),
                1
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }
}

/// Promotion retains exact authored CRLF/trailing newlines in source selection,
/// while an already captured pending selection remains frozen and independently
/// copyable. Reading either view cannot acknowledge or reinsert model input.
#[test]
fn steering_receipts_source_copy_survives_promotion_and_frozen_selection() {
    let (mut service, turn) = fixture();
    let display = "雪e\u{301} exact source\r\nsecond line\n\n";
    service
        .inject_agent_steering_with_display("%1", "exact input", display)
        .unwrap();
    let select = |screen: &mez_terminal::TerminalScreen, label: &str| {
        let row = screen
            .normal_content_lines()
            .iter()
            .position(|line| line.contains(label))
            .unwrap();
        let mut copy = crate::host::terminal::CopyMode::from_screen(screen, 24).unwrap();
        copy.set_agent_surface(true);
        copy.scroll_to_top();
        copy.move_cursor_by(row as isize, 0);
        copy.begin_keyboard_selection();
        copy.scroll_to_bottom();
        copy
    };
    let pending = select(service.agent_pane_screen("%1").unwrap(), "[pending]");
    let frozen = pending.clone();
    let context = service.agent_turn_contexts()[&turn.turn_id].clone();
    let sequence = service.steering_receipts_for_tests(&turn.turn_id)[0].sequence;
    service
        .agent
        .steering_receipts
        .get_mut(&turn.turn_id)
        .unwrap()
        .admit(7, &BTreeSet::from([sequence]));
    service.request_steering_presentation("%1");
    let promoted = select(service.agent_pane_screen("%1").unwrap(), "user> 雪");
    for copy in [&pending, &promoted] {
        assert_eq!(
            copy.copy_selection_with_format(crate::host::terminal::CopySelectionFormat::Source)
                .unwrap(),
            display
        );
    }
    assert_eq!(pending, frozen);
    assert_eq!(service.agent_turn_contexts()[&turn.turn_id], context);
    assert!(
        !service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n")
            .contains("[pending]")
    );
}

/// A visible promoted occurrence cannot be reconstructed from older durable
/// history while its exact write is outstanding. Settlement releases resize
/// admission, and the worker then preserves exactly one normal user row.
#[test]
fn steering_receipts_promoted_write_fences_async_resize_until_settlement() {
    let (mut service, turn) = fixture();
    let root = std::env::temp_dir().join(format!(
        "mez-steering-resize-fence-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
    service.set_agent_transcript_store(store.clone());
    service
        .append_agent_user_prompt_to_terminal_buffer("%1", "earlier durable source")
        .unwrap();
    service
        .inject_agent_steering_with_display("%1", "exact input", "promoted guidance")
        .unwrap();
    let sequence = service.steering_receipts_for_tests(&turn.turn_id)[0].sequence;
    service
        .agent
        .steering_receipts
        .get_mut(&turn.turn_id)
        .unwrap()
        .admit(7, &BTreeSet::from([sequence]));
    service.request_steering_presentation("%1");
    let effect = service
        .drain_transcript_persistence_transition()
        .side_effects
        .into_iter()
        .find(|effect| {
            matches!(
                effect,
                crate::runtime::RuntimeSideEffect::PersistSteeringPresentation { .. }
            )
        })
        .unwrap();
    service
        .apply_pane_resize_completion_event("%1", mez_mux::layout::Size::new(40, 24).unwrap())
        .unwrap();
    assert!(
        service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .is_none()
    );
    let text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(text.matches("user> promoted guidance").count(), 1, "{text}");
    let crate::runtime::RuntimeSideEffect::PersistSteeringPresentation {
        entry,
        generation,
        path,
        ..
    } = effect
    else {
        unreachable!();
    };
    store
        .append_presentation_many(std::slice::from_ref(entry.as_ref()))
        .unwrap();
    let source =
        crate::storage::transcript::steering::Source::decode(entry.source_text.as_deref().unwrap())
            .unwrap();
    let transition = service
        .apply_persistence_transition(
            crate::runtime::PersistenceEvent::SteeringPresentationSettled {
                conversation_id: turn.conversation_id.clone(),
                receipt_id: source.receipt.id,
                generation,
                path,
                success: true,
            },
        )
        .unwrap();
    assert!(transition.side_effects.iter().any(|effect| matches!(
        effect,
        crate::runtime::RuntimeSideEffect::DispatchAgentPresentationResize { .. }
    )));
    let work = service
        .take_agent_presentation_resize_work("%1")
        .unwrap()
        .unwrap();
    let result = RuntimeSessionService::build_agent_presentation_resize(work)
        .unwrap()
        .unwrap();
    assert!(
        service
            .apply_agent_presentation_resize_result(result)
            .unwrap()
    );
    let text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(text.matches("user> promoted guidance").count(), 1, "{text}");
    std::fs::remove_dir_all(root).unwrap();
}

/// Partial acknowledgement removes only the consumed occurrence. A failed
/// promotion install retries on the persistence drain without duplicating its
/// user row, acknowledging newer equal text, or changing canonical chronology.
#[test]
fn steering_receipts_promotion_failure_retries_only_display_once() {
    let (mut service, turn) = fixture();
    for display in ["first display", "second display"] {
        service
            .inject_agent_steering_with_display("%1", "same input", display)
            .unwrap();
    }
    let before = service.agent_turn_contexts()[&turn.turn_id].clone();
    let sequence = service.steering_receipts_for_tests(&turn.turn_id)[0].sequence;
    service
        .agent
        .steering_receipts
        .get_mut(&turn.turn_id)
        .unwrap()
        .admit(7, &BTreeSet::from([sequence]));
    service.fail_agent_presentation_install_for_tests(0);
    service.request_steering_presentation("%1");
    // Model the scheduled retry deadline rather than bypassing paced recovery
    // with a fresh explicit request or depending on elapsed fixture wall time.
    service.make_steering_presentation_retries_due_for_tests();
    service.drain_transcript_persistence_transition();
    let text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(text.matches("user> first display").count(), 1, "{text}");
    assert_eq!(
        text.matches("user> [pending] second display").count(),
        1,
        "{text}"
    );
    assert!(!text.contains("[pending] first display"), "{text}");
    assert_eq!(service.agent_turn_contexts()[&turn.turn_id], before);
    assert_eq!(
        service.steering_receipts_for_tests(&turn.turn_id)[1].status,
        Status::Pending
    );
}

/// A failed post-transfer commit with no peer mail must terminally settle its
/// exact partial turn rather than leave pending input without runnable ownership.
#[test]
fn steering_receipts_failed_deferred_context_commit_settles_partial_owner() {
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let primary = service
        .attach_primary(
            "primary",
            true,
            mez_mux::layout::Size::new(80, 24).unwrap(),
            120,
        )
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.mark_agent_compacting_for_tests("%1", 1);
    service
        .execute_agent_shell_command(&primary, "deferred occurrence")
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    let dispatch = service
        .take_pending_agent_prompt_history_for_tests()
        .remove(0);
    assert!(service.claim_agent_prompt_history_preparation(&dispatch));
    service.fail_next_peer_message_receive_after_context_storage_for_tests();
    let history =
        crate::runtime::execute_runtime_agent_prompt_history_work(dispatch.history_work.clone());
    assert!(
        service
            .complete_agent_prompt_history_preparation(&dispatch, history)
            .is_err()
    );
    assert_eq!(
        service.agent_turn_ledger().turn("turn-1").unwrap().state,
        mez_agent::AgentTurnState::Failed
    );
    assert_eq!(
        service.steering_receipts_for_tests("turn-1")[0].id,
        dispatch.steering_receipts[0].id
    );
    assert_eq!(
        service.steering_receipts_for_tests("turn-1")[0].status,
        Status::NotSent
    );
    assert!(!service.agent_work_is_scheduled("turn-1"));
    assert!(!service.agent_provider_task_is_owned("turn-1"));
    assert!(
        !service
            .complete_agent_prompt_history_preparation(
                &dispatch,
                crate::runtime::execute_runtime_agent_prompt_history_work(
                    dispatch.history_work.clone()
                )
            )
            .unwrap()
    );
    assert_eq!(service.agent_turn_ledger().turns().len(), 1);
}

/// Interrupted persistence may fail after the terminal ledger transition. The
/// receipts must settle first, preserve positive admission, and retain exact
/// continuation context independently of the failed durable write.
#[test]
fn steering_receipts_interrupted_persistence_failure_preserves_terminal_evidence() {
    let root = std::env::temp_dir().join(format!(
        "mez-steering-interrupt-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    service.set_agent_transcript_store(store.clone());
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let started = service.start_agent_prompt_turn("%1", "initial").unwrap();
    let turn = service
        .agent_turn_ledger()
        .turn(&started.turn_id)
        .unwrap()
        .clone();
    service
        .inject_agent_steering_with_display("%1", "admitted", "first")
        .unwrap();
    let first = service.steering_receipts_for_tests(&turn.turn_id)[0].sequence;
    service
        .agent
        .steering_receipts
        .get_mut(&turn.turn_id)
        .unwrap()
        .admit(7, &BTreeSet::from([first]));
    service
        .inject_agent_steering_with_display("%1", "unconsumed", "second")
        .unwrap();
    let before = service.agent_turn_contexts()[&turn.turn_id].clone();
    store.fail_next_transcript_append();
    assert!(
        service
            .finish_agent_turn("%1", &turn.turn_id, mez_agent::AgentTurnState::Interrupted)
            .is_err()
    );
    assert_eq!(
        service
            .agent_turn_ledger()
            .turn(&turn.turn_id)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Interrupted
    );
    let receipts = service.steering_receipts_for_tests(&turn.turn_id);
    assert_eq!(receipts[0].status, Status::Admitted(7));
    assert_eq!(receipts[1].status, Status::NotSent);
    assert_eq!(
        service.agent.interrupted_agent_continuations[&turn.agent_id].context,
        before
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// Optional diagnostics immediately after deferred transfer must not strand a
/// committed occurrence without canonical context or scheduler ownership.
#[test]
fn steering_receipts_deferred_transfer_trace_failure_retains_runnable_owner() {
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let primary = service
        .attach_primary(
            "primary",
            true,
            mez_mux::layout::Size::new(80, 24).unwrap(),
            120,
        )
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.mark_agent_compacting_for_tests("%1", 1);
    service
        .execute_agent_shell_command(&primary, "deferred occurrence")
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    let dispatch = service
        .take_pending_agent_prompt_history_for_tests()
        .remove(0);
    assert!(service.claim_agent_prompt_history_preparation(&dispatch));
    service
        .agent_shell_store_mut()
        .set_log_level("%1", mez_agent::AgentLogLevel::Debug)
        .unwrap();
    service.fail_agent_presentation_install_for_tests(0);
    let history =
        crate::runtime::execute_runtime_agent_prompt_history_work(dispatch.history_work.clone());
    assert!(
        service
            .complete_agent_prompt_history_preparation(&dispatch, history)
            .unwrap()
    );
    assert!(service.agent_turn_contexts().contains_key("turn-1"));
    assert!(service.agent_work_is_scheduled("turn-1"));
    assert_eq!(
        service.steering_receipts_for_tests("turn-1")[0].id,
        dispatch.steering_receipts[0].id
    );
    assert_eq!(
        service.steering_receipts_for_tests("turn-1")[0].status,
        Status::Pending
    );
}

/// Terminal ledger evidence must settle pending receipts even when the later
/// diagnostic trace fails, for both bound and replacement-conversation paths.
/// Optional paint cannot revoke canonical completion. Retained in-memory trace
/// and consumed failure evidence must remain observable without pretending the
/// line installed. Unfaulted controls prove the same wrapped-screen matcher is
/// capable of seeing each transition; this is not action/durability/replay ACK.
#[test]
fn steering_receipts_terminal_commit_settles_before_trace_failure() {
    for (rebound, fault) in [(false, false), (false, true), (true, false), (true, true)] {
        let (mut service, turn) = fixture();
        service
            .inject_agent_steering_with_display("%1", "pending", "display")
            .unwrap();
        if rebound {
            service
                .agent_shell_store_mut()
                .finish_turn("%1", &turn.turn_id)
                .unwrap();
            service
                .agent_shell_store_mut()
                .start_new_conversation("%1")
                .unwrap();
        }
        service
            .agent_shell_store_mut()
            .set_log_level("%1", mez_agent::AgentLogLevel::Debug)
            .unwrap();
        // Bound completion installs its footer and settled steering occurrence
        // before the transition trace; target that trace, not the new promotion.
        if fault {
            service.fail_agent_presentation_install_for_tests(if rebound { 0 } else { 2 });
        }
        let result = if rebound {
            service
                .finish_agent_turn_without_shell_session(
                    &turn,
                    mez_agent::AgentTurnState::Completed,
                )
                .map(|_| ())
        } else {
            service
                .finish_agent_turn("%1", &turn.turn_id, mez_agent::AgentTurnState::Completed)
                .map(|_| ())
        };
        assert!(
            result.is_ok(),
            "optional trace paint cannot reject canonical completion: rebound={rebound} fault={fault} result={result:?}"
        );
        if fault {
            assert!(
                service
                    .presentation
                    .agent_install_failure_countdown
                    .is_none(),
                "the actual pre-install fault must be consumed: rebound={rebound}"
            );
        }
        let reason = super::super::outcome::runtime_humanize_agent_diagnostic(if rebound {
            "finish_agent_turn_without_shell_session"
        } else {
            "finish_agent_turn"
        });
        let prefix = format!("agent trace: turn {} moved from ", turn.turn_id);
        let suffix = format!(" to completed ({reason})");
        let trace = service.agent_pane_trace_log_text("%1").unwrap();
        let transitions = trace
            .lines()
            .filter(|line| line.starts_with(&prefix) && line.ends_with(&suffix))
            .collect::<Vec<_>>();
        assert_eq!(
            transitions.len(),
            1,
            "retain one exact-turn terminal source: rebound={rebound} fault={fault} trace={trace}"
        );
        // Apply the SAME gutter/whitespace-insensitive matcher to positive and
        // fault arms. Every wrapped diagnostic row has a leading display gutter;
        // it is not part of the retained source and must not break the positive
        // control (or make the negative check vacuous).
        let compact = |text: &str| {
            text.lines()
                .flat_map(|line| line.trim_start().strip_prefix('│').unwrap_or(line).chars())
                .filter(|character| !character.is_whitespace())
                .collect::<String>()
        };
        let transition = compact(transitions[0].strip_prefix("agent trace: ").unwrap());
        let screen = compact(
            &service
                .agent_pane_screen("%1")
                .unwrap()
                .normal_content_lines()
                .join("\n"),
        );
        assert_eq!(
            screen.matches(transition.as_str()).count(),
            usize::from(!fault),
            "acknowledge only actually visible trace: rebound={rebound} fault={fault} screen={screen}"
        );
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .unwrap()
                .state,
            mez_agent::AgentTurnState::Completed
        );
        assert_eq!(
            service.steering_receipts_for_tests(&turn.turn_id)[0].status,
            Status::NotSent
        );
        assert!(service.agent.steering_receipts[&turn.turn_id].terminal);
    }
}

/// A presentation fault after canonical insertion cannot report accepted
/// steering as rejected or invite resubmission. Public ingress must retain one
/// occurrence and its original receipt even when the status install fails.
#[test]
fn steering_receipts_post_acceptance_presentation_failure_keeps_success() {
    let (mut service, turn) = fixture();
    let primary = service
        .attach_primary(
            "primary",
            true,
            mez_mux::layout::Size::new(80, 24).unwrap(),
            120,
        )
        .unwrap();
    // The public eager prompt echo installs first; the post-commit status is
    // the second install, where the deterministic failure is injected.
    service.fail_agent_presentation_install_for_tests(1);
    let response = service
        .execute_agent_shell_control_command(&primary, "accepted once")
        .unwrap();
    assert_eq!(
        service.agent_turn_contexts()[&turn.turn_id]
            .blocks()
            .iter()
            .filter(|block| block.content == "accepted once")
            .count(),
        1
    );
    assert_eq!(service.steering_receipts_for_tests(&turn.turn_id).len(), 1);
    assert!(response.contains("injected_user_input=true"), "{response}");
}

/// The final available order is a valid accepted occurrence. Transfer requires
/// no new order and must retain it; only subsequent new submissions may fail.
#[test]
fn steering_receipts_final_order_transfers_without_new_allocation() {
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let primary = service
        .attach_primary(
            "primary",
            true,
            mez_mux::layout::Size::new(80, 24).unwrap(),
            120,
        )
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.agent.next_steering_acceptance_order = u64::MAX - 1;
    service.mark_agent_compacting_for_tests("%1", 1);
    service
        .execute_agent_shell_command(&primary, "final occurrence")
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    let dispatch = service
        .take_pending_agent_prompt_history_for_tests()
        .remove(0);
    assert_eq!(dispatch.steering_receipts[0].acceptance_order, u64::MAX);
    assert!(service.claim_agent_prompt_history_preparation(&dispatch));
    let history =
        crate::runtime::execute_runtime_agent_prompt_history_work(dispatch.history_work.clone());
    assert!(
        service
            .complete_agent_prompt_history_preparation(&dispatch, history)
            .unwrap()
    );
    assert_eq!(
        service.steering_receipts_for_tests("turn-1")[0].acceptance_order,
        u64::MAX
    );
    assert!(
        service
            .inject_agent_steering_with_display("%1", "new", "new")
            .is_err()
    );
}

/// Source exhaustion rejects before canonical insertion, active owner pressure
/// never evicts pending work, and a terminal owner is the only eviction target.
#[test]
fn steering_receipts_source_and_owner_budgets_preserve_active_work() {
    let (mut service, turn) = fixture();
    let before = service.agent_turn_contexts()[&turn.turn_id].clone();
    assert!(
        service
            .inject_agent_steering_with_display("%1", "input", &"x".repeat(SOURCE_CAPACITY))
            .is_err()
    );
    assert_eq!(service.agent_turn_contexts()[&turn.turn_id], before);
    assert!(!service.agent.steering_receipts.contains_key(&turn.turn_id));
    for index in 0..OWNER_CAPACITY {
        let mut owner_turn = turn.clone();
        owner_turn.turn_id = format!("budget-{index:03}");
        service
            .agent
            .steering_receipts
            .insert(owner_turn.turn_id.clone(), Receipts::new(&owner_turn, None));
    }
    assert!(
        service
            .check_steering_receipt_capacity(&turn, "input", "display")
            .is_err()
    );
    assert_eq!(service.agent.steering_receipts.len(), OWNER_CAPACITY);
    service
        .agent
        .steering_receipts
        .get_mut("budget-000")
        .unwrap()
        .settle();
    service
        .check_steering_receipt_capacity(&turn, "input", "display")
        .unwrap();
    assert!(!service.agent.steering_receipts.contains_key("budget-000"));
    assert!(service.agent.steering_receipts.contains_key("budget-001"));
    assert!(service.agent.steering_receipts.contains_key(&turn.turn_id));
    assert_eq!(service.agent.steering_receipts.len(), OWNER_CAPACITY);
}

/// Failed canonical insertion must release a newly reserved empty receipt owner,
/// otherwise failed submissions consume the finite active-owner budget forever.
#[test]
fn steering_receipts_missing_context_releases_empty_reservation() {
    let (mut service, turn) = fixture();
    service.agent_turn_contexts_mut().remove(&turn.turn_id);
    assert!(
        service
            .inject_agent_steering_with_display("%1", "input", "display")
            .is_err()
    );
    assert!(!service.agent.steering_receipts.contains_key(&turn.turn_id));
}

/// Kernel identity can change between observations within one actor turn.
/// Final transfer must not reserve a replacement-root owner, and failed root
/// admission must settle rather than restore the original queue as pending.
#[test]
fn steering_receipts_successive_root_observations_cannot_rebind_or_restore() {
    use crate::runtime::processes::{
        RuntimePaneProcessIdentityInjection as Injection, RuntimePaneProcessIdentityUnavailable,
    };
    for phase in ["transfer", "admission-replaced", "admission-unavailable"] {
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        let primary = service
            .attach_primary(
                "primary",
                true,
                mez_mux::layout::Size::new(80, 24).unwrap(),
                120,
            )
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        service.start_initial_pane_process(Some("cat")).unwrap();
        let conversation = service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .session_id
            .clone();
        let epoch = service.agent_compaction_epoch("%1");
        service
            .queue_agent_compaction_steering(
                "%1",
                primary,
                conversation.clone(),
                epoch,
                "accepted".into(),
                "display".into(),
            )
            .unwrap();
        let entry = service.agent.agent_compaction_steering["%1"][0].clone();
        let original = entry.receipt.process.as_ref().unwrap();
        let identity = |start_token| Injection::Identity {
            role: original.role,
            generation: original.generation,
            process_id: original.process_id,
            start_token,
            executable_path: original.executable_path.clone(),
            live_start_token: None,
        };
        service.inject_pane_process_identity_for_tests("%1", identity(original.start_token));
        service.inject_pane_process_identity_for_tests(
            "%1",
            if phase == "admission-unavailable" {
                Injection::Unavailable(RuntimePaneProcessIdentityUnavailable::ExecutableUnreadable)
            } else {
                identity(original.start_token + 1)
            },
        );
        if phase == "transfer" {
            let turn = AgentTurnRecord {
                turn_id: "transfer-test".into(),
                conversation_id: conversation,
                agent_id: "agent-%1".into(),
                pane_id: "%1".into(),
                trigger: mez_agent::AgentTurnTrigger::UserPrompt,
                started_at_unix_seconds: 1,
                deadline_at_unix_millis: 0,
                policy_profile: "runtime".into(),
                model_profile: "default".into(),
                parent_turn_id: None,
                state: mez_agent::AgentTurnState::Queued,
                cooperation_mode: None,
                initial_capability: None,
            };
            let result = service.check_deferred_steering_receipts(&turn, 1, &[entry.receipt]);
            service.terminate_all_pane_processes().unwrap();
            assert!(result.is_err());
            assert!(!service.agent.steering_receipts.contains_key(&turn.turn_id));
        } else {
            let result = service.resume_agent_compaction_steering("%1");
            service.terminate_all_pane_processes().unwrap();
            assert!(result.is_ok_and(|started| !started));
            assert!(service.take_agent_compaction_steering("%1").is_empty());
            let settled =
                &service.agent.settled_compaction_steering[&("%1".into(), conversation, epoch)];
            assert_eq!(settled[0].id, entry.receipt.id);
            assert_eq!(settled[0].status, Status::NotSent);
            assert!(
                service
                    .take_pending_agent_prompt_history_for_tests()
                    .is_empty()
            );
        }
    }
}

/// Deferred guidance keeps its original root through queue release, history
/// claim and completion. A replacement must settle the same not-sent occurrence
/// without a new turn, even if conversation and command ownership still match.
#[test]
fn steering_receipts_deferred_root_replacement_fences_each_transition() {
    use crate::runtime::processes::RuntimePaneProcessIdentityInjection;
    for phase in ["queue", "claim", "complete", "unstarted"] {
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        let primary = service
            .attach_primary(
                "primary",
                true,
                mez_mux::layout::Size::new(80, 24).unwrap(),
                120,
            )
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        if phase != "unstarted" {
            service.start_initial_pane_process(Some("cat")).unwrap();
        }
        service.mark_agent_compacting_for_tests("%1", 1);
        service
            .execute_agent_shell_command(&primary, "accepted guidance")
            .unwrap();
        let entry = service.agent.agent_compaction_steering["%1"][0].clone();
        let replacement = entry.receipt.process.as_ref().map(|original| {
            RuntimePaneProcessIdentityInjection::Identity {
                role: original.role,
                generation: original.generation,
                process_id: original.process_id,
                start_token: original.start_token + 1,
                executable_path: original.executable_path.clone(),
                live_start_token: None,
            }
        });
        if phase == "queue" {
            service.inject_pane_process_identity_for_tests("%1", replacement.unwrap());
            service
                .execute_agent_shell_command(&primary, "/stop")
                .unwrap();
            assert!(
                service
                    .take_pending_agent_prompt_history_for_tests()
                    .is_empty()
            );
            let settled = &service.agent.settled_compaction_steering
                [&("%1".into(), entry.conversation, entry.epoch)];
            assert_eq!(settled[0].id, entry.receipt.id);
            assert_eq!(settled[0].status, Status::NotSent);
        } else {
            service
                .execute_agent_shell_command(&primary, "/stop")
                .unwrap();
            let dispatch = service
                .take_pending_agent_prompt_history_for_tests()
                .remove(0);
            if phase == "complete" {
                assert!(service.claim_agent_prompt_history_preparation(&dispatch));
            }
            if phase == "unstarted" {
                service.start_initial_pane_process(Some("cat")).unwrap();
            } else {
                service.inject_pane_process_identity_for_tests("%1", replacement.unwrap());
            }
            if phase == "complete" {
                let history = crate::runtime::execute_runtime_agent_prompt_history_work(
                    dispatch.history_work.clone(),
                );
                assert!(
                    !service
                        .complete_agent_prompt_history_preparation(&dispatch, history)
                        .unwrap()
                );
            } else {
                assert!(!service.claim_agent_prompt_history_preparation(&dispatch));
            }
            let settled = service.settled_deferred_receipts_for_tests(&dispatch);
            assert_eq!(settled[0].id, entry.receipt.id);
            assert_eq!(settled[0].status, Status::NotSent);
        }
        assert!(service.agent_turn_ledger().turns().is_empty());
        assert!(service.pending_agent_provider_tasks().is_empty());
        service.terminate_all_pane_processes().unwrap();
    }
}

/// A readable foreground fallback cannot establish an unreadable pane root.
/// Reject the first occurrence before reserving an owner or inserting input.
#[test]
fn steering_receipts_foreground_fallback_cannot_bind_root() {
    use crate::runtime::processes::{RuntimePaneProcessIdentityInjection, RuntimePaneProcessRole};
    let (mut service, turn) = fixture();
    service.start_initial_pane_process(Some("cat")).unwrap();
    let before = service.agent_turn_contexts()[&turn.turn_id].clone();
    service.inject_pane_process_identity_for_tests(
        "%1",
        RuntimePaneProcessIdentityInjection::Identity {
            role: RuntimePaneProcessRole::ForegroundProcessGroupLeader,
            generation: None,
            process_id: 12345,
            start_token: 1,
            executable_path: "/bin/sh".into(),
            live_start_token: None,
        },
    );
    let rejected = service
        .inject_agent_steering_with_display("%1", "must reject", "display")
        .is_err();
    service.terminate_all_pane_processes().unwrap();
    assert!(rejected);
    assert_eq!(service.agent_turn_contexts()[&turn.turn_id], before);
    assert!(!service.agent.steering_receipts.contains_key(&turn.turn_id));
}

/// An existing root must remain the same kernel incarnation between accepted
/// guidance occurrences. Replacement and unreadable evidence reject before
/// chronology changes; an in-place executable change is not a new incarnation.
#[test]
fn steering_receipts_existing_root_replacement_rejects_before_insertion() {
    use crate::runtime::processes::{
        RuntimePaneProcessIdentityInjection, RuntimePaneProcessIdentityUnavailable,
    };
    let (mut service, turn) = fixture();
    service.start_initial_pane_process(Some("cat")).unwrap();
    service
        .inject_agent_steering_with_display("%1", "accepted", "display")
        .unwrap();
    let original = service.agent.steering_receipts[&turn.turn_id]
        .process
        .clone()
        .unwrap();
    let mut exec = original.clone();
    exec.executable_path = "/different/in-place-executable".into();
    assert!(RuntimeSessionService::steering_process_matches(
        Some(&original),
        Some(&exec)
    ));
    let before = service.agent_turn_contexts()[&turn.turn_id].clone();
    service.inject_pane_process_identity_for_tests(
        "%1",
        RuntimePaneProcessIdentityInjection::Identity {
            role: original.role,
            generation: original.generation,
            process_id: original.process_id,
            start_token: original.start_token + 1,
            executable_path: original.executable_path.clone(),
            live_start_token: None,
        },
    );
    assert!(
        service
            .inject_agent_steering_with_display("%1", "replaced", "replaced")
            .is_err()
    );
    service.inject_pane_process_identity_for_tests(
        "%1",
        RuntimePaneProcessIdentityInjection::Unavailable(
            RuntimePaneProcessIdentityUnavailable::ExecutableUnreadable,
        ),
    );
    assert!(
        service
            .inject_agent_steering_with_display("%1", "unreadable", "unreadable")
            .is_err()
    );
    assert_eq!(service.agent_turn_contexts()[&turn.turn_id], before);
    assert_eq!(service.steering_receipts_for_tests(&turn.turn_id).len(), 1);
    service.terminate_all_pane_processes().unwrap();
}

/// Pre-history discard, stale epoch filtering and shutdown all consume the
/// actor's accepted queue and retain exact not-sent occurrence evidence. None
/// may start a turn, join the input again or lose its independent display source.
#[test]
fn steering_receipts_compaction_queue_teardown_preserves_occurrences() {
    for mode in ["discard", "stale", "shutdown"] {
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        let primary = service
            .attach_primary(
                "primary",
                true,
                mez_mux::layout::Size::new(80, 24).unwrap(),
                120,
            )
            .unwrap();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        let conversation = service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .session_id
            .clone();
        let epoch = service.agent_compaction_epoch("%1");
        let queued_epoch = if mode == "stale" { epoch + 1 } else { epoch };
        for display in ["first display", "second display"] {
            service
                .queue_agent_compaction_steering(
                    "%1",
                    primary.clone(),
                    conversation.clone(),
                    queued_epoch,
                    "same".into(),
                    display.into(),
                )
                .unwrap();
        }
        let ids = service.agent.agent_compaction_steering["%1"]
            .iter()
            .map(|entry| entry.receipt.id.clone())
            .collect::<Vec<_>>();
        match mode {
            "discard" => assert!(service.discard_agent_compaction_steering("%1")),
            "stale" => assert!(!service.resume_agent_compaction_steering("%1").unwrap()),
            _ => {
                service.agent.cancel_all_agent_commands();
            }
        }
        assert!(service.take_agent_compaction_steering("%1").is_empty());
        let settled =
            &service.agent.settled_compaction_steering[&("%1".into(), conversation, queued_epoch)];
        assert_eq!(
            settled
                .iter()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>(),
            ids
        );
        assert_ne!(ids[0], ids[1]);
        assert_eq!(settled[1].display, "second display");
        assert!(
            settled
                .iter()
                .all(|entry| entry.status == Status::NotSent && entry.sequence == 0)
        );
        assert!(service.agent_turn_ledger().turns().is_empty());
        assert!(
            service
                .take_pending_agent_prompt_history_for_tests()
                .is_empty()
        );
        assert!(service.pending_agent_provider_tasks().is_empty());
        service.discard_agent_compaction_steering("%1");
        assert_eq!(
            service
                .agent
                .settled_compaction_steering
                .values()
                .map(Vec::len)
                .sum::<usize>(),
            2
        );
    }
}

/// Queued and claimed history cancellation settles accepted occurrences on the
/// actor without a worker reply. Late callbacks cannot recreate evidence after
/// terminal retention eviction or disturb a replacement command owner.
#[test]
fn steering_receipts_history_cancellation_is_actor_owned() {
    for claimed in [false, true] {
        for shutdown in [false, true] {
            let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
            let primary = service
                .attach_primary(
                    "primary",
                    true,
                    mez_mux::layout::Size::new(80, 24).unwrap(),
                    120,
                )
                .unwrap();
            service
                .agent_shell_store_mut()
                .enter_or_resume("%1")
                .unwrap();
            service.mark_agent_compacting_for_tests("%1", 1);
            service
                .execute_agent_shell_command(&primary, "accepted guidance")
                .unwrap();
            service
                .execute_agent_shell_command(&primary, "/stop")
                .unwrap();
            let dispatch = service
                .take_pending_agent_prompt_history_for_tests()
                .remove(0);
            if claimed {
                assert!(service.claim_agent_prompt_history_preparation(&dispatch));
            }
            if shutdown {
                service.agent.cancel_all_agent_commands();
            } else {
                assert!(service.agent.cancel_agent_command("%1"));
            }
            let receipts = service.settled_deferred_receipts_for_tests(&dispatch);
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0].id, dispatch.steering_receipts[0].id);
            assert_eq!(receipts[0].status, Status::NotSent);
            assert!(service.agent.pending_deferred_steering.is_empty());
            service.agent.settled_deferred_steering.clear();
            let replacement = service
                .begin_agent_command_claim("%1", &dispatch.conversation_id)
                .unwrap();
            assert!(replacement > dispatch.claim_generation);
            assert!(
                !service
                    .complete_agent_prompt_history_preparation(
                        &dispatch,
                        Err(MezError::invalid_state("late worker failure"))
                    )
                    .unwrap()
            );
            assert!(
                service
                    .settled_deferred_receipts_for_tests(&dispatch)
                    .is_empty()
            );
            assert!(service.agent_command_is_active("%1"));
            assert!(service.agent_turn_ledger().turns().is_empty());
        }
    }
}

/// Failed history preparation settles the exact accepted occurrences once,
/// without a canonical turn, input replay, or ordinary admission evidence.
#[test]
fn steering_receipts_deferred_history_failure_is_not_sent_once() {
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let primary = service
        .attach_primary(
            "primary",
            true,
            mez_mux::layout::Size::new(80, 24).unwrap(),
            120,
        )
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.mark_agent_compacting_for_tests("%1", 1);
    for _ in 0..2 {
        service
            .execute_agent_shell_command(&primary, "same")
            .unwrap();
    }
    service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    let dispatch = service
        .take_pending_agent_prompt_history_for_tests()
        .remove(0);
    assert!(service.claim_agent_prompt_history_preparation(&dispatch));
    assert!(!service.claim_agent_prompt_history_preparation(&dispatch));
    assert!(
        service
            .settled_deferred_receipts_for_tests(&dispatch)
            .is_empty()
    );
    assert!(
        service
            .complete_agent_prompt_history_preparation(
                &dispatch,
                Err(MezError::invalid_state("fixture history failure"))
            )
            .is_err()
    );
    assert!(
        !service
            .complete_agent_prompt_history_preparation(
                &dispatch,
                Err(MezError::invalid_state("duplicate failure"))
            )
            .unwrap()
    );
    let receipts = service.settled_deferred_receipts_for_tests(&dispatch);
    assert_eq!(receipts.len(), 2);
    assert_ne!(receipts[0].id, receipts[1].id);
    assert_eq!(receipts[0].id, dispatch.steering_receipts[0].id);
    assert!(
        receipts
            .iter()
            .all(|entry| entry.status == Status::NotSent && entry.sequence == 0)
    );
    assert!(service.agent_turn_ledger().turns().is_empty());
    assert!(service.pending_agent_provider_tasks().is_empty());
}

/// Producer-assigned prompt identity survives equal historical content and
/// interrupted-context reconstruction. Binding must use the newly appended
/// occurrence, never the earlier equal-text event or a snapshot high-water.
#[test]
fn steering_receipts_prompt_identity_tracks_interrupted_remapping() {
    let (mut service, turn) = fixture();
    service
        .inject_agent_steering_with_display("%1", "same", "same")
        .unwrap();
    let previous = service
        .agent_turn_contexts()
        .get(&turn.turn_id)
        .unwrap()
        .event_sequence_high_water_mark();
    service.retain_interrupted_agent_continuation(&turn);
    let history = service.runtime_agent_history_epoch_context("%1").unwrap();
    let prepared = service
        .agent_context_for_pane_prompt_with_history("%1", "same", true, history)
        .unwrap();
    let event = prepared
        .context
        .chronology()
        .iter()
        .find(|event| event.sequence() == prepared.prompt_sequence)
        .unwrap();
    assert_eq!(event.block().content, "same");
    assert_eq!(
        event.semantic_kind(),
        mez_agent::ContextSemanticKind::UserEvent
    );
    let (context, continued, _, sequence) = service
        .prepare_interrupted_agent_continuation_context(
            &turn.agent_id,
            &turn.conversation_id,
            prepared.context,
            prepared.imported_history_sequence_high_water,
            prepared.prompt_sequence,
        )
        .unwrap();
    assert!(continued);
    assert!(sequence.get() > previous);
    assert!(
        mez_agent::ReplayEpochContext::from_owned_context(
            mez_agent::ReplayConversationId::new(&turn.conversation_id).unwrap(),
            context.clone(),
        )
        .is_ok(),
        "redirection must preserve the original private source seal"
    );
    let event = context
        .chronology()
        .iter()
        .find(|event| event.sequence() == sequence)
        .unwrap();
    assert_eq!(event.block().content, "same");
    assert_eq!(
        context
            .chronology()
            .iter()
            .filter(|event| event.block().content == "same")
            .count(),
        2
    );
}

/// Creates a normal active turn without a provider or daemon process.
fn fixture() -> (RuntimeSessionService, AgentTurnRecord) {
    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let started = service.start_agent_prompt_turn("%1", "initial").unwrap();
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == started.turn_id)
        .unwrap()
        .clone();
    (service, turn)
}

/// Equal accepted text remains two chronological occurrences and two receipts.
/// Partial admission, repeated admission and terminal settlement must preserve
/// exact identities without confusing later equal text with earlier requests.
#[test]
fn steering_receipts_equal_text_partial_admission_and_settlement() {
    let (mut service, turn) = fixture();
    for display in ["first display", "second display"] {
        service
            .inject_agent_steering_with_display("%1", "same", display)
            .unwrap();
    }
    let receipts = service.steering_receipts_for_tests(&turn.turn_id);
    assert_eq!(receipts.len(), 2);
    assert_ne!(receipts[0].id, receipts[1].id);
    assert!(receipts[0].sequence < receipts[1].sequence);
    assert_eq!(receipts[0].input, "same");
    assert_eq!(receipts[1].display, "second display");
    let first = receipts[0].sequence;
    let owner = service
        .agent
        .steering_receipts
        .get_mut(&turn.turn_id)
        .unwrap();
    owner.admit(0, &BTreeSet::from([first]));
    assert_eq!(owner.entries[0].status, Status::Pending);
    owner.admit(7, &BTreeSet::from([first]));
    owner.admit(8, &BTreeSet::from([first]));
    owner.settle();
    assert_eq!(owner.entries[0].status, Status::Admitted(7));
    assert_eq!(owner.entries[1].status, Status::NotSent);
    owner.admit(
        9,
        &owner.entries.iter().map(|entry| entry.sequence).collect(),
    );
    assert_eq!(owner.entries[1].status, Status::NotSent);
    let context = service.agent_turn_contexts().get(&turn.turn_id).unwrap();
    assert_eq!(
        context
            .blocks()
            .iter()
            .filter(|block| block.content == "same")
            .count(),
        2
    );
}

/// Capacity rejection happens before canonical mutation, and a foreign turn
/// cannot use another turn's receipt owner even with matching display text.
#[test]
fn steering_receipts_capacity_rejects_before_canonical_mutation() {
    let (mut service, turn) = fixture();
    for _ in 0..CAPACITY {
        service
            .inject_agent_steering_for_running_turn("%1", "same")
            .unwrap();
    }
    let before = service
        .agent_turn_contexts()
        .get(&turn.turn_id)
        .unwrap()
        .clone();
    assert!(
        service
            .inject_agent_steering_for_running_turn("%1", "overflow")
            .is_err()
    );
    assert_eq!(
        service.agent_turn_contexts().get(&turn.turn_id).unwrap(),
        &before
    );
    let mut foreign = turn.clone();
    foreign.conversation_id = "replacement".into();
    assert!(!service.agent.steering_receipts[&turn.turn_id].belongs_to(&foreign));
}

/// Guidance belongs to an already retained blocked or waiting task. Accepting
/// it must preserve the scheduler lane and ledger status without admitting a
/// provider, resuming an approval, or treating text as model-mail wake authority.
#[test]
fn steering_receipts_blocked_and_waiting_guidance_preserves_scheduler_owner() {
    for waiting in [false, true] {
        let (mut service, turn) = fixture();
        service.remove_pending_agent_provider_task(&turn.turn_id);
        if waiting {
            service
                .agent_scheduler_mut()
                .wait_running(&turn.turn_id)
                .unwrap();
        } else {
            service
                .agent_scheduler_mut()
                .block_running(&turn.turn_id)
                .unwrap();
        }
        service
            .agent_turn_ledger_mut()
            .finish_turn(&turn.turn_id, mez_agent::AgentTurnState::Blocked)
            .unwrap();
        let before = service.agent_scheduler().snapshot();
        assert_eq!(
            service
                .inject_agent_steering_with_display("%1", "guidance only", "display guidance",)
                .unwrap(),
            Some(turn.turn_id.clone())
        );
        assert_eq!(service.agent_scheduler().snapshot(), before);
        assert_eq!(service.agent_turn_ledger().turns().len(), 1);
        assert_eq!(
            service
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .unwrap()
                .state,
            mez_agent::AgentTurnState::Blocked
        );
        assert!(service.pending_agent_provider_tasks().is_empty());
        assert_eq!(
            service.steering_receipts_for_tests(&turn.turn_id)[0].status,
            Status::Pending
        );
    }
}
