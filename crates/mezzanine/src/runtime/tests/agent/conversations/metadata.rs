//! Agent conversation metadata tests.

use super::*;

/// Verifies `/resume` reloads saved provider token totals for the rebound
/// conversation.
///
/// Active-session metadata is the durable source for pane-level provider
/// accounting. A manual resume path must hydrate the same in-memory usage map
/// as daemon startup restore so `/status` does not reset token counts to zero.
#[test]
fn runtime_resume_restores_provider_token_usage_from_session_metadata() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-resume-tokens"));
    let mut service = test_runtime_service();
    let mezzanine_session_id = service.session().id.as_str().to_string();
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "saved-tokens".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-old".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "resume with prior token totals".to_string(),
        })
        .unwrap();
    let saved_token_usage_key = mez_agent::ModelTokenUsageKey::new("openai", "gpt-saved");
    let saved_token_usage = mez_agent::ModelTokenUsage {
        input_tokens: 900,
        output_tokens: 80,
        reasoning_tokens: 33,
        cached_input_tokens: Some(450),
        cache_write_input_tokens: None,
    };
    transcript_store
        .save_agent_session_metadata(
            &mezzanine_session_id,
            &[mez_agent::transcript::AgentSessionMetadata {
                mezzanine_session_id: mezzanine_session_id.clone(),
                pane_id: "%1".to_string(),
                conversation_id: "saved-tokens".to_string(),
                budget_reference: None,
                native_message_incarnation: None,
                persistent_subagent_owned: false,
                primary_display_name: None,
                steering_recovery: Vec::new(),
                prompt_cache_lineage_id: "lineage-saved-tokens".to_string(),
                visibility: "visible".to_string(),
                running_turn_id: None,
                running_turn_kind: None,
                transcript_entries: 1,
                log_level: "normal".to_string(),
                pane_model_profile: None,
                pane_model_profile_selection: None,
                planning_enabled: false,
                response_style: None,
                directive: Some("Prefer focused tests.".to_string()),
                routing_enabled: Some(true),
                root_routing_policy: Some("in-place".to_string()),
                approval_policy: Some("full-access".to_string()),
                pane_permission_preset_override: None,
                pane_approval_policy_override: None,
                working_directory: None,
                project_root: None,
                context_usage: Some("42%".to_string()),
                context_usage_snapshot: Some(mez_agent::AgentContextUsageSnapshot {
                    input_tokens: 420,
                    context_window_tokens: 1000,
                    cached_input_tokens: Some(450),
                }),
                latest_request_usage: Some(mez_agent::LatestModelRequestUsage {
                    model: saved_token_usage_key.clone(),
                    usage: mez_agent::ModelTokenUsage {
                        input_tokens: 420,
                        output_tokens: 30,
                        reasoning_tokens: 12,
                        cached_input_tokens: Some(400),
                        cache_write_input_tokens: None,
                    },
                }),
                token_usage: saved_token_usage,
                project_token_usage: Vec::new(),
                token_usage_by_model: std::collections::BTreeMap::from([(
                    saved_token_usage_key.clone(),
                    saved_token_usage,
                )]),
                allowed_actions: None,
            }],
        )
        .unwrap();
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let resumed = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"resume-tokens","method":"agent/shell/command","params":{"idempotency_key":"resume-tokens","input":"/resume saved-tokens"}}"#,
        &primary,
    );
    assert!(
        resumed.contains("conversation_id=saved-tokens"),
        "{resumed}"
    );
    assert_eq!(service.agent_routing_override("%1"), Some(true));
    assert_eq!(
        service.agent_root_routing_policy_override("%1"),
        Some(mez_agent::AutoSizingRoutingPolicy::InPlace)
    );
    assert_eq!(
        service.permission_policy().approval_policy,
        ApprovalPolicy::Ask
    );
    assert_eq!(
        service.permission_policy_for_pane("%1").approval_policy,
        ApprovalPolicy::FullAccess
    );
    assert_eq!(
        service
            .agent_context_usage_display("saved-tokens")
            .as_deref(),
        Some("42%")
    );
    let status = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"resume-token-status","method":"agent/shell/command","params":{"idempotency_key":"resume-token-status","input":"/status"}}"#,
        &primary,
    );

    assert!(
        status.contains(
            "| Pane agent tokens | gpt-saved via openai: input=450 cached_input=450 cache_write_input=unknown cumulative_cache_hit=50.00% output=80 reasoning=33 total=980 |"
        ),
        "{status}"
    );
    assert!(
        status.contains(
            "| Latest request cache hit | 95.24% (gpt-saved via openai; cached_input=400 input=420) |"
        ),
        "{status}"
    );
    assert!(
        status.contains("| openai | gpt-saved | 450 | 450 | 80 | 33 | 50.00% |"),
        "{status}"
    );
    let restored_metadata = transcript_store
        .load_agent_session_metadata(service.session().id.as_str())
        .unwrap();
    assert_eq!(restored_metadata.len(), 1, "{restored_metadata:#?}");
    let restored_metadata = &restored_metadata[0];
    assert_eq!(
        restored_metadata.conversation_id, "saved-tokens",
        "{restored_metadata:#?}"
    );
    assert_eq!(
        restored_metadata.token_usage_by_model,
        std::collections::BTreeMap::from([(saved_token_usage_key.clone(), saved_token_usage,)]),
        "{restored_metadata:#?}"
    );
    assert_eq!(
        restored_metadata
            .latest_request_usage
            .as_ref()
            .map(|sample| sample.usage.cached_input_tokens),
        Some(Some(400)),
        "{restored_metadata:#?}"
    );

    let (_, mut profile) = service
        .active_model_profile_for_pane("%1", "agent-%1", None)
        .unwrap();
    profile.provider = "openai".to_string();
    profile.model = "gpt-saved".to_string();
    service.record_agent_provider_token_usage_with_profile(
        "%1",
        mez_agent::ModelTokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            reasoning_tokens: 5,
            cached_input_tokens: Some(25),
            cache_write_input_tokens: None,
        },
        mez_agent::ModelTokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            reasoning_tokens: 5,
            cached_input_tokens: Some(25),
            cache_write_input_tokens: None,
        },
        Some(&profile),
    );
    let resumed_status = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"resume-token-status-after-usage","method":"agent/shell/command","params":{"idempotency_key":"resume-token-status-after-usage","input":"/status"}}"#,
        &primary,
    );
    assert!(
        resumed_status.contains("| openai | gpt-saved | 525 | 475 | 100 | 38 | 47.50% |"),
        "{resumed_status}"
    );
    assert!(
        resumed_status.contains(
            "| Latest request cache hit | 25.00% (gpt-saved via openai; cached_input=25 input=100) |"
        ),
        "{resumed_status}"
    );
    let resumed_metadata = transcript_store
        .load_agent_session_metadata(&mezzanine_session_id)
        .unwrap();
    assert_eq!(resumed_metadata.len(), 1, "{resumed_metadata:#?}");
    assert_eq!(
        resumed_metadata[0].token_usage_by_model,
        std::collections::BTreeMap::from([(
            saved_token_usage_key,
            mez_agent::ModelTokenUsage {
                input_tokens: 1000,
                output_tokens: 100,
                reasoning_tokens: 38,
                cached_input_tokens: Some(475),
                cache_write_input_tokens: None,
            },
        )]),
        "{resumed_metadata:#?}"
    );
}

/// Verifies conversation-owned catalogs survive active metadata replacement
/// while a pane resumes A, then B, then A after live configuration changes.
/// Only the active pane binding is checkpointed, so each durable conversation
/// must retain its own immutable catalog outside that replaceable record.
#[test]
fn runtime_resume_restores_each_conversation_catalog_after_active_replacement() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-resume-catalog-owner"));
    for conversation_id in ["catalog-a", "catalog-b"] {
        transcript_store
            .append(&mez_agent::transcript::TranscriptEntry {
                conversation_id: conversation_id.to_string(),
                sequence: 1,
                created_at_unix_seconds: 1,
                role: mez_agent::transcript::TranscriptRole::User,
                turn_id: format!("turn-{conversation_id}"),
                agent_id: "agent-%1".to_string(),
                pane_id: "%1".to_string(),
                content: format!("resume {conversation_id}"),
            })
            .unwrap();
    }
    let actions_a = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::ShellCommand,
    ]);
    let actions_b = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::SpawnAgent,
    ])
    .with_spawn_agent_sizing(mez_agent::SpawnAgentSizing { sizes: Vec::new() });
    transcript_store
        .save_conversation_allowed_actions("catalog-a", Some(actions_a.clone()))
        .unwrap();
    transcript_store
        .save_conversation_allowed_actions("catalog-b", Some(actions_b.clone()))
        .unwrap();

    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store);
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_agent_enabled_actions(mez_agent::AllowedActionSet::say_only());

    for (request_id, conversation_id, expected_actions) in [
        ("resume-a-first", "catalog-a", &actions_a),
        ("resume-b", "catalog-b", &actions_b),
        ("resume-a-again", "catalog-a", &actions_a),
    ] {
        let response = service.dispatch_runtime_control_body(
            &format!(
                r#"{{"jsonrpc":"2.0","id":"{request_id}","method":"agent/shell/command","params":{{"idempotency_key":"{request_id}","input":"/resume {conversation_id}"}}}}"#
            ),
            &primary,
        );
        assert!(
            response.contains(&format!("conversation_id={conversation_id}")),
            "{response}"
        );
        assert_eq!(
            service
                .agent_shell_store()
                .get("%1")
                .and_then(|session| session.allowed_actions.as_ref()),
            Some(expected_actions),
            "{conversation_id} should restore its own catalog"
        );
    }
}

/// Verifies direct resume rejects a malformed persisted root catalog before it
/// can replace the pane's current action surface.
///
/// A root conversation may omit its legacy catalog, but a present malformed
/// catalog must fail at durable metadata lookup rather than drifting from the
/// provider schema installed for the current pane.
#[test]
fn runtime_resume_rejects_malformed_persisted_root_action_catalog() {
    let transcript_store = AgentTranscriptStore::new(temp_root("resume-invalid-root-catalog"));
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "invalid-root-catalog".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-invalid-root-catalog".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "resume invalid root catalog".to_string(),
        })
        .unwrap();
    std::fs::write(
        transcript_store
            .presentation_path("invalid-root-catalog")
            .unwrap()
            .with_file_name("metadata.json"),
        br#"{"version":2,"conversation_kind":"root","allowed_actions":{"actions":[]}}"#,
    )
    .unwrap();

    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store);
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let prior = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .clone();

    let error = service
        .execute_agent_shell_resume_command("%1", "/resume invalid-root-catalog")
        .unwrap_err();

    assert!(
        error.message().contains("persisted action catalog"),
        "{error}"
    );
    assert_eq!(service.agent_shell_store().get("%1"), Some(&prior));
}

/// Verifies a failed final `/resume` checkpoint rolls back a newly captured
/// catalog sidecar, so a later successful resume captures then-current policy.
#[test]
fn runtime_resume_checkpoint_failure_rolls_back_first_catalog_capture() {
    let transcript_store =
        AgentTranscriptStore::new(temp_root("resume-catalog-checkpoint-rollback"));
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "resume-target".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-resume-target".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "resume target".to_string(),
        })
        .unwrap();

    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    let first_actions = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::ShellCommand,
    ]);
    service.set_agent_enabled_actions(first_actions);
    transcript_store.fail_next_agent_session_metadata_write();

    let error = service
        .execute_agent_shell_resume_command("%1", "/resume resume-target")
        .unwrap_err();
    assert!(
        error
            .message()
            .contains("agent session metadata write failure"),
        "{error}"
    );
    assert_eq!(
        transcript_store
            .conversation_allowed_actions("resume-target")
            .unwrap(),
        None,
        "failed resume must not leave an immutable first catalog behind"
    );

    let current_actions = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::SpawnAgent,
    ])
    .with_spawn_agent_sizing(mez_agent::SpawnAgentSizing { sizes: Vec::new() });
    service.set_agent_enabled_actions(current_actions.clone());
    service
        .execute_agent_shell_resume_command("%1", "/resume resume-target")
        .unwrap();
    assert_eq!(
        transcript_store
            .conversation_allowed_actions("resume-target")
            .unwrap(),
        Some(current_actions),
        "later resume must capture its current action catalog"
    );
}

/// Verifies that `/fork` returns a concrete runtime diagnostic when no
/// transcript store is attached instead of falling back to a generic
/// runtime-required placeholder.
#[test]
fn runtime_agent_shell_fork_reports_missing_transcript_store() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"fork-missing-store","method":"agent/shell/command","params":{"idempotency_key":"fork-missing-store","input":"/fork branch"}}"#,
        &primary,
    );

    assert!(response.contains(r#""kind":"display""#), "{response}");
    assert!(response.contains(r#""command":"fork""#), "{response}");
    assert!(
        response.contains("forked=false reason=transcript-store-unavailable"),
        "{response}"
    );
    assert!(response.contains("source=runtime-fork"), "{response}");
    assert!(!response.contains("requires_runtime"), "{response}");
}

/// Verifies a runtime setup failure after durable fork creation removes both
/// the newly created pane and every target-conversation persistence artifact.
#[test]
fn runtime_agent_shell_fork_rolls_back_post_persistence_setup_failure() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-agent-fork-rollback"));
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "fork-source".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-source".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "source prompt".to_string(),
        })
        .unwrap();
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .bind_conversation("%1", "fork-source", 1)
        .unwrap();
    let pane_count_before = service.session().windows()[0].panes().len();
    service.fail_next_agent_fork_after_persistence_for_tests();

    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"fork-rollback","method":"agent/shell/command","params":{"idempotency_key":"fork-rollback","input":"/fork fork-target"}}"#,
        &primary,
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&response).unwrap()["result"],
        serde_json::json!({"pane_id":"%1", "input":"/fork fork-target", "kind":"mutated", "command":"fork", "body":null, "turn":null})
    );
    assert!(service.agent_command_is_active("%1"));
    let response = service
        .run_pending_deferred_agent_command_for_tests()
        .unwrap()
        .unwrap();

    assert!(
        response.contains("injected agent fork failure after persistence"),
        "{response}"
    );
    assert_eq!(
        service.session().windows()[0].panes().len(),
        pane_count_before
    );
    let transcript_error = transcript_store.inspect("fork-target").unwrap_err();
    assert_eq!(
        transcript_error.kind(),
        mez_transcript_store::TranscriptStoreErrorKind::NotFound
    );
    assert!(
        transcript_store
            .inspect_presentation("fork-target")
            .unwrap()
            .is_empty()
    );
    assert!(
        service
            .agent_shell_store()
            .sessions()
            .all(|session| session.session_id != "fork-target")
    );
    assert_eq!(
        service
            .agent_shell_store()
            .get("%1")
            .map(|session| session.session_id.as_str()),
        Some("fork-source")
    );
    service.terminate_all_pane_processes().unwrap();
}
