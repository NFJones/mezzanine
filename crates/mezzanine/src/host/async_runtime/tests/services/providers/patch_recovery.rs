//! Exact malformed patch recovery through real local provider and actor workers.
//!
//! The loopback server emits ordinary provider HTTP responses, never fabricated
//! action results or completion events. Gates qualify rejection before effects;
//! production native patch workers own the sole corrected filesystem mutation.
//! Corrected patches create missing parents, retaining distinct directory facts
//! through actual provider continuation. Temporary runtime/auth/storage roots
//! isolate the fixture from user settings.

use super::*;

/// A malformed middle patch rejects its whole batch before either valid shell
/// sibling runs. The real provider service sends same-turn correction, then the
/// actor/native worker applies only the corrected patch and finishes normally.
/// The append-only source and action ledger must contain no rejected sibling
/// execution or duplicate successful file mutation.
#[tokio::test(flavor = "current_thread")]
async fn async_provider_exact_patch_repair_rejects_siblings_and_applies_once() {
    Box::pin(qualify(false, false, SummaryReply::Valid, false, false)).await;
}

/// Repeated invalid decoded patches, or a malformed outer response followed by
/// invalid patches, spend the same canonical repair capacity. Exactly two
/// corrective exchanges precede one response-only failure summary; the real
/// actor settles failed with no sibling/file effects and conserved mock usage.
#[tokio::test(flavor = "current_thread")]
async fn async_provider_exact_patch_exhaustion_leaves_all_effects_absent() {
    for malformed_outer in [false, true] {
        Box::pin(qualify(
            true,
            malformed_outer,
            SummaryReply::Valid,
            false,
            false,
        ))
        .await;
    }
}

/// Failure-summary parsing or response-only validation has a separate bounded
/// repair phase. Its billed observations must survive both successful summary
/// repair and failed summary exhaustion, without dispatching hostile actions.
#[tokio::test(flavor = "current_thread")]
async fn async_provider_exact_patch_summary_repair_conserves_all_observed_expense() {
    for reply in [
        SummaryReply::MalformedJson,
        SummaryReply::HostileBatch,
        SummaryReply::ExhaustedBatch,
    ] {
        Box::pin(qualify(true, false, reply, false, false)).await;
    }
}

/// A prior accepted batch may already have committed an effect before a later
/// malformed batch reaches correction. Both correction and exhaustion must
/// preserve that append exactly once: no rollback, sibling dispatch or replay
/// is permitted when the canonical worker settles the later rejected batch.
#[tokio::test(flavor = "current_thread")]
async fn async_provider_exact_patch_recovery_preserves_prior_effect_without_replay() {
    for exhausted in [false, true] {
        Box::pin(qualify(exhausted, false, SummaryReply::Valid, true, false)).await;
    }
}

/// Synthetic summary behavior, never a fabricated actor completion.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SummaryReply {
    /// An ordinary valid response-only summary.
    Valid,
    /// A nonretryable HTTP error with no observed summary usage.
    FailedRequest,
    /// Invalid JSON followed by one valid summary correction.
    MalformedJson,
    /// A forbidden action batch followed by one valid summary correction.
    HostileBatch,
    /// Two forbidden action batches exhaust the summary-only repair phase.
    ExhaustedBatch,
}

/// Three real malformed provider responses exhaust canonical correction. An
/// unbilled authentication failure in best-effort summary must settle that
/// original failure once, not restart the runtime's independent MAAP budget.
#[tokio::test(flavor = "current_thread")]
async fn async_provider_exact_patch_failed_summary_does_not_restart_correction() {
    Box::pin(qualify(
        true,
        true,
        SummaryReply::FailedRequest,
        false,
        false,
    ))
    .await;
}

/// A real in-place routing response selects the execution profile before the
/// malformed patch is emitted. Both correction and exhaustion stay on that
/// selected model and logical turn, without restarting routing or resetting
/// repair capacity; router expense is separately conserved in the same totals.
#[tokio::test(flavor = "current_thread")]
async fn async_provider_exact_patch_routed_recovery_preserves_selected_turn() {
    for exhausted in [false, true] {
        Box::pin(qualify(exhausted, false, SummaryReply::Valid, false, true)).await;
    }
}

/// Owns one isolated actor/provider/persistence pipeline under a finite deadline.
/// Auxiliary title generation is disabled so every observed HTTP exchange has
/// the admitted action or correction purpose, not a coincidental title request.
async fn qualify(
    exhausted: bool,
    malformed_outer: bool,
    summary_reply: SummaryReply,
    prior_effect: bool,
    routed: bool,
) {
    Box::pin(qualify_with_lifecycle(
        exhausted,
        malformed_outer,
        summary_reply,
        prior_effect,
        routed,
        Lifecycle::Keep,
    ))
    .await;
}

/// Lifecycle selected while an actual corrective HTTP request is held.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    /// Adopt the corrected or failed response normally.
    Keep,
    /// Stop the owning turn before releasing its response.
    Stop,
    /// Stop and replace its conversation before response release.
    Replace,
}

/// Cancellation and replacement during a held correction cannot dispatch its
/// valid late patch or replay an earlier append. The transport may already be
/// closed by cancellation; both outcomes must leave the same effect boundary.
#[tokio::test(flavor = "current_thread")]
async fn async_provider_exact_patch_cancelled_and_replaced_correction_has_no_late_effect() {
    for lifecycle in [Lifecycle::Stop, Lifecycle::Replace] {
        Box::pin(qualify_with_lifecycle(
            false,
            false,
            SummaryReply::Valid,
            true,
            false,
            lifecycle,
        ))
        .await;
    }
}

/// Extends the ordinary fixture with deterministic actor lifecycle changes,
/// keeping original request/accounting and transcript ownership unchanged.
async fn qualify_with_lifecycle(
    exhausted: bool,
    malformed_outer: bool,
    summary_reply: SummaryReply,
    prior_effect: bool,
    routed: bool,
    lifecycle: Lifecycle,
) {
    let root = std::env::temp_dir().join(format!(
        "mez-real-patch-repair-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    let root = std::fs::canonicalize(root).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let correction_seen = StdArc::new(tokio::sync::Notify::new());
    let correction_release = StdArc::new(tokio::sync::Notify::new());
    let final_seen = StdArc::new(tokio::sync::Notify::new());
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut first = async_provider_concurrency_read_http_request(&mut stream).await;
        if routed {
            assert!(first.contains(r#""model":"router-model""#));
            async_provider_concurrency_write_chat_content_response(
                &mut stream, "router-model",
                r#"{"version":1,"size":"large","reasoning_effort":"high","confidence":0.99,"rationale":"qualify selected patch execution"}"#,
            ).await;
            drop(stream);
            (stream, _) = listener.accept().await.unwrap();
            first = async_provider_concurrency_read_http_request(&mut stream).await;
            assert!(first.contains(r#""model":"local-chat-model""#));
        }
        assert!(first.contains("repair the complete patch batch"));
        let first_body: serde_json::Value =
            serde_json::from_str(first.split_once("\r\n\r\n").unwrap().1).unwrap();
        if prior_effect {
            let earlier = serde_json::json!({
                "rationale":"commit an earlier independent effect",
                "actions":[{"type":"shell_command","summary":"append earlier effect once","command":"printf earlier >> earlier-effect"}]
            }).to_string();
            async_provider_concurrency_write_chat_content_response(
                &mut stream,
                "local-chat-model",
                &earlier,
            )
            .await;
            drop(stream);
            (stream, _) = listener.accept().await.unwrap();
            let continuation = async_provider_concurrency_read_http_request(&mut stream).await;
            assert!(continuation.contains("shell_command"));
            assert_eq!(
                std::fs::read(root.join("earlier-effect")).unwrap(),
                b"earlier"
            );
        }
        let invalid = serde_json::json!({
            "rationale":"invalid middle patch must reject all actions",
            "actions":[
                {"type":"shell_command","summary":"first invalid sibling","command":"printf first >> forbidden-first"},
                {"type":"apply_patch","patch":"*** Begin Patch\n*** Add File: corrected/parents/file.txt\n+must not apply\n"},
                {"type":"shell_command","summary":"last invalid sibling","command":"printf last >> forbidden-last"}
            ]
        }).to_string();
        async_provider_concurrency_write_chat_content_response(
            &mut stream,
            "local-chat-model",
            if malformed_outer { "{" } else { &invalid },
        )
        .await;
        drop(stream);
        let (mut stream, _) = listener.accept().await.unwrap();
        let repair = async_provider_concurrency_read_http_request(&mut stream).await;
        let body: serde_json::Value =
            serde_json::from_str(repair.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["model"], first_body["model"]);
        assert_eq!(body["response_format"], first_body["response_format"]);
        if malformed_outer {
            assert!(repair.contains("provider MAAP output is malformed"));
        } else {
            assert!(
                repair.contains("apply_patch Mezzanine patch blocks must end with *** End Patch")
            );
        }
        correction_seen.notify_one();
        correction_release.notified().await;
        if lifecycle != Lifecycle::Keep {
            use tokio::io::AsyncWriteExt;
            let content = serde_json::json!({"rationale":"late valid correction", "actions":[{"type":"apply_patch","patch":"*** Begin Patch\n*** Add File: corrected/parents/file.txt\n+late forbidden effect\n*** End Patch"}]}).to_string();
            let body = serde_json::json!({"model":"local-chat-model","choices":[{"message":{"role":"assistant","content":content,"tool_calls":[]}}]}).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            // Cancellation may close this peer before the late response is sent.
            // Do not reinterpret a failed transport write as a fixture failure
            // or an adopted provider response; effects are asserted separately.
            let _ = stream.write_all(response.as_bytes()).await;
            final_seen.notify_one();
            return;
        }
        if exhausted {
            async_provider_concurrency_write_chat_content_response(
                &mut stream,
                "local-chat-model",
                if summary_reply == SummaryReply::FailedRequest {
                    "{"
                } else {
                    &invalid
                },
            )
            .await;
            drop(stream);
            let (mut stream, _) = listener.accept().await.unwrap();
            let second_repair = async_provider_concurrency_read_http_request(&mut stream).await;
            assert!(
                second_repair.contains(if summary_reply == SummaryReply::FailedRequest {
                    "provider MAAP output is malformed"
                } else {
                    "apply_patch Mezzanine patch blocks must end with *** End Patch"
                })
            );
            async_provider_concurrency_write_chat_content_response(
                &mut stream,
                "local-chat-model",
                if summary_reply == SummaryReply::FailedRequest {
                    "{"
                } else {
                    &invalid
                },
            )
            .await;
            drop(stream);
            let (mut stream, _) = listener.accept().await.unwrap();
            let summary = async_provider_concurrency_read_http_request(&mut stream).await;
            assert!(summary.contains("[failure summary state]"));
            assert!(!root.join("corrected/parents/file.txt").exists());
            assert!(!root.join("forbidden-first").exists());
            assert!(!root.join("forbidden-last").exists());
            if summary_reply == SummaryReply::FailedRequest {
                final_seen.notify_one();
                async_provider_concurrency_write_chat_error_response(
                    &mut stream,
                    401,
                    r#"{"error":{"message":"mock unauthorized"}}"#,
                )
                .await;
                return;
            }
            if summary_reply != SummaryReply::Valid {
                let hostile = serde_json::json!({"rationale":"must remain response-only", "actions":[{"type":"shell_command","summary":"must not execute summary","command":"printf forbidden > forbidden-summary"}]}).to_string();
                async_provider_concurrency_write_chat_content_response(
                    &mut stream,
                    "local-chat-model",
                    if summary_reply == SummaryReply::MalformedJson {
                        "{"
                    } else {
                        &hostile
                    },
                )
                .await;
                drop(stream);
                let (mut stream, _) = listener.accept().await.unwrap();
                let summary_repair =
                    async_provider_concurrency_read_http_request(&mut stream).await;
                assert!(summary_repair.contains("[failure summary state]"));
                final_seen.notify_one();
                if summary_reply == SummaryReply::ExhaustedBatch {
                    async_provider_concurrency_write_chat_content_response(
                        &mut stream,
                        "local-chat-model",
                        &hostile,
                    )
                    .await;
                } else {
                    async_provider_concurrency_write_chat_response(
                        &mut stream,
                        "failed bounded patch",
                    )
                    .await;
                }
                return;
            }
            final_seen.notify_one();
            async_provider_concurrency_write_chat_response(&mut stream, "failed bounded patch")
                .await;
            return;
        }
        let corrected = serde_json::json!({
            "rationale":"replace the entire rejected batch",
            "actions":[{"type":"apply_patch","patch":"*** Begin Patch\n*** Add File: corrected/parents/file.txt\n+corrected once\n*** End Patch"}]
        }).to_string();
        async_provider_concurrency_write_chat_content_response(
            &mut stream,
            "local-chat-model",
            &corrected,
        )
        .await;
        drop(stream);
        let (mut stream, _) = listener.accept().await.unwrap();
        let after_patch = async_provider_concurrency_read_http_request(&mut stream).await;
        assert!(after_patch.contains("apply_patch"));
        assert!(
            after_patch.contains("native_runtime"),
            "actual provider continuation lost native filesystem provenance"
        );
        assert!(
            after_patch.contains("directory_created"),
            "actual provider continuation lost separately confirmed directory effects"
        );
        assert_eq!(
            std::fs::read(root.join("corrected/parents/file.txt")).unwrap(),
            b"corrected once\n"
        );
        assert!(!root.join("forbidden-first").exists());
        assert!(!root.join("forbidden-last").exists());
        final_seen.notify_one();
        async_provider_concurrency_write_chat_response(&mut stream, "completed corrected patch")
            .await;
    };
    // Native filesystem authority must explicitly cover this private fixture;
    // shell approval bypass does not invent a filesystem write grant.
    let fixture_scope = serde_json::to_string(root.to_str().unwrap()).unwrap();
    let mut service = test_service();
    service.replace_config_layers(vec![ConfigLayer {
        name:"real-patch-repair".into(), path:None, format:ConfigFormat::Toml,
        scope:ConfigScope::Primary, trusted:true,
        text:format!("[agents]\nmaap_repair_attempt_limit=2\nshell_mode=\"native\"\nrouting={routed}\nsession_title_policy=\"objective\"\ndefault_provider=\"local-chat\"\ndefault_model_profile=\"default\"\n[agents.auto_sizing]\nroot_routing_policy=\"in-place\"\nrouter_model_profile=\"router\"\nsmall_model_profile=\"default\"\nmedium_model_profile=\"default\"\nlarge_model_profile=\"default\"\nallowed_reasoning_efforts=[\"high\"]\n[permissions]\nsandbox=\"policy-only\"\nread_scopes=[{fixture_scope}]\nwrite_scopes=[{fixture_scope}]\n[providers.local-chat]\nkind=\"openai-compatible\"\nbase_url=\"http://{address}/v1\"\nmodels=[\"local-chat-model\",\"router-model\"]\ndefault_model=\"local-chat-model\"\n[providers.local-chat.options]\nmaap_output=\"structured_json\"\nstructured_output=\"json_schema\"\n[model_profiles.router]\nprovider=\"local-chat\"\nmodel=\"router-model\"\ncontext_window_tokens=128000\n[model_profiles.default]\nprovider=\"local-chat\"\nmodel=\"local-chat-model\"\ncontext_window_tokens=128000\n"),
    }]).unwrap();
    service.set_auth_store(crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&root.join("auth")),
    ));
    let store = AgentTranscriptStore::new(root.join("transcripts"));
    service.set_agent_transcript_store(store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 1)
        .unwrap();
    service
        .start_initial_pane_process_with_launch_context(Some("cat"), Some(&root), None)
        .unwrap();
    service.set_pane_current_working_directory("%1", root.clone());
    service.permission_policy_mut().set_approval_bypass(true);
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
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let stop = StdArc::new(AtomicBool::new(false));
    let stopped = StdArc::new(tokio::sync::Notify::new());
    let writer_stop = AtomicBool::new(false);
    let writer_stopped = tokio::sync::Notify::new();
    // The original native producer needs actual checked storage before its next
    // provider claim. Keep the real writer alive through provider retirement,
    // then observe its exit before shutting down its actor request destination.
    let writer = Box::pin(async {
        let report = Box::pin(run_async_persistence_side_effect_service(
            &handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: u64::MAX,
                drain_limit: 64,
                idle_interval: Duration::from_millis(1),
            },
            |_, _| writer_stop.load(Ordering::Acquire),
        ))
        .await
        .unwrap();
        assert_eq!(report.failed, 0);
        writer_stopped.notify_one();
    });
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
        handle
            .execute_agent_shell_command(primary.clone(), "repair the complete patch batch".into())
            .await
            .unwrap();
        correction_seen.notified().await;
        assert!(!root.join("corrected/parents/file.txt").exists());
        assert!(!root.join("forbidden-first").exists());
        assert!(!root.join("forbidden-last").exists());
        if prior_effect {
            assert_eq!(
                std::fs::read(root.join("earlier-effect")).unwrap(),
                b"earlier"
            );
        }
        let config = handle
            .terminal_client_loop_config(TerminalClientLoopConfig::default())
            .await
            .unwrap();
        assert!(config.frame_context.panes.contains_key("%1"));
        if lifecycle != Lifecycle::Keep {
            let stopped = handle
                .execute_agent_shell_command(primary.clone(), "/stop".into())
                .await
                .unwrap();
            assert!(stopped.contains("state=cancelled"), "{stopped}");
            if lifecycle == Lifecycle::Replace {
                let replaced = handle
                    .execute_agent_shell_command(primary.clone(), "/new".into())
                    .await
                    .unwrap();
                assert!(replaced.contains("new=true"), "{replaced}");
            }
        }
        correction_release.notify_one();
        final_seen.notified().await;
        loop {
            let view = handle
                .render_client_view(
                    ClientViewRole::Primary,
                    Size::new(80, 24).unwrap(),
                    TerminalClientLoopConfig::default(),
                )
                .await
                .unwrap()
                .unwrap();
            let can_finish = matches!(
                summary_reply,
                SummaryReply::ExhaustedBatch | SummaryReply::FailedRequest
            ) || lifecycle != Lifecycle::Keep
                || view.lines.iter().any(|line| {
                    line.contains(if exhausted {
                        "failed bounded patch"
                    } else {
                        "completed corrected patch"
                    })
                });
            if can_finish && !handle.agent_turn_is_running("turn-1").await.unwrap() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stop.store(true, Ordering::SeqCst);
        stopped.notified().await;
        writer_stop.store(true, Ordering::Release);
        writer_stopped.notified().await;
        handle.shutdown().await.unwrap();
    };
    // Keep the composite five-owner join off this enclosing poll frame. Its
    // debug construction/poll temporaries otherwise consume over half a MiB
    // before entering actual actor/native work on an ordinary test stack.
    // This changes neither task scheduling nor the original cleanup deadline.
    let ((), report, (), (), mut exit) = tokio::time::timeout(
        Duration::from_secs(30),
        Box::pin(async { tokio::join!(client, provider, server, writer, actor.run()) }),
    )
    .await
    .unwrap();
    if lifecycle != Lifecycle::Keep {
        assert_eq!(report.executions, u64::from(prior_effect));
        assert_eq!(
            exit.service.agent_turn_ledger().turns()[0].state,
            mez_agent::AgentTurnState::Interrupted
        );
        assert!(!root.join("corrected/parents/file.txt").exists());
        assert!(!root.join("forbidden-first").exists());
        assert!(!root.join("forbidden-last").exists());
        assert_eq!(
            std::fs::read(root.join("earlier-effect")).unwrap(),
            b"earlier"
        );
        let entries = store.inspect(&conversation).unwrap();
        let results = entries
            .iter()
            .filter_map(|entry| {
                mez_agent::TranscriptContextEvent::from_transcript_content(&entry.content)
            })
            .filter_map(|event| match event {
                mez_agent::TranscriptContextEvent::ExecutionBlock {
                    source: mez_agent::ContextSourceKind::ActionResult,
                    content,
                    ..
                } => Some(content),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            results
                .iter()
                .filter(|content| content.contains("shell_command")
                    && content.contains("succeeded"))
                .count(),
            1
        );
        assert!(
            !results
                .iter()
                .any(|content| content.contains("apply_patch") && content.contains("succeeded"))
        );
        let current = exit.service.agent_shell_store().get("%1").unwrap();
        assert_eq!(
            current.session_id != conversation,
            lifecycle == Lifecycle::Replace
        );
        exit.service.terminate_all_pane_processes().unwrap();
        std::fs::remove_dir_all(root).unwrap();
        return;
    }
    assert_eq!(
        report.executions,
        (if summary_reply == SummaryReply::FailedRequest {
            0
        } else if exhausted {
            1
        } else {
            2
        }) + u64::from(prior_effect)
    );
    assert_eq!(exit.service.agent_turn_ledger().turns().len(), 1);
    assert_eq!(
        exit.service.agent_turn_ledger().turns()[0].state,
        if exhausted {
            mez_agent::AgentTurnState::Failed
        } else {
            mez_agent::AgentTurnState::Completed
        }
    );
    let entries = store.inspect(&conversation).unwrap();
    if summary_reply == SummaryReply::FailedRequest {
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.content.contains("canonical recovery facts"))
                .count(),
            1
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.content.contains("BudgetExhausted"))
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.content.contains("provider MAAP output is malformed"))
        );
    }
    let results = entries
        .iter()
        .filter_map(|entry| {
            mez_agent::TranscriptContextEvent::from_transcript_content(&entry.content)
        })
        .filter_map(|event| match event {
            mez_agent::TranscriptContextEvent::ExecutionBlock {
                source: mez_agent::ContextSourceKind::ActionResult,
                content,
                ..
            } => Some(content),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        results
            .iter()
            .filter(|content| content.contains("apply_patch") && content.contains("succeeded"))
            .count(),
        if exhausted { 0 } else { 1 }
    );
    assert!(
        results
            .iter()
            .all(|content| !content.contains("forbidden-first")
                && !content.contains("forbidden-last"))
    );
    let usage = exit
        .service
        .agent_token_usage_for_conversation(&conversation);
    assert_eq!(
        exit.service
            .agent_latest_request_usage(&conversation)
            .map(|sample| sample.usage.input_tokens),
        if summary_reply == SummaryReply::FailedRequest {
            None
        } else {
            Some(3)
        }
    );
    assert_eq!(
        exit.service
            .agent_context_usage_snapshot(&conversation)
            .map(|sample| sample.input_tokens),
        if summary_reply == SummaryReply::FailedRequest {
            None
        } else {
            Some(3)
        }
    );
    assert_eq!(
        usage.values().map(|usage| usage.input_tokens).sum::<u64>(),
        if summary_reply == SummaryReply::FailedRequest {
            9
        } else if summary_reply != SummaryReply::Valid {
            15
        } else if exhausted {
            12
        } else {
            9
        } + u64::from(prior_effect) * 3
            + u64::from(routed) * 3,
        "exhausted={exhausted} malformed_outer={malformed_outer}"
    );
    assert_eq!(
        usage.values().map(|usage| usage.output_tokens).sum::<u64>(),
        if summary_reply == SummaryReply::FailedRequest {
            6
        } else if summary_reply != SummaryReply::Valid {
            10
        } else if exhausted {
            8
        } else {
            6
        } + u64::from(prior_effect) * 2
            + u64::from(routed) * 2
    );
    if exhausted {
        assert!(!root.join("corrected/parents/file.txt").exists());
    } else {
        assert_eq!(
            std::fs::read(root.join("corrected/parents/file.txt")).unwrap(),
            b"corrected once\n"
        );
    }
    assert!(!root.join("forbidden-first").exists());
    assert!(!root.join("forbidden-last").exists());
    assert!(!root.join("forbidden-summary").exists());
    if prior_effect {
        assert_eq!(
            std::fs::read(root.join("earlier-effect")).unwrap(),
            b"earlier"
        );
        assert_eq!(
            results
                .iter()
                .filter(|content| content.contains("shell_command") && content.contains("succeeded"))
                .count(),
            1
        );
    }
    exit.service.terminate_all_pane_processes().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
