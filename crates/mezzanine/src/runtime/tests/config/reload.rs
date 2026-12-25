//! Runtime tests for config reload behavior.

use super::*;
use crate::config::CURRENT_CONFIG_SCHEMA_VERSION;

/// A pending project trust decision must not let a non-applied primary reload
/// replace the installed search selection or advance its generation.
#[tokio::test(flavor = "current_thread")]
async fn runtime_reload_with_pending_overlay_preserves_search_selection() {
    use crate::runtime::{RuntimeSnapshotControlAsyncOutcome, RuntimeSnapshotControlAsyncWorkKind};

    for prepared_path in [false, true] {
        let mut service = test_runtime_service();
        let primary = service
            .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
            .unwrap();
        let root = temp_root("runtime-reload-search-pending-trust");
        let path = root.join("config.toml");
        let initial =
            "[search]\ndefault_profile = 'work'\n[search.profiles.work]\nbackend = 'duckduckgo'\n";
        service
            .replace_config_layers(vec![
                ConfigLayer {
                    name: "primary".into(),
                    path: Some(path.clone()),
                    format: ConfigFormat::Toml,
                    scope: ConfigScope::Primary,
                    trusted: true,
                    text: initial.into(),
                },
                ConfigLayer {
                    name: "pending-project".into(),
                    path: None,
                    format: ConfigFormat::Toml,
                    scope: ConfigScope::ProjectOverlay,
                    trusted: false,
                    text: format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n"),
                },
            ])
            .unwrap();
        fs::write(&path, "[search]\ndefault_profile = 'duckduckgo'\n").unwrap();
        let generation = service.session.config_generation;
        let body = r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"pending-overlay-search"}}"#;
        let mut connection =
            crate::control::ControlConnectionState::trusted_existing_client(primary.clone());
        let reply = if prepared_path {
            let work = service
                .prepare_runtime_snapshot_control_async_work(body, &connection)
                .unwrap()
                .unwrap();
            let RuntimeSnapshotControlAsyncWorkKind::ConfigReload { layers, .. } = &work.kind
            else {
                panic!("expected configuration reload work");
            };
            let prepared = RuntimeSessionService::prepare_runtime_config_reload_async(
                &work.request,
                layers.clone(),
            )
            .await;
            service.complete_runtime_snapshot_control_async_work(
                work,
                RuntimeSnapshotControlAsyncOutcome::ConfigReload(prepared),
                &mut connection,
            )
        } else {
            service.dispatch_runtime_control_body(body, &primary)
        };
        let response: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(response["result"]["applied"], false, "{reply}");
        assert!(reply.contains("pending trust"), "{reply}");
        assert_eq!(service.session.config_generation, generation);
        assert_eq!(service.config_layers()[0].text, initial);
        assert!(!service.integration.legacy_search_available());

        fs::remove_file(&path).unwrap();
        assert_eq!(service.dispatch_runtime_control_body(body, &primary), reply);
        assert_eq!(service.session.config_generation, generation);
        assert!(!service.integration.legacy_search_available());
        fs::remove_dir_all(root).unwrap();
    }
}

/// An idempotent replay returns the original terminal reply without reading or
/// applying a different on-disk selection.
#[test]
fn runtime_direct_reload_replays_only_the_final_search_outcome() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-config-direct-search-replay");
    let path = root.join("config.toml");
    let blocked = root.join("blocked.jsonl");
    let old_audit = "[audit]\nenabled = true\nrequired = true\npath = 'old.jsonl'\n";
    service.set_config_root(root.clone());
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".into(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: old_audit.into(),
        }])
        .unwrap();
    let reload = |service: &mut RuntimeSessionService, key: &str| {
        service.dispatch_runtime_control_body(
            &format!(
                r#"{{"jsonrpc":"2.0","id":"{key}","method":"config/reload","params":{{"idempotency_key":"{key}"}}}}"#,
            ),
            &primary,
        )
    };

    assert!(service.integration.legacy_search_available());
    let original_search_revision = service.integration.search_registry_revision();
    fs::write(
        &path,
        format!(
            "{old_audit}[search]\ndefault_profile = 'work'\n[search.profiles.work]\nbackend = 'duckduckgo'\n"
        ),
    )
    .unwrap();
    let accepted = reload(&mut service, "accepted");
    assert!(accepted.contains(r#""applied":true"#), "{accepted}");
    assert!(!service.integration.legacy_search_available());
    let generation = service.session.config_generation;
    let accepted_search_revision = service.integration.search_registry_revision();
    assert_eq!(accepted_search_revision, original_search_revision + 1);

    fs::create_dir(&blocked).unwrap();
    let updated =
        "[history]\nlines = 11\n[audit]\nenabled = true\nrequired = true\npath = 'blocked.jsonl'\n";
    fs::write(&path, updated).unwrap();
    assert_eq!(reload(&mut service, "accepted"), accepted);
    assert_eq!(service.session.config_generation, generation);
    assert!(!service.integration.legacy_search_available());

    let refused = reload(&mut service, "refused");
    let error: serde_json::Value = serde_json::from_str(&refused).unwrap();
    assert!(error["error"].is_object(), "{refused}");
    assert_eq!(service.terminal_history_limit(), 11);
    assert!(!service.integration.legacy_search_available());
    fs::remove_dir(&blocked).unwrap();
    service.apply_runtime_config_layers().unwrap();
    assert!(!service.integration.legacy_search_available());
    assert_eq!(reload(&mut service, "refused"), refused);
    assert!(!service.integration.legacy_search_available());
    assert_eq!(
        service.integration.search_registry_revision(),
        accepted_search_revision
    );

    let recovered = reload(&mut service, "recovered");
    assert!(recovered.contains(r#""applied":true"#), "{recovered}");
    assert!(service.integration.legacy_search_available());
    assert_eq!(
        service.integration.search_registry_revision(),
        accepted_search_revision + 1
    );
    fs::remove_dir_all(root).unwrap();
}

/// A refused completion audit cannot publish search selection, even if the
/// general configuration layers were already projected by the reload.
#[tokio::test(flavor = "current_thread")]
async fn runtime_prepared_reload_keeps_search_selection_until_audit_succeeds() {
    use crate::runtime::{RuntimeSnapshotControlAsyncOutcome, RuntimeSnapshotControlAsyncWorkKind};

    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-config-reload-search-audit");
    let path = root.join("config.toml");
    let blocked = root.join("new-audit.jsonl");
    fs::create_dir(&blocked).unwrap();
    service.set_config_root(root.clone());
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[search]\ndefault_profile = 'work'\n[search.profiles.work]\nbackend = 'duckduckgo'\n[audit]\nenabled = true\nrequired = true\npath = 'old-audit.jsonl'\n".into(),
        }])
        .unwrap();
    fs::write(
        &path,
        "[search]\ndefault_profile = 'duckduckgo'\n[audit]\nenabled = true\nrequired = true\npath = 'new-audit.jsonl'\n",
    )
    .unwrap();
    assert!(!service.integration.legacy_search_available());

    let mut connection = crate::control::ControlConnectionState::trusted_existing_client(primary);
    for (key, accepted) in [("first", false), ("repaired", true)] {
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":"{key}","method":"config/reload","params":{{"idempotency_key":"{key}"}}}}"#
        );
        let work = service
            .prepare_runtime_snapshot_control_async_work(&body, &connection)
            .unwrap()
            .unwrap();
        let RuntimeSnapshotControlAsyncWorkKind::ConfigReload { layers, .. } = &work.kind else {
            panic!("expected configuration reload work");
        };
        let prepared = RuntimeSessionService::prepare_runtime_config_reload_async(
            &work.request,
            layers.clone(),
        )
        .await
        .unwrap();
        let reply = service.complete_runtime_snapshot_control_async_work(
            work,
            RuntimeSnapshotControlAsyncOutcome::ConfigReload(Ok(prepared)),
            &mut connection,
        );
        assert_eq!(reply.contains(r#""result":"#), accepted, "{reply}");
        assert_eq!(service.integration.legacy_search_available(), accepted);
        if !accepted {
            let original_audit = fs::read_to_string(root.join("old-audit.jsonl")).unwrap();
            assert!(original_audit.contains(r#""outcome":"started""#));
            fs::remove_dir(&blocked).unwrap();
        }
    }
    let audit = fs::read_to_string(blocked).unwrap();
    assert!(audit.contains(r#""outcome":"projected""#), "{audit}");
    assert!(!audit.contains(r#""outcome":"applied""#), "{audit}");
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn runtime_prepared_reload_rejects_same_generation_search_layer_change() {
    use crate::runtime::{RuntimeSnapshotControlAsyncOutcome, RuntimeSnapshotControlAsyncWorkKind};

    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-config-reload-search-drift");
    let path = root.join("config.toml");
    let layer = |text: &str| ConfigLayer {
        name: "primary".to_string(),
        path: Some(path.clone()),
        format: ConfigFormat::Toml,
        scope: ConfigScope::Primary,
        trusted: true,
        text: text.to_string(),
    };
    service
        .replace_config_layers(vec![layer("[history]\nlines = 4\n")])
        .unwrap();
    fs::write(&path, "[history]\nlines = 2\n").unwrap();
    let generation = service.session.config_generation;
    let mut connection = crate::control::ControlConnectionState::trusted_existing_client(primary);
    let work = service
        .prepare_runtime_snapshot_control_async_work(
            r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"same-generation-search"}}"#,
            &connection,
        )
        .unwrap()
        .unwrap();
    let RuntimeSnapshotControlAsyncWorkKind::ConfigReload { layers, .. } = &work.kind else {
        panic!("expected configuration reload work");
    };
    let prepared =
        RuntimeSessionService::prepare_runtime_config_reload_async(&work.request, layers.clone())
            .await
            .unwrap();

    let installed = layer(
        "[history]\nlines = 9\n[search]\ndefault_profile = 'work'\n[search.profiles.work]\nbackend = 'duckduckgo'\n",
    );
    service
        .replace_config_layers(vec![installed.clone()])
        .unwrap();
    assert_eq!(service.session.config_generation, generation);
    assert!(!service.integration.legacy_search_available());
    let reply = service.complete_runtime_snapshot_control_async_work(
        work,
        RuntimeSnapshotControlAsyncOutcome::ConfigReload(Ok(prepared)),
        &mut connection,
    );
    assert!(reply.contains("source layers changed"), "{reply}");
    assert_eq!(service.config_layers(), &[installed]);
    assert_eq!(service.terminal_history_limit(), 9);
    assert!(!service.integration.legacy_search_available());
    assert_eq!(service.session.config_generation, generation);
    fs::remove_dir_all(root).unwrap();
}

/// Verifies runtime config reload reloads layers and applies live policy.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn runtime_config_reload_reloads_layers_and_applies_live_policy() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-config-reload");
    let path = root.join("config.toml");
    fs::write(&path, "[permissions]\napproval_policy = \"full-access\"\n").unwrap();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: fs::read_to_string(&path).unwrap(),
        }])
        .unwrap();
    let audit_root = temp_root("runtime-config-audit");
    let audit_path = audit_root.join("audit.jsonl");
    service.set_audit_log(AuditLog::new(crate::security::audit::AuditConfig {
        enabled: true,
        path: audit_path.clone(),
        hash_chain: false,
        required: true,
    }));
    assert_eq!(
        service.permission_policy().approval_policy,
        ApprovalPolicy::FullAccess
    );

    fs::write(
        &path,
        "[permissions]\napproval_policy = \"ask\"\n[[permissions.command_rules]]\npattern = [\"cargo\", \"test\"]\ndecision = \"allow\"\nscope = \"session\"\nmatch = \"prefix\"\n",
    )
    .unwrap();
    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"reload-live-config"}}"#,
        &primary,
    );

    assert!(response.contains(r#""operation":"reload""#), "{response}");
    assert_eq!(
        service.permission_policy().approval_policy,
        ApprovalPolicy::Ask
    );
    assert_eq!(
        service
            .permission_policy()
            .evaluate_shell_command("cargo test --all-targets"),
        RuleDecision::Allow
    );
    let audit = fs::read_to_string(&audit_path).unwrap();
    assert!(audit.contains(r#""event_type":"configuration""#), "{audit}");
    assert!(audit.contains(r#""action":"reload""#), "{audit}");
    assert!(audit.contains(r#""outcome":"started""#), "{audit}");
    assert!(audit.contains(r#""outcome":"projected""#), "{audit}");
    assert!(!audit.contains(r#""outcome":"applied""#), "{audit}");
    assert!(audit.contains(r#""event_type":"permission""#), "{audit}");
    assert!(
        audit.contains(r#""permission_id":"permissions.approval_policy""#),
        "{audit}"
    );
    assert!(
        audit.contains(r#""permission_id":"permissions.command_rules""#),
        "{audit}"
    );
    assert!(
        audit.contains(r#""action_kind":"config_reload""#),
        "{audit}"
    );
    let _ = fs::remove_file(path);
    let _ = fs::remove_dir_all(audit_root);
    let _ = fs::remove_dir_all(root);
}

/// Verifies a session created under configuration A freezes its complete
/// action catalog before reload B can service its first provider request.
///
/// A session can exist before it submits a prompt or spawns a child. Reload
/// must capture the outgoing schema at that boundary rather than allowing the
/// first later provider request to observe the broader replacement catalog.
#[test]
fn runtime_config_reload_freezes_unbound_session_action_catalog() {
    let mut service = test_runtime_service();
    let catalog_a = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::ShellCommand,
    ]);
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "catalog-a".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nenabled_actions = [\"say\", \"shell_command\"]\n".to_string(),
        }])
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    assert!(
        service
            .agent_shell_store()
            .get("%1")
            .is_some_and(|session| session.allowed_actions.is_none())
    );

    service
        .replace_config_layers(vec![ConfigLayer {
            name: "catalog-b".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nenabled_actions = [\"say\"]\n".to_string(),
        }])
        .unwrap();

    assert_eq!(
        service
            .agent_shell_store()
            .get("%1")
            .and_then(|session| session.allowed_actions.as_ref()),
        Some(&catalog_a)
    );
    let turn = mez_agent::AgentTurnRecord {
        turn_id: "catalog-reload-turn".to_string(),
        conversation_id: service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .session_id
            .clone(),
        agent_id: "agent-%1".to_string(),
        pane_id: "%1".to_string(),
        trigger: mez_agent::AgentTurnTrigger::UserPrompt,
        started_at_unix_seconds: 1,
        deadline_at_unix_millis: 0,
        policy_profile: "default".to_string(),
        model_profile: "default".to_string(),
        parent_turn_id: None,
        state: mez_agent::AgentTurnState::Queued,
        cooperation_mode: None,
        initial_capability: None,
    };
    assert_eq!(
        service
            .agent_provider_request_control_for_turn(&turn)
            .unwrap()
            .0,
        Some(catalog_a),
        "the first provider request must retain the catalog captured before reload"
    );
}

/// Verifies a reload checkpoint persists the outgoing catalog before the new
/// configuration is applied, so daemon restart cannot recapture the replacement.
#[test]
fn runtime_config_reload_persists_frozen_catalog_across_restart() {
    let transcript_store = AgentTranscriptStore::new(temp_root("runtime-reload-catalog-restart"));
    let mut service = test_runtime_service();
    let catalog_a = mez_agent::AllowedActionSet::from_actions([
        mez_agent::AllowedAction::Say,
        mez_agent::AllowedAction::ShellCommand,
    ]);
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "catalog-a".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nenabled_actions = [\"say\", \"shell_command\"]\n".to_string(),
        }])
        .unwrap();
    service.set_agent_transcript_store(transcript_store.clone());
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
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: conversation_id.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "reload-catalog-turn".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "preserve the outgoing catalog".to_string(),
        })
        .unwrap();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "catalog-b".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nenabled_actions = [\"say\"]\n".to_string(),
        }])
        .unwrap();

    assert_eq!(
        transcript_store
            .conversation_allowed_actions(&conversation_id)
            .unwrap(),
        Some(catalog_a.clone())
    );
    let mut restarted = test_runtime_service();
    restarted.session.id = service.session().id.clone();
    restarted.set_agent_enabled_actions(mez_agent::AllowedActionSet::say_only());
    restarted.set_agent_transcript_store(transcript_store);
    assert_eq!(
        restarted
            .restore_agent_sessions_from_transcript_store()
            .unwrap(),
        1
    );
    assert_eq!(
        restarted
            .agent_shell_store()
            .get("%1")
            .and_then(|session| session.allowed_actions.as_ref()),
        Some(&catalog_a)
    );
}

/// Verifies a rejected persisted configuration mutation restores both the
/// in-memory and durable absence of an unbound session's outgoing catalog.
///
/// The candidate narrows `enabled_actions` but fails a later relationship
/// validation. The pre-application checkpoint must therefore be rolled back
/// rather than leaving an immutable catalog behind for a change that failed.
#[test]
fn runtime_rejected_config_mutation_rolls_back_unbound_catalog_checkpoint() {
    let root = temp_root("runtime-rejected-catalog-checkpoint");
    fs::create_dir_all(&root).unwrap();
    let path = root.join("config.toml");
    let initial_text = "[agents]\nenabled_actions = [\"say\", \"shell_command\"]\n";
    fs::write(&path, initial_text).unwrap();
    let transcript_store = AgentTranscriptStore::new(root.join("transcripts"));
    let mut service = test_runtime_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: initial_text.to_string(),
        }])
        .unwrap();
    service.set_agent_transcript_store(transcript_store.clone());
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
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: conversation_id.clone(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "rejected-catalog-turn".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "keep the old catalog until configuration commits".to_string(),
        })
        .unwrap();

    let error = runtime_apply_persisted_config_mutation_batch(
        &mut service,
        path.clone(),
        &[
            ConfigMutation {
                path: "agents.enabled_actions".to_string(),
                operation: ConfigMutationOperation::Set(ConfigMutationValue::StringArray(vec![
                    "say".to_string(),
                ])),
            },
            ConfigMutation {
                path: "agents.default_personality".to_string(),
                operation: ConfigMutationOperation::Set(ConfigMutationValue::String(
                    "missing-profile".to_string(),
                )),
            },
        ],
        "test:catalog-checkpoint-rollback",
    )
    .unwrap_err();

    assert!(error.message().contains("is not defined"), "{error}");
    assert!(
        service
            .agent_shell_store()
            .get("%1")
            .is_some_and(|session| session.allowed_actions.is_none())
    );
    assert_eq!(
        transcript_store
            .conversation_allowed_actions(&conversation_id)
            .unwrap(),
        None
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), initial_text);
    let _ = fs::remove_dir_all(root);
}

/// Verifies zen mode follows normal layer precedence and live reload semantics.
///
/// A trusted project layer must override the primary value, and reloading that
/// same layer must atomically replace the stored presentation boolean without
/// changing the independently configured frame toggles.
#[test]
fn runtime_config_reload_applies_layered_zen_mode() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-zen-mode-reload");
    let primary_path = root.join("config.toml");
    let project_path = root.join("project.toml");
    fs::write(
        &primary_path,
        "[terminal]\nzen_mode = false\n[frames.window]\nenabled = true\n[frames.pane]\nenabled = true\n",
    )
    .unwrap();
    fs::write(
        &project_path,
        format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[terminal]\nzen_mode = false\n"),
    )
    .unwrap();
    service
        .replace_config_layers(vec![
            ConfigLayer {
                name: "primary".to_string(),
                path: Some(primary_path.clone()),
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: fs::read_to_string(&primary_path).unwrap(),
            },
            ConfigLayer {
                name: "project".to_string(),
                path: Some(project_path.clone()),
                format: ConfigFormat::Toml,
                scope: ConfigScope::ProjectOverlay,
                trusted: true,
                text: fs::read_to_string(&project_path).unwrap(),
            },
        ])
        .unwrap();

    service.start_initial_pane_process(Some("cat")).unwrap();
    assert!(!service.terminal_zen_mode());
    assert!(service.window_frames_enabled());
    assert!(service.pane_frames_enabled());
    assert_eq!(
        service.process_pane_screen("%1").unwrap().size(),
        Size::new(100, 38).unwrap()
    );

    fs::write(
        &project_path,
        format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[terminal]\nzen_mode = true\n"),
    )
    .unwrap();
    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"reload-zen-mode"}}"#,
        &primary,
    );

    assert!(response.contains(r#""operation":"reload""#), "{response}");
    assert!(service.terminal_zen_mode());
    assert!(service.window_frames_enabled());
    assert!(service.pane_frames_enabled());
    assert_eq!(
        service.process_pane_screen("%1").unwrap().size(),
        Size::new(100, 40).unwrap()
    );

    fs::write(
        &project_path,
        format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[terminal]\nzen_mode = false\n"),
    )
    .unwrap();
    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"restore","method":"config/reload","params":{"idempotency_key":"restore-zen-mode"}}"#,
        &primary,
    );

    assert!(response.contains(r#""operation":"reload""#), "{response}");
    assert!(!service.terminal_zen_mode());
    assert_eq!(
        service.process_pane_screen("%1").unwrap().size(),
        Size::new(100, 38).unwrap()
    );

    fs::write(
        &project_path,
        format!(
            "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[terminal]\nzen_mode = \"sometimes\"\n"
        ),
    )
    .unwrap();
    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"reload-invalid","method":"config/reload","params":{"idempotency_key":"reload-invalid-zen-mode"}}"#,
        &primary,
    );

    assert!(response.contains(r#""error""#), "{response}");
    assert!(!service.terminal_zen_mode());
    assert!(service.window_frames_enabled());
    assert!(service.pane_frames_enabled());
    assert_eq!(
        service.process_pane_screen("%1").unwrap().size(),
        Size::new(100, 38).unwrap()
    );
    service.terminate_all_pane_processes().unwrap();
    let _ = fs::remove_dir_all(root);
}

/// Verifies an invalid pane-status replacement leaves the complete previously
/// applied rail and named-pill snapshot intact.
///
/// Runtime presentation settings are parsed before replacement, so a bad
/// condition or unsupported action must not partially change either rail.
#[test]
fn runtime_config_reload_rolls_back_invalid_pane_status_snapshot() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-pane-status-reload");
    let path = root.join("config.toml");
    fs::write(
        &path,
        "version = 89\n[frames.pane]\nleft_status = \"#{pane.progress}\"\nright_status = \"#{pill.model}\"\n[frames.pane.pills.model]\nfield = \"agent.model\"\nlabel = \"Model\"\nwhen = [\"agent-view\", \"nonempty\"]\n",
    )
    .unwrap();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: fs::read_to_string(&path).unwrap(),
        }])
        .unwrap();
    let before = service.pane_status_config().clone();

    fs::write(
        &path,
        "version = 89\n[frames.pane]\nleft_status = \"changed\"\nright_status = \"#{pill.model}\"\n[frames.pane.pills.model]\nfield = \"agent.model\"\nwhen = [\"agent-view\", \"shell-view\"]\n",
    )
    .unwrap();
    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"reload-pane-status","method":"config/reload","params":{"idempotency_key":"reload-invalid-pane-status"}}"#,
        &primary,
    );

    assert!(response.contains(r#""error""#), "{response}");
    assert_eq!(service.pane_status_config(), &before);
    let _ = fs::remove_dir_all(root);
}

/// Verifies runtime config reload applies history limit to live screens.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[test]
fn runtime_config_reload_applies_history_limit_to_live_screens() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-history-reload");
    let path = root.join("config.toml");
    fs::write(&path, "[history]\nlines = 4\nrotate_lines = 2\n").unwrap();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: fs::read_to_string(&path).unwrap(),
        }])
        .unwrap();
    let mut screen = TerminalScreen::new(Size::new(12, 2).unwrap(), 4).unwrap();
    screen.restore_normal_styled_content(
        &["one".to_string(), "two".to_string(), "three".to_string()],
        &[],
    );
    service.set_pane_screen("%1".to_string(), screen);

    fs::write(&path, "[history]\nlines = 2\nrotate_lines = 3\n").unwrap();
    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"reload-history-limit"}}"#,
        &primary,
    );

    assert!(response.contains(r#""operation":"reload""#), "{response}");
    assert_eq!(service.terminal_history_limit(), 2);
    assert_eq!(service.terminal_history_rotate_lines(), 3);
    let screen = service.pane_screen("%1").unwrap();
    assert_eq!(screen.history_limit(), 2);
    assert_eq!(screen.history_rotate_lines(), 3);
    assert_eq!(
        screen.history().lines().collect::<Vec<_>>(),
        vec!["two", "three"]
    );
    let _ = fs::remove_file(path);
    let _ = fs::remove_dir_all(root);
}

/// Verifies a live history reload applies saved-session age and count as one
/// typed policy rather than leaving either half at a stale prior value.
#[test]
fn runtime_config_reload_applies_saved_session_retention_policy_atomically() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-saved-session-retention-reload");
    let path = root.join("config.toml");
    let transcript_store = AgentTranscriptStore::new(root.join("agent-sessions"));
    service.set_agent_transcript_store(transcript_store);
    fs::write(
        &path,
        "[history]\nsaved_sessions_limit = 40\nsaved_sessions_retention_days = 30\n",
    )
    .unwrap();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: fs::read_to_string(&path).unwrap(),
        }])
        .unwrap();
    service.persistence.enable_transcript_adapter();

    // Hook projection can fail after the terminal settings have been applied.
    // A rejected image must neither install its retention limits nor enqueue a
    // worker holding a copy of those limits.
    let effective = crate::config::compose_effective_config(service.config_layers()).unwrap();
    let mut structured =
        crate::runtime::config::runtime_effective_config_value(service.config_layers()).unwrap();
    structured["history"]["saved_sessions_limit"] = serde_json::json!(2);
    structured["hooks"] = serde_json::json!({"invalid": false});
    let error = service
        .apply_prepared_runtime_config(
            effective,
            structured,
            crate::runtime::RuntimeConfigAffectedSubsystems::all(),
        )
        .unwrap_err();
    assert!(error.message().contains("hooks.invalid"), "{error}");
    assert_eq!(
        service
            .agent_transcript_store()
            .unwrap()
            .saved_session_retention_policy()
            .max_active_sessions,
        40
    );
    service
        .restore_runtime_config_layers_without_catalog_freeze()
        .unwrap();
    let effects = service
        .drain_transcript_persistence_transition()
        .side_effects;
    assert!(!effects.iter().any(|effect| matches!(
        effect,
        RuntimeSideEffect::PersistSavedSessionRetention { .. }
    )));

    fs::write(
        &path,
        "[history]\nsaved_sessions_limit = 25\nsaved_sessions_retention_days = 15\n",
    )
    .unwrap();
    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"reload-saved-session-retention"}}"#,
        &primary,
    );

    assert!(response.contains(r#""operation":"reload""#), "{response}");
    let policy = service
        .agent_transcript_store()
        .unwrap()
        .saved_session_retention_policy();
    assert_eq!(policy.max_active_sessions, 25);
    assert_eq!(policy.retention_days, 15);
    let persistence = service
        .drain_transcript_persistence_transition()
        .side_effects;
    assert!(matches!(
        persistence.as_slice(),
        [RuntimeSideEffect::PersistSavedSessionRetention {
            schedule_next: false,
            ..
        }]
    ));
    let _ = fs::remove_dir_all(root);
}

/// Verifies an unrelated live reload does not rescan persistent memory.
///
/// Persistent records are hydrated during daemon startup. A later history
/// setting change must not pull records written by another process into the
/// running session, because doing so adds unrelated filesystem work to the
/// serialized runtime control path.
#[test]
fn runtime_config_reload_does_not_reload_persistent_memory() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(100, 40).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-config-reload-memory");
    let config_root = root.join("config");
    fs::create_dir_all(&config_root).unwrap();
    service.set_config_root(config_root.clone());
    let path = config_root.join("config.toml");
    fs::write(&path, "[history]\nlines = 4\n").unwrap();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: fs::read_to_string(&path).unwrap(),
        }])
        .unwrap();

    let store = crate::storage::memory::PersistentMemoryStore::under_config_root(&config_root);
    store
        .upsert(mez_agent::memory::MemoryRecord::new_with_defaults(
            "external-memory",
            mez_agent::memory::MemoryScope::Global,
            120,
            120,
            mez_agent::memory::MemorySource::User,
            20,
            "written after runtime startup",
        ))
        .unwrap();
    fs::write(&path, "[history]\nlines = 2\n").unwrap();

    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"reload","method":"config/reload","params":{"idempotency_key":"reload-without-memory"}}"#,
        &primary,
    );

    assert!(response.contains(r#""operation":"reload""#), "{response}");
    assert_eq!(service.terminal_history_limit(), 2);
    assert!(
        service
            .memory_records()
            .iter()
            .all(|record| record.content != "written after runtime startup")
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies runtime config reload applies the model-correction retry budget.
///
/// Action-failure recovery is intentionally bounded so a repeated bad action
/// cannot loop forever, but the bound must be configurable for providers and
/// tasks that need more than the default repair attempts.
#[test]
fn runtime_config_reload_applies_action_failure_retry_limit() {
    let mut service = test_runtime_service();
    assert_eq!(service.agent_action_failure_retry_limit(), 5);
    let root = temp_root("runtime-action-failure-retry-limit");
    let path = root.join("config.toml");
    fs::write(&path, "[agents]\naction_failure_retry_limit = 2\n").unwrap();

    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: fs::read_to_string(&path).unwrap(),
        }])
        .unwrap();

    assert_eq!(service.agent_action_failure_retry_limit(), 2);
    let _ = fs::remove_file(path);
    let _ = fs::remove_dir_all(root);
}

/// The MAAP allowance can be disabled explicitly and returns to five on removal.
#[test]
fn runtime_config_reload_applies_maap_repair_attempt_limit() {
    let mut service = test_runtime_service();
    assert_eq!(service.agent_maap_repair_attempt_limit(), 5);
    for (text, expected) in [
        ("[agents]\nmaap_repair_attempt_limit = 0\n", 0),
        ("[agents]\nmaap_repair_attempt_limit = 9\n", 9),
        ("[agents]\n", 5),
    ] {
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "primary".to_string(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: text.to_string(),
            }])
            .unwrap();
        assert_eq!(service.agent_maap_repair_attempt_limit(), expected);
    }
}

/// Verifies runtime config reload updates provider retry count and unlimited
/// mode independently without replacing the scheduler or its delay bounds.
#[test]
fn runtime_config_reload_applies_provider_error_retry_policy() {
    let mut service = test_runtime_service();
    assert_eq!(
        service.provider_retry_scheduler_mut().policy(),
        mez_agent::DEFAULT_PROVIDER_RETRY_POLICY
    );
    let root = temp_root("runtime-provider-error-retry-policy");
    let path = root.join("config.toml");
    fs::write(
        &path,
        "[agents]\nprovider_error_retry_limit = 2\nprovider_error_retry_unlimited = true\n",
    )
    .unwrap();

    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: fs::read_to_string(&path).unwrap(),
        }])
        .unwrap();

    let policy = service.provider_retry_scheduler_mut().policy();
    assert_eq!(policy.max_attempts, 2);
    assert!(policy.unlimited);
    assert_eq!(policy.initial_delay_ms, 1_000);
    assert_eq!(policy.max_delay_ms, 15 * 60 * 1_000);
    let _ = fs::remove_file(path);
    let _ = fs::remove_dir_all(root);
}

/// Verifies runtime config reload changes the deadline used by future turns.
///
/// Existing turns retain their snapshotted absolute deadline in their turn
/// record, while this live value supplies the duration for later turn creation.
#[test]
fn runtime_config_reload_applies_agent_turn_timeout() {
    let mut service = test_runtime_service();
    assert_eq!(
        service.agent_turn_timeout_ms(),
        mez_agent::DEFAULT_AGENT_TURN_TIMEOUT_MS
    );
    let root = temp_root("runtime-agent-turn-timeout");
    let path = root.join("config.toml");
    fs::write(&path, "[agents]\nturn_timeout_ms = 900000\n").unwrap();

    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: fs::read_to_string(&path).unwrap(),
        }])
        .unwrap();

    assert_eq!(service.agent_turn_timeout_ms(), 900_000);
    let _ = fs::remove_file(path);
    let _ = fs::remove_dir_all(root);
}

/// Verifies native shell timeout reloads apply to future turns while an
/// existing turn preserves the deadline captured at its creation boundary.
#[test]
fn runtime_config_reload_snapshots_native_shell_timeout_per_turn() {
    let mut service = test_runtime_service();
    assert_eq!(
        service.agent_native_shell_timeout_ms(),
        mez_agent::DEFAULT_NATIVE_SHELL_TIMEOUT_MS
    );
    service.set_agent_native_shell_timeout_ms(4_321);
    service.snapshot_agent_native_shell_timeout_for_turn("turn-existing");
    service.set_agent_native_shell_timeout_ms(1_234);

    assert_eq!(
        service.agent_native_shell_timeout_ms_for_turn("turn-existing"),
        4_321
    );
    assert_eq!(service.agent_native_shell_timeout_ms(), 1_234);
    assert_eq!(
        service.agent_native_shell_timeout_ms_for_turn("turn-created-after-reload"),
        1_234
    );
}

/// Verifies always-exposed MCP server selection is replaced on config reload.
///
/// The setting is live request policy, so removing a server from configuration
/// must affect later model turns without retaining a stale runtime snapshot.
#[test]
fn runtime_config_reload_replaces_always_exposed_mcp_servers() {
    let mut service = test_runtime_service();

    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nalways_exposed_mcp_servers = [\"GitHub\", \"state\"]\n".to_string(),
        }])
        .unwrap();
    assert_eq!(
        service.integration.always_exposed_mcp_servers(),
        &["GitHub".to_string(), "state".to_string()]
    );

    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nalways_exposed_mcp_servers = [\"state\"]\n".to_string(),
        }])
        .unwrap();
    assert_eq!(
        service.integration.always_exposed_mcp_servers(),
        &["state".to_string()]
    );
}

/// Verifies that subagent wait policy is a validated live agent option.
///
/// The default must remain join-and-wait so parent turns do not race ahead of
/// delegated work, while explicit `detach` configuration remains available for
/// workflows that want fire-and-forget delegation. Invalid values must fail
/// config application with a diagnosable error rather than silently changing
/// scheduler semantics.
#[test]
fn runtime_config_reload_applies_subagent_wait_policy() {
    let mut service = test_runtime_service();
    assert_eq!(service.subagent_wait_policy(), SubagentWaitPolicy::Join);

    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nsubagent_wait_policy = \"detach\"\n".to_string(),
        }])
        .unwrap();
    assert_eq!(service.subagent_wait_policy(), SubagentWaitPolicy::Detach);

    let error = service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nsubagent_wait_policy = \"invalid\"\n".to_string(),
        }])
        .unwrap_err();
    assert!(
        error.message().contains("unsupported subagent wait policy"),
        "{error}"
    );
}

/// Verifies reload updates the prospective subagent display-name policy without
/// rewriting any state associated with children that already exist.
///
/// The name allocator consumes this setting only when a later spawn begins, so
/// configuration replacement must update the stored mode while leaving existing
/// runtime lineage untouched. Invalid values must reject the replacement and
/// retain the last valid effective mode rather than silently falling back.
#[test]
fn runtime_config_reload_applies_prospective_subagent_name_mode() {
    let mut service = test_runtime_service();
    assert_eq!(
        service.subagent_name_mode(),
        crate::runtime::config::SubagentNameMode::Machine
    );
    service.set_subagent_lineage(
        "agent-%existing",
        RuntimeSubagentLineage {
            parent_agent_id: "agent-%1".to_string(),
            root_agent_id: "agent-%1".to_string(),
            depth: 1,
            display_name: "existing child".to_string(),
            terminal: false,
        },
    );

    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nname_mode = \"literal\"\n".to_string(),
        }])
        .unwrap();
    assert_eq!(
        service.subagent_name_mode(),
        crate::runtime::config::SubagentNameMode::Literal
    );
    assert_eq!(
        service
            .subagent_lineage("agent-%existing")
            .map(|lineage| lineage.display_name.as_str()),
        Some("existing child")
    );

    let error = service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nname_mode = \"robot\"\n".to_string(),
        }])
        .unwrap_err();
    assert!(
        error
            .message()
            .contains("agents.name_mode must be machine, alien, human, or literal"),
        "{error}"
    );
    assert_eq!(
        service.subagent_name_mode(),
        crate::runtime::config::SubagentNameMode::Literal
    );
}

/// Verifies the production disk-backed reload path retains the last accepted
/// subagent display-name mode when the replacement file contains an invalid
/// value.
///
/// Unlike in-memory layer replacement, this exercises the control endpoint's
/// file read and transactional application boundary. An invalid persisted
/// value must report a reload error without replacing the live allocation
/// policy that later spawns will consume.
#[test]
fn runtime_config_reload_from_disk_rolls_back_invalid_subagent_name_mode() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let root = temp_root("runtime-subagent-name-mode-disk-reload");
    let path = root.join("config.toml");
    fs::write(
        &path,
        format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[agents]\nname_mode = \"literal\"\n"),
    )
    .unwrap();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: Some(path.clone()),
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: fs::read_to_string(&path).unwrap(),
        }])
        .unwrap();
    assert_eq!(
        service.subagent_name_mode(),
        crate::runtime::config::SubagentNameMode::Literal
    );

    fs::write(
        &path,
        format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n[agents]\nname_mode = \"robot\"\n"),
    )
    .unwrap();
    let response = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"reload-invalid-subagent-name-mode","method":"config/reload","params":{"idempotency_key":"reload-invalid-subagent-name-mode"}}"#,
        &primary,
    );

    assert!(response.contains(r#""error""#), "{response}");
    assert!(
        response.contains("agents.name_mode must be machine, alien, human, or literal"),
        "{response}"
    );
    assert_eq!(
        service.subagent_name_mode(),
        crate::runtime::config::SubagentNameMode::Literal
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies direct runtime parsing defaults an omitted display-name mode and
/// accepts only the four exact documented strings.
///
/// Config validation normally guards file-backed input, but runtime callers can
/// construct effective JSON directly. This parser-level regression keeps that
/// boundary fail-closed for representative wrong scalar types and spellings,
/// while preserving the default when the agents table or key is absent.
#[test]
fn runtime_subagent_name_mode_parser_defaults_and_rejects_invalid_values() {
    for root in [serde_json::json!({}), serde_json::json!({"agents": {}})] {
        assert_eq!(
            crate::runtime::config::runtime_subagent_name_mode_from_config(&root).unwrap(),
            crate::runtime::config::SubagentNameMode::Machine
        );
    }
    for (value, expected) in [
        ("machine", crate::runtime::config::SubagentNameMode::Machine),
        ("alien", crate::runtime::config::SubagentNameMode::Alien),
        ("human", crate::runtime::config::SubagentNameMode::Human),
        ("literal", crate::runtime::config::SubagentNameMode::Literal),
    ] {
        let root = serde_json::json!({"agents": {"name_mode": value}});
        assert_eq!(
            crate::runtime::config::runtime_subagent_name_mode_from_config(&root).unwrap(),
            expected
        );
    }
    for value in [
        serde_json::json!("nonhuman"),
        serde_json::json!("Human"),
        serde_json::json!(7),
        serde_json::json!(false),
    ] {
        let root = serde_json::json!({"agents": {"name_mode": value}});
        let error =
            crate::runtime::config::runtime_subagent_name_mode_from_config(&root).unwrap_err();
        assert_eq!(
            error.message(),
            "agents.name_mode must be machine, alien, human, or literal"
        );
    }
}

/// Verifies that subagent width and depth limits are live agent options.
///
/// Delegation capacity is runtime scheduling policy rather than static config
/// metadata. Reloading these values must update the service immediately so
/// subsequent control and MAAP spawns apply the same current limits without
/// restarting the session.
#[test]
fn runtime_config_reload_applies_subagent_capacity_limits() {
    let mut service = test_runtime_service();

    assert_eq!(service.max_root_subagents(), 4);
    assert_eq!(service.max_subagents_per_subagent(), 2);
    assert_eq!(service.max_subagent_depth(), 2);

    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text:
                "[agents]\nmax_root_subagents = 6\nmax_subagents_per_subagent = 3\nmax_depth = 4\n"
                    .to_string(),
        }])
        .unwrap();

    assert_eq!(service.max_root_subagents(), 6);
    assert_eq!(service.max_subagents_per_subagent(), 3);
    assert_eq!(service.max_subagent_depth(), 4);

    let error = service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[agents]\nmax_root_subagents = 0\n".to_string(),
        }])
        .unwrap_err();
    assert!(
        error
            .message()
            .contains("agents.max_root_subagents must be a positive integer"),
        "{error}"
    );
}

/// Verifies applying a new emoji-width policy rebuilds existing pane cells
/// before later output uses the updated width. Without this rebuild, a wide
/// warning-sign continuation cell would survive the narrow policy and make
/// subsequent writes wrap at an obsolete column.
#[test]
fn runtime_config_reload_rebuilds_live_emoji_cell_footprints() {
    let mut service = test_runtime_service();
    let mut screen = TerminalScreen::new(Size::new(5, 2).unwrap(), 10).unwrap();
    screen.feed("ab⚠️c".as_bytes());
    service.set_pane_screen("%1".to_string(), screen);

    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[terminal]\nemoji_width = \"narrow\"\n".to_string(),
        }])
        .unwrap();
    let screen = service.pane_screen_mut("%1").unwrap();
    screen.feed(b"d");

    assert_eq!(screen.visible_lines()[0], "ab⚠️cd");
    assert_eq!(screen.cursor_state().row, 0);
    assert_eq!(screen.cursor_state().column, 4);
}

/// Verifies a pane-selected generated profile retains its explicit policy but
/// rebases inherited provider-model metadata when configuration is replaced.
///
/// Reload must preserve the override definition rather than copying a stale
/// effective option map from the old provider-model base.
#[test]
fn runtime_config_reload_rebases_generated_model_profile_definitions() {
    let mut service = test_runtime_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let config = |context_window_tokens| ConfigLayer {
        name: "primary".to_string(),
        path: None,
        format: ConfigFormat::Toml,
        scope: ConfigScope::Primary,
        trusted: true,
        text: format!(
            "[agents]\ndefault_provider = \"custom\"\ndefault_model_profile = \"work\"\n[providers.custom]\nkind = \"openai-compatible\"\ndefault_model = \"model-a\"\n[providers.custom.models.primary]\nid = \"model-a\"\ncontext_window_tokens = {context_window_tokens}\n[model_profiles.work]\nprovider = \"custom\"\nmodel = \"model-a\"\n"
        ),
    };
    service
        .replace_config_layers(vec![config(100_000)])
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();

    let latency = service.dispatch_runtime_control_body(
        r#"{"jsonrpc":"2.0","id":"latency","method":"agent/shell/command","params":{"idempotency_key":"latency-rebase","input":"/latency fast"}}"#,
        &primary,
    );
    assert!(latency.contains(r#""kind":"mutated""#), "{latency}");
    let (generated_name, before) = service
        .active_model_profile_for_pane("%1", "agent-%1", None)
        .unwrap();
    assert_eq!(before.known_context_window_tokens(), Some(100_000));
    assert_eq!(before.latency_preference.as_deref(), Some("fast"));

    service
        .replace_config_layers(vec![config(200_000)])
        .unwrap();

    let (reloaded_name, after) = service
        .active_model_profile_for_pane("%1", "agent-%1", None)
        .unwrap();
    assert_eq!(reloaded_name, generated_name);
    assert_eq!(after.known_context_window_tokens(), Some(200_000));
    assert_eq!(after.latency_preference.as_deref(), Some("fast"));
    assert_eq!(before.known_context_window_tokens(), Some(100_000));
}
