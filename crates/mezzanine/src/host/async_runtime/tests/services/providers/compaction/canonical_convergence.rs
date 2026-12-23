//! Compaction convergence through real actor leases and canonical OpenAI
//! Responses HTTP construction. All traffic and synthetic auth are local to
//! this fixture; no user configuration, credentials or live provider is used.

use super::*;
use tokio::io::AsyncWriteExt;

/// An unknown model limit is valid for ordinary inference. When that request
/// is rejected for context length, compaction is unavailable, not service-fatal.
#[tokio::test(flavor = "current_thread")]
async fn async_openai_missing_compaction_budget_fails_only_the_original_turn() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let root = std::env::temp_dir().join(format!(
        "mez-openai-missing-compaction-budget-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    let store = AgentTranscriptStore::new(root.join("transcripts"));
    let auth = crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&root),
    );
    auth.login_openai_provider_credential(
        "default",
        crate::security::auth::OpenAiProviderCredential {
            api_key: "synthetic-loopback-only".into(),
            refresh_token: None,
            account_id: Some("synthetic-account".into()),
            organization_id: None,
            token_expires_at: None,
        },
        &auth.file_credential_store("openai").unwrap(),
    )
    .unwrap();
    let mut service = test_service();
    service.set_agent_transcript_store(store.clone());
    let config = ConfigLayer {
        name: "missing-compaction-budget".into(),
        path: None,
        format: ConfigFormat::Toml,
        scope: ConfigScope::Primary,
        trusted: true,
        text: format!(
            "[agents]\ndefault_provider=\"openai\"\ndefault_model_profile=\"default\"\nsession_title_policy=\"objective\"\n[providers.openai]\nkind=\"openai\"\nbase_url=\"http://{address}/v1/responses\"\nmodels=[\"gpt-test\",\"gpt-known\"]\ndefault_model=\"gpt-test\"\n[model_profiles.default]\nprovider=\"openai\"\nmodel=\"gpt-test\"\n[model_profiles.known]\nprovider=\"openai\"\nmodel=\"gpt-known\"\nmax_input_tokens=40000\n"
        ),
    };
    service.replace_config_layers(vec![config.clone()]).unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .execute_agent_shell_command(&primary, "saved source before context rejection")
        .unwrap();
    let predecessor = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .running_turn_id
        .clone()
        .unwrap();
    crate::test_support::compaction_source::complete_task(
        &mut service,
        &predecessor,
        "original source task completed",
        mez_agent::ProviderApiCompatibility::OpenAiResponses,
    );
    service.checkpoint_agent_session_metadata().unwrap();
    let archived = store.inspect(&conversation).unwrap();
    assert!(!archived.is_empty());
    service.terminate_all_pane_processes().unwrap();
    let session = service.session().clone();
    drop(service);
    let mut service = RuntimeSessionService::new(session, root.join("actor.sock"), 1).unwrap();
    service.enable_legacy_managed_startup_for_tests();
    service.set_auth_store(auth);
    service.set_agent_transcript_store(store.clone());
    service.replace_config_layers(vec![config]).unwrap();
    assert_eq!(
        service
            .restore_agent_sessions_from_transcript_store()
            .unwrap(),
        1
    );
    assert_eq!(
        service.agent_shell_store().get("%1").unwrap().session_id,
        conversation
    );
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "original rejected request")
        .unwrap();
    let turn = service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .running_turn_id
        .clone()
        .unwrap();
    let profile = service.agent_turn_model_profile(&turn).unwrap();
    assert_eq!(profile.model, "gpt-test");
    assert_eq!(profile.max_input_tokens(), None);
    assert_eq!(profile.context_window_tokens(), None);
    let sibling = service
        .split_pane_with_process(
            &primary,
            mez_mux::layout::SplitDirection::Vertical,
            Some("cat >/dev/null"),
        )
        .unwrap()
        .pane_id;
    let sibling_conversation = service
        .agent_shell_store_mut()
        .enter_or_resume(sibling.as_str())
        .unwrap()
        .session_id
        .clone();
    service
        .session_mut_for_tests()
        .select_pane(&primary, "%1")
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let stop = AtomicBool::new(false);
    let stopped = tokio::sync::Notify::new();
    let provider = async {
        let result = run_async_agent_provider_service(
            &handle,
            AsyncAgentProviderServiceConfig::new(1)
                .unwrap()
                .with_idle_interval(Duration::from_millis(5))
                .unwrap(),
            |_, state| {
                stop.load(Ordering::SeqCst) || matches!(state, RuntimeLifecycleState::Stopping)
            },
        )
        .await;
        stopped.notify_one();
        result
    };
    let (shutdown_server, mut server_shutdown) = tokio::sync::oneshot::channel();
    let server = async {
        let (mut socket, _) = tokio::select! {
            result = listener.accept() => result.unwrap(),
            result = &mut server_shutdown => { result.unwrap(); return 0; },
        };
        let body = tokio::select! {
            body = read_body(&mut socket, true) => body,
            result = &mut server_shutdown => { result.unwrap(); return 0; },
        };
        let submitted = body.to_string();
        assert!(submitted.contains("original rejected request"));
        assert!(submitted.contains("saved source before context rejection"));
        async_provider_concurrency_write_chat_error_response(&mut socket, 400,
            r#"{"error":{"message":"context length exceeded PRIVATE_PROVIDER_SENTINEL","code":"context_length_exceeded"}}"#).await;
        drop(socket);
        let (mut socket, _) = tokio::select! {
            result = listener.accept() => result.unwrap(),
            result = &mut server_shutdown => { result.unwrap(); return 1; },
        };
        let body = tokio::select! {
            body = read_body(&mut socket, true) => body,
            result = &mut server_shutdown => { result.unwrap(); return 1; },
        };
        assert_eq!(body["model"], "gpt-test");
        assert!(body.to_string().contains("sibling unknown-limit request"));
        respond(&mut socket, "sibling completed", true).await;
        drop(socket);
        let (mut socket, _) = tokio::select! {
            result = listener.accept() => result.unwrap(),
            result = &mut server_shutdown => { result.unwrap(); return 2; },
        };
        let body = tokio::select! {
            body = read_body(&mut socket, true) => body,
            result = &mut server_shutdown => { result.unwrap(); return 2; },
        };
        assert_eq!(body["model"], "gpt-known");
        let submitted = body.to_string();
        assert!(submitted.contains("fresh request after model selection"));
        assert!(submitted.contains("saved source before context rejection"));
        respond_with_model(&mut socket, "original pane recovered", true, "gpt-known").await;
        tokio::select! {
            biased;
            result = listener.accept() => panic!("unexpected subsequent provider connection: {:?}", result.map(|(_, address)| address)),
            result = &mut server_shutdown => result.unwrap(),
        }
        3
    };
    let client = async {
        handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::DispatchAgentProvider {
                agent_id: AgentId::opaque("agent-%1").unwrap(),
                turn_id: turn.clone(),
            }])
            .await
            .unwrap();
        let settled = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    _ = stopped.notified() => break (false, false),
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {
                        if handle.provider_turn_state_and_ownership_for_tests(&turn).await.unwrap()
                            == (Some(mez_agent::AgentTurnState::Failed), (false, false)) {
                            let displayed = handle.pane_screen_text_for_tests("%1").await.unwrap();
                            if displayed.matches("compaction unavailable:").count() != 1
                                || displayed.contains("PRIVATE_PROVIDER_SENTINEL")
                                || !displayed.contains("/model") || !displayed.contains("max_input_tokens") {
                                break (true, false);
                            }
                            let mut duplicate = RuntimeEventBatch::new();
                            duplicate.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Failed {
                                agent_id: AgentId::opaque("agent-%1").unwrap(),
                                turn_id: turn.clone(),
                                claim_generation: 1,
                                kind: "invalid_state".into(),
                                message: "context length exceeded".into(),
                                provider_failure_json: Some(r#"{"status_code":400,"code":"context_length_exceeded"}"#.into()),
                                provider_raw_text: None,
                                provider_output_limit_state: None,
                            }));
                            assert_eq!(handle.submit_runtime_events(duplicate).await.unwrap().applied, 0);
                            drain_missing_budget_fixture_persistence(&handle).await;
                            let manual = match handle.execute_agent_shell_command(primary.clone(), "/compact".into()).await {
                                Ok(manual) => manual,
                                Err(error) => break (true, { eprintln!("manual no-work command failed: {error}"); false }),
                            };
                            if !manual.contains("reason=missing-compaction-budget") {
                                assert!(manual.contains("state=preparing"), "{manual}");
                                loop {
                                    if handle.pane_screen_text_for_tests("%1").await.unwrap().contains("compact skipped") {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                }
                            }
                            assert!(handle.pending_agent_provider_tasks().await.unwrap().is_empty());
                            handle.execute_terminal_command(primary.clone(), format!("select-pane -t {sibling}")).await.unwrap();
                            handle.execute_agent_shell_command(primary.clone(), "sibling unknown-limit request".into()).await.unwrap();
                            loop {
                                if handle.pane_screen_text_for_tests(sibling.as_str()).await.unwrap().contains("sibling completed") {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            drain_missing_budget_fixture_persistence(&handle).await;
                            handle.execute_terminal_command(primary.clone(), "select-pane -t %1".into()).await.unwrap();
                            handle.execute_agent_shell_command(primary.clone(), "/model known".into()).await.unwrap();
                            handle.execute_agent_shell_command(primary.clone(), "fresh request after model selection".into()).await.unwrap();
                            loop {
                                if handle.pane_screen_text_for_tests("%1").await.unwrap().contains("original pane recovered") {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            drain_missing_budget_fixture_persistence(&handle).await;
                            break (true, true);
                        }
                    }
                }
            }
        }).await;
        if !matches!(settled, Ok((false, _))) {
            stop.store(true, Ordering::SeqCst);
            stopped.notified().await;
        }
        let _ = shutdown_server.send(());
        handle.shutdown().await.unwrap();
        settled
    };
    let actor = Box::pin(async move { Box::new(actor.run().await) });
    let (settled, provider, requests, mut exit) =
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(
                Box::pin(client),
                Box::pin(provider),
                Box::pin(server),
                actor
            )
        })
        .await
        .expect("hosted missing-budget fixture settled");
    exit.service.terminate_all_pane_processes().unwrap();
    let epoch = store.compaction_epoch(&conversation).unwrap();
    let history = store.inspect(&conversation).unwrap();
    std::fs::remove_dir_all(root).unwrap();
    provider.expect("missing limits must not stop the provider service");
    assert_eq!(
        requests, 3,
        "exact rejection, sibling, and fresh original-pane request"
    );
    assert_eq!(
        settled.unwrap(),
        (true, true),
        "the original turn must explain how to retry"
    );
    assert_eq!(
        exit.service.agent_turn_ledger().turn(&turn).unwrap().state,
        mez_agent::AgentTurnState::Failed
    );
    assert!(
        exit.service
            .agent_turn_ledger()
            .turns()
            .iter()
            .any(|record| record.conversation_id == sibling_conversation
                && record.state == mez_agent::AgentTurnState::Completed)
    );
    assert!(
        exit.service
            .agent_turn_ledger()
            .turns()
            .iter()
            .any(|record| record.conversation_id == conversation
                && record.model_profile == "known"
                && record.state == mez_agent::AgentTurnState::Completed)
    );
    assert!(
        !exit
            .service
            .agent_provider_retry_turn_ids()
            .any(|id| id == &turn)
    );
    assert!(!exit.service.agent_is_compacting("%1"));
    assert!(exit.service.pending_agent_provider_tasks().is_empty());
    assert!(exit.service.pending_agent_compaction_tasks().is_empty());
    assert!(epoch.is_none());
    assert!(history.starts_with(&archived));
}

async fn drain_missing_budget_fixture_persistence(
    handle: &crate::host::async_runtime::AsyncRuntimeSessionHandle,
) {
    run_async_persistence_side_effect_service(
        handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: 8,
            drain_limit: 64,
            idle_interval: Duration::from_millis(1),
        },
        |_, _| false,
    )
    .await
    .unwrap();
}

/// Actual provider boundary interrupted before completed-output validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryPath {
    /// A usable completed summary needs no extra model work.
    Direct,
    /// Incomplete HTTP body, followed by the exact frozen request.
    Transport,
    /// Typed provider generation cutoff, handled by the common output repair.
    OutputLimit,
    /// Compactor context rejection requiring smaller private source input.
    ContextSplit,
}

/// An ordinary context rejection freezes one fitting auxiliary input. A usable
/// long final publishes once and admits one ordinary continuation without size
/// chasing or a prospective ordinary-request fit gate.
/// Every captured canonical OpenAI body omits max_output_tokens, with and
/// without an internal allocation and in streaming and nonstreaming modes.
#[tokio::test(flavor = "current_thread")]
async fn async_openai_compaction_accepts_usable_long_final_once() {
    for stream in [false, true] {
        for allocation in [false, true] {
            Box::pin(qualify(false, stream, allocation, RetryPath::Direct, false)).await;
        }
    }
}

/// Manual preparation freezes canonical source and profile controls. The
/// common worker publishes one usable long final in one inference,
/// without dispatching an ordinary turn, in both stream/allocation modes.
#[tokio::test(flavor = "current_thread")]
async fn async_openai_manual_compaction_accepts_usable_long_final_once() {
    for stream in [false, true] {
        for allocation in [false, true] {
            Box::pin(qualify(true, stream, allocation, RetryPath::Direct, false)).await;
        }
    }
}

/// Actual auxiliary retries preserve canonical omission. Transport retains
/// exact input, generation cutoffs add bounded guidance, and context rejection
/// splits private source before chunk/synthesis work, in both streaming routes.
mod async_openai_compaction_retry_wires_omit_max_output_tokens {
    use super::*;

    // Each named route runs automatic and manual compaction with both
    // allocation modes. Each call still owns its actor, listener and store.
    macro_rules! route {
        ($name:ident, $streaming:literal, $retry:ident) => {
            mod $name {
                use super::*;

                #[tokio::test(flavor = "current_thread")]
                async fn automatic_uncapped() {
                    Box::pin(qualify(false, $streaming, false, RetryPath::$retry, false)).await;
                }

                #[tokio::test(flavor = "current_thread")]
                async fn automatic_allocated() {
                    Box::pin(qualify(false, $streaming, true, RetryPath::$retry, false)).await;
                }

                #[tokio::test(flavor = "current_thread")]
                async fn manual_uncapped() {
                    Box::pin(qualify(true, $streaming, false, RetryPath::$retry, false)).await;
                }

                #[tokio::test(flavor = "current_thread")]
                async fn manual_allocated() {
                    Box::pin(qualify(true, $streaming, true, RetryPath::$retry, false)).await;
                }
            }
        };
    }

    route!(unary_transport, false, Transport);
    route!(unary_output_limit, false, OutputLimit);
    route!(unary_context_split, false, ContextSplit);
    route!(streaming_transport, true, Transport);
    route!(streaming_output_limit, true, OutputLimit);
    route!(streaming_context_split, true, ContextSplit);
}

/// A second authoritative rejection of the accepted head must terminalize as
/// context unavailable, with one auxiliary call and no source/retention walkdown.
#[tokio::test(flavor = "current_thread")]
async fn async_openai_compaction_unchanged_head_rejection_never_reenters_model_work() {
    for streaming in [false, true] {
        Box::pin(qualify(false, streaming, true, RetryPath::Direct, true)).await;
    }
}

/// Owns the actor, worker, HTTP endpoint and response gate under one deadline.
/// Publication and archived source are observed independently of worker output.
async fn qualify(
    manual: bool,
    streaming: bool,
    allocation: bool,
    retry: RetryPath,
    reject_continuation: bool,
) {
    assert!(!reject_continuation || !manual);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let root = std::env::temp_dir().join(format!(
        "mez-openai-convergence-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    let store = AgentTranscriptStore::new(root.join("transcripts"));
    let auth = crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&root),
    );
    if streaming {
        // Existing ChatGPT route selects streaming. Synthetic non-expiring
        // credentials are fixture-owned and never leave the loopback endpoint.
        auth.login_openai_provider_credential(
            "default",
            crate::security::auth::OpenAiProviderCredential {
                api_key: "synthetic-loopback-only".into(),
                refresh_token: None,
                account_id: Some("synthetic-account".into()),
                organization_id: None,
                token_expires_at: None,
            },
            &auth.file_credential_store("openai").unwrap(),
        )
        .unwrap();
    }
    let mut service = test_service();
    service.set_agent_transcript_store(store.clone());
    service.set_auth_store(auth);
    service.configure_provider_retry_policy(mez_agent::ProviderRetryPolicy {
        max_attempts: 3,
        unlimited: false,
        initial_delay_ms: 20,
        max_delay_ms: 40,
    });
    let cap = if allocation {
        "max_output_tokens=12000\n"
    } else {
        ""
    };
    // Ordinary input reaches the wire before compaction. The repeated-rejection
    // case leaves genuine closed source in the raw tail, so only the new fence
    // can prevent another compactor; no limit changes during recovery.
    let input = if manual { 20000 } else { 100000 };
    let window = if manual { 40000 } else { 200000 };
    let retention = if reject_continuation { 100 } else { 10 };
    service.replace_config_layers(vec![ConfigLayer {
        name: "canonical-convergence".into(), path: None, format: ConfigFormat::Toml,
        scope: ConfigScope::Primary, trusted: true,
        text: format!("[agents]\ndefault_provider=\"openai\"\ndefault_model_profile=\"default\"\nsession_title_policy=\"objective\"\ncompaction_raw_retention_percent={retention}\n[providers.openai]\nkind=\"openai\"\nbase_url=\"http://{address}/v1/responses\"\nmodels=[\"gpt-test\"]\ndefault_model=\"gpt-test\"\n[model_profiles.default]\nprovider=\"openai\"\nmodel=\"gpt-test\"\ncontext_window_tokens={window}\nmax_input_tokens={input}\n{cap}"),
    }]).unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    let mut exact_manual_root = None;
    let turn = if manual {
        let original = (1..=3)
            .map(|sequence| {
                format!(
                    "CANONICAL_FROZEN_SOURCE_{sequence} {}",
                    "evidence ".repeat(1000),
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let current = crate::test_support::compaction_source::complete_task_and_admit_successor(
            &mut service,
            &primary,
            &original,
            "original manual source task completed",
            "preserve this exact manual task",
            mez_agent::ProviderApiCompatibility::OpenAiResponses,
        );
        exact_manual_root = Some(
            service.agent_turn_contexts()[&current]
                .chronology()
                .iter()
                .rev()
                .find(|event| event.block().source == mez_agent::ContextSourceKind::UserInstruction)
                .unwrap()
                .clone(),
        );
        crate::test_support::compaction_source::complete_task(
            &mut service,
            &current,
            "current manual task completed",
            mez_agent::ProviderApiCompatibility::OpenAiResponses,
        );
        None
    } else {
        // One original instruction is an indivisible canonical source unit.
        // A provider context rejection must use private chunks and synthesis,
        // without inventing execution closure for old unaccounted wire rows.
        let original = (1..=3)
            .map(|sequence| {
                format!(
                    "CANONICAL_FROZEN_SOURCE_{sequence} {}",
                    "evidence ".repeat(8000),
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        Some(
            crate::test_support::compaction_source::complete_task_and_admit_successor(
                &mut service,
                &primary,
                &original,
                "original source task completed",
                "continue with frozen evidence",
                mez_agent::ProviderApiCompatibility::OpenAiResponses,
            ),
        )
    };
    let archived = store.inspect(&conversation).unwrap();
    let initial_effect = turn
        .as_ref()
        .map(|turn| RuntimeSideEffect::DispatchAgentProvider {
            agent_id: AgentId::opaque("agent-%1").unwrap(),
            turn_id: turn.clone(),
        });
    let started = StdArc::new(tokio::sync::Notify::new());
    let release = StdArc::new(tokio::sync::Notify::new());
    let published = StdArc::new(tokio::sync::Notify::new());
    let phase = std::sync::atomic::AtomicUsize::new(0);
    let server = async {
        let mut requests = Vec::new();
        if !manual {
            let (mut socket, _) = listener.accept().await.unwrap();
            requests.push(read_body(&mut socket, streaming).await);
            phase.store(1, Ordering::SeqCst);
            async_provider_concurrency_write_chat_error_response(&mut socket, 400,
                r#"{"error":{"message":"context length exceeded","code":"context_length_exceeded"}}"#).await;
        }
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut body = read_body(&mut socket, streaming).await;
        if !reject_continuation {
            assert!(body.to_string().contains("CANONICAL_FROZEN_SOURCE_1"));
        }
        assert!(!body.to_string().contains("continue with frozen evidence"));
        phase.store(2, Ordering::SeqCst);
        if retry != RetryPath::Direct {
            requests.push(body.clone());
            interrupt(&mut socket, retry, streaming).await;
            drop(socket);
            (socket, _) = listener.accept().await.unwrap();
            let next = read_body(&mut socket, streaming).await;
            if retry == RetryPath::Transport {
                assert_eq!(body, next, "transport retries preserve exact frozen body");
            } else if retry == RetryPath::ContextSplit {
                assert!(next.to_string().len() < body.to_string().len());
            } else {
                assert!(
                    next.to_string()
                        .contains("[private epoch compaction output repair]")
                );
            }
            body = next;
        }
        // A fitting source with usable output needs one auxiliary call. Long
        // output is accepted without word targets or prospective fit correction.
        let corrected = if retry == RetryPath::Direct {
            format!("{}END", "v ".repeat(50_000))
        } else {
            "CANONICAL_ACCEPTED_PRIVATE".to_owned()
        };
        phase.store(3, Ordering::SeqCst);
        requests.push(body);
        started.notify_one();
        release.notified().await;
        respond(&mut socket, &corrected, streaming).await;
        let mut final_summary = corrected.clone();
        let mut extra_summaries = 0;
        if !manual || retry == RetryPath::ContextSplit {
            loop {
                let (mut socket, _) = if manual {
                    tokio::select! {
                        _ = published.notified() => break,
                        connection = listener.accept() => connection.unwrap(),
                    }
                } else {
                    listener.accept().await.unwrap()
                };
                let body = read_body(&mut socket, streaming).await;
                let next = body.to_string();
                if retry == RetryPath::ContextSplit && next.contains("conversation compactor") {
                    extra_summaries += 1;
                    assert!(extra_summaries <= 8, "finite frozen chunk/synthesis work");
                    requests.push(body);
                    final_summary = "CANONICAL_ACCEPTED_SYNTHESIS".into();
                    respond(&mut socket, &final_summary, streaming).await;
                    continue;
                }
                assert!(
                    next.contains(&final_summary),
                    "ordinary request must use the accepted head"
                );
                phase.store(4, Ordering::SeqCst);
                requests.push(body);
                if reject_continuation {
                    let (_, mut current) = store
                        .load_replay_epoch(&conversation, mez_agent::AgentContext::empty())
                        .unwrap()
                        .unwrap();
                    current
                        .select_provider_projection(
                            mez_agent::ReplayProviderProjection::new(
                                mez_agent::ProviderApiCompatibility::OpenAiResponses,
                                "openai",
                                "gpt-test",
                            )
                            .unwrap(),
                        )
                        .unwrap();
                    let policy = mez_agent::ReplayTailPolicy::new(input, retention).unwrap();
                    assert!(
                        matches!(
                            current.prepare_compaction(policy).unwrap(),
                            mez_agent::ReplayCompactionPreparation::Ready(_)
                        ),
                        "old retained source is selectable; reentry must be blocked by identity"
                    );
                    assert!(!current.automatic_compaction_is_fresh(policy).unwrap());
                    async_provider_concurrency_write_chat_error_response(&mut socket, 400,
                        r#"{"error":{"message":"context length exceeded","code":"context_length_exceeded"}}"#).await;
                } else {
                    respond(
                        &mut socket,
                        "ordinary canonical continuation completed",
                        streaming,
                    )
                    .await;
                }
                break;
            }
        }
        (requests, final_summary, extra_summaries)
    };
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let stop = StdArc::new(AtomicBool::new(false));
    let stopped = StdArc::new(tokio::sync::Notify::new());
    let provider = async {
        let report = run_async_agent_provider_service(
            &handle,
            AsyncAgentProviderServiceConfig::new(1)
                .unwrap()
                .with_idle_interval(Duration::from_millis(5))
                .unwrap(),
            |_, state| {
                stop.load(Ordering::SeqCst) || matches!(state, RuntimeLifecycleState::Stopping)
            },
        )
        .await
        .unwrap();
        stopped.notify_one();
        report
    };
    let client = async {
        if let Some(effect) = initial_effect {
            handle
                .queue_runtime_side_effects(vec![effect])
                .await
                .unwrap();
        } else {
            let outcome = handle
                .execute_agent_shell_command(primary.clone(), "/compact".into())
                .await
                .unwrap();
            assert!(
                outcome.contains("state=preparing"),
                "manual preparation must start"
            );
        }
        loop {
            tokio::select! {
                _ = started.notified() => break,
                _ = tokio::time::sleep(Duration::from_millis(5)) => {
                    for effect in handle.drain_timer_side_effects(32).await.unwrap() {
                        if let RuntimeSideEffect::ScheduleTimer { key, .. } = effect
                            && key.kind == RuntimeTimerKind::CompactionRetry {
                            let mut events = RuntimeEventBatch::new();
                            events.push(RuntimeEvent::Timer(TimerEvent { key, now_ms: 1 }));
                            assert_eq!(handle.submit_runtime_events(events).await.unwrap().applied, 1);
                        }
                    }
                    let view = handle.render_client_view(ClientViewRole::Primary, Size::new(100, 30).unwrap(),
                        TerminalClientLoopConfig::default()).await.unwrap().unwrap();
                    if let Some(cause) = view.lines.iter().find(|line| line.contains("agent: failure:") || line.contains("compact failed")) {
                        panic!("fixture admission failed before summary gate: {cause}");
                    }
                }
            }
        }
        assert!(store.compaction_epoch(&conversation).unwrap().is_none());
        assert!(
            store
                .load_replay_epoch(&conversation, mez_agent::AgentContext::empty())
                .unwrap()
                .is_none()
        );
        assert!(
            handle
                .pending_agent_provider_tasks()
                .await
                .unwrap()
                .is_empty()
        );
        release.notify_one();
        loop {
            run_async_persistence_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 4,
                    drain_limit: 64,
                    idle_interval: Duration::from_millis(1),
                },
                |_, _| false,
            )
            .await
            .unwrap();
            let view = handle
                .render_client_view(
                    ClientViewRole::Primary,
                    Size::new(100, 30).unwrap(),
                    TerminalClientLoopConfig::default(),
                )
                .await
                .unwrap()
                .unwrap();
            if view.lines.iter().any(|line| {
                line.contains(if manual {
                    "canonical compaction head accepted"
                } else if reject_continuation {
                    "context unavailable"
                } else {
                    "ordinary canonical continuation completed"
                })
            }) && (!reject_continuation
                || !handle
                    .agent_turn_is_running(turn.as_deref().unwrap())
                    .await
                    .unwrap())
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        published.notify_one();
        stop.store(true, Ordering::SeqCst);
        stopped.notified().await;
        run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 8,
                drain_limit: 64,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| false,
        )
        .await
        .unwrap();
        handle.shutdown().await.unwrap();
    };
    // Keep the actor and its exit out of the inline join and timeout frames.
    let actor = Box::pin(async move { Box::new(actor.run().await) });
    let ((), report, (requests, corrected, extra_summaries), mut exit) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(Box::pin(client), Box::pin(provider), Box::pin(server), actor)
    }).await.unwrap_or_else(|_| panic!("canonical fixture deadline: manual={manual} streaming={streaming} allocation={allocation} phase={}", phase.load(Ordering::SeqCst)));
    assert_eq!(
        requests.len(),
        (if manual { 1 } else { 3 }) + usize::from(retry != RetryPath::Direct) + extra_summaries
    );
    if retry == RetryPath::ContextSplit {
        // The rejected original is one completed recovery wave. Smaller input
        // may then use parallel waves of up to four actual auxiliary requests;
        // report.executions counts those worker outcomes, not HTTP requests.
        // Exact response expense and complete wire capture are checked below.
        let ordinary = u64::from(!manual && !reject_continuation);
        let successful_auxiliary = 1 + extra_summaries as u64;
        assert!(
            (ordinary + 1 + successful_auxiliary.div_ceil(4)..=ordinary + 1 + successful_auxiliary)
                .contains(&report.executions)
        );
    } else {
        assert_eq!(
            report.executions,
            (if manual || reject_continuation { 1 } else { 2 })
                + extra_summaries as u64
                + u64::from(retry == RetryPath::OutputLimit)
        );
    }
    if retry == RetryPath::ContextSplit {
        assert!(
            extra_summaries >= 1,
            "rejected source must complete its remaining private work: manual={manual} streaming={streaming} extra={extra_summaries}"
        );
    }
    assert!(!exit.service.agent_is_compacting("%1"));
    assert!(exit.service.pending_agent_provider_tasks().is_empty());
    assert!(exit.service.pending_agent_compaction_tasks().is_empty());
    let usage = exit
        .service
        .agent_token_usage_for_conversation(&conversation);
    let input: u64 = usage.values().map(|value| value.input_tokens).sum();
    let output: u64 = usage.values().map(|value| value.output_tokens).sum();
    let cutoff = u64::from(retry == RetryPath::OutputLimit);
    let complete_responses =
        (if manual || reject_continuation { 1 } else { 2 }) + extra_summaries as u64;
    assert_eq!(input, complete_responses * 100 + cutoff * 10);
    assert_eq!(output, complete_responses * 10 + cutoff);
    let (_, cold) = AgentTranscriptStore::new(store.root())
        .load_replay_epoch(&conversation, mez_agent::AgentContext::empty())
        .unwrap()
        .unwrap();
    assert_eq!(cold.context().chronology()[0].block().content, corrected);
    if reject_continuation {
        assert_eq!(cold.revision().get(), 1);
    }
    if let Some(exact) = exact_manual_root {
        assert_eq!(
            cold.context()
                .chronology()
                .iter()
                .find(|event| event.record().occurrence_id() == exact.record().occurrence_id()),
            Some(&exact)
        );
    }
    assert_eq!(
        &store.inspect(&conversation).unwrap()[..archived.len()],
        archived.as_slice()
    );
    if !manual {
        assert_eq!(
            exit.service
                .agent_turn_ledger()
                .turn(turn.as_deref().unwrap())
                .unwrap()
                .state,
            if reject_continuation {
                mez_agent::AgentTurnState::Failed
            } else {
                mez_agent::AgentTurnState::Completed
            }
        );
    }
    exit.service.terminate_all_pane_processes().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// Captures and checks the actual canonical HTTP body, not ModelRequest fields.
async fn read_body(socket: &mut tokio::net::TcpStream, streaming: bool) -> serde_json::Value {
    let request = async_provider_concurrency_read_http_request(socket).await;
    let body: serde_json::Value =
        serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert!(body.get("max_output_tokens").is_none());
    assert_eq!(body["stream"], streaming);
    body
}

/// Emits real incomplete/cutoff/context-limit wire responses. The production
/// retry owner, not incomplete response content, decides subsequent work.
async fn interrupt(socket: &mut tokio::net::TcpStream, retry: RetryPath, streaming: bool) {
    match retry {
        RetryPath::ContextSplit => async_provider_concurrency_write_chat_error_response(
            socket,
            400,
            r#"{"error":{"message":"context length exceeded","code":"context_length_exceeded"}}"#,
        )
        .await,
        RetryPath::Transport => {
            let fragment = "{\"status\":\"completed\",\"output\":[";
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{fragment}", fragment.len() + 100).as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
        RetryPath::OutputLimit => {
            let response = serde_json::json!({"id":"fixture-incomplete", "model":"gpt-test", "status":"incomplete",
                "incomplete_details":{"reason":"max_output_tokens"}, "output":[], "usage":{"input_tokens":10,"output_tokens":1}});
            let (content_type, body) = if streaming {
                (
                    "text/event-stream",
                    format!(
                        "event: response.incomplete\ndata: {}\n\n",
                        serde_json::json!({"type":"response.incomplete", "response":response})
                    ),
                )
            } else {
                ("application/json", response.to_string())
            };
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
        RetryPath::Direct => unreachable!("direct path injects no failure"),
    }
}

/// Supplies complete framed MAAP through real Responses JSON/SSE parsing.
async fn respond(socket: &mut tokio::net::TcpStream, text: &str, streaming: bool) {
    respond_with_model(socket, text, streaming, "gpt-test").await;
}

async fn respond_with_model(
    socket: &mut tokio::net::TcpStream,
    text: &str,
    streaming: bool,
    model: &str,
) {
    let batch = serde_json::json!({"rationale":"complete fixture output", "actions":[{
        "type":"say", "status":"final", "content_type":"text/plain; charset=utf-8", "text":text,
    }]})
    .to_string();
    let response = serde_json::json!({"id":"fixture-response", "model":model, "status":"completed",
        "output":[{"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":batch}]}],
        "usage":{"input_tokens":100,"output_tokens":10}});
    let (content_type, body) = if streaming {
        (
            "text/event-stream",
            format!(
                "event: response.output_item.done\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
                serde_json::json!({"type":"response.output_item.done", "item":response["output"][0]}),
                serde_json::json!({"type":"response.completed", "response":response})
            ),
        )
    } else {
        ("application/json", response.to_string())
    };
    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
}
