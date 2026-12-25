//! Async-runtime tests owned by providers behavior.

use super::super::*;
use crate::host::async_runtime::run_async_agent_command_service;

mod auth_refresh;
mod compaction;
mod issue_recovery;
mod network_cancellation;
mod patch_recovery;
mod preparation;
mod remember;
mod stack_qualification;

/// Verifies async agent provider service polls runtime queue.
///
/// This regression scenario documents the behavior being protected so a
/// failure points at a concrete contract change rather than an incidental
/// implementation detail.
#[tokio::test(flavor = "current_thread")]
async fn async_agent_provider_service_polls_runtime_queue() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();
    let service_handle = handle.clone();
    let service = async move {
        let report = run_async_agent_provider_service(
            &service_handle,
            AsyncAgentProviderServiceConfig::new(1).unwrap(),
            |polls, _| polls >= 1,
        )
        .await
        .unwrap();
        let _ = service_handle.shutdown().await.unwrap();
        report
    };

    let (report, exit) = tokio::join!(service, actor.run());

    assert_eq!(report.polls, 1);
    assert_eq!(report.idle_polls, 1);
    assert_eq!(report.executions, 0);
    assert!(exit.commands_processed >= 3);
}

/// Verifies the provider worker claims its dedicated FIFO route without
/// scanning or consuming unrelated timer work from another worker route.
#[tokio::test(flavor = "current_thread")]
async fn async_provider_drain_preserves_unrelated_timer_work() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();

    let client = async {
        let key = RuntimeTimerKey::new(RuntimeTimerKind::ProviderPoll, "provider-route", 1);
        handle
            .queue_runtime_side_effects(vec![
                RuntimeSideEffect::ScheduleTimer {
                    key: key.clone(),
                    delay_ms: 1,
                },
                RuntimeSideEffect::DispatchAgentProvider {
                    agent_id: AgentId::opaque("agent-%1").unwrap(),
                    turn_id: "turn-provider-route".to_string(),
                },
            ])
            .await
            .unwrap();

        assert_eq!(
            handle
                .drain_agent_provider_dispatch_side_effects(1)
                .await
                .unwrap(),
            vec![RuntimeSideEffect::DispatchAgentProvider {
                agent_id: AgentId::opaque("agent-%1").unwrap(),
                turn_id: "turn-provider-route".to_string(),
            }]
        );
        assert_eq!(
            handle.drain_timer_side_effects(1).await.unwrap(),
            vec![RuntimeSideEffect::ScheduleTimer { key, delay_ms: 1 }]
        );
        handle.shutdown().await.unwrap();
    };

    let ((), _) = tokio::join!(client, actor.run());
}

/// Verifies deferred interactive commands use their dedicated route instead of
/// competing with provider dispatch claims.
///
/// A saturated provider worker can drain only provider-owned work; the command
/// lane retains its exact dispatch until the command service claims it.
#[tokio::test(flavor = "current_thread")]
async fn async_command_drain_preserves_unrelated_provider_dispatch() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let client = async {
        let command = RuntimeSideEffect::DispatchAgentCommand {
            primary_client_id: primary,
            pane_id: "%1".to_string(),
            conversation_id: "conversation-route".to_string(),
            command: "auth-status".to_string(),
            input: "/auth-status".to_string(),
            claim_generation: 1,
        };
        let provider = RuntimeSideEffect::DispatchAgentProvider {
            agent_id: AgentId::opaque("agent-%1").unwrap(),
            turn_id: "turn-command-route".to_string(),
        };
        handle
            .queue_runtime_side_effects(vec![provider.clone(), command.clone()])
            .await
            .unwrap();

        assert_eq!(
            handle
                .drain_agent_provider_dispatch_side_effects(1)
                .await
                .unwrap(),
            vec![provider]
        );
        assert_eq!(
            handle
                .drain_agent_command_dispatch_side_effects(1)
                .await
                .unwrap(),
            vec![command]
        );
        handle.shutdown().await.unwrap();
    };

    let ((), _) = tokio::join!(client, actor.run());
}

/// Verifies the production deferred-command worker acknowledges a submitted
/// command, keeps its owning prompt synchronous while execution is held outside
/// the actor, and still permits another pane to accept input and render.
///
/// The worker gate is an explicit test-only handoff point rather than a timing
/// race: it proves the complete submit, dispatch, claim, execute, settle, and
/// render path without relying on filesystem latency or scheduler luck.
#[tokio::test(flavor = "current_thread")]
async fn async_command_worker_keeps_other_panes_responsive_while_command_runs() {
    let started = StdArc::new(tokio::sync::Notify::new());
    let release = StdArc::new(tokio::sync::Notify::new());
    let mut service = test_service();
    let transcript_root = std::env::temp_dir().join(format!(
        "mez-async-direct-resume-worker-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&transcript_root).unwrap();
    let transcript_store = AgentTranscriptStore::new(transcript_root.clone());
    transcript_store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "resume-worker-target".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-resume-worker-target".to_string(),
            agent_id: "agent-%9".to_string(),
            pane_id: "%9".to_string(),
            content: "saved resume prompt".to_string(),
        })
        .unwrap();
    service.set_agent_transcript_store(transcript_store);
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
    let second_pane = service
        .split_pane_with_process(
            &primary,
            mez_mux::layout::SplitDirection::Vertical,
            Some("cat >/dev/null"),
        )
        .unwrap()
        .pane_id;
    service
        .agent_shell_store_mut()
        .enter_or_resume(second_pane.as_str())
        .unwrap();
    service
        .session_mut_for_tests()
        .select_pane(&primary, "%1")
        .unwrap();
    service.set_deferred_agent_command_probe_for_tests(started.clone(), release.clone());
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let stop = StdArc::new(AtomicBool::new(false));
    let client = async {
        let worker_handle = handle.clone();
        let worker_stop = StdArc::clone(&stop);
        let worker = tokio::spawn(async move {
            run_async_agent_command_service(
                &worker_handle,
                AsyncAgentProviderServiceConfig::new(1)
                    .unwrap()
                    .with_idle_interval(Duration::from_millis(5))
                    .unwrap(),
                move |_, state| {
                    worker_stop.load(Ordering::SeqCst)
                        || matches!(state, RuntimeLifecycleState::Stopping)
                },
            )
            .await
        });

        let submit = AttachedTerminalClientStepPlan {
            actions: vec![TerminalClientLoopAction::ForwardToPane(
                b"/resume resume-worker-target\r".to_vec(),
            )],
            output_lines: Vec::new(),
            output_line_style_spans: Vec::new(),
            input_hangup: false,
            output_hangup: false,
            error_roles: Vec::new(),
        };
        handle
            .apply_attached_terminal_step_plan(primary.clone(), submit)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("production command worker must claim the submitted command");

        let busy_view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        let busy_text = busy_view.lines.join("\n");
        assert!(busy_text.contains("command running"), "{busy_text}");
        assert!(!busy_text.contains("waiting for daemon"), "{busy_text}");
        assert!(!busy_text.contains("async"), "{busy_text}");

        handle
            .execute_terminal_command(primary.clone(), format!("select-pane -t {second_pane}"))
            .await
            .unwrap();
        let other_pane = handle
            .apply_attached_terminal_step_plan(
                primary.clone(),
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(b"x".to_vec())],
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(other_pane.agent_prompt_inputs_applied, 1);

        let second_pane_view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap();
        assert!(
            second_pane_view.is_some(),
            "the second pane must remain renderable while command work is blocked"
        );

        handle
            .execute_terminal_command(primary.clone(), "select-pane -t %1".to_string())
            .await
            .unwrap();
        let refused = handle
            .apply_attached_terminal_step_plan(
                primary.clone(),
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(b"x".to_vec())],
                    output_lines: Vec::new(),
                    output_line_style_spans: Vec::new(),
                    input_hangup: false,
                    output_hangup: false,
                    error_roles: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(refused.agent_prompt_inputs_applied, 1);

        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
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
                if !view
                    .lines
                    .iter()
                    .any(|line| line.contains("command running"))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("released command worker must settle before shutdown");
        stop.store(true, Ordering::SeqCst);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), worker)
                .await
                .expect("command worker must settle after release")
                .unwrap()
                .unwrap(),
            1
        );
        let settled_view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(80, 24).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            !settled_view
                .lines
                .iter()
                .any(|line| line.contains("command running")),
            "{:?}",
            settled_view.lines
        );
        handle.shutdown().await.unwrap();
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies worker-held prompt history preparation does not block unrelated
/// pane input and cannot queue provider work before its actor-side commit.
#[tokio::test(flavor = "current_thread")]
async fn async_prompt_history_worker_keeps_other_panes_responsive_before_commit() {
    qualify_prompt_history_worker(false, false, HeldPromptChange::None).await;
}

/// The authenticated control route must not synchronously read history or
/// submit provider work ahead of the deferred history preparation.
#[tokio::test(flavor = "current_thread")]
async fn async_control_prompt_uses_history_worker_before_provider_offer() {
    qualify_prompt_history_worker(true, false, HeldPromptChange::None).await;
}

/// Snapshot-enabled ingress must preserve the same prompt acceptance contract.
#[tokio::test(flavor = "current_thread")]
async fn async_snapshot_control_prompt_uses_history_worker_before_provider_offer() {
    qualify_prompt_history_worker(true, true, HeldPromptChange::None).await;
}

/// An accepted frame can be stopped while its worker still owns the read.
/// The real late callback must not admit a turn into the rebound pane.
#[tokio::test(flavor = "current_thread")]
async fn async_control_prompt_stop_and_rebind_rejects_late_history() {
    for snapshots in [false, true] {
        qualify_prompt_history_worker(true, snapshots, HeldPromptChange::StopAndRebind).await;
    }
}

/// Config changes must invalidate already-dispatched history without a Stop,
/// conversation replacement, or another change to the prompt's source.
#[tokio::test(flavor = "current_thread")]
async fn async_control_prompt_config_change_rejects_late_history() {
    for snapshots in [false, true] {
        qualify_prompt_history_worker(true, snapshots, HeldPromptChange::Config).await;
    }
}

/// A disk-only trust change must invalidate the original worker's history.
#[tokio::test(flavor = "current_thread")]
async fn async_control_prompt_disk_trust_revocation_rejects_late_history() {
    for snapshots in [false, true] {
        qualify_prompt_history_worker(true, snapshots, HeldPromptChange::TrustRevocation).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn async_control_prompt_context_read_failure_still_contracts_trust() {
    qualify_prompt_history_worker(true, false, HeldPromptChange::TrustAndContextFailure).await;
}

/// Disk-only changes do not advance the actor's config generation.
#[tokio::test(flavor = "current_thread")]
async fn async_control_prompt_disk_overlay_change_rejects_late_history() {
    for (before, after) in [(Some(700), Some(900)), (None, Some(900)), (Some(700), None)] {
        for snapshots in [false, true] {
            qualify_prompt_history_worker(
                true,
                snapshots,
                HeldPromptChange::DiskOverlay { before, after },
            )
            .await;
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn async_control_prompt_unreadable_overlay_rejects_late_history() {
    for snapshots in [false, true] {
        qualify_prompt_history_worker(true, snapshots, HeldPromptChange::UnreadableOverlay).await;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeldPromptChange {
    None,
    StopAndRebind,
    Config,
    TrustRevocation,
    TrustAndContextFailure,
    UnreadableOverlay,
    RetargetAlias,
    DiskOverlay {
        before: Option<u32>,
        after: Option<u32>,
    },
}

fn write_held_prompt_overlay(project: &std::path::Path, lines: u32) {
    std::fs::create_dir_all(project.join(".mezzanine")).unwrap();
    std::fs::write(
        project.join(".mezzanine/config.toml"),
        format!(
            "version = {}\n[history]\nlines = {lines}\n",
            crate::config::CURRENT_CONFIG_SCHEMA_VERSION
        ),
    )
    .unwrap();
}

/// Identical overlay bytes do not authorize a different resolved source.
#[tokio::test(flavor = "current_thread")]
async fn async_control_prompt_same_bytes_at_retargeted_alias_rejects_late_history() {
    for snapshots in [false, true] {
        qualify_prompt_history_worker(true, snapshots, HeldPromptChange::RetargetAlias).await;
    }
}

/// Diagnostic timing only: there is no wall-clock performance threshold.
#[tokio::test(flavor = "current_thread")]
async fn async_framed_prompt_adoption_scaling_observation() {
    for rows in [32, 320] {
        qualify_prompt_history_worker_with_archive(true, false, HeldPromptChange::None, rows, None)
            .await;
    }
}

/// Exercises the framed actor path, not only the blocking history function.
/// The warm handle is primed from the same checked archive it will admit.
#[tokio::test(flavor = "current_thread")]
async fn async_framed_typed_prompt_adopts_cold_and_warm_history() {
    for rows in [32, 320] {
        for phase in [
            TypedHistory::Cold,
            TypedHistory::Warm,
            TypedHistory::Extended,
        ] {
            qualify_prompt_history_worker_with_archive(
                true,
                false,
                HeldPromptChange::None,
                rows,
                Some(phase),
            )
            .await;
        }
    }
}

async fn qualify_prompt_history_worker(control: bool, snapshots: bool, change: HeldPromptChange) {
    qualify_prompt_history_worker_with_archive(control, snapshots, change, 0, None).await;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TypedHistory {
    Cold,
    Warm,
    Extended,
}

async fn qualify_prompt_history_worker_with_archive(
    control: bool,
    snapshots: bool,
    change: HeldPromptChange,
    rows: u64,
    phase: Option<TypedHistory>,
) {
    use crate::security::project::{ProjectTrustStore, TrustDecision};
    use crate::test_support::replay_epoch::{CONVERSATION, Fixture};
    use futures_util::FutureExt;

    let typed_warm = phase.map(|p| p != TypedHistory::Cold);
    let extended = phase == Some(TypedHistory::Extended);
    let mut prefix_bytes = 0;
    let started = StdArc::new(tokio::sync::Notify::new());
    let release = StdArc::new(tokio::sync::Notify::new());
    let mut service = if change == HeldPromptChange::TrustAndContextFailure {
        test_service_with_event_log()
    } else {
        test_service()
    };
    let transcript_root = std::env::temp_dir().join(format!(
        "mez-async-prompt-history-worker-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&transcript_root).unwrap();
    if typed_warm.is_some() {
        // Claim the real provider work below without issuing a network request.
        let auth = crate::security::auth::AuthStore::new(
            crate::security::auth::AuthPaths::under_config_root(&transcript_root),
        );
        let credentials = auth.file_credential_store("openai").unwrap();
        auth.login_with_api_key("openai", "openai", "synthetic-key", &credentials)
            .unwrap();
        service.set_auth_store(auth);
        service
            .replace_config_layers(vec![ConfigLayer {
                name: "framed-prompt-claim".into(),
                path: None,
                format: ConfigFormat::Toml,
                scope: ConfigScope::Primary,
                trusted: true,
                text: r#"
[agents]
default_provider = "openai"
default_model_profile = "default"
shell_mode = "pane"
session_title_policy = "first_prompt"
[permissions]
sandbox = "policy-only"
[providers.openai]
kind = "openai"
base_url = "http://127.0.0.1:9"
models = ["test"]
default_model = "test"
[model_profiles.default]
provider = "openai"
model = "test"
context_window_tokens = 128000
"#
                .into(),
            }])
            .unwrap();
    }
    let mut layers = service.config_layers().to_vec();
    if let Some(layer) = layers.first_mut() {
        layer
            .text
            .push_str("\n[terminal]\nagent_log_timestamps = false\n");
    } else {
        layers.push(ConfigLayer {
            name: "held-prompt-layout-fixture".into(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[terminal]\nagent_log_timestamps = false\n".into(),
        });
    }
    // Config mutations must target the same authored fixture that reload sees.
    if change == HeldPromptChange::Config {
        let path = transcript_root.join("held-prompt-primary.toml");
        std::fs::write(&path, &layers[0].text).unwrap();
        layers[0].path = Some(path);
    }
    service.replace_config_layers(layers).unwrap();
    let typed = typed_warm.map(|_| Fixture::new());
    let transcript_store = AgentTranscriptStore::new(
        typed
            .as_ref()
            .map_or(&transcript_root, |fixture| &fixture.root),
    );
    service.set_agent_transcript_store(transcript_store.clone());
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    let trust_fixture = matches!(
        change,
        HeldPromptChange::TrustRevocation
            | HeldPromptChange::TrustAndContextFailure
            | HeldPromptChange::UnreadableOverlay
            | HeldPromptChange::RetargetAlias
            | HeldPromptChange::DiskOverlay { .. }
    )
    .then(|| {
        let project = transcript_root.join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        match change {
            HeldPromptChange::DiskOverlay {
                before: Some(lines),
                ..
            } => write_held_prompt_overlay(&project, lines),
            HeldPromptChange::UnreadableOverlay => write_held_prompt_overlay(&project, 700),
            HeldPromptChange::RetargetAlias => {
                write_held_prompt_overlay(&project, 700);
                let dir = project.join(".mezzanine");
                let path = dir.join("config.toml");
                std::fs::rename(&path, dir.join("first.toml")).unwrap();
                std::fs::copy(dir.join("first.toml"), dir.join("second.toml")).unwrap();
                std::os::unix::fs::symlink("first.toml", &path).unwrap();
            }
            _ => {}
        }
        let path = transcript_root.join("trust.json");
        let mut trusted = ProjectTrustStore::default();
        trusted
            .decide(project.clone(), TrustDecision::Trusted, None)
            .unwrap();
        trusted.save_to_file(&path).unwrap();
        service.set_project_trust_store(trusted.clone(), Some(path.clone()));
        service.set_pane_current_working_directory("%1", project.clone());
        (project, path, trusted)
    });
    let context_fault_path = (change == HeldPromptChange::TrustAndContextFailure).then(|| {
        let config_root = transcript_root.join("context-config");
        service.set_config_root(config_root.clone());
        config_root.join("context-documents.sqlite")
    });
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    let conversation = if typed.is_some() {
        service
            .agent_shell_store_mut()
            .bind_conversation("%1", CONVERSATION, rows)
            .unwrap();
        CONVERSATION.to_owned()
    } else {
        conversation
    };
    let seed = (1..=if typed.is_some() { 0 } else { rows })
        .map(|sequence| mez_agent::TranscriptEntry {
            conversation_id: conversation.clone(),
            sequence,
            created_at_unix_seconds: sequence,
            role: mez_agent::TranscriptRole::User,
            turn_id: format!("turn-seed-{sequence:04}"),
            agent_id: "agent-%1".into(),
            pane_id: "%1".into(),
            content: format!("{sequence:04}: {}", "generated history ".repeat(32)),
        })
        .collect::<Vec<_>>();
    let archive_bytes = if let Some(fixture) = &typed {
        let mut archive = fixture.delayed_original_rows();
        let template = archive.last().unwrap().clone();
        archive.extend((archive.len() as u64 + 1..=rows).map(|sequence| {
            mez_agent::TranscriptEntry {
                sequence,
                content: format!("audit only {}", "diagnostic ".repeat(32)),
                ..template.clone()
            }
        }));
        // Prime the original store handle, then extend via a separate writer.
        // The final authored occurrence must reach the provider, not just the parser.
        let arrival = extended.then(|| {
            use mez_agent::transcript::TranscriptContextRecord;
            use mez_agent::{ContextBlock, ContextBlockRecord, TranscriptContextEvent};
            let mut row = archive.pop().unwrap();
            let block = ContextBlock::user_event("later prompt", "one new authored arrival");
            let record = ContextBlockRecord::allocate(&block).unwrap();
            let event = TranscriptContextEvent::user_event(
                fixture.source.checkpoint().unwrap().next_event_sequence() + 9,
                &block.label,
                &block.content,
            )
            .unwrap();
            row.content = TranscriptContextRecord::new(event, record, None)
                .unwrap()
                .to_transcript_content()
                .unwrap();
            row
        });
        let batch = crate::storage::transcript::TranscriptAppendBatch::owned_rows(archive).unwrap();
        fixture
            .store
            .commit_accounted_transcript_batch(&batch, 91)
            .unwrap();
        if typed_warm == Some(true) {
            let snapshot = transcript_store
                .conversation_replay_snapshot(&conversation, &[], |_| None)
                .unwrap();
            assert!(snapshot.replay.is_some());
            assert_eq!(
                snapshot.view.committed.len() as u64,
                rows - u64::from(extended)
            );
            prefix_bytes =
                std::fs::metadata(transcript_store.transcript_path(&conversation).unwrap())
                    .unwrap()
                    .len();
        }
        if let Some(row) = arrival {
            let suffix =
                crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row]).unwrap();
            fixture
                .store
                .commit_accounted_transcript_batch(&suffix, 92)
                .unwrap();
        }
        std::fs::metadata(transcript_store.transcript_path(&conversation).unwrap())
            .unwrap()
            .len()
    } else if rows > 0 {
        transcript_store.append_many(&seed).unwrap();
        service
            .agent_shell_store_mut()
            .restore_transcript_position(
                "%1",
                mez_agent::AgentTranscriptPosition::uncompacted(rows),
            )
            .unwrap();
        std::fs::metadata(transcript_store.transcript_path(&conversation).unwrap())
            .unwrap()
            .len()
    } else {
        0
    };
    let second_pane = service
        .split_pane_with_process(
            &primary,
            mez_mux::layout::SplitDirection::Vertical,
            Some("cat >/dev/null"),
        )
        .unwrap()
        .pane_id;
    service
        .agent_shell_store_mut()
        .enter_or_resume(second_pane.as_str())
        .unwrap();
    service
        .session_mut_for_tests()
        .select_pane(&primary, "%1")
        .unwrap();
    service.set_prompt_history_preparation_probe_for_tests(started.clone(), release.clone());
    let (handle, mut actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let workers = actor.retain_history_workers_for_tests();
    let decode_probe = typed_warm.map(|_| workers.observe_next_prompt_decode());
    let snapshots = snapshots.then(|| {
        crate::storage::snapshot::SnapshotRepository::new(transcript_root.join("snapshots"))
    });
    let control_request = async |input, connection| {
        match &snapshots {
            Some(snapshots) => {
                handle
                    .handle_control_input_for_connection_with_snapshots(
                        input,
                        4096,
                        connection,
                        snapshots.clone(),
                    )
                    .await
            }
            None => {
                handle
                    .handle_control_input_for_connection(input, 4096, connection)
                    .await
            }
        }
        .unwrap()
    };

    let scenario = async {
        super::super::actor_fixture::settle_startup_retention(&handle).await;
        let submitted_at = std::time::Instant::now();
        let (replay, acceptance_us) = if control {
            let frame = crate::control::encode_control_body(
                r#"{"jsonrpc":"2.0","id":"prompt","method":"agent/shell/command","params":{"idempotency_key":"prompt-once","input":"prepare the transcript history"}}"#,
            );
            let result = control_request(
                frame.clone(),
                crate::control::ControlConnectionState::trusted_existing_client(primary.clone()),
            )
            .await;
            let acceptance_us = submitted_at.elapsed().as_micros();
            let (body, _) = crate::control::decode_control_frame(&result.output, 4096).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                parsed["result"],
                serde_json::json!({
                    "pane_id": "%1", "input": "prepare the transcript history",
                    "kind": "mutated", "command": "prompt", "body": null, "turn": null,
                }),
                "{body}"
            );
            let replay = control_request(frame.clone(), result.connection).await;
            assert_eq!(replay.output, result.output);
            (Some((frame, replay)), acceptance_us)
        } else {
            handle
                .apply_attached_terminal_step_plan(
                    primary.clone(),
                    AttachedTerminalClientStepPlan {
                        actions: vec![TerminalClientLoopAction::ForwardToPane(
                            b"prepare the transcript history\r".to_vec(),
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
            (None, submitted_at.elapsed().as_micros())
        };
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("prompt history worker must reach its deterministic gate");
        assert!(
            handle
                .pending_agent_provider_tasks()
                .await
                .unwrap()
                .is_empty(),
            "provider work must wait for history commit"
        );
        assert!(
            handle
                .drain_agent_provider_dispatch_side_effects(2)
                .await
                .unwrap()
                .is_empty(),
            "held history must not transfer provider dispatch"
        );
        let preparation_view = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(100, 30).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            preparation_view
                .lines
                .iter()
                .any(|line| line.contains("preparing conversation history")),
            "{:?}",
            preparation_view.lines
        );
        // Observe an actual preparation frame without attributing the held
        // worker's later execution or the next render to this milestone.
        let preparation_frame_us = submitted_at.elapsed().as_micros();
        if let Some((frame, replay)) = replay.as_ref() {
            // A framed read and a duplicate mutation must both complete while
            // the original history worker is held, without admitting a turn.
            let list = crate::control::encode_control_body(
                r#"{"jsonrpc":"2.0","id":"held","method":"agent/task/list","params":{"target":{"pane_id":"%1"}}}"#,
            );
            let result = control_request(list, replay.connection.clone()).await;
            let (body, _) = crate::control::decode_control_frame(&result.output, 4096).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(parsed["result"]["tasks"], serde_json::json!([]), "{body}");
            let duplicate = control_request(frame.clone(), result.connection).await;
            assert_eq!(duplicate.output, replay.output);
            let busy = crate::control::encode_control_body(
                r#"{"jsonrpc":"2.0","id":"busy","method":"agent/shell/command","params":{"idempotency_key":"busy-once","input":"another prompt while preparing"}}"#,
            );
            let busy = control_request(busy, duplicate.connection).await;
            let (body, _) = crate::control::decode_control_frame(&busy.output, 4096).unwrap();
            assert!(
                body.contains("interactive command is already active"),
                "{body}"
            );
            // The database is shared, and the first write must not be overtaken
            // by a later command that takes the ordinary inline path.
            let help = crate::control::encode_control_body(
                r#"{"jsonrpc":"2.0","id":"help","method":"agent/shell/command","params":{"idempotency_key":"help-once","input":"/help"}}"#,
            );
            let help = control_request(help, busy.connection).await;
            let (body, _) = crate::control::decode_control_frame(&help.output, 65_536).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(parsed["result"]["command"], "help", "{body}");
            assert!(
                transcript_store
                    .prompt_history(&conversation)
                    .unwrap()
                    .is_empty(),
                "neither framed submission should write recall before the persistence worker runs"
            );
            let persistence = run_async_persistence_side_effect_service(
                &handle,
                AsyncRuntimeSideEffectServiceConfig {
                    max_polls: 64,
                    drain_limit: 64,
                    idle_interval: Duration::from_millis(1),
                },
                // The ordered writer can spend polls on earlier transcript
                // claims. Drain the queued work and check the durable order.
                |_, _| true,
            )
            .await
            .unwrap();
            assert_eq!(persistence.failed, 0);
            assert_eq!(
                transcript_store.prompt_history(&conversation).unwrap(),
                ["prepare the transcript history", "/help"],
                "readline recall order must match submission order"
            );
        }

        handle
            .execute_terminal_command(primary.clone(), format!("select-pane -t {second_pane}"))
            .await
            .unwrap();
        let draft = "sibling-draft-check";
        let before_input = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(100, 30).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!before_input.lines.iter().any(|line| line.contains(draft)));
        let other_pane = handle
            .apply_attached_terminal_step_plan(
                primary.clone(),
                AttachedTerminalClientStepPlan {
                    actions: vec![TerminalClientLoopAction::ForwardToPane(
                        draft.as_bytes().to_vec(),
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
        assert_eq!(other_pane.agent_prompt_inputs_applied, 1);

        let after_input = handle
            .render_client_view(
                ClientViewRole::Primary,
                Size::new(100, 30).unwrap(),
                TerminalClientLoopConfig::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            after_input.lines.iter().any(|line| line.contains(draft)),
            "{:?}",
            after_input.lines
        );
        assert!(
            handle
                .pending_agent_provider_tasks()
                .await
                .unwrap()
                .is_empty()
        );

        let phases = [
            AsyncRuntimeLatencyPhase::PromptHistoryWorker,
            AsyncRuntimeLatencyPhase::PromptHistoryApply,
        ];
        let held = handle.metrics().await.unwrap();
        for phase in phases {
            assert_eq!(held.phase_latency(phase).observations, 0, "{phase:?}");
        }
        for phase in [
            AsyncRuntimeLatencyPhase::PromptOverlayWorker,
            AsyncRuntimeLatencyPhase::PromptOverlayApply,
        ] {
            assert_eq!(held.phase_latency(phase).observations, 1, "{phase:?}");
        }

        let expected_completions = if change != HeldPromptChange::None {
            let (frame, original) = replay.as_ref().unwrap();
            handle
                .execute_terminal_command(primary.clone(), "select-pane -t %1".to_string())
                .await
                .unwrap();
            let connection = if change == HeldPromptChange::Config {
                let set = crate::control::encode_control_body(
                    r#"{"jsonrpc":"2.0","id":"set","method":"config/set","params":{"path":"history.lines","value":2048,"idempotency_key":"set-held-prompt-config"}}"#,
                );
                let mutation = control_request(set, original.connection.clone()).await;
                let (body, _) =
                    crate::control::decode_control_frame(&mutation.output, 4096).unwrap();
                let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(parsed["result"]["applied"], true, "{body}");
                mutation.connection
            } else if let HeldPromptChange::DiskOverlay { after, .. } = change {
                let (project, _, _) = trust_fixture.as_ref().unwrap();
                if let Some(lines) = after {
                    write_held_prompt_overlay(project, lines);
                } else {
                    std::fs::remove_file(project.join(".mezzanine/config.toml")).unwrap();
                }
                original.connection.clone()
            } else if change == HeldPromptChange::UnreadableOverlay {
                let (project, _, _) = trust_fixture.as_ref().unwrap();
                let path = project.join(".mezzanine/config.toml");
                // A lookup loop is a deterministic failure independent of UID.
                std::fs::remove_file(&path).unwrap();
                std::os::unix::fs::symlink("config.toml", &path).unwrap();
                original.connection.clone()
            } else if change == HeldPromptChange::RetargetAlias {
                let (project, _, _) = trust_fixture.as_ref().unwrap();
                let path = project.join(".mezzanine/config.toml");
                std::fs::remove_file(&path).unwrap();
                std::os::unix::fs::symlink("second.toml", &path).unwrap();
                original.connection.clone()
            } else if let Some((project, path, trusted)) = &trust_fixture {
                let mut revoked = trusted.clone();
                revoked
                    .decide(project.clone(), TrustDecision::Revoked, None)
                    .unwrap();
                // No actor request installs the new decision before the callback.
                revoked.save_to_file(path).unwrap();
                if let Some(context_fault_path) = &context_fault_path {
                    std::fs::write(context_fault_path, b"not a SQLite database").unwrap();
                }
                original.connection.clone()
            } else {
                let stop = crate::control::encode_control_body(
                    r#"{"jsonrpc":"2.0","id":"stop","method":"agent/shell/command","params":{"idempotency_key":"stop-once","input":"/stop"}}"#,
                );
                let stopped = control_request(stop, original.connection.clone()).await;
                let (body, _) =
                    crate::control::decode_control_frame(&stopped.output, 4096).unwrap();
                let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(parsed["result"]["command"], "stop", "{body}");
                assert!(body.contains("command_cancelled=true"), "{body}");
                let new = crate::control::encode_control_body(
                    r#"{"jsonrpc":"2.0","id":"new","method":"agent/shell/command","params":{"idempotency_key":"new-once","input":"/new"}}"#,
                );
                let rebound = control_request(new, stopped.connection).await;
                let (body, _) =
                    crate::control::decode_control_frame(&rebound.output, 4096).unwrap();
                let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(parsed["result"]["kind"], "mutated", "{body}");
                assert_eq!(parsed["result"]["command"], "new", "{body}");
                rebound.connection
            };

            release.notify_one();
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let metrics = handle.metrics().await.unwrap();
                    if metrics
                        .phase_latency(AsyncRuntimeLatencyPhase::PromptHistoryApply)
                        .observations
                        == 1
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the live actor must handle the original worker's late outcome");
            assert!(
                handle
                    .pending_agent_provider_tasks()
                    .await
                    .unwrap()
                    .is_empty()
            );
            let duplicate = control_request(frame.clone(), connection).await;
            assert_eq!(duplicate.output, original.output);
            let connection = if matches!(
                change,
                HeldPromptChange::TrustRevocation | HeldPromptChange::TrustAndContextFailure
            ) {
                if let Some(context_fault_path) = &context_fault_path {
                    std::fs::remove_file(context_fault_path).unwrap();
                }
                let (project, _, _) = trust_fixture.as_ref().unwrap();
                let restore = crate::control::encode_control_body(
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": "restore-trust",
                        "method": "project/trust/decide",
                        "params": {
                            "project_root": project,
                            "decision": "trust",
                            "idempotency_key": "restore-held-prompt-trust",
                        },
                    })
                    .to_string(),
                );
                let restored = control_request(restore, duplicate.connection).await;
                let (body, _) =
                    crate::control::decode_control_frame(&restored.output, 4096).unwrap();
                let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert!(parsed.get("error").is_none(), "{body}");
                assert!(body.contains(r#""state":"trusted""#), "{body}");
                restored.connection
            } else {
                if change == HeldPromptChange::UnreadableOverlay {
                    let (project, _, _) = trust_fixture.as_ref().unwrap();
                    std::fs::remove_file(project.join(".mezzanine/config.toml")).unwrap();
                    write_held_prompt_overlay(project, 700);
                }
                duplicate.connection
            };
            let replacement = crate::control::encode_control_body(
                r#"{"jsonrpc":"2.0","id":"replacement","method":"agent/shell/command","params":{"idempotency_key":"replacement-once","input":"prepare replacement history"}}"#,
            );
            let accepted = control_request(replacement, connection).await;
            let (body, _) = crate::control::decode_control_frame(&accepted.output, 4096).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(parsed["result"]["command"], "prompt", "{body}");
            assert!(parsed["result"]["turn"].is_null(), "{body}");
            tokio::time::timeout(Duration::from_secs(2), started.notified())
                .await
                .expect("the replacement prompt must have its own history worker");
            assert!(
                handle
                    .pending_agent_provider_tasks()
                    .await
                    .unwrap()
                    .is_empty()
            );
            2
        } else {
            1
        };
        let released_at = std::time::Instant::now();
        release.notify_one();
        let offer = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let mut offers = handle.pending_agent_provider_tasks().await.unwrap();
                if !offers.is_empty() {
                    assert_eq!(offers.len(), 1);
                    break offers.pop().unwrap();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("released history worker must commit before shutdown");
        assert_eq!(offer.pane_id, "%1");
        let agent_id = AgentId::opaque(offer.agent_id.clone()).unwrap();
        let dispatch = RuntimeSideEffect::DispatchAgentProvider {
            agent_id: agent_id.clone(),
            turn_id: offer.turn_id.clone(),
        };
        assert_eq!(
            handle
                .drain_agent_provider_dispatch_side_effects(2)
                .await
                .unwrap(),
            vec![dispatch],
            "the adopted prompt transfers exactly one dispatch to the provider route"
        );
        let release_to_dispatch_us = released_at.elapsed().as_micros();
        if let Some((frame, replay)) = replay {
            let again = control_request(frame, replay.connection).await;
            assert_eq!(again.output, replay.output);
            assert_eq!(
                handle.pending_agent_provider_tasks().await.unwrap(),
                vec![offer.clone()]
            );
            assert!(
                handle
                    .drain_agent_provider_dispatch_side_effects(2)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        let applied = handle.metrics().await.unwrap();
        for phase in phases.into_iter().chain([
            AsyncRuntimeLatencyPhase::PromptOverlayWorker,
            AsyncRuntimeLatencyPhase::PromptOverlayApply,
        ]) {
            assert_eq!(
                applied.phase_latency(phase).observations,
                expected_completions,
                "{phase:?}"
            );
        }
        if let Some((warm, probe)) = typed_warm.zip(decode_probe) {
            let (decoded_rows, decoded_bytes) = probe.await.unwrap();
            assert_eq!(decoded_rows, if warm { u64::from(extended) } else { rows });
            assert_eq!(decoded_bytes, archive_bytes - prefix_bytes - decoded_rows);
            eprintln!(
                "FRAMED_TYPED_DECODE warm={warm} phase={phase:?} rows={rows} decoded_rows={decoded_rows} decoded_bytes={decoded_bytes}"
            );
        }
        if rows > 0 {
            eprintln!(
                "FRAMED_PROMPT typed_warm={typed_warm:?} rows={rows} archive_bytes={archive_bytes} acceptance_us={acceptance_us} preparation_frame_us={preparation_frame_us} release_to_dispatch_us={release_to_dispatch_us} worker_ms={} apply_ms={}",
                applied
                    .phase_latency(AsyncRuntimeLatencyPhase::PromptHistoryWorker)
                    .sum,
                applied
                    .phase_latency(AsyncRuntimeLatencyPhase::PromptHistoryApply)
                    .sum,
            );
        }
        if let Some(fixture) = &typed {
            let claim = handle
                .claim_configured_agent_provider_task(agent_id.clone(), offer.turn_id.clone())
                .await
                .unwrap()
                .expect("the original admitted prompt must reach provider claim");
            assert_eq!(claim.turn.turn_id, offer.turn_id);
            assert_eq!(claim.turn.conversation_id, conversation);
            let context = claim.context.durable();
            assert!(context.execution_group_is_pending(&fixture.group));
            assert_eq!(
                context
                    .blocks()
                    .iter()
                    .filter(|block| block.content == "one new authored arrival")
                    .count(),
                usize::from(extended)
            );
            assert_eq!(
                context
                    .blocks()
                    .iter()
                    .filter(|block| block.content == "prepare the transcript history")
                    .count(),
                1
            );
            assert!(context.blocks().iter().all(|block| {
                !block.content.starts_with("audit only ")
                    && !block.content.contains("MUST_NOT_REENTER")
            }));
            assert!(
                handle
                    .claim_configured_agent_provider_task(agent_id, offer.turn_id)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    };

    let client = async {
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            std::panic::AssertUnwindSafe(scenario).catch_unwind(),
        )
        .await;
        release.notify_waiters();
        release.notify_one();
        (outcome, handle.shutdown().await)
    };
    // Keep the large futures and actor exit out of the inline join state.
    let actor_run = Box::pin(actor.run());
    let ((outcome, shutdown), mut exit) =
        tokio::join!(Box::pin(client), async { Box::new(actor_run.await) });
    let retirement = exit.service.terminate_all_pane_processes();
    let joined = tokio::time::timeout(Duration::from_secs(5), workers.join())
        .await
        .expect("retire the original history workers before removing their store");
    std::fs::remove_dir_all(&transcript_root).unwrap();
    assert!(!transcript_root.exists());
    retirement.unwrap();
    shutdown.unwrap();
    if let Err(panic) = outcome.expect("prompt history scenario timed out") {
        std::panic::resume_unwind(panic);
    }
    let replaced = change != HeldPromptChange::None;
    // Each submission reaches the overlay and history workers before the
    // history gate. Join both even when the original claim was cancelled.
    assert_eq!(joined.unwrap(), if replaced { 4 } else { 2 });
    if change == HeldPromptChange::TrustAndContextFailure {
        assert!(
            exit.service
                .event_log()
                .unwrap()
                .replay_for(&crate::protocol::event::EventAudience::AllPrimaries)
                .iter()
                .any(|event| event.payload.contains("external_project_trust_refresh"))
        );
    }
    let turns = exit.service.agent_turn_ledger().turns();
    assert_eq!(turns.len(), 1);
    let turn = &turns[0];
    let bound = &exit
        .service
        .agent_shell_store()
        .get("%1")
        .unwrap()
        .session_id;
    assert_eq!(
        bound != &conversation,
        change == HeldPromptChange::StopAndRebind
    );
    assert_eq!(&turn.conversation_id, bound);
    let contexts = exit.service.agent_turn_contexts();
    if let Some(fixture) = &typed {
        let saved = fixture.source.context().chronology();
        let context = &contexts[&turn.turn_id];
        let chronology = context.chronology();
        assert!(chronology.len() > saved.len());
        for (old, current) in saved.iter().zip(chronology) {
            if old.sequence() == fixture.instruction {
                // New-task admission retires the previous instruction without
                // changing its event identity or bytes.
                assert_eq!(current.sequence(), old.sequence());
                assert_eq!(current.record(), old.record());
                assert_eq!(current.block(), old.block());
                assert_eq!(
                    current.retention(),
                    mez_agent::ContextRetention::Summarizable
                );
            } else {
                assert_eq!(current, old);
            }
        }
        assert!(context.execution_group_is_pending(&fixture.group));
        assert!(chronology[saved.len()..].iter().all(|event| {
            let content = &event.block().content;
            !content.starts_with("audit only ") && !content.contains("MUST_NOT_REENTER")
        }));
    } else if rows > 0 {
        let chronology = contexts[&turn.turn_id].chronology();
        assert!(chronology.len() > seed.len());
        assert!(chronology.iter().zip(&seed).all(|(event, row)| {
            event.block().source == mez_agent::ContextSourceKind::TranscriptUser
                && event.block().content == row.content
        }));
        assert_eq!(
            chronology
                .iter()
                .filter(|event| event.block().source == mez_agent::ContextSourceKind::TranscriptUser)
                .count(),
            seed.len(),
            "the measured adoption must not duplicate legacy user rows"
        );
    }
    assert_eq!(
        contexts
            .values()
            .flat_map(|context| context.chronology())
            .filter(|event| { event.block().content == "prepare the transcript history" })
            .count(),
        usize::from(!replaced),
        "only a current original prompt may enter canonical context"
    );
    if replaced {
        assert_eq!(
            contexts
                .get(&turn.turn_id)
                .expect("the replacement turn must have canonical context")
                .chronology()
                .iter()
                .filter(|event| event.block().content == "prepare replacement history")
                .count(),
            1,
            "only the replacement prompt may be admitted after invalidation"
        );
    }
}

/// Verifies that an idle provider service performs a bounded actor-state probe
/// even when no notification arrives. This protects prompt submission on slow
/// systems from a missed side-effect notification permit: ordinary prompt work
/// still wakes the service immediately, while the bounded probe keeps queued
/// turns from staying stranded forever.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn async_agent_provider_service_uses_bounded_idle_probe() {
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(test_service())
        .build()
        .unwrap();

    let client = async {
        let config = AsyncAgentProviderServiceConfig::new(1)
            .unwrap()
            .with_idle_interval(Duration::from_millis(10))
            .unwrap();
        let report = tokio::time::timeout(
            Duration::from_millis(50),
            run_async_agent_provider_service(&handle, config, |polls, _| polls >= 2),
        )
        .await
        .unwrap()
        .unwrap();
        let _ = handle.shutdown().await.unwrap();
        report
    };

    let (report, exit) = tokio::join!(client, actor.run());
    assert_eq!(report.polls, 2);
    assert_eq!(report.idle_polls, 2);
    assert_eq!(report.executions, 0);
    assert!(exit.commands_processed >= 1);
}

/// Verifies provider monitors treat actor closure during shutdown as ordinary
/// cancellation while preserving unexpected liveness failures from a running
/// actor. The lifecycle watch is the authoritative distinction between those
/// outcomes even when its final value remains `Running` after sender closure.
#[test]
fn async_agent_provider_monitor_classifies_actor_closure_by_lifecycle() {
    let (closed_tx, closed_lifecycle) = tokio::sync::watch::channel(RuntimeLifecycleState::Running);
    drop(closed_tx);
    let closed_result = crate::host::async_runtime::client::classify_provider_monitor_liveness(
        Err(MezError::invalid_state(
            "async runtime session actor is closed",
        )),
        &closed_lifecycle,
    )
    .unwrap();
    assert!(!closed_result);

    let (terminal_tx, terminal_lifecycle) =
        tokio::sync::watch::channel(RuntimeLifecycleState::Running);
    terminal_tx.send(RuntimeLifecycleState::Stopping).unwrap();
    let terminal_result = crate::host::async_runtime::client::classify_provider_monitor_liveness(
        Err(MezError::invalid_state(
            "async runtime session actor reply was dropped",
        )),
        &terminal_lifecycle,
    )
    .unwrap();
    assert!(!terminal_result);

    let (_running_tx, running_lifecycle) =
        tokio::sync::watch::channel(RuntimeLifecycleState::Running);
    let error = crate::host::async_runtime::client::classify_provider_monitor_liveness(
        Err(MezError::invalid_state("unexpected liveness failure")),
        &running_lifecycle,
    )
    .unwrap_err();
    assert_eq!(error.message(), "unexpected liveness failure");
}

/// Verifies that the provider service delegates provider-poll timer ownership
/// to the actor instead of retaining a local duplicate guard. With pending
/// provider work and no timer worker draining the queue, multiple idle provider
/// polls should leave exactly one scheduled provider-poll timer side effect.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn async_agent_provider_service_uses_actor_owned_provider_poll_guard() {
    let idle_interval = Duration::from_millis(25);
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
    assert_eq!(service.pending_agent_provider_tasks().len(), 1);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let service_handle = handle.clone();
    let service = async move {
        run_async_agent_provider_service(
            &service_handle,
            AsyncAgentProviderServiceConfig::new(1)
                .unwrap()
                .with_idle_interval(idle_interval)
                .unwrap(),
            |polls, _| polls >= 2,
        )
        .await
        .unwrap()
    };
    let clock = async {
        tokio::task::yield_now().await;
        tokio::time::advance(idle_interval).await;
        tokio::task::yield_now().await;
        tokio::time::advance(idle_interval).await;
    };
    let client = async {
        let (report, ()) = tokio::join!(service, clock);
        assert_eq!(report.polls, 2);
        assert_eq!(report.idle_polls, 2);
        assert_eq!(report.executions, 0);

        let timers = handle.drain_timer_side_effects(8).await.unwrap();
        assert_eq!(timers.len(), 1);
        let RuntimeSideEffect::ScheduleTimer { key, delay_ms } = &timers[0] else {
            panic!("expected provider poll timer side effect, got {timers:?}");
        };
        assert_eq!(key.kind, RuntimeTimerKind::ProviderPoll);
        assert_eq!(key.owner_id, "agent-provider");
        assert_eq!(*delay_ms, idle_interval.as_millis() as u64);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut exit) = tokio::join!(client, actor.run());
    assert!(exit.metrics.runtime_side_effects_queued >= 1);
    assert!(exit.metrics.runtime_side_effects_drained >= 1);
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Builds one provider completion containing a single native shell action.
///
/// The returned execution is final so worker settlement closes the turn
/// without scheduling an unrelated configured-provider continuation.
fn native_shell_provider_execution(
    task: &crate::runtime::RuntimeAgentProviderTask,
    command: String,
) -> mez_agent::AgentTurnExecution {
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
        id: "shell-1".to_string(),

        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "Run a bounded native command".to_string(),
            command,
            interactive: false,
            stateful: false,
            timeout_ms: Some(5_000),
        },
    };
    let response_batch = mez_agent::MaapBatch {
        rationale: "test native worker liveness".to_string(),

        actions: vec![action.clone()],
    };
    mez_agent::AgentTurnExecution {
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
                mez_agent::AgentCapability::Shell,
            ),
            messages: vec![mez_agent::ModelMessage {
                role: mez_agent::ModelMessageRole::User,
                source: mez_agent::ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                content: "exercise native worker liveness".to_string(),
            }]
            .into(),
        },
        response: mez_agent::ModelResponse {
            provider: task.model_profile.provider.clone(),
            model: task.model_profile.model.clone(),
            raw_text: "native shell worker response".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(response_batch),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![mez_agent::ActionResult::running(
            &turn,
            &action,
            vec!["shell command accepted for native execution".to_string()],
            Some(r#"{"state":"pending_dispatch"}"#.to_string()),
        )],
        final_turn: true,
        terminal_state: mez_agent::AgentTurnState::Running,
    }
}

/// Verifies a running native command does not block unrelated actor requests.
///
/// The command writes a start sentinel before sleeping. Once that sentinel is
/// visible, a lifecycle request must complete well before the child exits.
/// Inline native execution in the serialized actor makes this assertion time
/// out, while external blocking-worker execution keeps the actor responsive.
///
/// The debug-build actor chain needs more stack than the default libtest
/// thread provides (it aborts at about 2 MiB), so the body runs on a
/// dedicated 32 MiB thread instead of the harness thread. This keeps the
/// regression active in ordinary `cargo test` runs on every platform.
#[test]
fn async_native_shell_worker_keeps_runtime_actor_responsive() {
    std::thread::Builder::new()
        .name("native-worker-liveness".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread runtime should build");
            runtime.block_on(async_native_shell_worker_keeps_runtime_actor_responsive_body());
        })
        .expect("32 MiB native-worker-liveness thread should spawn")
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
}

/// The async body of the native-worker liveness regression. See
/// `async_native_shell_worker_keeps_runtime_actor_responsive` for the
/// contract this protects and why it runs on a dedicated large-stack thread.
async fn async_native_shell_worker_keeps_runtime_actor_responsive_body() {
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "native-worker-liveness".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[permissions]\nsandbox = \"policy-only\"\n".to_string(),
        }])
        .unwrap();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service.set_agent_native_shell_mode_for_tests("%1");
    service.set_pane_readiness("%1", mez_agent::PaneReadinessState::InteractiveBlocked);
    service.permission_policy_mut().set_approval_bypass(true);
    let start = service
        .execute_agent_shell_command(&primary, "exercise native worker liveness")
        .unwrap();
    assert!(start.contains(r#""state":"running""#), "{start}");
    let task = service
        .pending_agent_provider_tasks()
        .into_iter()
        .find(|task| task.turn_id == "turn-1")
        .expect("agent prompt should queue turn-1 provider task");
    let sentinel = std::env::temp_dir().join(format!(
        "mez-native-actor-liveness-{}-{}",
        std::process::id(),
        crate::runtime::current_unix_millis()
    ));
    let release = sentinel.with_extension("release");
    let command = format!(
        "printf started > '{}'; while [ ! -e '{}' ]; do sleep 0.01; done; printf finished",
        sentinel.display(),
        release.display()
    );
    let execution = native_shell_provider_execution(&task, command);
    let turn = service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == task.turn_id)
        .cloned()
        .expect("native worker turn should remain in the ledger");
    service.remove_pending_agent_provider_task(&task.turn_id);
    let execution = service
        .apply_agent_provider_execution(
            &turn,
            &task.model_profile,
            &task.model_profile.provider,
            execution,
        )
        .unwrap();
    assert_eq!(execution.terminal_state, mez_agent::AgentTurnState::Running);
    let (native_turn_id, native_action_id) = service
        .pending_native_shell_actions()
        .into_iter()
        .next()
        .expect("provider execution should queue native shell work");
    let turn_id = task.turn_id.clone();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let stop = StdArc::new(AtomicBool::new(false));
    let provider_handle = handle.clone();
    let provider_stop = StdArc::clone(&stop);
    let provider = async move {
        run_async_agent_provider_service(
            &provider_handle,
            AsyncAgentProviderServiceConfig::new(1)
                .unwrap()
                .with_idle_interval(Duration::from_millis(5))
                .unwrap(),
            move |_, state| {
                provider_stop.load(Ordering::SeqCst)
                    || matches!(state, RuntimeLifecycleState::Stopping)
            },
        )
        .await
        .unwrap()
    };
    let submit_handle = handle.clone();
    let submit = async move {
        let queued = submit_handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::DispatchNativeShellAction {
                turn_id: native_turn_id,
                action_id: native_action_id,
            }])
            .await
            .unwrap();
        assert_eq!(queued, 1);
    };
    let probe_handle = handle.clone();
    let sentinel_for_probe = sentinel.clone();
    let release_for_probe = release.clone();
    let probe = async move {
        for _ in 0..200 {
            if sentinel_for_probe.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            sentinel_for_probe.exists(),
            "native child did not publish its start sentinel"
        );
        let state =
            tokio::time::timeout(Duration::from_millis(200), probe_handle.lifecycle_state())
                .await
                .expect("runtime actor was blocked by native shell execution")
                .unwrap();
        assert_eq!(state, RuntimeLifecycleState::Running);
        std::fs::write(&release_for_probe, b"release").unwrap();
        for _ in 0..400 {
            if !probe_handle.agent_turn_is_running(&turn_id).await.unwrap() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("native shell worker did not settle its turn");
    };
    let client_work = async {
        let ((), ()) = tokio::join!(submit, probe);
        stop.store(true, Ordering::SeqCst);
    };
    // Keep the provider future out of the nested cooperative joins.
    let provider = Box::pin(provider);
    let client = async {
        let ((), report) = tokio::join!(client_work, provider);
        assert_eq!(report.executions, 0);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let client = Box::pin(client);
    let actor = Box::pin(async move { Box::new(actor.run().await) });
    let ((), mut exit) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(client, actor)
    })
    .await
    .expect("native worker liveness regression should remain bounded");
    assert!(!exit.service.agent_turn_is_running("turn-1"));
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_file(sentinel);
    let _ = std::fs::remove_file(release);
}

/// Verifies that a provider-completed shell action whose pane cannot accept
/// shell input fails the agent turn instead of failing the async runtime actor
/// request. This reproduces the daemon-exit class where the model's first shell
/// command reaches runtime dispatch before a pane process is available.
#[tokio::test(flavor = "current_thread")]
async fn async_provider_completed_shell_dispatch_error_fails_turn_without_exiting_runtime() {
    let mut service = test_service();
    let primary = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 10)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .set_log_level("%1", mez_agent::AgentLogLevel::Trace)
        .unwrap();
    service.permission_policy_mut().set_approval_bypass(true);
    let start = service
        .execute_agent_shell_command(&primary, "list files")
        .unwrap();
    assert!(start.contains(r#""state":"running""#), "{start}");
    let task = service
        .pending_agent_provider_tasks()
        .into_iter()
        .find(|task| task.turn_id == "turn-1")
        .expect("agent prompt should queue turn-1 provider task");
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
        id: "shell-1".to_string(),

        payload: mez_agent::AgentActionPayload::ShellCommand {
            summary: "List files in the current directory".to_string(),
            command: "ls".to_string(),
            interactive: false,
            stateful: false,
            timeout_ms: Some(60_000),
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
                mez_agent::AgentCapability::Shell,
            ),
            messages: vec![mez_agent::ModelMessage {
                role: mez_agent::ModelMessageRole::User,
                source: mez_agent::ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                content: "list files".to_string(),
            }]
            .into(),
        },
        response: mez_agent::ModelResponse {
            provider: task.model_profile.provider.clone(),
            model: task.model_profile.model.clone(),
            raw_text: "shell command response".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(response_batch),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![mez_agent::ActionResult::running(
            &turn,
            &action,
            vec!["shell command accepted for pane execution".to_string()],
            Some(r#"{"state":"pending_dispatch"}"#.to_string()),
        )],
        final_turn: false,
        terminal_state: mez_agent::AgentTurnState::Running,
    };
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
    let client = async move {
        let mut provider_batch = RuntimeEventBatch::new();
        provider_batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
            agent_id: AgentId::opaque(task.agent_id).unwrap(),
            turn_id: task.turn_id.clone(),
            claim_generation: 1,
            execution: Box::new(execution),
        }));
        let report = handle.submit_runtime_events(provider_batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(
            handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), actor_exit) = tokio::join!(client, actor.run());
    assert_eq!(
        actor_exit.service.lifecycle_state(),
        RuntimeLifecycleState::Running
    );
    assert!(actor_exit.service.pending_agent_provider_tasks().is_empty());
    assert!(!actor_exit.service.agent_turn_is_running("turn-1"));
    assert_eq!(
        actor_exit
            .service
            .agent_shell_store()
            .get("%1")
            .and_then(|session| session.running_turn_id.as_deref()),
        None
    );
    let pane_text = actor_exit
        .service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(
        pane_text.contains("│ thinking: test action batch rationale"),
        "{pane_text}"
    );
    assert!(
        pane_text.contains("shell command failed before execution"),
        "{pane_text}"
    );
    assert!(pane_text.contains("pane process not found"), "{pane_text}");
}

/// Verifies malformed provider-completion action state fails only the affected
/// agent turn instead of failing the async runtime actor request.
///
/// Provider completions arrive after the provider claim has already been
/// cleared. If applying the completion discovers an impossible internal action
/// state, such as a running network result whose action is missing from the
/// returned batch, the runtime must settle the turn as failed and keep the
/// daemon usable for other panes.
#[tokio::test(flavor = "current_thread")]
async fn async_provider_completion_application_error_fails_turn_without_exiting_runtime() {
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
        .execute_agent_shell_command(&primary, "research patch behavior")
        .unwrap();
    assert!(start.contains(r#""state":"running""#), "{start}");
    let task = service
        .pending_agent_provider_tasks()
        .into_iter()
        .find(|task| task.turn_id == "turn-1")
        .expect("agent prompt should queue turn-1 provider task");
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
    let batch_action = mez_agent::AgentAction {
        id: "fetch-listed".to_string(),

        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.com/listed".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let missing_action = mez_agent::AgentAction {
        id: "fetch-missing-result".to_string(),

        payload: mez_agent::AgentActionPayload::FetchUrl {
            url: "https://example.com/missing".to_string(),
            format: None,
            max_bytes: None,
        },
    };
    let response_batch = mez_agent::MaapBatch {
        rationale: "test action batch rationale".to_string(),

        actions: vec![batch_action],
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
                mez_agent::AgentCapability::NetworkFetch,
            ),
            messages: vec![mez_agent::ModelMessage {
                role: mez_agent::ModelMessageRole::User,
                source: mez_agent::ContextSourceKind::UserInstruction,
                placement: mez_agent::ContextPlacement::ConversationAppend,
                content: "research patch behavior".to_string(),
            }]
            .into(),
        },
        response: mez_agent::ModelResponse {
            provider: task.model_profile.provider.clone(),
            model: task.model_profile.model.clone(),
            raw_text: "network completion response".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(response_batch),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: Default::default(),
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: vec![mez_agent::ActionResult::running(
            &turn,
            &missing_action,
            vec!["network action accepted".to_string()],
            Some(r#"{"state":"pending_network"}"#.to_string()),
        )],
        final_turn: false,
        terminal_state: mez_agent::AgentTurnState::Running,
    };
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
    let client = async move {
        let mut provider_batch = RuntimeEventBatch::new();
        provider_batch.push(RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
            agent_id: AgentId::opaque(task.agent_id).unwrap(),
            turn_id: task.turn_id.clone(),
            claim_generation: 1,
            execution: Box::new(execution),
        }));
        let report = handle.submit_runtime_events(provider_batch).await.unwrap();
        assert_eq!(report.accepted, 1);
        assert_eq!(report.applied, 1);
        assert_eq!(
            handle.lifecycle_state().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
    };

    let ((), mut actor_exit) = tokio::join!(client, actor.run());
    assert_eq!(
        actor_exit.service.lifecycle_state(),
        RuntimeLifecycleState::Running
    );
    assert!(actor_exit.service.pending_agent_provider_tasks().is_empty());
    assert!(!actor_exit.service.agent_turn_is_running("turn-1"));
    assert_eq!(
        actor_exit
            .service
            .agent_shell_store()
            .get("%1")
            .and_then(|session| session.running_turn_id.as_deref()),
        None
    );
    let pane_text = actor_exit
        .service
        .pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(pane_text.contains("Failed after"), "{pane_text}");
    actor_exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that configured provider task failures stay scoped to the pending
/// agent turn when the async provider service polls the runtime queue. This
/// protects the interactive prompt UX from crashing the daemon when the default
/// provider cannot run, such as a fresh OpenAI setup with no attached auth
/// store.
#[tokio::test(flavor = "current_thread")]
async fn async_agent_provider_service_keeps_running_after_prompt_provider_failure() {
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
    assert_eq!(service.pending_agent_provider_tasks().len(), 1);
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let service_handle = handle.clone();
    let timer_handle = handle.clone();
    let shutdown_handle = handle.clone();
    let service = async move {
        run_async_agent_provider_service(
            &service_handle,
            AsyncAgentProviderServiceConfig::new(1).unwrap(),
            |polls, _| polls >= 4,
        )
        .await
        .unwrap()
    };
    let timer = async move {
        run_async_runtime_timer_side_effect_service(
            &timer_handle,
            AsyncRuntimeSideEffectServiceConfig {
                max_polls: 8,
                drain_limit: 8,
                idle_interval: Duration::from_millis(1),
            },
            0,
            |polls, _| polls >= 8,
        )
        .await
        .unwrap()
    };
    let client = async move {
        let (report, timer_report) = tokio::join!(service, timer);
        let _ = shutdown_handle.shutdown().await.unwrap();
        (report, timer_report)
    };

    let ((report, timer_report), mut exit) = tokio::join!(client, actor.run());

    assert!(report.polls >= 2, "{report:?}");
    assert!(report.idle_polls >= 1, "{report:?}");
    assert_eq!(report.executions, 0);
    assert!(timer_report.fired >= 1, "{timer_report:?}");
    assert!(exit.service.pending_agent_provider_tasks().is_empty());
    assert_eq!(
        exit.service
            .agent_shell_store()
            .get("%1")
            .and_then(|session| session.running_turn_id.as_deref()),
        None
    );
    assert!(exit.commands_processed >= 4);
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that the async provider service wakes from runtime notifications
/// when a prompt queues provider work after an initially idle poll. This ties
/// agent prompt latency to notification delivery once the actor observes a user
/// prompt.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn async_agent_provider_service_wakes_when_prompt_queues_work() {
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
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();

    let provider_handle = handle.clone();
    let provider = async move {
        run_async_agent_provider_service(
            &provider_handle,
            AsyncAgentProviderServiceConfig::new(1).unwrap(),
            |polls, _| polls >= 2,
        )
        .await
        .unwrap()
    };
    let (prompt_done_tx, prompt_done_rx) = tokio::sync::oneshot::channel();
    let prompt_handle = handle.clone();
    let prompt = async move {
        tokio::task::yield_now().await;
        let start = prompt_handle
            .execute_agent_shell_command(primary, "summarize the pane".to_string())
            .await
            .unwrap();
        assert!(start.contains(r#""state":"running""#), "{start}");
        let _ = prompt_done_tx.send(());
    };
    let watchdog = async move {
        let _ = prompt_done_rx.await;
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        panic!("provider service did not process prompt work after actor notification");
    };
    let provider_or_watchdog = async move {
        tokio::select! {
            report = provider => report,
            _ = watchdog => unreachable!("provider wakeup watchdog panicked"),
        }
    };
    let client = async {
        let (report, ()) = tokio::join!(provider_or_watchdog, prompt);
        assert!(report.polls >= 2, "{report:?}");
        assert!(report.idle_polls >= 1, "{report:?}");
        assert_eq!(report.executions, 0);
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        report
    };

    let (report, mut exit) = tokio::join!(client, actor.run());
    assert_eq!(report.terminal_state, RuntimeLifecycleState::Running);
    assert!(exit.service.pending_agent_provider_tasks().is_empty());
    assert_eq!(
        exit.service
            .agent_shell_store()
            .get("%1")
            .and_then(|session| session.running_turn_id.as_deref()),
        None
    );
    exit.service.terminate_all_pane_processes().unwrap();
}

/// Verifies that one slow provider request does not block another pane's
/// provider request from being claimed and executed.
///
/// The mock provider intentionally withholds the slow response until it has
/// observed the fast request. A serialized provider service would wait forever
/// on the first request and the test timeout would fail before the second pane
/// could reach the server.
#[tokio::test(flavor = "current_thread")]
async fn async_agent_provider_service_does_not_serialize_provider_requests_across_panes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fast_request_seen = StdArc::new(AtomicBool::new(false));
    let fast_request_notify = StdArc::new(tokio::sync::Notify::new());
    let request_count = StdArc::new(AtomicUsize::new(0));
    let server_seen = request_count.clone();
    let server_fast_seen = fast_request_seen.clone();
    let server_notify = fast_request_notify.clone();
    let server = tokio::spawn(async move {
        let mut handlers = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request_count = server_seen.clone();
            let fast_request_seen = server_fast_seen.clone();
            let fast_request_notify = server_notify.clone();
            handlers.push(tokio::spawn(async move {
                let request = async_provider_concurrency_read_http_request(&mut stream).await;
                request_count.fetch_add(1, Ordering::SeqCst);
                if request.contains("fast-unblocked-provider") {
                    fast_request_seen.store(true, Ordering::SeqCst);
                    fast_request_notify.notify_waiters();
                    async_provider_concurrency_write_chat_response(
                        &mut stream,
                        "fast pane completed",
                    )
                    .await;
                } else if request.contains("slow-gated-provider") {
                    while !fast_request_seen.load(Ordering::SeqCst) {
                        fast_request_notify.notified().await;
                    }
                    async_provider_concurrency_write_chat_response(
                        &mut stream,
                        "slow pane completed",
                    )
                    .await;
                } else {
                    panic!("unexpected provider request: {request}");
                }
            }));
        }
        for handler in handlers {
            handler.await.unwrap();
        }
    });

    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: format!(
                "[agents]\n\
                 default_provider = \"local-chat\"\n\
                 default_model_profile = \"default\"\n\
                 max_concurrent_agents = 4\n\
                 \n\
                 [providers.local-chat]\n\
                 kind = \"openai-compatible\"\n\
                 base_url = \"http://{address}/v1\"\n\
                 models = [\"local-chat-model\"]\n\
                 default_model = \"local-chat-model\"\n\
                 \n\
                 [providers.local-chat.options]\n\
                 maap_output = \"structured_json\"\n\
                 structured_output = \"json_schema\"\n\
                 \n\
                 [model_profiles.default]\n\
                 provider = \"local-chat\"\n\
                 model = \"local-chat-model\"\n"
            ),
        }])
        .unwrap();
    let auth_root = std::env::temp_dir().join(format!(
        "mez-async-provider-concurrency-auth-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&auth_root);
    service.set_auth_store(crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&auth_root),
    ));
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 10)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "slow-gated-provider")
        .unwrap();
    let second_pane = service
        .split_pane_with_process(
            &primary,
            mez_mux::layout::SplitDirection::Vertical,
            Some("cat >/dev/null"),
        )
        .unwrap()
        .pane_id;
    service
        .agent_shell_store_mut()
        .enter_or_resume(second_pane.as_str())
        .unwrap();
    service
        .execute_agent_shell_command(&primary, "fast-unblocked-provider")
        .unwrap();
    assert_eq!(service.pending_agent_provider_tasks().len(), 2);

    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let provider_handle = handle.clone();
    let client = async move {
        let pending = provider_handle
            .pending_agent_provider_tasks()
            .await
            .unwrap();
        assert_eq!(pending.len(), 2);
        let side_effects = pending
            .into_iter()
            .map(|task| RuntimeSideEffect::DispatchAgentProvider {
                agent_id: AgentId::opaque(task.agent_id).unwrap(),
                turn_id: task.turn_id,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            provider_handle
                .queue_runtime_side_effects(side_effects)
                .await
                .unwrap(),
            2
        );
        let report = tokio::time::timeout(
            Duration::from_secs(2),
            run_async_agent_provider_service(
                &provider_handle,
                AsyncAgentProviderServiceConfig::new(1)
                    .unwrap()
                    .with_idle_interval(Duration::from_millis(5))
                    .unwrap(),
                |polls, _| polls >= 8,
            ),
        )
        .await
        .expect("provider service should not block behind the slow request")
        .unwrap();
        assert_eq!(report.executions, 2, "{report:?}");
        assert_eq!(
            handle.shutdown().await.unwrap(),
            RuntimeLifecycleState::Running
        );
        report
    };

    let (report, mut exit) = tokio::join!(client, actor.run());
    assert_eq!(request_count.load(Ordering::SeqCst), 2);
    assert!(fast_request_seen.load(Ordering::SeqCst));
    assert!(exit.service.pending_agent_provider_tasks().is_empty());
    assert_eq!(exit.service.agent_scheduler().snapshot().running, 0);
    assert_eq!(report.executions, 2);
    exit.service.terminate_all_pane_processes().unwrap();
    tokio::time::timeout(Duration::from_secs(1), server)
        .await
        .unwrap()
        .unwrap();
    let _ = std::fs::remove_dir_all(auth_root);
}

/// Test-owned executable that implements Bubblewrap's probe and status
/// protocols without claiming to provide filesystem or namespace confinement.
///
/// The deterministic lifecycle regression uses this fixture so routing,
/// transaction settlement, and provider redispatch remain covered on hosts
/// where user namespaces are unavailable. Real confinement is covered by a
/// separate explicit host acceptance test below.
#[cfg(unix)]
struct BubblewrapProtocolFixture {
    root: PathBuf,
    executable: PathBuf,
}

#[cfg(unix)]
impl BubblewrapProtocolFixture {
    /// Creates an executable that accepts the production Bubblewrap argv,
    /// runs the materialized command file, and emits trusted status documents.
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "mez-routed-bubblewrap-protocol-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let executable = root.join("bubblewrap-protocol-fixture");
        std::fs::write(
            &executable,
            "#!/bin/sh\n\
             if [ \"$1\" != \"--json-status-fd\" ]; then\n\
               printf '%s' 'mez-bubblewrap-capability-v6'\n\
               exit 0\n\
             fi\n\
             host_command=\n\
             while [ \"$#\" -gt 2 ]; do\n\
               if [ \"$1\" = \"--ro-bind\" ] && [ \"$3\" = \"/run/mez/command\" ]; then\n\
                 host_command=$2\n\
                 break\n\
               fi\n\
               shift\n\
             done\n\
             if [ -z \"$host_command\" ]; then\n\
               printf '{\"child-pid\":%s}\\n' \"$$\" >&3\n\
               printf '{\"exit-code\":0}\\n' >&3\n\
               printf '%s' 'mez-bubblewrap-capability-v6'\n\
               exit 0\n\
             fi\n\
             printf '{\"child-pid\":%s}\\n' \"$$\" >&3\n\
             /bin/sh \"$host_command\"\n\
             status=$?\n\
             printf '{\"exit-code\":%s}\\n' \"$status\" >&3\n\
             exit \"$status\"\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&executable, permissions).unwrap();
        Self { root, executable }
    }
}

#[cfg(unix)]
impl Drop for BubblewrapProtocolFixture {
    /// Removes the test-owned executable after the routed sequence settles.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Requires this Linux host to execute the exact production Bubblewrap
/// capability profile used by routed shell actions.
#[cfg(target_os = "linux")]
fn assert_real_bubblewrap_profile_is_available() -> PathBuf {
    let mut service = test_service();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "real-bubblewrap-probe".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: "[permissions]\nsandbox = \"bubblewrap\"\n".to_string(),
        }])
        .unwrap();
    let crate::runtime::SandboxConfig::Bubblewrap(config) =
        &service.configured_permissions().sandbox
    else {
        unreachable!();
    };
    if !Path::new(&config.executable).is_file() {
        panic!("real Bubblewrap acceptance requires {}", config.executable);
    }
    let plan =
        crate::security::sandbox::bubblewrap_capability_probe_plan(config, "/bin/sh").unwrap();
    // The production capability profile reports lifecycle status on the
    // descriptor it reserves, so the child must own that descriptor. A fresh
    // uniquely named 0700 directory plus `create_new` proves this fixture
    // created the sink (create_dir fails on collision, so no unverified path is
    // ever deleted), and the shared sole-reaper owner supplies complete
    // capture, one deadline and observed cleanup instead of an unguarded
    // `Command::output`.
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    let mut sink = None;
    for _ in 0..8 {
        let candidate = std::env::temp_dir().join(format!(
            "mez-bwrap-probe-{}-{}",
            std::process::id(),
            crate::storage::token_usage::new_token_usage_event_id()
        ));
        match builder.create(&candidate) {
            Ok(()) => {
                sink = Some(candidate);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => panic!("real Bubblewrap probe sink: {error}"),
        }
    }
    let status_dir = sink.expect("exclusively owned probe sink directory");
    let status_path = status_dir.join("status.json");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&status_path)
        .unwrap();
    let mut command = std::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg("exec 3>\"$1\"; shift; exec \"$@\"")
        .arg("mez-bubblewrap-status")
        .arg(&status_path)
        .arg(&plan.executable)
        .args(&plan.arguments);
    let output = crate::security::sandbox::tests::real_bubblewrap::workload_owner::output(
        command,
        None,
        crate::security::sandbox::tests::real_bubblewrap::REAL_BUBBLEWRAP_EXECUTION_TIMEOUT,
    )
    .unwrap_or_else(|error| panic!("real Bubblewrap acceptance probe failed: {error}"));
    let status_bytes = std::fs::read(&status_path).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&status_dir);
    assert!(
        !status_bytes.is_empty(),
        "real Bubblewrap acceptance requires a lifecycle status report on its reserved descriptor"
    );
    assert!(
        output.status.success(),
        "real Bubblewrap acceptance requires the production capability profile: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        plan.expected_stdout,
        "real Bubblewrap acceptance requires the exact production capability sentinel"
    );
    PathBuf::from(&plan.executable)
}

/// Verifies the production Bubblewrap capability profile reports its lifecycle
/// status on the descriptor it reserves, through the shared sole-reaper owner.
///
/// Ignored: requires real Bubblewrap on a supported host. Routed acceptance
/// below additionally depends on the production-stack qualification tracked
/// separately, so an abort there is not a probe failure.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires real Bubblewrap on a supported host"]
fn real_bubblewrap_capability_profile_reports_on_reserved_status_descriptor() {
    let executable = assert_real_bubblewrap_profile_is_available();
    assert!(executable.is_file());
}

/// Verifies the complete routed continuation lifecycle independently of host
/// namespace support using a deterministic Bubblewrap-protocol executable.
#[cfg(unix)]
#[test]
fn async_routed_subagent_settles_with_bubblewrap_protocol_fixture() {
    std::thread::Builder::new()
        .name("bubblewrap-protocol-fixture".to_string())
        .stack_size(4 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let fixture = BubblewrapProtocolFixture::new();
                    assert_routed_subagent_settles_after_in_place_selection(
                        &fixture.executable,
                        "printf '%s%s\\n' 'ROUTED_SANDBOX_' 'ACTION'",
                        "ROUTED_SANDBOX_ACTION",
                    )
                    .await;
                });
        })
        .unwrap()
        .join()
        .unwrap();
}

/// Verifies a lineage-owned subagent completes the exact routed sequence with
/// a genuine production-profile Bubblewrap launch and cannot write through the
/// configured read-only project mount. This acceptance test is ignored by
/// default because an explicit run must fail, rather than pass by skipping,
/// when the host cannot create the required user namespaces.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires a Linux host with production Bubblewrap namespace support"]
async fn async_routed_subagent_settles_with_real_bubblewrap() {
    let denied_write_path = std::env::current_dir().unwrap().join(format!(
        ".mez-routed-bubblewrap-write-{}",
        std::process::id()
    ));
    std::fs::write(&denied_write_path, b"host write preflight").unwrap();
    std::fs::remove_file(&denied_write_path).unwrap();
    let quoted_path = format!(
        "'{}'",
        denied_write_path.to_string_lossy().replace('\'', "'\"'\"'")
    );
    let payload = format!(
        "if ( : > {quoted_path} ) 2>/dev/null; then rm -f {quoted_path}; printf '%s%s\\n' 'ROUTED_SANDBOX_' 'ESCAPE'; exit 97; fi; printf '%s%s\\n' 'ROUTED_SANDBOX_' 'ACTION'"
    );
    let command = format!("sh -c '{}'", payload.replace('\'', "'\"'\"'"));
    let effects = mez_agent::permissions::classify_shell_command(&command, None).unwrap();
    assert_eq!(effects.len(), 1);
    assert!(effects[0].unknown);
    assert!(effects[0].writes.is_empty());
    assert!(effects[0].creates.is_empty());
    let bubblewrap_executable = assert_real_bubblewrap_profile_is_available();
    // The composite retains actor/provider/pane-service futures. Keep it off
    // the libtest/Tokio wrapper frames while preserving the default thread
    // stack and every actual routing, sandbox and result assertion below.
    Box::pin(assert_routed_subagent_settles_after_in_place_selection(
        &bubblewrap_executable,
        &command,
        "ROUTED_SANDBOX_ACTION",
    ))
    .await;
    assert!(
        !denied_write_path.exists(),
        "the real Bubblewrap action must not create a host project file"
    );
}

/// Runs the shared async in-place routing sequence for one Bubblewrap
/// executable after the owning test has established what that executable
/// proves.
///
/// The same turn must first reach the router model, apply its selection once,
/// redispatch through the actor/provider-service boundary to the selected
/// model, execute a sandboxed shell action, redispatch after pane settlement,
/// and finally settle visible output. The four HTTP request models make a
/// lost redispatch or accidental second routing pass fail at its exact
/// boundary rather than passing through queue-state inspection alone.
#[cfg(unix)]
async fn assert_routed_subagent_settles_after_in_place_selection(
    bubblewrap_executable: &Path,
    sandbox_command: &str,
    sandbox_output: &str,
) {
    assert!(
        !sandbox_command.contains(sandbox_output),
        "the expected shell output must not appear literally in action history"
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let bubblewrap_executable = bubblewrap_executable.to_string_lossy();
    let sandbox_command = sandbox_command.to_string();
    let project_root = std::env::current_dir()
        .unwrap()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let requests = StdArc::new(Mutex::new(Vec::new()));
    let server_requests = requests.clone();
    let server = tokio::spawn(async move {
        for (request_index, expected_model) in ["router-model", "selected-model", "selected-model"]
            .into_iter()
            .enumerate()
        {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = async_provider_concurrency_read_http_request(&mut stream).await;
            assert!(
                request.contains(&format!(r#""model":"{expected_model}""#)),
                "unexpected routed provider request: {request}"
            );
            server_requests.lock().unwrap().push(request);
            if request_index == 0 {
                async_provider_concurrency_write_chat_content_response(
                    &mut stream,
                    expected_model,
                    r#"{"version":1,"size":"large","reasoning_effort":"high","confidence":0.99,"rationale":"routed subagent needs the selected model"}"#,
                )
                .await;
            } else if request_index == 1 {
                let content = serde_json::json!({
                    "rationale": "exercise the routed subagent sandbox",
                    "objective": null,
                    "actions": [{
                        "type": "shell_command",
                        "summary": "Print the routed sandbox marker.",
                        "command": sandbox_command
                    }]
                })
                .to_string();
                async_provider_concurrency_write_chat_content_response(
                    &mut stream,
                    expected_model,
                    &content,
                )
                .await;
            } else {
                let content = serde_json::json!({
                    "rationale": "complete the routed subagent turn",
                    "objective": null,
                    "actions": [{
                        "type": "say",
                        "status": "final",
                        "content_type": "text/plain; charset=utf-8",
                        "text": "Routed subagent completed."
                    }]
                })
                .to_string();
                async_provider_concurrency_write_chat_content_response(
                    &mut stream,
                    expected_model,
                    &content,
                )
                .await;
            }
        }
    });

    let mut service = test_service_with_event_log();
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "primary".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: format!(
                r#"
[agents]
default_provider = "local-routing"
default_model_profile = "default"
routing = true
max_concurrent_agents = 4

[agents.auto_sizing]
router_model_profile = "router"
small_model_profile = "small"
medium_model_profile = "medium"
large_model_profile = "large"
allowed_reasoning_efforts = ["low", "medium", "high", "xhigh"]
fallback_policy = "use-default-profile"

[providers.local-routing]
kind = "openai-compatible"
base_url = "http://{address}/v1"
models = ["router-model", "small-model", "medium-model", "selected-model"]
default_model = "medium-model"

[providers.local-routing.options]
maap_output = "structured_json"
structured_output = "json_schema"

[model_profiles.default]
provider = "local-routing"
model = "medium-model"
reasoning_profile = "medium"

[model_profiles.router]
provider = "local-routing"
model = "router-model"
reasoning_profile = "low"

[model_profiles.small]
provider = "local-routing"
model = "small-model"
reasoning_profile = "medium"

[model_profiles.medium]
provider = "local-routing"
model = "medium-model"
reasoning_profile = "medium"

[model_profiles.large]
provider = "local-routing"
model = "selected-model"
reasoning_profile = "high"

[permissions]
sandbox = "bubblewrap"
read_scopes = ["{project_root}"]
write_scopes = []

[permissions.bubblewrap]
executable = "{bubblewrap_executable}"
"#
            ),
        }])
        .unwrap();
    let auth_root = std::env::temp_dir().join(format!(
        "mez-async-routed-subagent-auth-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&auth_root);
    service.set_auth_store(crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&auth_root),
    ));
    let primary = service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 20)
        .unwrap();
    service.start_initial_pane_process(None).unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .agent_shell_store_mut()
        .set_log_level("%1", mez_agent::AgentLogLevel::Verbose)
        .unwrap();
    service.permission_policy_mut().set_approval_bypass(true);
    let spawned = service
        .spawn_runtime_subagent(
            &primary,
            SubagentSpawnRequest {
                parent_agent_id: "agent-%1".to_string(),
                requested_role: "worker".to_string(),
                placement: "new-pane".to_string(),
                cooperation_mode: CooperationMode::OwnedWrite,
                cooperation_mode_defaulted: false,
                read_scopes: vec![project_root],
                read_scopes_defaulted: false,
                write_scopes: Vec::new(),
                write_scopes_defaulted: false,
                session_mode: mez_agent::SubagentSessionMode::New,
                initial_model_size: None,
                initial_reasoning_effort: None,
                task_prompt: "finish this routed subagent task".to_string(),
                explicit_user_approval: true,
                skip_initial_turn: false,
            },
            RuntimeSubagentPlacement::NewPane {
                direction: SplitDirection::Vertical,
                select: false,
            },
        )
        .unwrap();
    let spawned = serde_json::from_str::<serde_json::Value>(&spawned).unwrap();
    let child_agent_id = spawned["agent"]["id"]
        .as_str()
        .expect("spawned child agent id")
        .to_string();
    let child_pane_id = spawned["pane"]["pane_id"]
        .as_str()
        .expect("spawned child pane id")
        .to_string();
    let child_turn_id = spawned["turn"]["id"]
        .as_str()
        .expect("spawned child turn id")
        .to_string();
    assert_ne!(child_pane_id, "%1");
    assert_eq!(child_agent_id, format!("agent-{child_pane_id}"));
    service
        .agent_shell_store_mut()
        .set_log_level(&child_pane_id, mez_agent::AgentLogLevel::Verbose)
        .unwrap();
    let pending = service.pending_agent_provider_tasks();
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0].agent_id, child_agent_id);
    assert_eq!(pending[0].pane_id, child_pane_id);
    assert_eq!(pending[0].turn_id, child_turn_id);

    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let workers_done = StdArc::new(AtomicBool::new(false));
    let provider_handle = handle.clone();
    let provider_stop = StdArc::clone(&workers_done);
    let (provider_ready_tx, provider_ready_rx) = tokio::sync::oneshot::channel();
    let (provider_stopped_tx, provider_stopped_rx) = tokio::sync::oneshot::channel();
    let provider = async move {
        let _ = provider_ready_tx.send(());
        let report = run_async_agent_provider_service(
            &provider_handle,
            AsyncAgentProviderServiceConfig::new(1)
                .unwrap()
                .with_idle_interval(Duration::from_millis(5))
                .unwrap(),
            move |_, state| {
                provider_stop.load(Ordering::SeqCst)
                    || matches!(state, RuntimeLifecycleState::Stopping)
            },
        )
        .await
        .unwrap();
        let _ = provider_stopped_tx.send(());
        report
    };
    let pane_worker_handle = handle.clone();
    let pane_worker_stop = StdArc::clone(&workers_done);
    let (pane_worker_ready_tx, pane_worker_ready_rx) = tokio::sync::oneshot::channel();
    let (pane_worker_stopped_tx, pane_worker_stopped_rx) = tokio::sync::oneshot::channel();
    let pane_worker = async move {
        let _ = pane_worker_ready_tx.send(());
        let report = run_async_pane_process_supervisor_service(
            pane_worker_handle,
            AsyncPaneProcessSupervisorServiceConfig {
                max_polls: u64::MAX,
                take_limit: 8,
                idle_interval: Duration::from_millis(1),
                pane_service: AsyncPaneProcessServiceConfig {
                    max_polls: u64::MAX,
                    output_drain_limit: 1,
                    drain_limit: 8,
                    idle_interval: Duration::from_millis(1),
                    foreground_metadata_interval: Duration::from_secs(60),
                },
            },
            move |_, state| {
                pane_worker_stop.load(Ordering::SeqCst)
                    || matches!(state, RuntimeLifecycleState::Stopping)
            },
        )
        .await
        .unwrap();
        let _ = pane_worker_stopped_tx.send(());
        report
    };
    let client_handle = handle.clone();
    let client_child_agent_id = child_agent_id.clone();
    let client_child_turn_id = child_turn_id.clone();
    let client = async move {
        provider_ready_rx
            .await
            .expect("provider worker should start before routed dispatch");
        pane_worker_ready_rx
            .await
            .expect("pane worker should start before routed dispatch");
        let queued = client_handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::DispatchAgentProvider {
                agent_id: AgentId::opaque(client_child_agent_id).unwrap(),
                turn_id: client_child_turn_id.clone(),
            }])
            .await
            .unwrap();
        assert_eq!(queued, 1);
        for _ in 0..1_000 {
            if !client_handle
                .agent_turn_is_running(&client_child_turn_id)
                .await
                .unwrap()
            {
                workers_done.store(true, Ordering::SeqCst);
                provider_stopped_rx
                    .await
                    .expect("provider worker should stop after routed turn settlement");
                pane_worker_stopped_rx
                    .await
                    .expect("pane worker should stop after routed turn settlement");
                return client_handle.shutdown().await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("routed sandbox continuation did not settle");
    };

    let (report, lifecycle_before_actor_exit, supervisor_report, mut exit) =
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(provider, client, pane_worker, actor.run())
        })
        .await
        .expect("routed sandbox provider sequence should not stall");
    let requests_snapshot = requests.lock().unwrap().clone();
    let pane_text = exit
        .service
        .pane_screen(&child_pane_id)
        .map(|screen| screen.normal_content_lines().join("\n"))
        .unwrap_or_else(|| "<pane unavailable>".to_string());
    let retained_events = exit
        .service
        .event_log()
        .map(|event_log| event_log.replay_for(&EventAudience::AllPrimaries))
        .unwrap_or_default();
    let failed_execution = exit
        .service
        .agent_turn_executions()
        .get(&child_turn_id)
        .map(|execution| execution.response.raw_text.clone());
    assert_eq!(
        lifecycle_before_actor_exit,
        RuntimeLifecycleState::Running,
        "report={report:?} supervisor={supervisor_report:?} requests={requests_snapshot:#?} turns={:#?} pane={pane_text} events={retained_events:#?} failed_execution={failed_execution:#?}",
        exit.service.agent_turn_ledger().turns()
    );
    assert_eq!(
        report.executions,
        2,
        "report={report:?} supervisor={supervisor_report:?} requests={requests_snapshot:#?} turns={:#?} pane={pane_text} events={retained_events:#?} failed_execution={failed_execution:#?}",
        exit.service.agent_turn_ledger().turns()
    );
    assert_eq!(report.terminal_state, RuntimeLifecycleState::Running);
    assert!(supervisor_report.spawned_workers >= 1);
    assert_eq!(
        supervisor_report.terminal_state,
        RuntimeLifecycleState::Running
    );
    tokio::time::timeout(Duration::from_secs(1), server)
        .await
        .unwrap()
        .unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(
        requests.len(),
        3,
        "lifecycle={lifecycle_before_actor_exit:?} report={report:?} supervisor={supervisor_report:?} requests={requests:#?} turns={:#?} pane={pane_text} events={retained_events:#?} failed_execution={failed_execution:#?}",
        exit.service.agent_turn_ledger().turns()
    );
    assert!(requests[0].contains(r#""model":"router-model""#));
    assert!(requests[1].contains(r#""model":"selected-model""#));
    assert!(requests[2].contains(r#""model":"selected-model""#));
    assert!(
        !requests[1].contains(sandbox_output),
        "the shell action request must not contain the expected output marker: {}",
        requests[1]
    );
    assert!(
        requests[2].contains(sandbox_output),
        "the post-settlement selected-model request must contain the sandbox action output: {}",
        requests[2]
    );
    assert!(
        !requests[2].contains("ROUTED_SANDBOX_ESCAPE"),
        "the real Bubblewrap action must not report a successful write through the read-only mount: {}",
        requests[2]
    );
    assert_eq!(
        exit.service.runtime_metrics().shell_actions_dispatched,
        1,
        "the routed sandbox action must reach pane dispatch exactly once"
    );
    assert!(
        exit.service.runtime_metrics().shell_transactions_succeeded >= 1,
        "the routed sandbox action must settle successfully through the pane"
    );
    assert_eq!(
        exit.service.runtime_metrics().shell_transactions_failed,
        0,
        "the routed sandbox sequence must not hide a failed shell transaction"
    );
    assert!(exit.service.pending_agent_provider_tasks().is_empty());
    assert!(!exit.service.agent_turn_is_running(&child_turn_id));
    assert_eq!(exit.service.agent_scheduler().snapshot().running, 0);
    let turn = exit
        .service
        .agent_turn_ledger()
        .turns()
        .iter()
        .find(|turn| turn.turn_id == child_turn_id)
        .expect("routed subagent turn should remain in the ledger");
    assert_eq!(turn.agent_id, child_agent_id);
    assert_eq!(turn.pane_id, child_pane_id);
    assert_eq!(turn.state, mez_agent::AgentTurnState::Completed);
    let trace = exit
        .service
        .agent_pane_trace_log_text(&child_pane_id)
        .expect("routed subagent trace should survive terminal pane cleanup");
    assert_eq!(
        trace
            .matches(
                "routing selected policy: in place, provider: local-routing, model: selected-model",
            )
            .count(),
        1,
        "{trace}"
    );
    let message_state = exit.service.message_service().snapshot_state().unwrap();
    let terminal_result = message_state
        .accepted_messages
        .iter()
        .find(|message| {
            message
                .envelope
                .id
                .starts_with(&format!("{child_turn_id}:task_result:final:"))
                && message.envelope.message_type == "task_result"
        })
        .expect("terminal subagent output should remain durable after child-pane cleanup");
    let terminal_payload =
        serde_json::from_str::<serde_json::Value>(&terminal_result.envelope.payload).unwrap();
    assert_eq!(terminal_payload["task_id"], child_turn_id);
    assert_eq!(terminal_payload["success"], true);
    assert!(
        terminal_payload["output"]
            .as_str()
            .is_some_and(|output| output.contains("Routed subagent completed.")),
        "{terminal_payload}"
    );
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(auth_root);
}

/// Verifies the async provider service executes one turn-less generated-title
/// task end to end: it claims the queued title, sends the bounded request,
/// sanitizes the reply, and settles the row title without creating a turn.
#[tokio::test(flavor = "current_thread")]
async fn async_agent_provider_service_settles_a_generated_session_title() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // The mock provider answers the bounded title request. It tolerates one
    // retry so a failed first attempt cannot hang on an unaccepted connection.
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for _ in 0..2 {
            let accepted =
                tokio::time::timeout(Duration::from_millis(500), listener.accept()).await;
            let Ok(Ok((mut stream, _))) = accepted else {
                break;
            };
            requests.push(async_provider_concurrency_read_http_request(&mut stream).await);
            // A title reply is plain assistant text, not a structured MAAP batch:
            // a payload-shaped reply is rejected as a malformed generation.
            async_provider_concurrency_write_chat_content_response(
                &mut stream,
                "local-chat-model",
                "Inspect the backlog",
            )
            .await;
        }
        requests
    });
    let root = std::env::temp_dir().join(format!(
        "mez-async-title-dispatch-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let transcript_store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
    let mut service = test_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service.set_auth_store(crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&root),
    ));
    service
        .replace_config_layers(vec![ConfigLayer {
            name: "title-dispatch".to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: format!(
                "[agents]\n\
                 default_provider = \"local-chat\"\n\
                 default_model_profile = \"default\"\n\
                 max_concurrent_agents = 4\n\
                 \n\
                 [providers.local-chat]\n\
                 kind = \"openai-compatible\"\n\
                 base_url = \"http://{address}/v1\"\n\
                 models = [\"local-chat-model\"]\n\
                 default_model = \"local-chat-model\"\n\
                 \n\
                 [model_profiles.default]\n\
                 provider = \"local-chat\"\n\
                 model = \"local-chat-model\"\n"
            ),
        }])
        .unwrap();
    service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 10)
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
    assert!(
        service
            .schedule_runtime_agent_session_title(&conversation_id, Some("summarize the backlog"))
            .is_ok()
    );
    assert_eq!(
        service.pending_agent_session_title_tasks(),
        vec![conversation_id.clone()]
    );
    assert!(service.agent_turn_ledger().turns().is_empty());

    let queued_dispatch = service
        .pending_agent_session_title_dispatch_id(&conversation_id)
        .unwrap()
        .to_string();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let provider_handle = handle.clone();
    let queued_conversation = conversation_id.clone();
    let client = async move {
        let queued = provider_handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::DispatchAgentSessionTitle {
                conversation_id: queued_conversation,
                dispatch_id: queued_dispatch,
            }])
            .await
            .unwrap();
        assert_eq!(queued, 1);
        let report = tokio::time::timeout(
            Duration::from_secs(5),
            run_async_agent_provider_service(
                &provider_handle,
                AsyncAgentProviderServiceConfig::new(1)
                    .unwrap()
                    .with_idle_interval(Duration::from_millis(5))
                    .unwrap(),
                |polls, _| polls >= 200,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let _ = provider_handle.shutdown().await.unwrap();
        report
    };
    let (report, mut exit) = tokio::join!(client, actor.run());
    assert!(report.polls >= 1, "{report:?}");

    let requests = server.await.unwrap();
    assert!(
        !requests.is_empty(),
        "no title request reached the provider"
    );
    assert!(
        requests
            .iter()
            .any(|request| request.contains("session title")),
        "{requests:?}"
    );
    assert!(exit.service.pending_agent_session_title_tasks().is_empty());
    // Generating a title is a side channel: no turn exists for it at all.
    assert!(exit.service.agent_turn_ledger().turns().is_empty());
    let trace = exit
        .service
        .agent_pane_trace_log_text("%1")
        .unwrap_or_default();
    assert_eq!(
        transcript_store
            .session_generated_title(&conversation_id)
            .unwrap()
            .map(|mirror| mirror.title),
        Some("Inspect the backlog".to_string()),
        "{trace}"
    );
    exit.service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// One mock provider reply for a generated-title request.
enum TitleReply {
    /// Assistant content returned with HTTP 200.
    Content(String),
    /// Provider HTTP failure with one status code and JSON body.
    Error { status: u16, body: String },
}

/// Runs one generated-title dispatch plan against a mock provider.
///
/// The plan answers each accepted provider request in order, so a test drives real
/// reply shapes (a title, an empty reply, an oversize reply, a provider HTTP
/// failure) through the worker path instead of injecting a settled outcome.
/// Returns the service, the transcript store, the conversation id, and the raw
/// request bodies the mock provider received.
async fn run_session_title_reply_plan(
    name: &str,
    agent_config: &str,
    plan: Vec<TitleReply>,
) -> (
    RuntimeSessionService,
    AgentTranscriptStore,
    String,
    Vec<String>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for reply in plan {
            let accepted =
                tokio::time::timeout(Duration::from_millis(500), listener.accept()).await;
            let Ok(Ok((mut stream, _))) = accepted else {
                break;
            };
            requests.push(async_provider_concurrency_read_http_request(&mut stream).await);
            match reply {
                TitleReply::Content(content) => {
                    async_provider_concurrency_write_chat_content_response(
                        &mut stream,
                        "local-chat-model",
                        &content,
                    )
                    .await;
                }
                TitleReply::Error { status, body } => {
                    async_provider_concurrency_write_chat_error_response(
                        &mut stream,
                        status,
                        &body,
                    )
                    .await;
                }
            }
        }
        requests
    });
    let root = std::env::temp_dir().join(format!(
        "mez-async-title-plan-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let transcript_store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
    let mut service = test_service();
    service.set_agent_transcript_store(transcript_store.clone());
    service.set_auth_store(crate::security::auth::AuthStore::new(
        crate::security::auth::AuthPaths::under_config_root(&root),
    ));
    service
        .replace_config_layers(vec![ConfigLayer {
            name: format!("title-plan-{name}"),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: format!(
                "[agents]\n\
                 default_provider = \"local-chat\"\n\
                 default_model_profile = \"default\"\n\
                 max_concurrent_agents = 4\n\
                 {agent_config}\n\
                 [providers.local-chat]\n\
                 kind = \"openai-compatible\"\n\
                 base_url = \"http://{address}/v1\"\n\
                 models = [\"local-chat-model\", \"title-model\"]\n\
                 default_model = \"local-chat-model\"\n\
                 \n\
                 [model_profiles.default]\n\
                 provider = \"local-chat\"\n\
                 model = \"local-chat-model\"\n\
                 \n\
                 [model_profiles.title]\n\
                 provider = \"local-chat\"\n\
                 model = \"title-model\"\n"
            ),
        }])
        .unwrap();
    service
        .attach_primary("primary", true, Size::new(100, 30).unwrap(), 10)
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
    assert!(
        service
            .schedule_runtime_agent_session_title(&conversation_id, Some("summarize the backlog"))
            .is_ok()
    );

    let queued_dispatch = service
        .pending_agent_session_title_dispatch_id(&conversation_id)
        .unwrap()
        .to_string();
    let (handle, actor) = AsyncRuntimeActorFixture::from_service(service)
        .build()
        .unwrap();
    let provider_handle = handle.clone();
    let queued_conversation = conversation_id.clone();
    let client = async move {
        let queued = provider_handle
            .queue_runtime_side_effects(vec![RuntimeSideEffect::DispatchAgentSessionTitle {
                conversation_id: queued_conversation,
                dispatch_id: queued_dispatch,
            }])
            .await
            .unwrap();
        assert_eq!(queued, 1);
        let report = tokio::time::timeout(
            Duration::from_secs(5),
            run_async_agent_provider_service(
                &provider_handle,
                AsyncAgentProviderServiceConfig::new(1)
                    .unwrap()
                    .with_idle_interval(Duration::from_millis(5))
                    .unwrap(),
                |polls, _| polls >= 200,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let _ = provider_handle.shutdown().await.unwrap();
        report
    };
    let (report, exit) = tokio::join!(client, actor.run());
    assert!(report.polls >= 1, "{report:?}");
    let requests = server.await.unwrap();
    (exit.service, transcript_store, conversation_id, requests)
}

/// Verifies a real provider failure reply produces a bounded title reason and one
/// bounded retry through the worker path.
#[tokio::test(flavor = "current_thread")]
async fn async_agent_provider_service_reports_a_bounded_reason_for_a_provider_failure() {
    let failure = || TitleReply::Error {
        status: 500,
        body: r#"{"error":{"message":"upstream failed","type":"server_error"}}"#.to_string(),
    };
    let (mut service, transcript_store, conversation_id, requests) =
        run_session_title_reply_plan("provider-failure", "", vec![failure(), failure()]).await;

    assert!(
        !requests.is_empty(),
        "no title request reached the provider"
    );
    assert!(
        transcript_store
            .session_generated_title(&conversation_id)
            .unwrap()
            .is_none(),
        "a provider failure must not store a title"
    );
    let trace = service.agent_pane_trace_log_text("%1").unwrap_or_default();
    assert_eq!(trace.matches("retry scheduled").count(), 1, "{trace}");
    assert!(trace.contains("reason: provider error"), "{trace}");
    assert!(trace.contains("attempts exhausted"), "{trace}");
    assert!(service.pending_agent_session_title_tasks().is_empty());
    service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(transcript_store.root());
}

/// Verifies structured and empty provider replies are rejected end to end with
/// their own bounded reasons.
#[tokio::test(flavor = "current_thread")]
async fn async_agent_provider_service_rejects_malformed_and_empty_title_replies() {
    let (mut service, transcript_store, conversation_id, requests) = run_session_title_reply_plan(
        "malformed-empty",
        "",
        vec![
            // A structured payload the provider passes through to the sanitizer.
            TitleReply::Content("mezzanine-action-json\n[]".to_string()),
            TitleReply::Content("   ".to_string()),
        ],
    )
    .await;

    assert_eq!(requests.len(), 2, "one bounded retry only");
    assert!(
        transcript_store
            .session_generated_title(&conversation_id)
            .unwrap()
            .is_none()
    );
    let trace = service.agent_pane_trace_log_text("%1").unwrap_or_default();
    assert!(trace.contains("reason: malformed"), "{trace}");
    assert!(trace.contains("reason: empty"), "{trace}");
    service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(transcript_store.root());
}

/// Verifies a payload-shaped title reply is rejected end to end with a bounded
/// reason instead of being stored as a title.
#[tokio::test(flavor = "current_thread")]
async fn async_agent_provider_service_rejects_a_payload_shaped_title_reply() {
    let payload = || TitleReply::Content(r#"{"title":"Inspect the backlog"}"#.to_string());
    let (mut service, transcript_store, conversation_id, requests) =
        run_session_title_reply_plan("payload-shaped", "", vec![payload(), payload()]).await;

    assert_eq!(requests.len(), 2, "one bounded retry only");
    assert!(
        transcript_store
            .session_generated_title(&conversation_id)
            .unwrap()
            .is_none(),
        "a payload-shaped reply must not become a title"
    );
    let trace = service.agent_pane_trace_log_text("%1").unwrap_or_default();
    assert!(trace.contains("reason: provider error"), "{trace}");
    assert!(trace.contains("attempts exhausted"), "{trace}");
    service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(transcript_store.root());
}

/// Verifies an oversize provider reply is rejected end to end instead of being
/// truncated into a plausible title.
#[tokio::test(flavor = "current_thread")]
async fn async_agent_provider_service_rejects_an_oversize_title_reply() {
    let oversize = || TitleReply::Content("alpha ".repeat(200));
    let (mut service, transcript_store, conversation_id, requests) =
        run_session_title_reply_plan("oversize", "", vec![oversize(), oversize()]).await;

    assert_eq!(requests.len(), 2, "one bounded retry only");
    assert!(
        transcript_store
            .session_generated_title(&conversation_id)
            .unwrap()
            .is_none()
    );
    let trace = service.agent_pane_trace_log_text("%1").unwrap_or_default();
    assert!(trace.contains("reason: oversize"), "{trace}");
    service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(transcript_store.root());
}

/// Verifies the configured title model-profile override carries the title request
/// end to end while the conversation keeps its own profile.
#[tokio::test(flavor = "current_thread")]
async fn async_agent_provider_service_uses_the_configured_title_profile() {
    let (mut service, transcript_store, conversation_id, requests) = run_session_title_reply_plan(
        "title-profile-override",
        "session_title_model_profile = \"title\"\n",
        vec![TitleReply::Content("Inspect the backlog".to_string())],
    )
    .await;

    assert!(
        requests
            .iter()
            .any(|request| request.contains("title-model")),
        "the title request must use the override profile: {requests:?}"
    );
    assert_eq!(
        transcript_store
            .session_generated_title(&conversation_id)
            .unwrap()
            .map(|mirror| mirror.title),
        Some("Inspect the backlog".to_string())
    );
    service.terminate_all_pane_processes().unwrap();
    let _ = std::fs::remove_dir_all(transcript_store.root());
}
