//! Async-runtime tests owned by agent provider behavior.

use super::super::*;

/// Verifies slow provider preparation does not block pane, window, or group
/// lifecycle mutation in the serialized runtime actor. The MCP fixture holds
/// initialization pending until the test releases it; a new-window command
/// must still complete while the provider claim waits outside actor ownership.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_processes_lifecycle_commands_while_provider_preparation_is_pending() {
    exercise_provider_preparation_lifecycle(false).await;
}

/// Stopping a turn while external MCP preparation is held must make the late
/// claim a no-op. The returned discovery outcome may be adopted, but cannot
/// restore the retired profile, claim a worker, or revive the interrupted turn.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_stop_during_provider_preparation_discards_late_claim() {
    exercise_provider_preparation_lifecycle(true).await;
}

/// Holds real stdio MCP initialization while an unrelated command or `/stop`
/// executes through the actor. File gates make the ordering deterministic.
async fn exercise_provider_preparation_lifecycle(stop: bool) {
    let root = std::env::temp_dir().join(format!(
        "mez-provider-preparation-responsiveness-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let started_path = root.join("started");
    let release_path = root.join("release");
    let script = format!(
        r#"printf started > '{}'
while [ ! -e '{}' ]; do sleep 0.01; done
while IFS= read -r line; do
case "$line" in
  *'"method":"initialize"'*)
printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2025-11-25","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"fixture","version":"1.0.0"}}}}}}'
;;
  *'"method":"notifications/initialized"'*)
;;
  *'"method":"tools/list"'*)
printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"tools":[]}}}}'
;;
esac
done"#,
        started_path.display(),
        release_path.display()
    );
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "slow-provider-preparation".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: format!(
                "[agents]\nshell_mode = \"pane\"\n[mcp_servers.fixture]\ncommand = \"/bin/sh\"\nargs = [\"-c\", {}]\nstartup_timeout_ms = 5000\napproval = \"allow\"\n",
                serde_json::to_string(&script).unwrap()
            ),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    // This fixture deliberately exercises pane-mode implicit stdio discovery;
    // native provider preparation does not launch executable integrations.
    service
        .execute_agent_shell_command(&primary, "exercise slow provider preparation")
        .unwrap();
    let task = service.pending_agent_provider_tasks()[0].clone();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let claim_handle = handle.clone();
        let claim = tokio::spawn(async move {
            claim_handle
                .claim_configured_agent_provider_task(
                    AgentId::opaque(task.agent_id).unwrap(),
                    task.turn_id,
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !started_path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("MCP preparation should reach the gated fixture");

        if stop {
            handle
                .execute_agent_shell_command(primary.clone(), "/stop".to_string())
                .await
                .unwrap();
        }
        let output = tokio::time::timeout(
            Duration::from_millis(250),
            handle.execute_terminal_command(primary.clone(), "new-window responsive".to_string()),
        )
        .await
        .expect("new-window must not queue behind provider preparation")
        .unwrap();
        assert!(output.contains("window"), "{output}");

        std::fs::write(&release_path, b"release").unwrap();
        let dispatch = claim.await.unwrap().unwrap();
        if stop {
            assert!(
                dispatch.is_none(),
                "late preparation must not revive a stopped turn"
            );
            assert!(
                handle
                    .pending_agent_provider_tasks()
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.service.session().windows().len(), 2);
    if stop {
        let turn = exit.service.agent_turn_ledger().turns().last().unwrap();
        assert_eq!(turn.state, mez_agent::AgentTurnState::Interrupted);
        assert!(
            exit.service
                .agent_turn_model_profile(&turn.turn_id)
                .is_none()
        );
        assert!(!exit.service.agent_provider_task_is_claimed(&turn.turn_id));
    }
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies submitting `/list-mcp` starts configured MCP transports outside
/// serialized actor ownership, leaving unrelated terminal work responsive
/// until the fixture releases discovery.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_list_mcp_startup_does_not_block_terminal_commands() {
    let root = std::env::temp_dir().join(format!(
        "mez-list-mcp-responsiveness-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let started_path = root.join("started");
    let release_path = root.join("release");
    let script = format!(
        concat!(
            "printf started > '{}'\n",
            "while [ ! -e '{}' ]; do sleep 0.01; done\n",
            "while IFS= read -r line; do\n",
            "case \"$line\" in\n",
            "  *'\"method\":\"initialize\"'*)\n",
            "printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"fixture\",\"version\":\"1.0.0\"}}}}}}'\n",
            ";;\n",
            "  *'\"method\":\"notifications/initialized\"'*) ;;\n",
            "  *'\"method\":\"tools/list\"'*)\n",
            "printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"tools\":[]}}}}'\n",
            ";;\n",
            "esac\n",
            "done"
        ),
        started_path.display(),
        release_path.display()
    );
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "slow-list-mcp".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: format!(
                "[mcp_servers.fixture]\ncommand = \"/bin/sh\"\nargs = [\"-c\", {}]\nstartup_timeout_ms = 5000\napproval = \"allow\"\n",
                serde_json::to_string(&script).unwrap()
            ),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let list_mcp_handle = handle.clone();
        let list_mcp_primary = primary.clone();
        let list_mcp = tokio::spawn(async move {
            list_mcp_handle
                .execute_agent_shell_command(list_mcp_primary, "/list-mcp".to_string())
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !started_path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("list-mcp startup should reach the gated fixture");

        let output = tokio::time::timeout(
            Duration::from_millis(250),
            handle.execute_terminal_command(primary.clone(), "show-metrics".to_string()),
        )
        .await
        .expect("terminal command must not queue behind list-mcp startup")
        .unwrap();
        assert!(output.contains("metrics source=async-runtime"), "{output}");

        std::fs::write(&release_path, b"release").unwrap();
        let response = list_mcp.await.unwrap().unwrap();
        assert!(response.contains("\"command\":\"list-mcp\""), "{response}");
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert_eq!(exit.service.session().windows().len(), 1);
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies that async provider worker failures can finish the active agent
/// turn through typed runtime event ingress. The failed event has enough
/// identity and error information to reuse the configured provider failure
/// path, including audit, prompt display, scheduler cleanup, and pending-task
/// removal, without returning an error to the daemon supervisor. A projected
/// unvalidated provider preview must disappear while the failure remains.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_applies_agent_provider_failure_events() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service
        .execute_agent_shell_command(&primary, "summarize the pane")
        .unwrap();
    assert!(start.contains(r#""state":"running""#), "{start}");
    let pending = service.pending_agent_provider_tasks();
    assert_eq!(pending.len(), 1);
    let task = pending[0].clone();
    let high_water_mark = service
        .agent_turn_contexts()
        .get(&task.turn_id)
        .unwrap()
        .event_sequence_high_water_mark();
    service
        .record_claimed_agent_provider_context_for_tests(&task.turn_id, high_water_mark)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let mut progress = RuntimeEventBatch::new();
        for event in [
            mez_agent::StreamingSayEvent::Started {
                action_index: 0,
                status: mez_agent::SayStatus::Progress,
                content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
            },
            mez_agent::StreamingSayEvent::TextDelta {
                action_index: 0,
                text: "unvalidated preview marker".to_string(),
            },
        ] {
            progress.push(RuntimeEvent::AgentProvider(
                AgentProviderEvent::StreamingSay {
                    agent_id: AgentId::opaque(task.agent_id.clone()).unwrap(),
                    turn_id: task.turn_id.clone(),
                    pane_id: task.pane_id.clone(),
                    claim_generation: 1,
                    event,
                },
            ));
        }
        assert_eq!(
            handle
                .submit_runtime_events(progress)
                .await
                .unwrap()
                .applied,
            2
        );
        let work = handle
            .take_streaming_say_projection_work(task.pane_id.clone(), task.turn_id.clone())
            .await
            .unwrap()
            .expect("unvalidated progress should project before failure");
        let projection = RuntimeSessionService::build_agent_streaming_say_projection(work).unwrap();
        assert!(
            handle
                .apply_streaming_say_projection(projection)
                .await
                .unwrap()
        );
        let view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(view.lines.join("\n").contains("unvalidated preview marker"));
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Failed {
            agent_id: AgentId::opaque(task.agent_id).unwrap(),
            turn_id: task.turn_id,
            claim_generation: 1,
            kind: "invalid_state".to_string(),
            message: "provider worker failed before response".to_string(),
            provider_failure_json: None,
            provider_raw_text: None,
            provider_output_limit_state: None,
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(report.side_effects, 1);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert!(exit.service.pending_agent_provider_tasks().is_empty());
    assert_eq!(
        exit.service
            .agent_shell_store()
            .get("%1")
            .and_then(|session| session.running_turn_id.as_deref()),
        None
    );
    let pane_text = exit
        .service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(pane_text.contains("agent: failure:"), "{pane_text}");
    assert_eq!(
        pane_text
            .matches("provider worker failed before response")
            .count(),
        1,
        "{pane_text}"
    );
    assert!(
        pane_text.contains("provider worker failed before response"),
        "{pane_text}"
    );
    assert!(
        !pane_text.contains("unvalidated preview marker"),
        "{pane_text}"
    );
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that async provider worker completions can apply a model-produced
/// execution through typed runtime ingress. This keeps successful provider
/// output on the same actor-owned transcript, audit, scheduler, prompt display,
/// and pane rendering path as the compatibility provider poller while allowing
/// future workers to perform network I/O outside the actor.
#[test]
fn async_actor_applies_agent_provider_completion_events() {
    std::thread::Builder::new()
        .name("provider-log-mode-parity".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread runtime should build");
            runtime.block_on(async {
                let complete = actor_provider_completion_case(false).await;
                let streamed = actor_provider_completion_case(true).await;
                assert_eq!(complete, streamed);
            });
        })
        .expect("provider-log test thread should spawn")
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
}

/// Runs the same actor completion with or without optional installed progress.
async fn actor_provider_completion_case(
    streamed: bool,
) -> (Vec<mez_terminal::TerminalStyledLine>, Vec<(String, String)>) {
    let mut service = test_service();
    let transcript_root = std::env::temp_dir().join(format!(
        "mez-provider-log-parity-{}-{streamed}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&transcript_root);
    service.set_agent_transcript_store(AgentTranscriptStore::new(transcript_root.clone()));
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let start = service
        .execute_agent_shell_command(&primary, "summarize the pane")
        .unwrap();
    assert!(start.contains(r#""state":"running""#), "{start}");
    let pending = service.pending_agent_provider_tasks();
    assert_eq!(pending.len(), 1);
    let task = pending[0].clone();
    let turn = mez_agent::AgentTurnRecord {
        turn_id: task.turn_id.clone(),
        conversation_id: "conversation-1".to_string(),
        agent_id: task.agent_id.clone(),
        pane_id: task.pane_id.clone(),
        trigger: mez_agent::AgentTurnTrigger::UserPrompt,
        started_at_unix_seconds: 1,
        deadline_at_unix_millis: 0,
        policy_profile: "default".to_string(),
        model_profile: "default".to_string(),
        parent_turn_id: None,
        state: mez_agent::AgentTurnState::Running,
        cooperation_mode: None,

        initial_capability: None,
    };
    let action = mez_agent::AgentAction {
        id: "say-1".to_string(),

        payload: mez_agent::AgentActionPayload::Say {
            status: mez_agent::SayStatus::Final,
            text: "Typed completion applied.".to_string(),
            content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
        },
    };
    let later = mez_agent::AgentAction {
        id: "say-2".to_string(),
        payload: mez_agent::AgentActionPayload::Say {
            status: mez_agent::SayStatus::Final,
            text: "Later validated answer.".to_string(),
            content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
        },
    };
    let response_batch = mez_agent::MaapBatch {
        rationale: "test action batch rationale".to_string(),

        actions: vec![action.clone(), later.clone()],
    };
    let execution = mez_agent::AgentTurnExecution {
        request: mez_agent::ModelRequest {
            provider: task.model_profile.provider.clone(),
            model: task.model_profile.model.clone(),
            model_capabilities: Default::default(),
            max_input_tokens: None,
            reasoning_effort: task
                .model_profile
                .provider_options
                .get("reasoning_effort")
                .cloned()
                .or_else(|| task.model_profile.reasoning_profile.clone()),
            thinking_enabled: task.model_profile.thinking_enabled(),
            latency_preference: task.model_profile.latency_preference.clone(),
            prompt_cache_retention: task
                .model_profile
                .provider_options
                .get("prompt_cache_retention")
                .cloned(),
            max_output_tokens: task.model_profile.max_output_tokens(),
            temperature: None,
            stop: None,
            prompt_cache_session_id: None,
            prompt_cache_lineage_id: None,
            turn_id: task.turn_id.clone(),
            agent_id: task.agent_id.clone(),
            available_mcp_tools: Vec::new(),
            memory_actions_enabled: false,
            issue_actions_enabled: true,
            interaction_kind: mez_agent::ModelInteractionKind::ActionExecution,
            allowed_actions: mez_agent::AllowedActionSet::for_capability(
                mez_agent::AgentCapability::RespondOnly,
            ),
            messages: vec![mez_agent::ModelMessage {
                role: mez_agent::ModelMessageRole::User,
                source: mez_agent::ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                content: "summarize the pane".to_string(),
            }]
            .into(),
        },
        response: mez_agent::ModelResponse {
            provider: task.model_profile.provider.clone(),
            model: task.model_profile.model.clone(),
            raw_text: "Typed completion applied.".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(response_batch),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: [&action, &later]
            .into_iter()
            .map(|action| {
                mez_agent::ActionResult::succeeded(
                    &turn,
                    action,
                    vec![match action.id.as_str() {
                        "say-1" => "Typed completion applied.".to_string(),
                        _ => "Later validated answer.".to_string(),
                    }],
                    None,
                )
            })
            .collect(),
        final_turn: true,
        terminal_state: mez_agent::AgentTurnState::Completed,
    };
    let (claimless_handle, claimless_actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let claimless_client = async {
        super::super::actor_fixture::settle_startup_retention(&claimless_handle).await;
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
            agent_id: AgentId::opaque(task.agent_id.clone()).unwrap(),
            turn_id: task.turn_id.clone(),
            claim_generation: 1,
            execution: Box::new(execution.clone()),
        }));
        let report = claimless_handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 0);
        claimless_handle.shutdown().await.unwrap();
    };
    let ((), mut claimless_exit) = tokio::join!(claimless_client, claimless_actor.run());
    assert!(claimless_exit.service.agent_turn_is_running(&task.turn_id));
    let high_water_mark = claimless_exit
        .service
        .agent_turn_contexts()
        .get(&task.turn_id)
        .unwrap()
        .event_sequence_high_water_mark();
    claimless_exit
        .service
        .record_claimed_agent_provider_context_for_tests(&task.turn_id, high_water_mark)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(claimless_exit.service)
        .build()
        .unwrap();

    let client = async {
        let completion = |claim_generation, execution: mez_agent::AgentTurnExecution| {
            let mut batch = RuntimeEventBatch::new();
            batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id: AgentId::opaque(task.agent_id.clone()).unwrap(),
                turn_id: task.turn_id.clone(),
                claim_generation,
                execution: Box::new(execution),
            }));
            batch
        };
        let stale = handle
            .submit_runtime_events(completion(2, execution.clone()))
            .await
            .unwrap();
        assert_eq!(stale.accepted, 1);
        assert_eq!(stale.applied, 0);

        if streamed {
            let mut progress = RuntimeEventBatch::new();
            for event in [
                mez_agent::StreamingSayEvent::Started {
                    action_index: 0,
                    status: mez_agent::SayStatus::Final,
                    content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
                },
                mez_agent::StreamingSayEvent::TextDelta {
                    action_index: 0,
                    text: "Typed completion applied.".to_string(),
                },
                mez_agent::StreamingSayEvent::TextComplete { action_index: 0 },
                mez_agent::StreamingSayEvent::ActionComplete { action_index: 0 },
                mez_agent::StreamingSayEvent::Started {
                    action_index: 1,
                    status: mez_agent::SayStatus::Final,
                    content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
                },
                mez_agent::StreamingSayEvent::TextDelta {
                    action_index: 1,
                    text: "Later validated answer.".to_string(),
                },
                mez_agent::StreamingSayEvent::TextComplete { action_index: 1 },
                mez_agent::StreamingSayEvent::ActionComplete { action_index: 1 },
            ] {
                progress.push(RuntimeEvent::AgentProvider(
                    AgentProviderEvent::StreamingSay {
                        agent_id: AgentId::opaque(task.agent_id.clone()).unwrap(),
                        turn_id: task.turn_id.clone(),
                        pane_id: task.pane_id.clone(),
                        claim_generation: 1,
                        event,
                    },
                ));
            }
            assert_eq!(
                handle
                    .submit_runtime_events(progress)
                    .await
                    .unwrap()
                    .applied,
                8
            );
            let work = handle
                .take_streaming_say_projection_work(task.pane_id.clone(), task.turn_id.clone())
                .await
                .unwrap()
                .expect("provider progress should project before completion");
            let projection =
                RuntimeSessionService::build_agent_streaming_say_projection(work).unwrap();
            assert!(
                handle
                    .apply_streaming_say_projection(projection)
                    .await
                    .unwrap()
            );
            let view = handle
                .render_client_view(
                    ClientViewRole::Primary,
                    Size::new(80, 24).unwrap(),
                    TerminalClientLoopConfig::default(),
                )
                .await
                .unwrap()
                .unwrap();
            let before_completion = view.lines.join("\n");
            assert_eq!(
                before_completion
                    .matches("Typed completion applied.")
                    .count(),
                1,
                "{before_completion}"
            );
            assert!(
                !before_completion.contains("Later validated answer."),
                "a later final say remains deferred until settlement: {before_completion}"
            );
        }

        let report = handle
            .submit_runtime_events(completion(1, execution))
            .await
            .unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert!(report.side_effects >= 1);
        let queued = handle
            .inspect_queued_persistence_for_tests(128)
            .await
            .unwrap();
        let settled = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 16,
                idle_interval: Duration::from_millis(1),
                ..Default::default()
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!(settled.failed, 0);
        let sources = queued
            .into_iter()
            .filter_map(|effect| match effect {
                RuntimeSideEffect::PersistPresentationEntries { entries, .. } => Some(entries),
                _ => None,
            })
            .flatten()
            .filter_map(|entry| {
                let text = entry.source_text?;
                let content_type = entry.source_content_type?;
                if content_type == crate::storage::transcript::activity::ACTIVITY_CONTENT_TYPE {
                    let activity =
                        crate::storage::transcript::activity::ActivitySource::decode(&text)
                            .unwrap();
                    Some((activity.source, activity.content_type))
                } else {
                    Some((text, content_type))
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        sources
    };

    let (sources, mut exit) = tokio::join!(client, actor.run());
    assert!(exit.service.pending_agent_provider_tasks().is_empty());
    assert_eq!(
        exit.service
            .agent_shell_store()
            .get("%1")
            .and_then(|session| session.running_turn_id.as_deref()),
        None
    );
    let pane_text = exit
        .service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        pane_text.contains("Typed completion applied."),
        "{pane_text}"
    );
    assert_eq!(
        pane_text
            .matches("│ mez> Typed completion applied.")
            .count(),
        1,
        "{pane_text}"
    );
    assert_eq!(
        pane_text.matches("│ mez> Later validated answer.").count(),
        1,
        "{pane_text}"
    );
    assert!(
        pane_text.find("│ mez> Typed completion applied.").unwrap()
            < pane_text.find("│ mez> Later validated answer.").unwrap(),
        "{pane_text}"
    );
    assert_eq!(
        pane_text
            .matches("│ thinking: test action batch rationale")
            .count(),
        1,
        "{pane_text}"
    );
    let presented = exit
        .service
        .pane_screen("%1")
        .unwrap()
        .normal_styled_content_lines()
        .into_iter()
        .map(|mut line| {
            // Elapsed-time status can cross a second boundary between the two
            // runs; compare all rows and styles without treating that clock as
            // provider-log output.
            // Producer identity/occurrence basis is intentionally distinct;
            // compare visual/style/copy parity, with stamp contracts tested separately.
            line.presentation = None;
            if line.text.starts_with("│ Worked for ") {
                line.text = "│ Worked for <elapsed>".to_string();
                line.copy_text = Some("Worked for <elapsed>".to_string());
            }
            line
        })
        .collect();
    exit.service.terminate_all_pane_processes().unwrap();
    let assistant_sources = sources
        .into_iter()
        .filter(|(text, _)| {
            matches!(
                text.as_str(),
                "test action batch rationale"
                    | "Typed completion applied."
                    | "Later validated answer."
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        assistant_sources
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>(),
        [
            "test action batch rationale",
            "Typed completion applied.",
            "Later validated answer."
        ],
        "streamed={streamed}: {assistant_sources:?}"
    );
    let _ = std::fs::remove_dir_all(transcript_root);
    (presented, assistant_sources)
}

/// Verifies provider-produced issue writes cross the actor-validation,
/// blocking persistence, and typed actor-resume boundaries before a sibling
/// external action becomes dispatchable.
///
/// The issue database must remain untouched after provider event ingress and
/// appear only after the persistence worker drains the validated settlement.
/// The sibling network action must remain queued but fenced until that same
/// settlement stores the execution used by external-action dispatch.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_fences_external_actions_while_provider_persistence_settles() {
    run_provider_persistence_handoff(false).await;
}

/// A full transient lane cannot leave persistence-owned work without a lease
/// or allow an unclaimed issue write after the affected turn fails.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_rejected_persistence_deadline_settles_exact_turn() {
    run_provider_persistence_handoff(true).await;
}

/// Drives the same provider completion with normal or rejected timer admission.
async fn run_provider_persistence_handoff(saturate_deadline: bool) {
    let config_root = std::env::temp_dir().join(format!(
        "mez-provider-issue-settlement-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&config_root);
    let mut service = test_service();
    service.set_config_root(config_root.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "record the issue")
        .unwrap();
    let task = service.pending_agent_provider_tasks()[0].clone();
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == task.turn_id)
        .cloned()
        .unwrap();
    let issue_action = mez_agent::AgentAction {
        id: "issue-add-1".to_string(),

        payload: mez_agent::AgentActionPayload::IssueAdd {
            kind: "task".to_string(),
            state: None,
            priority: None,
            title: "Deferred provider persistence".to_string(),
            body: None,
            notes: None,
            depends_on: Vec::new(),
        },
    };
    let network_action = mez_agent::AgentAction {
        id: "fetch-after-issue-1".to_string(),

        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.test/after-issue".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let execution = mez_agent::AgentTurnExecution {
        request: mez_agent::ModelRequest {
            provider: task.model_profile.provider.clone(),
            model: task.model_profile.model.clone(),
            model_capabilities: Default::default(),
            max_input_tokens: None,
            reasoning_effort: task
                .model_profile
                .provider_options
                .get("reasoning_effort")
                .cloned()
                .or_else(|| task.model_profile.reasoning_profile.clone()),
            thinking_enabled: task.model_profile.thinking_enabled(),
            latency_preference: task.model_profile.latency_preference.clone(),
            prompt_cache_retention: task
                .model_profile
                .provider_options
                .get("prompt_cache_retention")
                .cloned(),
            max_output_tokens: task.model_profile.max_output_tokens(),
            temperature: None,
            stop: None,
            prompt_cache_session_id: None,
            prompt_cache_lineage_id: None,
            turn_id: task.turn_id.clone(),
            agent_id: task.agent_id.clone(),
            available_mcp_tools: Vec::new(),
            memory_actions_enabled: false,
            issue_actions_enabled: true,
            interaction_kind: mez_agent::ModelInteractionKind::ActionExecution,
            allowed_actions: mez_agent::AllowedActionSet::all_enabled(),
            messages: vec![mez_agent::ModelMessage {
                role: mez_agent::ModelMessageRole::User,
                source: mez_agent::ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                content: "record the issue".to_string(),
            }]
            .into(),
        },
        response: mez_agent::ModelResponse {
            provider: task.model_profile.provider.clone(),
            model: task.model_profile.model.clone(),
            raw_text: "issue and network actions".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "persist one issue before fetching a source".to_string(),

                actions: vec![issue_action.clone(), network_action.clone()],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![
            mez_agent::ActionResult::running(
                &turn,
                &issue_action,
                vec!["issue action accepted".to_string()],
                Some(r#"{"state":"pending_persistence"}"#.to_string()),
            ),
            mez_agent::ActionResult::running(
                &turn,
                &network_action,
                vec!["network action accepted for worker execution".to_string()],
                None,
            ),
        ],
        final_turn: true,
        terminal_state: mez_agent::AgentTurnState::Running,
    };
    let database_path = config_root.join("issues.sqlite");
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .config(AsyncRuntimeActorConfig {
            side_effect_buffer: if saturate_deadline { 1 } else { 512 },
            ..AsyncRuntimeActorConfig::default()
        })
        .build()
        .unwrap();

    let client = async {
        handle
            .record_claimed_agent_provider_task_for_tests(task.turn_id.clone(), 1)
            .await
            .unwrap();
        if saturate_deadline {
            handle
                .queue_runtime_side_effects(vec![RuntimeSideEffect::DispatchAgentProvider {
                    agent_id: AgentId::opaque("agent-%1").unwrap(),
                    turn_id: "unrelated-turn".to_string(),
                }])
                .await
                .unwrap();
        }
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
            agent_id: AgentId::opaque(task.agent_id).unwrap(),
            turn_id: task.turn_id,
            claim_generation: 1,
            execution: Box::new(execution),
        }));
        let ingress = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(ingress.applied, 1);
        assert!(!database_path.exists());
        if saturate_deadline {
            assert!(
                handle
                    .drain_timer_side_effects(8)
                    .await
                    .unwrap()
                    .iter()
                    .all(
                        |effect| !matches!(effect, RuntimeSideEffect::ScheduleTimerAt { key, .. }
                    if key.kind == RuntimeTimerKind::ProviderPersistence)
                    )
            );
            assert!(
                handle
                    .drain_persistence_side_effects(8)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let queued = handle.drain_runtime_side_effects(8).await.unwrap();
            assert!(queued.iter().any(|effect| matches!(effect,
                RuntimeSideEffect::DispatchAgentProvider { turn_id, .. }
                    if turn_id == "unrelated-turn")));
            handle.shutdown().await.unwrap();
            return;
        }
        let lease = handle
            .drain_timer_side_effects(8)
            .await
            .unwrap()
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::ScheduleTimerAt { key, .. }
                    if key.kind == RuntimeTimerKind::ProviderPersistence =>
                {
                    Some(key)
                }
                _ => None,
            })
            .expect("provider persistence must have a deadline");
        assert_eq!(lease.owner_id, turn.turn_id);
        assert!(
            handle
                .drain_agent_provider_dispatch_side_effects(8)
                .await
                .unwrap()
                .is_empty(),
            "external dispatch must remain fenced while persistence owns the turn"
        );

        let persistence = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 2,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 2,
        )
        .await
        .unwrap();
        assert_eq!(persistence.drained, 1);
        assert_eq!(persistence.completed, 1);
        assert_eq!(persistence.failed, 0);
        assert_eq!(persistence.applied_events, 1);
        assert!(
            handle
                .drain_timer_side_effects(8)
                .await
                .unwrap()
                .iter()
                .any(|effect| matches!(effect,
                    RuntimeSideEffect::CancelTimer { key } if key == &lease
                ))
        );
        let mut late = RuntimeEventBatch::new();
        late.push(RuntimeEvent::Timer(TimerEvent {
            key: lease,
            now_ms: 1,
        }));
        assert_eq!(handle.submit_runtime_events(late).await.unwrap().applied, 0);
        assert_eq!(
            handle
                .drain_agent_provider_dispatch_side_effects(8)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::DispatchApprovedExternalAction {
                turn_id: turn.turn_id.clone(),
                action_id: network_action.id.clone(),
            }],
            "persistence settlement must release the preserved network action"
        );
        handle.shutdown().await.unwrap();
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    if saturate_deadline {
        assert!(!database_path.exists());
        assert_eq!(
            exit.service
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .unwrap()
                .state,
            mez_agent::AgentTurnState::Failed
        );
        assert!(
            exit.service
                .agent_provider_persistence_progress_turn_ids()
                .next()
                .is_none()
        );
        exit.service.terminate_all_pane_processes().unwrap();
        let _ = std::fs::remove_dir_all(config_root);
        return;
    }
    let connection = rusqlite::Connection::open(&database_path).unwrap();
    let count = connection
        .query_row("SELECT COUNT(*) FROM issues", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!(count, 1);
    assert!(exit.service.agent_turn_is_running(&turn.turn_id));
    assert_eq!(
        exit.service.pending_approved_external_actions(),
        vec![(turn.turn_id.clone(), network_action.id)]
    );
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(config_root);
}

/// A lost persistence-worker result must fail only the exact waiting generation,
/// without retrying a write or allowing its late failure to settle another turn.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_expires_lost_provider_persistence_result() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let response = service
        .execute_agent_shell_command(&primary, "wait for persistence")
        .unwrap();
    assert!(response.contains(r#""state":"running""#), "{response}");
    let turn_id = service.pending_agent_provider_tasks()[0].turn_id.clone();
    service.remove_pending_agent_provider_task(&turn_id);
    let generation = service.mark_agent_provider_persistence_pending(&turn_id);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let client = async {
        let key = RuntimeTimerKey::new(RuntimeTimerKind::ProviderPersistence, &turn_id, generation);
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::ScheduleTimer {
                key: key.clone(),
                delay_ms: 120_000,
            }])
            .await
            .unwrap();
        assert!(handle.drain_timer_side_effects(8).await.unwrap().iter().any(|effect|
            matches!(effect, RuntimeSideEffect::ScheduleTimer { key: scheduled, .. } if scheduled == &key)));
        let mut early = RuntimeEventBatch::new();
        early.push(RuntimeEvent::Timer(TimerEvent {
            key: key.clone(),
            now_ms: 1,
        }));
        assert_eq!(
            handle.submit_runtime_events(early).await.unwrap().applied,
            0
        );
        assert!(handle.agent_turn_is_running(&turn_id).await.unwrap());
        // Delivery alone is not expiry authority. Spend the captured active
        // allowance without waiting two wall-clock minutes in this fixture.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(121)).await;
        let mut expired = RuntimeEventBatch::new();
        expired.push(RuntimeEvent::Timer(TimerEvent {
            key: key.clone(),
            now_ms: 1,
        }));
        assert_eq!(
            handle.submit_runtime_events(expired).await.unwrap().applied,
            1
        );
        let mut late = RuntimeEventBatch::new();
        late.push(RuntimeEvent::AgentProvider(
            AgentProviderEvent::PersistenceFailed {
                turn_id: turn_id.clone(),
                generation,
                provider_id: "test".to_string(),
                kind: "persistence".to_string(),
                message: "late worker failure".to_string(),
            },
        ));
        assert_eq!(handle.submit_runtime_events(late).await.unwrap().applied, 0);
        let mut duplicate = RuntimeEventBatch::new();
        duplicate.push(RuntimeEvent::Timer(TimerEvent { key, now_ms: 2 }));
        assert_eq!(
            handle
                .submit_runtime_events(duplicate)
                .await
                .unwrap()
                .applied,
            0
        );
        tokio::time::resume();
        handle.shutdown().await.unwrap();
    };
    let ((), exit) = tokio::join!(client, actor.run());
    assert_eq!(
        exit.service
            .agent_turn_ledger()
            .turn(&turn_id)
            .unwrap()
            .state,
        mez_agent::AgentTurnState::Failed
    );
    assert!(
        exit.service
            .agent_provider_persistence_progress_turn_ids()
            .next()
            .is_none()
    );
    let pane = exit
        .service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(pane.contains("stage=awaiting_worker"), "{pane}");
    let text = pane.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        text.contains("committed and must not be replayed"),
        "{pane}"
    );
}

/// Verifies that provider completions queue durable transcript entries for the
/// persistence worker when a transcript store is configured. The actor assigns
/// transcript sequence numbers and records the pane reference immediately, while
/// filesystem writes happen only after the persistence worker drains the typed
/// transcript side effect.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_defers_agent_transcript_entries_to_persistence_worker() {
    let transcript_root = std::env::temp_dir().join(format!(
        "mez-async-transcript-defer-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&transcript_root);
    let transcript_store = AgentTranscriptStore::new(transcript_root.clone());
    let mut service = test_service();
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let transcript_path = transcript_store.transcript_path(&conversation_id).unwrap();
    let start = service
        .execute_agent_shell_command(&primary, "summarize the pane")
        .unwrap();
    assert!(start.contains(r#""state":"running""#), "{start}");
    let pending = service.pending_agent_provider_tasks();
    assert_eq!(pending.len(), 1);
    let task = pending[0].clone();
    let turn = mez_agent::AgentTurnRecord {
        turn_id: task.turn_id.clone(),
        conversation_id: "conversation-1".to_string(),
        agent_id: task.agent_id.clone(),
        pane_id: task.pane_id.clone(),
        trigger: mez_agent::AgentTurnTrigger::UserPrompt,
        started_at_unix_seconds: 1,
        deadline_at_unix_millis: 0,
        policy_profile: "default".to_string(),
        model_profile: "default".to_string(),
        parent_turn_id: None,
        state: mez_agent::AgentTurnState::Running,
        cooperation_mode: None,

        initial_capability: None,
    };
    let action = mez_agent::AgentAction {
        id: "say-1".to_string(),

        payload: mez_agent::AgentActionPayload::Say {
            status: mez_agent::SayStatus::Final,
            text: "Typed transcript completion.".to_string(),
            content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
        },
    };
    let response_batch = mez_agent::MaapBatch {
        rationale: "test action batch rationale".to_string(),

        actions: vec![action.clone()],
    };
    let execution = mez_agent::AgentTurnExecution {
        request: mez_agent::ModelRequest {
            provider: task.model_profile.provider.clone(),
            model: task.model_profile.model.clone(),
            model_capabilities: Default::default(),
            max_input_tokens: None,
            reasoning_effort: task
                .model_profile
                .provider_options
                .get("reasoning_effort")
                .cloned()
                .or_else(|| task.model_profile.reasoning_profile.clone()),
            thinking_enabled: task.model_profile.thinking_enabled(),
            latency_preference: task.model_profile.latency_preference.clone(),
            prompt_cache_retention: task
                .model_profile
                .provider_options
                .get("prompt_cache_retention")
                .cloned(),
            max_output_tokens: task.model_profile.max_output_tokens(),
            temperature: None,
            stop: None,
            prompt_cache_session_id: None,
                prompt_cache_lineage_id: None,
            turn_id: task.turn_id.clone(),
            agent_id: task.agent_id.clone(),
            available_mcp_tools: Vec::new(),
                memory_actions_enabled: false,
                issue_actions_enabled: true,
            interaction_kind: mez_agent::ModelInteractionKind::ActionExecution,
            allowed_actions: mez_agent::AllowedActionSet::for_capability(
                mez_agent::AgentCapability::RespondOnly,
            ),
            messages: vec![mez_agent::ModelMessage {
                role: mez_agent::ModelMessageRole::User,
                source: mez_agent::ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                content: "summarize the pane".to_string(),
            }]
            .into(),
        },
        response: mez_agent::ModelResponse {
            provider: task.model_profile.provider.clone(),
            model: task.model_profile.model.clone(),
            raw_text: "Typed transcript completion.".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(response_batch),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![mez_agent::ActionResult::succeeded(
            &turn,
            &action,
            vec!["Typed transcript completion.".to_string()],
            Some(
                r#"{"kind":"say","status":"final","content_type":"text/plain; charset=utf-8","text":"Typed transcript completion."}"#
                    .to_string(),
            ),
        )],
        final_turn: true,
        terminal_state: mez_agent::AgentTurnState::Completed,
    };
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        handle
            .record_claimed_agent_provider_task_for_tests(task.turn_id.clone(), 1)
            .await
            .unwrap();
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
            agent_id: AgentId::opaque(task.agent_id).unwrap(),
            turn_id: task.turn_id,
            claim_generation: 1,
            execution: Box::new(execution),
        }));

        let report = handle.submit_runtime_events(batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert!(report.side_effects >= 2);
        assert!(!transcript_path.exists());
        assert!(
            transcript_store
                .pending_append_receipts()
                .unwrap()
                .is_empty(),
            "no append is admitted before the checked bookkeeping read"
        );

        // Single-claim offers and receipt enrollment can take separate polls.
        // Exercise the final drain rather than assuming a fixed batch layout.
        let persistence = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 128,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| true,
        )
        .await
        .unwrap();
        assert!(persistence.drained >= 7);
        assert!(persistence.completed >= 6);
        assert_eq!(persistence.failed, 0);
        assert!(persistence.bytes_written > 0);

        let entries = transcript_store.inspect(&conversation_id).unwrap();
        assert!(!entries.is_empty());
        assert!(
            entries
                .iter()
                .any(|entry| { entry.content.contains("Typed transcript completion.") })
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert!(exit.service.pending_agent_provider_tasks().is_empty());
    assert!(exit.commands_processed >= 4);
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(transcript_root);
}

/// Verifies that submitted agent prompts are appended to the shared prompt
/// history through the persistence worker instead of being written while actor
/// state is applying the prompt. This keeps the hot input path non-blocking
/// while preserving the global prompt-history UX across sessions.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_defers_agent_prompt_history_to_persistence_worker() {
    let transcript_root = std::env::temp_dir().join(format!(
        "mez-async-prompt-history-defer-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&transcript_root);
    let transcript_store = AgentTranscriptStore::new(transcript_root.clone());
    let mut service = test_service();
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let conversation_id = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id
        .clone();
    let prompt_history_path = transcript_store
        .prompt_history_file(&conversation_id)
        .unwrap();
    let mezzanine_session_id = service.session().id.as_str().to_string();
    transcript_store.initialize(1).unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        // Startup retention owns an exact writer occurrence. Settle it before
        // inspecting the later prompt effects through the compatibility drain.
        let startup = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 1,
                ..Default::default()
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!((startup.completed, startup.failed), (1, 0));
        let response = handle
            .execute_agent_shell_command(primary.clone(), "remember this prompt".to_string())
            .await
            .unwrap();
        assert!(response.contains(r#""state":"running""#), "{response}");
        assert!(!prompt_history_path.exists());
        assert!(
            transcript_store
                .prompt_history(&conversation_id)
                .unwrap()
                .is_empty()
        );

        let steering = handle
            .execute_agent_shell_command(primary.clone(), "keep the latest checkpoint".to_string())
            .await
            .unwrap();
        assert!(steering.contains("injected_user_input"), "{steering}");

        let pending = handle
            .inspect_queued_persistence_for_tests(16)
            .await
            .unwrap();
        assert!(
            pending.iter().all(|effect| match effect {
                RuntimeSideEffect::PersistPresentationEntries { entries, .. } =>
                    entries.iter().all(|entry| {
                        entry.source_text.as_deref() != Some("keep the latest checkpoint")
                    }),
                _ => true,
            }),
            "pending steering must not be persisted as an ordinary prompt: {pending:?}"
        );
        assert_eq!(
            pending
                .iter()
                .filter(|effect| matches!(
                    effect,
                    RuntimeSideEffect::PersistAgentSessionMetadata { .. }
                ))
                .count(),
            1,
            "successive prompt mutations must retain only the newest pending metadata checkpoint: {pending:?}"
        );
        let metadata_position = pending
            .iter()
            .position(|effect| {
                matches!(
                    effect,
                    RuntimeSideEffect::PersistAgentSessionMetadata { .. }
                )
            })
            .expect("queued metadata checkpoint");
        let last_prompt_history_position = pending
            .iter()
            .rposition(|effect| matches!(effect, RuntimeSideEffect::PersistPromptHistory { .. }))
            .expect("queued prompt history");
        assert!(
            metadata_position > last_prompt_history_position,
            "the coalesced metadata checkpoint must follow every accepted prompt-history write: {pending:?}"
        );
        transcript_store.fail_next_agent_session_metadata_write();

        let persistence = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                // Each presentation group, checkpoint, and checkpoint retry
                // now ends its own writer offer.
                max_polls: 8,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        )
        .await
        .unwrap();
        assert_eq!(startup.drained + persistence.drained, 8);
        assert_eq!(startup.completed + persistence.completed, 6);
        assert_eq!(persistence.failed, 1);
        assert!(persistence.bytes_written > 0);

        assert_eq!(
            transcript_store.prompt_history(&conversation_id).unwrap(),
            vec![
                String::from("remember this prompt"),
                String::from("keep the latest checkpoint"),
            ]
        );
        assert!(
            transcript_store
                .load_agent_session_metadata(&mezzanine_session_id)
                .unwrap()
                .iter()
                .any(|metadata| metadata.conversation_id == conversation_id),
            "the persistence worker must checkpoint the accepted prompt session"
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert!(exit.commands_processed >= 4);
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(transcript_root);
}

/// Verifies that the async actor defers `/init` scaffold creation to the
/// persistence worker. The command path records the user-visible mutation
/// immediately, but the project instruction file is created by the async
/// persistence worker so the actor does not perform the potentially slow file
/// write inline.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_defers_agent_init_scaffold_to_persistence_worker() {
    let root = std::env::temp_dir().join(format!(
        "mez-async-agent-init-defer-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let scaffold = root.join("AGENTS.md");
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    let started = service
        .start_initial_pane_process(Some("sleep 30"))
        .unwrap();
    service
        .apply_pane_foreground_process_event(
            started.pane_id.clone(),
            "sleep",
            started.primary_pid,
            Some(root.to_string_lossy().to_string()),
        )
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let response = handle
            .execute_agent_shell_command(primary, "/init".to_string())
            .await
            .unwrap();
        assert!(response.contains(r#""kind":"mutated""#), "{response}");
        assert!(response.contains(r#""command":"init""#), "{response}");
        assert!(response.contains("created=true"), "{response}");
        assert!(
            !scaffold.exists(),
            "async actor should not create AGENTS.md before persistence worker drains"
        );

        let persistence = run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 2,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            |polls, _| polls >= 2,
        )
        .await
        .unwrap();
        assert_eq!(persistence.drained, 1);
        assert_eq!(persistence.completed, 1);
        assert_eq!(persistence.failed, 0);
        assert!(persistence.bytes_written > 0);

        let text = std::fs::read_to_string(&scaffold).unwrap();
        assert!(text.contains("# Repository Guidelines"), "{text}");
        assert!(
            text.contains("## Build, Test, and Development Commands"),
            "{text}"
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert!(exit.commands_processed >= 4);
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// Verifies submitting `/refresh-provider-info` through the visible interactive
/// prompt delegates provider I/O outside the actor and renders the completed
/// catalog report instead of the synchronous live-runtime diagnostic.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_refreshes_provider_info_from_interactive_prompt() {
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "interactive-provider-refresh".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\ndefault_provider = \"openai\"\ndefault_model_profile = \"default\"\n\n[providers.openai]\nkind = \"openai\"\nmodels = [\"gpt-5.5\"]\ndefault_model = \"gpt-5.5\"\n".to_string(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        handle
            .apply_attached_terminal_step_plan(
                primary.clone(),
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(
                        b"/refresh-provider-info\r".to_vec(),
                    )],
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .await
            .unwrap();
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        let view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        let output = view.lines.join("\n");
        assert!(
            output.contains("providers=1 refreshed=1 failed=0"),
            "{output}"
        );
        assert!(
            !output.contains("requires the live agent runtime"),
            "{output}"
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies an interactive provider-refresh completion invalidates its exact
/// owning client after the original prompt render has already been consumed.
/// The explicit completion fence prevents identical render effects from
/// coalescing and masking this completion-boundary contract.
#[tokio::test(flavor = "current_thread")]
async fn async_actor_invalidates_owner_after_provider_info_refresh_completion() {
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "interactive-provider-refresh-completion".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\ndefault_provider = \"openai\"\ndefault_model_profile = \"default\"\n\n[providers.openai]\nkind = \"openai\"\nmodels = [\"gpt-5.5\"]\ndefault_model = \"gpt-5.5\"\n".to_string(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let mut refresh = service
        .prepare_agent_prompt_provider_info_refresh(&primary, "%1", "/refresh-provider-info")
        .unwrap()
        .expect("interactive provider refresh should prepare worker-owned work");
    let work = refresh
        .work
        .take()
        .expect("prepared provider refresh should retain worker-owned work");
    let outcome = RuntimeSessionService::execute_provider_info_refresh(work).await;
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        handle
            .complete_agent_prompt_provider_info_refresh_for_tests(refresh, outcome)
            .await
            .unwrap();
        assert_eq!(
            handle
                .drain_render_side_effects_for_client(primary.clone(), 8)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::RenderClient {
                client_id: primary.clone(),
                reason: RenderInvalidationReason::AgentPrompt,
            }]
        );
        let view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            view.lines
                .join("\n")
                .contains("providers=1 refreshed=1 failed=0")
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
}
