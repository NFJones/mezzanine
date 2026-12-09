//! Real message acceptance across metadata-only streamed preview settlement.
//!
//! A provisional resize can invalidate projection metadata without changing the
//! source revision or screen. Settlement must accept that current generation,
//! retire ownership and continue, never repeating transport to repair display.

use super::*;

/// Exercises genuine message-service acceptance after the complete payload was
/// already displayed, then rebased through an admitted height-only PTY resize
/// event. Plain/Markdown, hidden normal-mode JSON and
/// verbose JSON retain their eligibility at wide/narrow widths with timestamps
/// on and off. Repeated finalization cannot resend, repersist or alter receipts.
#[test]
fn runtime_streamed_outbound_noop_settlement_continues_exactly_once() {
    for (content_type, verbose, payload) in [
        (
            "text/plain; charset=utf-8",
            false,
            "settled payload evidence",
        ),
        (
            "text/markdown; charset=utf-8",
            false,
            "**settled** payload evidence",
        ),
        ("application/json", false, "{\"settled\":true}"),
        ("application/json", true, "{\"settled\":true}"),
    ] {
        for cap in [24, 80] {
            for timestamps in [false, true] {
                streamed_outbound_noop_case(
                    content_type,
                    verbose,
                    payload,
                    cap,
                    timestamps,
                    None,
                    false,
                );
            }
        }
    }
}

/// A real accepted send followed by a rejected settlement must leave terminal
/// action evidence in canonical context even when the owning provider handler
/// returns an error. The one-shot fault changes only the captured revision at
/// the actual finalizer, not the send result or projector outcome.
#[test]
fn runtime_outbound_settlement_failure_retains_provider_evidence() {
    for asynchronous in [false, true] {
        streamed_outbound_noop_case(
            "text/plain; charset=utf-8",
            false,
            "accepted failure-boundary payload",
            80,
            false,
            Some(asynchronous),
            false,
        );
    }
}

/// A tracked accepted send keeps its exact native receipt and actual returned
/// ID after a genuine required projection rejection. Both synchronous and
/// asynchronous handlers must retain the successful result, report the original
/// integrity error and avoid a provider or message retry to repair display.
#[test]
fn runtime_tracked_outbound_settlement_failure_retains_request_and_evidence() {
    for asynchronous in [false, true] {
        streamed_outbound_noop_case(
            "text/plain; charset=utf-8",
            false,
            "tracked accepted projection failure",
            80,
            false,
            Some(asynchronous),
            true,
        );
    }
}

/// Runs one real sender/receiver pair without a provider or external transport.
fn streamed_outbound_noop_case(
    content_type: &str,
    verbose: bool,
    payload: &str,
    cap: usize,
    timestamps: bool,
    failure_boundary: Option<bool>,
    tracked: bool,
) {
    streamed_outbound_noop_case_with_storage(
        (content_type, verbose, payload, cap, timestamps),
        failure_boundary,
        tracked,
        false,
        None,
    );
}

#[test]
fn runtime_streamed_outbound_index_failure_retains_sender_row() {
    streamed_outbound_noop_case_with_storage(
        (
            "text/plain; charset=utf-8",
            false,
            "accepted sender output",
            80,
            false,
        ),
        None,
        false,
        true,
        None,
    );
}

#[test]
fn runtime_streamed_outbound_refusal_preserves_admitted_echo() {
    for fail_withdrawal in [false, true] {
        streamed_outbound_noop_case_with_storage(
            (
                "text/plain; charset=utf-8",
                false,
                "first accepted echo",
                80,
                false,
            ),
            None,
            false,
            true,
            Some(SecondEcho::Refuse { fail_withdrawal }),
        );
    }
}

#[test]
fn runtime_streamed_outbound_reverse_settlement_preserves_action_order() {
    for (replay, retire_between) in [(false, false), (true, false), (true, true)] {
        streamed_outbound_noop_case_with_storage(
            (
                "text/plain; charset=utf-8",
                false,
                "first accepted echo",
                80,
                false,
            ),
            None,
            false,
            false,
            Some(SecondEcho::Reverse {
                replay,
                retire_between,
                terminal_cleanup: None,
            }),
        );
    }
}

#[test]
fn runtime_streamed_outbound_terminal_cleanup_rearms_resize() {
    for discard in [false, true] {
        streamed_outbound_noop_case_with_storage(
            (
                "text/plain; charset=utf-8",
                false,
                "first accepted echo",
                80,
                false,
            ),
            None,
            false,
            false,
            Some(SecondEcho::Reverse {
                replay: false,
                retire_between: false,
                terminal_cleanup: Some(discard),
            }),
        );
    }
}

#[derive(Clone, Copy)]
enum SecondEcho {
    Refuse {
        fail_withdrawal: bool,
    },
    Reverse {
        replay: bool,
        retire_between: bool,
        terminal_cleanup: Option<bool>,
    },
}

fn streamed_outbound_noop_case_with_storage(
    display: (&str, bool, &str, usize, bool),
    failure_boundary: Option<bool>,
    tracked: bool,
    fail_sender_index: bool,
    second_echo: Option<SecondEcho>,
) {
    let (content_type, verbose, payload, cap, timestamps) = display;
    let mut service = test_runtime_service();
    super::timestamp_settings::replace_timestamp_settings(
        &mut service,
        timestamps,
        cap,
        if verbose {
            "[agents]\npeer_message_log_mode = \"verbose\"\n"
        } else {
            ""
        },
    );
    let primary = service
        .attach_primary("primary", true, Size::new(160, 40).unwrap(), 200)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let peer = service
        .split_pane_with_process(&primary, SplitDirection::Vertical, Some("cat >/dev/null"))
        .unwrap();
    let peer_pane = peer.pane_id.as_str();
    let peer_agent = format!("agent-{peer_pane}");
    let recipient = format!("agent:{peer_agent}");
    let store = AgentTranscriptStore::new(temp_root("outbound-noop"));
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .agent_shell_store_mut()
        .enter_or_resume(peer_pane)
        .unwrap();
    let peer_identity = service
        .ensure_runtime_message_identity(
            &peer_agent,
            None,
            "agent",
            &[],
            crate::runtime::current_unix_millis(),
        )
        .unwrap();
    service
        .control
        .message_service_mut()
        .subscribe(&peer_identity.agent_id)
        .unwrap();
    set_agent_pane_screen_for_test(
        &mut service,
        "%1",
        TerminalScreen::new(Size::new(80, 24).unwrap(), 200).unwrap(),
    );
    let started = service
        .start_agent_prompt_turn("%1", "send once and continue")
        .unwrap();
    service.remove_pending_agent_provider_task(&started.turn_id);
    let turn = service
        .agent_turn_ledger()
        .turn(&started.turn_id)
        .unwrap()
        .clone();
    service.presentation.occurrence_clock_millis = Some(Some(3_723_000));
    let visible = verbose || content_type != "application/json";
    for event in [
        mez_agent::StreamingSayEvent::MessageStarted {
            action_index: 0,
            recipient: recipient.clone(),
            content_type: content_type.into(),
        },
        mez_agent::StreamingSayEvent::MessagePayloadDelta {
            action_index: 0,
            text: payload.into(),
        },
    ] {
        service
            .apply_agent_streaming_say_event_to_terminal_buffer("%1", &turn.turn_id, &event)
            .unwrap();
    }
    let work = service
        .take_agent_streaming_say_projection_work("%1", &turn.turn_id)
        .unwrap();
    assert_eq!(work.is_some(), visible);
    if let Some(work) = work {
        assert!(
            service
                .apply_agent_streaming_say_projection_result(
                    RuntimeSessionService::build_agent_streaming_say_projection(work).unwrap()
                )
                .unwrap()
        );
    }
    let original_entry = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_styled_content_lines()
        .iter()
        .find(|row| row.text.contains('<'))
        .and_then(|row| row.presentation.clone());
    assert_eq!(
        original_entry.is_some(),
        visible,
        "visible streamed rows must carry real occurrence evidence"
    );
    for event in [
        mez_agent::StreamingSayEvent::MessagePayloadComplete { action_index: 0 },
        mez_agent::StreamingSayEvent::ActionComplete { action_index: 0 },
    ] {
        // The two-send fixture observes complete payloads before the action
        // receipt gates the visible prefix at the first ordinal.
        if second_echo.is_some()
            && matches!(event, mez_agent::StreamingSayEvent::ActionComplete { .. })
        {
            continue;
        }
        service
            .apply_agent_streaming_say_event_to_terminal_buffer("%1", &turn.turn_id, &event)
            .unwrap();
    }
    let action = mez_agent::AgentAction {
        id: "accepted-noop-message".into(),
        payload: mez_agent::AgentActionPayload::SendMessage {
            expect_reply: tracked,
            recipient: recipient.clone(),
            scope: Some("session".into()),
            content_type: content_type.into(),
            payload: payload.into(),
            correlation_id: Some("noop-correlation".into()),
        },
    };
    let mut actions = vec![action.clone()];
    if second_echo.is_some() {
        let second_payload = "second accepted echo";
        for event in [
            mez_agent::StreamingSayEvent::MessageStarted {
                action_index: 1,
                recipient: recipient.clone(),
                content_type: content_type.into(),
            },
            mez_agent::StreamingSayEvent::MessagePayloadDelta {
                action_index: 1,
                text: second_payload.into(),
            },
            mez_agent::StreamingSayEvent::MessagePayloadComplete { action_index: 1 },
        ] {
            service
                .apply_agent_streaming_say_event_to_terminal_buffer("%1", &turn.turn_id, &event)
                .unwrap();
        }
        actions.push(mez_agent::AgentAction {
            id: "second-message".into(),
            payload: mez_agent::AgentActionPayload::SendMessage {
                expect_reply: false,
                recipient,
                scope: Some("session".into()),
                content_type: content_type.into(),
                payload: second_payload.into(),
                correlation_id: None,
            },
        });
        let work = service
            .take_agent_streaming_say_projection_work("%1", &turn.turn_id)
            .unwrap()
            .unwrap();
        service
            .apply_agent_streaming_say_projection_result(
                RuntimeSessionService::build_agent_streaming_say_projection(work).unwrap(),
            )
            .unwrap();
    }
    let action_results = actions
        .iter()
        .map(|action| mez_agent::ActionResult::running(&turn, action, Vec::new(), None))
        .collect();
    let mut execution = mez_agent::AgentTurnExecution {
        request: runtime_model_request_fixture(&turn.turn_id),
        response: mez_agent::ModelResponse {
            provider: "runtime-batch".into(),
            model: "test".into(),
            raw_text: String::new(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: String::new(),
                actions,
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: Default::default(),
        action_results,
        final_turn: false,
        terminal_state: AgentTurnState::Running,
    };
    service
        .reconcile_agent_streaming_say_completion("%1", &turn.turn_id, &execution)
        .unwrap();
    if let Some(work) = service
        .take_agent_streaming_say_projection_work("%1", &turn.turn_id)
        .unwrap()
    {
        // Reconciliation advances the source-copy revision. Install that real
        // generation first; equal glyphs alone would not establish a no-op.
        service
            .apply_agent_streaming_say_projection_result(
                RuntimeSessionService::build_agent_streaming_say_projection(work).unwrap(),
            )
            .unwrap();
    }
    assert!(
        service
            .apply_pane_resize_completion_event("%1", Size::new(80, 25).unwrap())
            .unwrap(),
        "a genuine height change must be admitted"
    );
    let displayed = service.agent_pane_screen("%1").unwrap().clone();
    assert_eq!(displayed.size(), Size::new(80, 25).unwrap());
    let lineage = service.agent_pane_screen_lineage("%1", &conversation);
    // This must not pass vacuously because the finalizer found no dirty work.
    let work = service
        .take_agent_streaming_say_projection_work("%1", &turn.turn_id)
        .unwrap();
    assert_eq!(work.is_some(), visible);
    let rejection_candidate = work
        .clone()
        .map(|work| RuntimeSessionService::build_agent_streaming_say_projection(work).unwrap());
    if let Some(work) = work {
        let candidate = RuntimeSessionService::build_agent_streaming_say_projection(work).unwrap();
        assert!(
            candidate.screen == displayed,
            "fixture must reach an identical current projection (including copy/occurrence metadata)"
        );
        assert_eq!(Some(candidate.installed_lineage), lineage);
        assert_eq!(candidate.turn_id, turn.turn_id);
        assert_eq!(candidate.conversation_id, conversation);
    }
    let sequence = service.message_service().next_message_sequence();
    let metrics_before = service.runtime_metrics().clone();
    service.presentation.occurrence_clock_millis = Some(Some(99_999_000));
    if let Some(asynchronous) = failure_boundary {
        // Typed fixture provenance models the already completed canonical
        // invocation; result application must preserve it, never infer counts.
        let expected_facts = asynchronous.then(|| mez_agent::recovery_attribution::RecoveryFacts {
            turn_id: execution.request.turn_id.clone(),
            agent_id: execution.request.agent_id.clone(),
            provider: execution.request.provider.clone(),
            model: execution.request.model.clone(),
            phase: 0,
            attempts_reserved: 0,
            attempt_limit: 2,
            provider_calls_started: 1,
            incomplete_retries_reserved: 0,
            provider_call_limit: 16,
            repair_calls_started: 0,
            last_request_kind: mez_agent::ModelInteractionKind::ActionExecution,
            stage: None,
            disposition: mez_agent::recovery_attribution::RecoveryDisposition::NotRequired,
            batch_planned: true,
        });
        if let Some(facts) = &expected_facts {
            execution.attach_recovery_facts(facts.clone());
        }
        service.reject_next_settled_outbound_projection_for_tests();
        let profile = runtime_model_profile("runtime-batch", "test");
        let outcome = if asynchronous {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(
                    service
                        .apply_agent_provider_execution_async_for_tests(&turn, &profile, execution),
                )
        } else {
            service.apply_agent_provider_execution(&turn, &profile, "runtime-batch", execution)
        };
        service.terminate_all_pane_processes().unwrap();
        let Err(error) = outcome else {
            panic!("async={asynchronous}: expected post-acceptance settlement failure");
        };
        assert!(
            error.message().contains(
                "settled outbound preview projection was rejected: reason=source_revision;"
            ),
            "async={asynchronous}: {error}"
        );
        assert!(!error.message().contains(payload));
        assert_eq!(
            error.recovery_facts(),
            expected_facts.as_ref(),
            "preserve supplied facts exactly; do not invent absent facts"
        );
        let messages = service.message_service().snapshot_state().unwrap();
        assert_eq!(
            messages.accepted_messages.len(),
            1,
            "send must have been accepted before the actual finalizer failed"
        );
        assert_eq!(messages.accepted_messages[0].envelope.payload, payload);
        assert_eq!(messages.next_sequence, sequence + 1);
        assert_eq!(
            service.tracked_message_request_usage().0.0,
            usize::from(tracked)
        );
        let evidence = service
            .agent_turn_contexts()
            .get(&turn.turn_id)
            .unwrap()
            .blocks()
            .iter()
            .filter(|block| block.source == mez_agent::ContextSourceKind::ActionResult)
            .collect::<Vec<_>>();
        assert_eq!(
            evidence.len(),
            1,
            "async={asynchronous}: accepted terminal result lost across provider-handler error"
        );
        assert!(
            evidence[0]
                .content
                .contains(&messages.accepted_messages[0].envelope.id)
        );
        assert!(
            evidence[0].content.contains("succeeded"),
            "{}",
            evidence[0].content
        );
        assert!(
            !service.remove_pending_agent_provider_task(&turn.turn_id),
            "presentation failure must not queue a provider retry"
        );
        return;
    }
    if let Some(SecondEcho::Reverse {
        replay,
        retire_between,
        terminal_cleanup,
    }) = second_echo
    {
        let messages = service.message_service().snapshot_state().unwrap();
        let batch = execution.response.action_batch.as_ref().unwrap();
        let second = "second accepted echo";
        let before = displayed.normal_content_lines().join("\n");
        assert!(before.find(payload).unwrap() < before.find(second).unwrap());
        // Model two already accepted stored callbacks arriving out of order.
        // This drives only sender presentation, not transport.
        for index in [1, 0] {
            let action = &batch.actions[index];
            service
                .settle_accepted_outbound_message_preview("%1", &turn.turn_id, index, action)
                .unwrap();
            execution.action_results[index] =
                mez_agent::ActionResult::succeeded(&turn, action, Vec::new(), None);
            if index == 1 {
                assert!(
                    service
                        .apply_pane_resize_completion_event("%1", Size::new(79, 26).unwrap())
                        .unwrap()
                );
                let dispatches = service
                    .presentation
                    .take_agent_presentation_resize_dispatch_effects_up_to(1);
                assert!(
                    matches!(dispatches.as_slice(), [crate::runtime::RuntimeSideEffect::DispatchAgentPresentationResize { pane_id, .. }] if pane_id == "%1")
                );
                assert!(
                    service
                        .take_agent_presentation_resize_work("%1")
                        .unwrap()
                        .is_none(),
                    "canonical resize must not split the active sender layout"
                );
                if let Some(discard) = terminal_cleanup {
                    if discard {
                        assert!(
                            service
                                .discard_agent_streaming_say_presentation("%1", Some(&turn.turn_id))
                                .unwrap()
                        );
                    } else {
                        assert!(
                            service
                                .finalize_agent_streaming_say_presentation(
                                    "%1",
                                    Some(&turn.turn_id)
                                )
                                .unwrap()
                        );
                    }
                    let dispatches = service
                        .presentation
                        .take_agent_presentation_resize_dispatch_effects_up_to(1);
                    assert!(
                        matches!(dispatches.as_slice(), [crate::runtime::RuntimeSideEffect::DispatchAgentPresentationResize { pane_id, .. }] if pane_id == "%1")
                    );
                    let work = service
                        .take_agent_presentation_resize_work("%1")
                        .unwrap()
                        .expect("terminal cleanup must wake the held resize");
                    let result = RuntimeSessionService::build_agent_presentation_resize(work)
                        .unwrap()
                        .unwrap();
                    assert!(
                        service
                            .apply_agent_presentation_resize_result(result)
                            .unwrap()
                    );
                    let screen = service
                        .agent_pane_screen("%1")
                        .unwrap()
                        .normal_content_lines()
                        .join("\n");
                    assert_eq!(screen.matches(second).count(), 1, "{screen}");
                    assert!(!screen.contains(payload), "{screen}");
                    assert_eq!(
                        service.message_service().snapshot_state().unwrap(),
                        messages
                    );
                    service.terminate_all_pane_processes().unwrap();
                    return;
                }
                if retire_between {
                    service
                        .append_agent_status_text_to_terminal_buffer("%1", "BETWEEN_CALLBACKS")
                        .unwrap();
                }
            }
        }
        if replay {
            let dispatches = service
                .presentation
                .take_agent_presentation_resize_dispatch_effects_up_to(1);
            assert!(
                matches!(dispatches.as_slice(), [crate::runtime::RuntimeSideEffect::DispatchAgentPresentationResize { pane_id, .. }] if pane_id == "%1")
            );
            let work = service
                .take_agent_presentation_resize_work("%1")
                .unwrap()
                .expect("the requested resize remains pending after both callbacks");
            let projection = RuntimeSessionService::build_agent_presentation_resize(work)
                .unwrap()
                .expect("the admitted sender rows support semantic replay");
            assert!(
                service
                    .apply_agent_presentation_resize_result(projection)
                    .unwrap()
            );
            service
                .append_agent_status_text_to_terminal_buffer("%1", "AFTER_SETTLEMENT")
                .unwrap();
        }
        service
            .finalize_settled_outbound_message_previews("%1", &turn.turn_id, &execution)
            .unwrap();
        let screen = service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n");
        assert_eq!(
            service.agent_pane_screen("%1").unwrap().size(),
            Size::new(79, 26).unwrap()
        );
        assert_eq!(screen.matches(payload).count(), 1, "{screen}");
        assert_eq!(screen.matches(second).count(), 1, "{screen}");
        assert!(
            screen.find(payload).unwrap() < screen.find(second).unwrap(),
            "{screen}"
        );
        if retire_between {
            let between = screen.find("BETWEEN_CALLBACKS").unwrap();
            assert!(
                screen.find(payload).unwrap() < between && between < screen.find(second).unwrap(),
                "{screen}"
            );
        }
        assert_eq!(
            service.message_service().snapshot_state().unwrap(),
            messages
        );
        service.terminate_all_pane_processes().unwrap();
        return;
    }
    // Inspect committed delivery even if presentation fails, and clean up the
    // test processes before the expected baseline panic. Never retry the send.
    let tail = store.presentation_path(&conversation).unwrap();
    let staging = tail.with_file_name("presentation-index.tsv.pending");
    if fail_sender_index {
        std::fs::create_dir(&staging).unwrap();
    }
    if let Some(SecondEcho::Refuse { fail_withdrawal }) = second_echo {
        assert!(
            displayed
                .normal_content_lines()
                .iter()
                .any(|row| row.contains("second accepted echo"))
        );
        service
            .persistence
            .limit_static_presentation_rows_for_tests(1);
        service.presentation.reject_next_streaming_composite_install = fail_withdrawal;
    }
    let executed = service.execute_running_message_actions_for_turn(&turn, &mut execution);
    if fail_sender_index {
        std::fs::remove_dir(&staging).unwrap();
    }
    if let Some(SecondEcho::Refuse { fail_withdrawal }) = second_echo {
        let accepted = service.message_service().snapshot_state().unwrap();
        assert_eq!(accepted.next_sequence, sequence + 2);
        assert_eq!(accepted.accepted_messages.len(), 2);
        assert!(
            execution
                .action_results
                .iter()
                .all(|result| { result.status == mez_agent::ActionStatus::Succeeded })
        );
        let error = executed.unwrap_err();
        assert!(error.message().contains("capacity exhausted"), "{error}");
        assert!(!service.presentation.reject_next_streaming_composite_install);
        let before_cleanup = service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines();
        assert_eq!(
            before_cleanup
                .iter()
                .any(|row| row.contains("second accepted echo")),
            fail_withdrawal,
        );
        if fail_withdrawal {
            service
                .finalize_settled_outbound_message_previews("%1", &turn.turn_id, &execution)
                .unwrap();
            let screen = service
                .agent_pane_screen("%1")
                .unwrap()
                .normal_content_lines()
                .join("\n");
            assert_eq!(screen.matches(payload).count(), 1, "{screen}");
            assert!(!screen.contains("second accepted echo"), "{screen}");
        }
        service
            .persistence
            .limit_static_presentation_rows_for_tests(2);
        service
            .append_agent_status_text_to_terminal_buffer("%1", "AFTER_REFUSAL")
            .unwrap();
        service
            .finalize_settled_outbound_message_previews("%1", &turn.turn_id, &execution)
            .unwrap();
        let screen = service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n");
        assert_eq!(screen.matches(payload).count(), 1, "{screen}");
        assert!(!screen.contains("second accepted echo"), "{screen}");
        assert!(screen.contains("AFTER_REFUSAL"), "{screen}");
        let entries = store.inspect_presentation(&conversation).unwrap();
        let sent = entries
            .iter()
            .filter_map(|row| row.source_text.as_deref())
            .filter(|source| source.contains("\"direction\":\"sent\""))
            .collect::<Vec<_>>();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains(payload));
        assert_eq!(
            service.message_service().snapshot_state().unwrap(),
            accepted
        );
        service.terminate_all_pane_processes().unwrap();
        return;
    }
    let message_id = format!("{}:{}", turn.turn_id, action.id);
    assert_eq!(
        execution.action_results[0].status,
        mez_agent::ActionStatus::Succeeded,
        "message execution must settle successfully before projection finalization"
    );
    assert_eq!(
        service
            .message_service()
            .snapshot_state()
            .unwrap()
            .accepted_messages
            .iter()
            .filter(|entry| entry.envelope.id == message_id)
            .count(),
        1,
        "real message acceptance precedes finalization"
    );
    let executed = match executed {
        Ok(executed) => executed,
        Err(error) => {
            service.terminate_all_pane_processes().unwrap();
            panic!("post-acceptance preview finalization failed: {error}");
        }
    };
    assert_eq!(executed, 1);
    assert_eq!(
        execution.action_results[0].status,
        mez_agent::ActionStatus::Succeeded
    );
    assert_eq!(execution.terminal_state, AgentTurnState::Running);
    let result: serde_json::Value = serde_json::from_str(
        execution.action_results[0]
            .structured_content_json
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(result["message_id"], message_id);
    assert_eq!(result["delivery_status"], "accepted");
    assert_eq!(result["queued_recipients"], 1);
    assert_eq!(result["sequence"], sequence);
    assert!(
        !service
            .finalize_agent_streaming_say_presentation("%1", Some(&turn.turn_id))
            .unwrap(),
        "settlement must already have retired streaming ownership"
    );
    assert_eq!(service.agent_pane_screen("%1").unwrap(), &displayed);
    assert_eq!(
        service.agent_pane_screen_lineage("%1", &conversation),
        lineage
    );
    let metrics = service.runtime_metrics();
    assert_eq!(
        metrics.agent_streaming_projection_results,
        metrics_before.agent_streaming_projection_results + u64::from(visible)
    );
    assert_eq!(
        metrics.agent_streaming_projection_installs,
        metrics_before.agent_streaming_projection_installs
    );
    assert_eq!(
        metrics.agent_streaming_projection_rejections,
        metrics_before.agent_streaming_projection_rejections
    );
    // Exercise a real captured display result after production send settlement.
    // This is deliberately after the unchanged no-op metric assertions above:
    // a genuine stale result must increment rejection, never replay transport.
    let settled_messages = service.message_service().snapshot_state().unwrap();
    let settled_results = execution.action_results.clone();
    let settled_screen = service.agent_pane_screen("%1").unwrap().clone();
    if let Some(stale) = rejection_candidate {
        let rejected = service
            .apply_agent_streaming_say_projection_outcome(stale)
            .unwrap();
        assert_eq!(
            rejected,
            crate::runtime::render::RuntimeStreamingSayProjectionApplyOutcome::Rejected(
                crate::runtime::render::RuntimeStreamingSayProjectionRejection::MissingOwner
            )
        );
        let error = rejected
            .require_accepted("settled outbound preview projection was rejected")
            .unwrap_err();
        assert!(error.message().contains("reason=missing_owner;"));
        assert!(!error.message().contains(payload));
    }
    assert_eq!(execution.action_results, settled_results);
    assert_eq!(
        service.message_service().snapshot_state().unwrap(),
        settled_messages
    );
    assert_eq!(service.agent_pane_screen("%1").unwrap(), &settled_screen);
    let messages = service.message_service().snapshot_state().unwrap();
    assert_eq!(messages.next_sequence, sequence + 1);
    let receiver_cursor = messages
        .subscriptions
        .iter()
        .find(|cursor| cursor.recipient == peer_agent)
        .expect("receiver committed a delivery cursor");
    assert_eq!(receiver_cursor.last_sequence, sequence);
    let accepted: Vec<_> = messages
        .accepted_messages
        .iter()
        .filter(|entry| entry.envelope.id == message_id)
        .collect();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].envelope.payload, payload);
    assert_eq!(
        accepted[0].envelope.correlation_id.as_deref(),
        Some("noop-correlation")
    );
    let entries = store.inspect_presentation(&conversation).unwrap();
    let sent: Vec<_> = entries
        .iter()
        .filter(|entry| {
            entry
                .source_text
                .as_deref()
                .is_some_and(|source| source.contains("accepted-noop-message"))
        })
        .collect();
    assert_eq!(sent.len(), usize::from(visible));
    if let Some(sent) = sent.first() {
        assert_eq!(
            sent.presentation, original_entry,
            "sent persistence retains the first streamed occurrence, not settlement time"
        );
        assert!(
            sent.source_text
                .as_deref()
                .unwrap()
                .contains("\"direction\":\"sent\"")
        );
        assert_eq!(
            crate::runtime::render::peer_message_presentation_receive_identity(
                sent.source_content_type.as_deref().unwrap(),
                sent.source_text.as_deref().unwrap()
            ),
            None
        );
    }
    // This sender-only regression preserves receiver commit/outbox evidence;
    // it must not force an unrelated receiver presenter to succeed. Keep the
    // exact pending source (or already durable receipt) if presentation is
    // deferred or fails; never change an id or replay transport to repair it.
    let receiver_conversation = service
        .agent_shell_store()
        .get(peer_pane)
        .unwrap()
        .session_id
        .clone();
    let received = store.inspect_presentation(&receiver_conversation).unwrap();
    let received_ids: Vec<_> = received
        .iter()
        .filter_map(|entry| {
            crate::runtime::render::peer_message_presentation_receive_identity(
                entry.source_content_type.as_deref()?,
                entry.source_text.as_deref()?,
            )
        })
        .collect();
    let receipts = service.snapshot_unsettled_received_peer_message_presentations();
    let expected_identity =
        format!("peer-message recipient={peer_agent} sequence={sequence} id={message_id}");
    assert_eq!(
        received_ids.len() + receipts.len(),
        usize::from(visible),
        "each visible committed message must have exactly one pending or durable receiver receipt"
    );
    if let Some(identity) = received_ids.first() {
        assert_eq!(identity, &expected_identity);
    }
    if let Some(receipt) = receipts.first() {
        assert_eq!(receipt.identity, expected_identity);
        assert_eq!(receipt.recipient_agent_id, peer_agent);
        assert_eq!(receipt.pane_id, peer_pane);
        assert_eq!(receipt.conversation_id, receiver_conversation);
        assert_eq!(receipt.sequence, sequence);
        assert_eq!(receipt.content_type, content_type);
        assert_eq!(receipt.payload, payload);
        assert!(receipt.presentation_eligible);
        assert!(receipt.occurrence.is_valid());
        receipt.validate().unwrap();
        let receiver_turn = service.agent_turn_ledger().turn(&receipt.turn_id).unwrap();
        assert_eq!(receiver_turn.agent_id, peer_agent);
        assert_eq!(receiver_turn.conversation_id, receiver_conversation);
    }
    let context_label =
        crate::runtime::control::runtime_peer_message_block_label(sequence, &message_id);
    let context_count = |service: &RuntimeSessionService| {
        service
            .agent_turn_contexts()
            .values()
            .flat_map(|context| context.blocks())
            .filter(|block| {
                block.source == mez_agent::ContextSourceKind::PeerMessage
                    && block.label == context_label
            })
            .count()
    };
    assert_eq!(
        context_count(&service),
        1,
        "recipient context commits exactly once; sender presentation is not another context event"
    );
    for _ in 0..2 {
        service
            .finalize_settled_outbound_message_previews("%1", &turn.turn_id, &execution)
            .unwrap();
    }
    assert_eq!(
        service.message_service().snapshot_state().unwrap(),
        messages,
        "presentation finalization cannot alter messages or cursors"
    );
    assert_eq!(store.inspect_presentation(&conversation).unwrap(), entries);
    if fail_sender_index {
        let retained: Vec<_> = service
            .persistence
            .failed_static_presentation_rows_for_tests()
            .filter(|(_, path, _)| *path == tail)
            .collect();
        assert_eq!(retained.len(), 1);
        let (entry, _, stage) = retained[0];
        let written = sent[0];
        assert_eq!(entry.presentation, written.presentation);
        assert_eq!(entry.source_text, written.source_text);
        assert_eq!(entry.source_content_type, written.source_content_type);
        assert_eq!(entry.display_lines, written.display_lines);
        assert_eq!(entry.copy_lines, written.copy_lines);
        assert_eq!(entry.style_names, written.style_names);
        assert!(matches!(
            stage,
            crate::runtime::PresentationAppendFailureStage::UncertainWithAssignment { .. }
        ));
        assert!(service.ordinary_presentation_write_failed("%1"));
    }
    assert_eq!(
        service.snapshot_unsettled_received_peer_message_presentations(),
        receipts,
        "outbound finalization preserves exact pending receiver source, occurrence, eligibility and live-rendered state"
    );
    assert_eq!(context_count(&service), 1);
    assert_eq!(
        store.inspect_presentation(&receiver_conversation).unwrap(),
        received
    );
    assert_eq!(
        service.agent_pane_screen("%1").unwrap(),
        &displayed,
        "source/copy/time metadata must remain exact"
    );
    // Keep the sentinel below the narrow timestamp-reserved body width; the
    // previous multiword phrase legitimately wrapped across display rows.
    service
        .append_agent_status_text_to_terminal_buffer("%1", "continued")
        .unwrap();
    assert_eq!(
        service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n")
            .matches("continued")
            .count(),
        1,
        "type={content_type} verbose={verbose} cap={cap} timestamps={timestamps}"
    );
    assert_eq!(
        store
            .inspect_presentation(&conversation)
            .unwrap()
            .iter()
            .filter(|entry| entry.source_text.as_deref() == Some(r#"[["status","continued"]]"#)
                && entry.source_content_type.as_deref() == Some("application/vnd.mezzanine.agent-presentation.styled-lines+json; charset=utf-8"))
            .count(),
        1,
        "normal continuation must persist its exact typed status source once"
    );
    service
        .complete_running_agent_turn_and_start_ready(
            &turn,
            AgentTurnState::Completed,
            "accepted message settled",
        )
        .unwrap();
    let next = service
        .start_agent_prompt_turn("%1", "next ordinary turn")
        .unwrap();
    assert_ne!(next.turn_id, turn.turn_id);
    assert_eq!(
        service.message_service().next_message_sequence(),
        sequence + 1
    );
    service.terminate_all_pane_processes().unwrap();
}

/// A stream can pause immediately after rationale start. That empty component
/// owns no visible rows but remains valid source during durable resize replay.
/// Initial producer metadata and a reconstructed durable baseline can require
/// a changed screen even with no visible rationale rows. Replay must retain the
/// owner, and its subsequent identical candidate must be accepted without redraw.
#[test]
fn runtime_streamed_empty_rationale_noop_survives_resize_replay() {
    let mut service = test_runtime_service();
    let store = AgentTranscriptStore::new(temp_root("empty-rationale-noop-replay"));
    service
        .attach_primary("primary", true, Size::new(48, 12).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    set_agent_pane_screen_for_test(
        &mut service,
        "%1",
        TerminalScreen::new(Size::new(48, 12).unwrap(), 120).unwrap(),
    );
    service
        .append_agent_status_text_to_terminal_buffer("%1", "durable prefix")
        .unwrap();
    assert!(
        store
            .inspect_presentation(&conversation)
            .unwrap()
            .iter()
            .any(|entry| entry.source_text.is_some())
    );
    service
        .apply_agent_streaming_say_event_to_terminal_buffer(
            "%1",
            "empty-rationale",
            &mez_agent::StreamingSayEvent::RationaleStarted,
        )
        .unwrap();
    let work = service
        .take_agent_streaming_say_projection_work("%1", "empty-rationale")
        .unwrap()
        .expect("an empty started rationale remains source");
    service
        .apply_agent_streaming_say_projection_result(
            RuntimeSessionService::build_agent_streaming_say_projection(work.clone()).unwrap(),
        )
        .unwrap();
    let candidate = RuntimeSessionService::build_agent_streaming_say_projection(work).unwrap();
    assert!(
        &candidate.screen == service.agent_pane_screen("%1").unwrap(),
        "empty source must leave the entire prefix screen unchanged"
    );
    let before = service.runtime_metrics().clone();
    let rebuilt = service.rebuild_agent_presentation_after_resize("%1", Size::new(40, 12).unwrap());
    if let Err(error) = rebuilt {
        service.terminate_all_pane_processes().unwrap();
        panic!("empty-rationale resize replay failed: {error}");
    }
    assert!(rebuilt.unwrap());
    let after = service.runtime_metrics();
    assert_eq!(
        after.agent_streaming_projection_results,
        before.agent_streaming_projection_results + 1
    );
    assert_eq!(
        after.agent_streaming_projection_installs,
        before.agent_streaming_projection_installs + 1
    );
    assert_eq!(
        after.agent_streaming_projection_rejections,
        before.agent_streaming_projection_rejections
    );
    assert_eq!(
        service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n")
            .matches("durable prefix")
            .count(),
        1
    );
    assert!(
        service
            .take_agent_streaming_say_projection_work("%1", "empty-rationale")
            .unwrap()
            .is_none(),
        "accepted replay must advance projection metadata"
    );
    assert!(
        service
            .apply_pane_resize_completion_event("%1", Size::new(40, 13).unwrap())
            .unwrap()
    );
    let screen = service.agent_pane_screen("%1").unwrap().clone();
    let lineage = service.agent_pane_screen_lineage("%1", &conversation);
    let work = service
        .take_agent_streaming_say_projection_work("%1", "empty-rationale")
        .unwrap()
        .unwrap();
    let candidate = RuntimeSessionService::build_agent_streaming_say_projection(work).unwrap();
    assert!(
        candidate.screen == screen,
        "retained empty-source owner must produce an identical current candidate after height resize"
    );
    let before_noop = service.runtime_metrics().clone();
    assert_eq!(
        service
            .apply_agent_streaming_say_projection_outcome(candidate)
            .unwrap(),
        crate::runtime::render::RuntimeStreamingSayProjectionApplyOutcome::AcceptedUnchanged
    );
    assert_eq!(
        service.agent_pane_screen_lineage("%1", &conversation),
        lineage
    );
    assert!(service.agent_pane_screen("%1").unwrap() == &screen);
    assert_eq!(
        service
            .runtime_metrics()
            .agent_streaming_projection_installs,
        before_noop.agent_streaming_projection_installs
    );
    assert_eq!(
        service
            .runtime_metrics()
            .agent_streaming_projection_rejections,
        before_noop.agent_streaming_projection_rejections
    );
    service
        .apply_agent_streaming_say_event_to_terminal_buffer(
            "%1",
            "empty-rationale",
            &mez_agent::StreamingSayEvent::RationaleTextDelta {
                text: "continued thinking".into(),
            },
        )
        .unwrap();
    let work = service
        .take_agent_streaming_say_projection_work("%1", "empty-rationale")
        .unwrap()
        .unwrap();
    assert!(
        service
            .apply_agent_streaming_say_projection_result(
                RuntimeSessionService::build_agent_streaming_say_projection(work).unwrap()
            )
            .unwrap()
    );
    assert!(
        service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n")
            .contains("continued thinking")
    );
    service.terminate_all_pane_processes().unwrap();
}
