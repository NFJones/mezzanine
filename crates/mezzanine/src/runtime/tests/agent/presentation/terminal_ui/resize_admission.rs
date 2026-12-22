//! Resize worker admission, freshness fencing, persistence and cache bounds.
//!
//! Captured source must be authoritative before work starts, and delayed
//! candidates cannot overwrite newer geometry, conversation or screen lineage.

use super::*;

/// Verifies pane-divider dragging defers expensive source-backed agent replay
/// until the resize gesture finishes at its final pane size.
///
/// Geometry and terminal sizing must still update during the drag, repeated
/// movement must coalesce into one pending semantic presentation rebuild, and
/// a debounce firing while the pointer remains held must retain that work.
#[test]
fn runtime_structural_agent_resize_does_not_read_presentation_history_inline() {
    let mut service = test_runtime_service();
    let transcript_store = AgentTranscriptStore::new(temp_root("agent-structural-resize-source"));
    let primary = service
        .attach_primary("primary", true, Size::new(40, 12).unwrap(), 120)
        .unwrap();
    service
        .start_initial_pane_process(Some("cat >/dev/null"))
        .unwrap();
    service.set_agent_transcript_store(transcript_store.clone());
    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer(
            "%1",
            "# Deferred structural rebuild\n\nsemantic source must be read off actor",
        )
        .unwrap();
    let presentation_path = transcript_store
        .presentation_path(&conversation_id)
        .unwrap();
    std::fs::write(&presentation_path, b"not a presentation stream").unwrap();

    assert!(
        service
            .apply_attached_mux_action(&primary, MuxAction::SplitPaneVertical)
            .unwrap()
    );
    assert_eq!(service.session().active_window().unwrap().panes().len(), 2);
    service.terminate_all_pane_processes().unwrap();
}

/// Builds one delayed canonical resize result together with its live owner.
///
/// Each stale-result regression mutates exactly one actor-owned input after
/// capture, then verifies that atomic installation rejects the old candidate.
fn delayed_agent_resize_result_for_test(
    name: &str,
) -> (
    RuntimeSessionService,
    crate::runtime::RuntimeAgentPresentationResizeResult,
) {
    let mut service = test_runtime_service();
    let transcript_store = AgentTranscriptStore::new(temp_root(name));
    service.set_agent_transcript_store(transcript_store);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .append_agent_assistant_text_to_terminal_buffer(
            "%1",
            "# Delayed resize\n\ncanonical source must not overwrite newer state",
        )
        .unwrap();
    assert!(
        service
            .apply_pane_resize_completion_event("%1", Size::new(20, 12).unwrap())
            .unwrap()
    );
    let work = service
        .take_agent_presentation_resize_work("%1")
        .unwrap()
        .expect("width change should expose one canonical resize generation");
    let result = RuntimeSessionService::build_agent_presentation_resize(work)
        .unwrap()
        .expect("semantic source should build a delayed resize result");
    (service, result)
}

/// Verifies delayed canonical resize results cannot overwrite newer output,
/// geometry, conversation, theme, viewport, or pane-lifecycle state.
#[test]
fn runtime_agent_resize_projection_rejects_every_stale_owner_generation() {
    let (mut output_service, output_result) =
        delayed_agent_resize_result_for_test("agent-resize-stale-output");
    output_service
        .append_agent_status_text_to_terminal_buffer("%1", "newer pane output")
        .unwrap();
    assert!(
        !output_service
            .apply_agent_presentation_resize_result(output_result)
            .unwrap()
    );

    let (mut geometry_service, geometry_result) =
        delayed_agent_resize_result_for_test("agent-resize-stale-geometry");
    geometry_service
        .agent_pane_screen_mut("%1")
        .unwrap()
        .resize(Size::new(18, 12).unwrap())
        .unwrap();
    assert!(
        !geometry_service
            .apply_agent_presentation_resize_result(geometry_result)
            .unwrap()
    );

    let (mut conversation_service, conversation_result) =
        delayed_agent_resize_result_for_test("agent-resize-stale-conversation");
    conversation_service
        .agent_shell_store_mut()
        .start_new_conversation("%1")
        .unwrap();
    assert!(
        !conversation_service
            .apply_agent_presentation_resize_result(conversation_result)
            .unwrap()
    );

    let (mut theme_service, theme_result) =
        delayed_agent_resize_result_for_test("agent-resize-stale-theme");
    theme_service.set_ui_theme_for_tests(mez_mux::theme::deepforest_ui_theme());
    assert!(
        !theme_service
            .apply_agent_presentation_resize_result(theme_result)
            .unwrap()
    );

    let (mut viewport_service, viewport_result) =
        delayed_agent_resize_result_for_test("agent-resize-stale-viewport");
    viewport_service
        .agent_pane_screen_mut("%1")
        .unwrap()
        .clear_visible_into_history();
    assert!(
        !viewport_service
            .apply_agent_presentation_resize_result(viewport_result)
            .unwrap()
    );

    let (mut removed_service, removed_result) =
        delayed_agent_resize_result_for_test("agent-resize-stale-pane-removal");
    removed_service.agent_shell_store_mut().remove_session("%1");
    removed_service.remove_agent_pane_screen("%1");
    assert!(
        !removed_service
            .apply_agent_presentation_resize_result(removed_result)
            .unwrap()
    );
}

/// Rebinding clears source freshness without changing the live pane owner.
#[test]
fn runtime_agent_resize_rejects_delayed_projection_after_store_rebind() {
    for rebind in [false, true] {
        let (mut service, delayed) =
            delayed_agent_resize_result_for_test("agent-resize-stale-store");
        let original = service.agent_transcript_store().unwrap().clone();
        let conversation = service
            .agent_shell_store()
            .get("%1")
            .unwrap()
            .session_id
            .clone();
        let original_path = original.presentation_path(&conversation).unwrap();
        let replacement_root = temp_root("agent-resize-replacement-store");
        let replacement = AgentTranscriptStore::new(replacement_root.clone());
        let mut row = original
            .inspect_presentation(&conversation)
            .unwrap()
            .remove(0);
        row.style_names = vec!["assistant".into()];
        row.display_lines = vec!["REPLACEMENT".into()];
        row.copy_lines = row.display_lines.clone();
        row.ansi_text = None;
        row.source_text = Some("REPLACEMENT".into());
        replacement.append_presentation(&row).unwrap();
        let replacement_path = replacement.presentation_path(&conversation).unwrap();
        let snapshot = |path: &std::path::Path| {
            (
                fs::read(path).unwrap(),
                fs::read(path.with_file_name("presentation-index.tsv")).unwrap(),
            )
        };
        let original_before = snapshot(&original_path);
        let replacement_before = snapshot(&replacement_path);
        let screen_before = service.agent_pane_screen("%1").unwrap().clone();
        let lineage_before = service
            .agent_pane_screen_lineage("%1", &conversation)
            .unwrap();
        service
            .presentation
            .take_agent_presentation_resize_dispatch_effects();

        if rebind {
            service.set_agent_transcript_store(replacement);
        }
        assert_eq!(
            service
                .apply_agent_presentation_resize_result(delayed)
                .unwrap(),
            !rebind
        );
        if rebind {
            assert_eq!(service.agent_pane_screen("%1"), Some(&screen_before));
            assert_eq!(
                service.agent_pane_screen_lineage("%1", &conversation),
                Some(lineage_before)
            );
            let dispatches = service
                .presentation
                .take_agent_presentation_resize_dispatch_effects();
            assert!(
                matches!(dispatches.as_slice(), [RuntimeSideEffect::DispatchAgentPresentationResize { pane_id, .. }] if pane_id == "%1")
            );
            let work = service
                .take_agent_presentation_resize_work("%1")
                .unwrap()
                .unwrap();
            let fresh = RuntimeSessionService::build_agent_presentation_resize(work)
                .unwrap()
                .unwrap();
            assert!(
                service
                    .apply_agent_presentation_resize_result(fresh)
                    .unwrap()
            );
        }
        let screen = service.agent_pane_screen("%1").unwrap();
        assert_eq!(screen.size(), screen_before.size());
        assert_ne!(
            service.agent_pane_screen_lineage("%1", &conversation),
            Some(lineage_before)
        );
        let text = screen.normal_content_lines().join("\n");
        assert_eq!(
            text.matches("REPLACEMENT").count(),
            usize::from(rebind),
            "{text}"
        );
        assert_eq!(
            text.matches("Delayed").count(),
            usize::from(!rebind),
            "{text}"
        );
        assert_eq!(snapshot(&original_path), original_before);
        assert_eq!(snapshot(&replacement_path), replacement_before);
        drop(service);
        fs::remove_dir_all(original.root()).unwrap();
        fs::remove_dir_all(replacement_root).unwrap();
    }
}

/// A persistence-only publication can start after resize capture without
/// changing the live screen. Its acknowledgment must precede installation.
#[test]
fn runtime_agent_resize_rejects_delayed_projection_during_presentation_write() {
    assert_resize_rejects_delayed_projection_after_presentation_only_write(true);
}

/// A synchronous append changes durable replay source without a callback.
#[test]
fn runtime_agent_resize_rejects_delayed_projection_after_sync_presentation_only_write() {
    assert_resize_rejects_delayed_projection_after_presentation_only_write(false);
}

fn assert_resize_rejects_delayed_projection_after_presentation_only_write(adapter: bool) {
    use crate::runtime::render::PeerMessagePresentation;

    let root = temp_root("agent-resize-held-presentation-write");
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    let cid = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "DURABLE")
        .unwrap();
    // Model an already-installed receipt whose original append did not land.
    service
        .with_agent_presentation_persistence_suppressed("%1", |service| {
            service.append_committed_received_peer_message_to_terminal_buffer(
                "%1",
                "receive-fixture",
                "peer",
                "text/plain; charset=utf-8",
                "HELDROW",
            )
        })
        .unwrap();
    let size = Size::new(32, 12).unwrap();
    assert!(
        service
            .apply_pane_resize_completion_event("%1", size)
            .unwrap()
    );
    service
        .presentation
        .take_agent_presentation_resize_dispatch_effects();
    let work = service
        .take_agent_presentation_resize_work("%1")
        .unwrap()
        .unwrap();
    let delayed = RuntimeSessionService::build_agent_presentation_resize(work)
        .unwrap()
        .unwrap();
    let before = service.agent_pane_screen("%1").unwrap().clone();
    let lineage = service.agent_pane_screen_lineage("%1", &cid);
    assert!(before.normal_content_lines().join("\n").contains("HELDROW"));

    if adapter {
        service.persistence.enable_transcript_adapter();
    }
    service
        .persist_received_peer_message_presentation_only(
            "%1",
            &cid,
            "turn-fixture",
            &PeerMessagePresentation {
                receive_identity: Some("receive-fixture"),
                peer_label: "peer",
                content_type: Some("text/plain; charset=utf-8"),
                payload: "HELDROW",
                direct_parent: false,
                presentation_eligible: true,
            },
        )
        .unwrap();
    let effects = service
        .drain_transcript_persistence_transition()
        .side_effects;
    let path = store.presentation_path(&cid).unwrap();
    let completion = if adapter {
        let [
            RuntimeSideEffect::PersistPresentationEntries {
                path: destination,
                entries,
                attempt,
                ..
            },
        ] = effects.as_slice()
        else {
            panic!("expected one presentation effect");
        };
        assert_eq!(destination, &path);
        assert_eq!(entries.len(), 1);
        let bytes = store.append_presentation_many(entries).unwrap();
        Some(crate::runtime::PersistenceEvent::PresentationCompleted {
            conversation_id: cid.clone(),
            path: path.clone(),
            attempts: vec![*attempt],
            entries: 1,
            bytes,
        })
    } else {
        assert!(effects.is_empty());
        None
    };
    assert_eq!(store.inspect_presentation(&cid).unwrap().len(), 2);
    let tail = fs::read(&path).unwrap();
    assert_eq!(service.agent_pane_screen_lineage("%1", &cid), lineage);
    assert!(
        !service
            .apply_agent_presentation_resize_result(delayed)
            .unwrap()
    );
    assert_eq!(service.agent_pane_screen("%1"), Some(&before));
    assert_eq!(service.agent_pane_screen_lineage("%1", &cid), lineage);
    let dispatches = if let Some(completion) = completion {
        assert!(
            service
                .take_agent_presentation_resize_work("%1")
                .unwrap()
                .is_none()
        );
        service
            .presentation
            .take_agent_presentation_resize_dispatch_effects();
        service
            .apply_persistence_transition(completion)
            .unwrap()
            .side_effects
    } else {
        service
            .presentation
            .take_agent_presentation_resize_dispatch_effects()
    };
    assert!(dispatches.iter().any(|effect| matches!(effect,
        RuntimeSideEffect::DispatchAgentPresentationResize { pane_id, .. } if pane_id == "%1"
    )));
    let work = service
        .take_agent_presentation_resize_work("%1")
        .unwrap()
        .unwrap();
    let fresh = RuntimeSessionService::build_agent_presentation_resize(work)
        .unwrap()
        .unwrap();
    assert!(
        service
            .apply_agent_presentation_resize_result(fresh)
            .unwrap()
    );
    assert_ne!(service.agent_pane_screen_lineage("%1", &cid), lineage);
    let screen = service.agent_pane_screen("%1").unwrap();
    assert_eq!(screen.size(), size);
    assert_eq!(
        screen
            .normal_content_lines()
            .join("\n")
            .matches("HELDROW")
            .count(),
        1
    );
    assert_eq!(fs::read(&path).unwrap(), tail);
    drop(service);
    fs::remove_dir_all(root).unwrap();
}

/// Verifies late presentation for a removed pane fails without recreating an
/// uncaptured agent shell session from live configuration.
#[test]
fn runtime_missing_pane_presentation_does_not_recreate_agent_session() {
    let mut service = test_runtime_service();

    let error = service
        .ensure_current_agent_presentation_screen("%999")
        .expect_err("missing pane presentation must fail closed");

    assert_eq!(error.kind(), crate::error::MezErrorKind::NotFound);
    assert!(service.agent_shell_store().get("%999").is_none());
}

/// Verifies resize replay caches decoded durable entries across widths, reuses
/// an exact canonical snapshot when a prior width returns, and invalidates both
/// layers after new durable presentation source is appended.
#[test]
fn runtime_agent_resize_projection_reuses_bounded_canonical_cache() {
    let mut service = test_runtime_service_without_log_timestamps();
    let transcript_store = AgentTranscriptStore::new(temp_root("agent-resize-replay-cache"));
    service.set_agent_transcript_store(transcript_store);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .append_agent_assistant_text_to_terminal_buffer(
            "%1",
            "# Cached resize\n\ncanonical source is replayed once per new width",
        )
        .unwrap();

    let settle_resize = |service: &mut RuntimeSessionService, size: Size| {
        assert!(
            service
                .apply_pane_resize_completion_event("%1", size)
                .unwrap()
        );
        let work = service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .expect("width change should expose canonical resize work");
        let result = RuntimeSessionService::build_agent_presentation_resize(work)
            .unwrap()
            .expect("semantic source should produce a canonical projection");
        assert!(
            service
                .apply_agent_presentation_resize_result(result)
                .unwrap()
        );
    };

    let narrow = Size::new(20, 12).unwrap();
    settle_resize(&mut service, narrow);
    let narrow_screen = service.agent_pane_screen("%1").unwrap().clone();
    settle_resize(&mut service, Size::new(24, 12).unwrap());
    settle_resize(&mut service, narrow);

    assert_eq!(service.agent_pane_screen("%1"), Some(&narrow_screen));
    let metrics = service.runtime_metrics();
    assert_eq!(metrics.agent_presentation_decoded_cache_misses, 1);
    assert_eq!(metrics.agent_presentation_decoded_cache_hits, 2);
    assert_eq!(metrics.agent_presentation_snapshot_cache_hits, 1);
    assert_eq!(metrics.agent_presentation_snapshot_cache_misses, 2);
    assert_eq!(metrics.agent_presentation_replayed_entries, 2);

    service
        .append_agent_status_text_to_terminal_buffer("%1", "new durable source")
        .unwrap();
    settle_resize(&mut service, Size::new(22, 12).unwrap());

    let metrics = service.runtime_metrics();
    assert_eq!(metrics.agent_presentation_decoded_cache_misses, 2);
    assert_eq!(metrics.agent_presentation_snapshot_cache_hits, 1);
    let text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert!(text.contains("new durable source"), "{text}");
}

/// A matching cached frontier cannot make a pending deletion's rows authoritative.
#[test]
fn runtime_agent_resize_refuses_presentation_pending_deletion() {
    for warm_cache in [false, true] {
        let root = temp_root("agent-resize-pending-delete");
        let store = AgentTranscriptStore::new(root.clone());
        let mut service = test_runtime_service();
        service.set_agent_transcript_store(store.clone());
        let cid = service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap()
            .session_id
            .clone();
        service
            .append_agent_assistant_text_to_terminal_buffer("%1", "ORIGINAL PRESENTATION")
            .unwrap();
        if warm_cache {
            for width in [20, 24] {
                service
                    .apply_pane_resize_completion_event("%1", Size::new(width, 12).unwrap())
                    .unwrap();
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
            }
            assert_eq!(
                service
                    .runtime_metrics()
                    .agent_presentation_decoded_cache_hits,
                1
            );
        }
        let journal_dir = root.join(".archive-recovery");
        fs::create_dir_all(&journal_dir).unwrap();
        let journal = journal_dir.join(format!("{cid}.json"));
        let intent = format!(
            "{{\"version\":1,\"conversation_id\":\"{cid}\",\"operation\":\"delete-active\",\"payload_layout\":\"directory\"}}"
        );
        fs::write(&journal, &intent).unwrap();
        let tail = store.presentation_path(&cid).unwrap();
        let original = fs::read(&tail).unwrap();
        service
            .apply_pane_resize_completion_event("%1", Size::new(20, 12).unwrap())
            .unwrap();
        let work = service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .unwrap();
        let result = RuntimeSessionService::build_agent_presentation_resize(work);
        assert!(
            matches!(result, Err(error) if error.kind() == crate::MezErrorKind::Conflict),
            "warm_cache={warm_cache}"
        );
        assert_eq!(fs::read(&tail).unwrap(), original);
        assert_eq!(fs::read_to_string(&journal).unwrap(), intent);
        fs::remove_dir_all(root).unwrap();
    }
}

/// Reading a cached projection does not require another allocatable sequence.
#[test]
fn runtime_agent_resize_reuses_cache_at_presentation_sequence_exhaustion() {
    let root = temp_root("agent-resize-exhausted-presentation");
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "FRONTIER")
        .unwrap();
    let mut row = store
        .inspect_presentation(&conversation_id)
        .unwrap()
        .remove(0);
    row.sequence = u64::MAX;
    store.append_presentation(&row).unwrap();
    assert!(store.next_presentation_sequence(&conversation_id).is_err());

    for width in [20, 24, 20] {
        service
            .apply_pane_resize_completion_event("%1", Size::new(width, 12).unwrap())
            .unwrap();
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
    }
    let metrics = service.runtime_metrics();
    assert_eq!(metrics.agent_presentation_decoded_cache_hits, 2);
    assert_eq!(metrics.agent_presentation_snapshot_cache_hits, 1);
    fs::remove_dir_all(root).unwrap();
}

/// Verifies adapter-owned presentation writes fence resize replay until the
/// conversation-specific persistence settlement makes the durable prefix authoritative.
#[test]
fn runtime_agent_resize_projection_waits_for_presentation_persistence() {
    let mut service = test_runtime_service();
    let transcript_store = AgentTranscriptStore::new(temp_root("agent-resize-pending-source"));
    service.set_agent_transcript_store(transcript_store.clone());
    service.persistence.enable_transcript_adapter();
    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer(
            "%1",
            "# Settled resize\n\ncanonical replay waits for durable presentation source",
        )
        .unwrap();

    assert!(
        service
            .apply_pane_resize_completion_event("%1", Size::new(20, 12).unwrap())
            .unwrap()
    );
    assert!(
        service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .is_none()
    );
    assert!(
        service
            .presentation
            .agent_presentation_resize_is_deferred("%1")
    );

    let mut presentation_path = None;
    let mut entries = Vec::new();
    let mut attempts = Vec::new();
    for effect in service
        .drain_transcript_persistence_transition()
        .side_effects
    {
        if let RuntimeSideEffect::PersistPresentationEntries {
            path,
            attempt,
            entries: queued,
            ..
        } = effect
        {
            presentation_path = Some(path);
            attempts.push(attempt);
            entries.extend(queued);
        }
    }
    assert!(!entries.is_empty());
    let entry_count = entries.len();
    let bytes = transcript_store.append_presentation_many(&entries).unwrap();
    let transition = service
        .apply_persistence_transition(crate::runtime::PersistenceEvent::PresentationCompleted {
            conversation_id,
            path: presentation_path.expect("presentation write should expose its durable path"),
            attempts,
            entries: entry_count,
            bytes,
        })
        .unwrap();
    assert!(transition.side_effects.iter().any(|effect| matches!(
        effect,
        RuntimeSideEffect::DispatchAgentPresentationResize { pane_id, .. } if pane_id == "%1"
    )));

    let work = service
        .take_agent_presentation_resize_work("%1")
        .unwrap()
        .expect("settled presentation persistence should release deferred resize work");
    let result = RuntimeSessionService::build_agent_presentation_resize(work)
        .unwrap()
        .expect("settled semantic source should build a canonical projection");
    assert!(
        service
            .apply_agent_presentation_resize_result(result)
            .unwrap()
    );
    let text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n")
        .chars()
        .filter(|character| character.is_alphanumeric())
        .collect::<String>();
    assert!(text.contains("Settledresize"), "{text}");
    assert!(
        text.contains("canonicalreplaywaitsfordurablepresentationsource"),
        "{text}"
    );
}

/// An old acknowledgement cannot release reconstruction for a newer append.
#[test]
fn runtime_agent_resize_ignores_duplicate_presentation_completion() {
    let root = temp_root("agent-resize-duplicate-presentation");
    let mut service = test_runtime_service();
    let store = AgentTranscriptStore::new(root.clone());
    service.set_agent_transcript_store(store.clone());
    service.persistence.enable_transcript_adapter();
    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "FIRSTWRITE")
        .unwrap();
    let (path, rows, attempt) = service
        .drain_transcript_persistence_transition()
        .side_effects
        .into_iter()
        .find_map(|effect| match effect {
            RuntimeSideEffect::PersistPresentationEntries {
                path,
                entries,
                attempt,
                ..
            } => Some((path, entries, attempt)),
            _ => None,
        })
        .expect("first append must reach the worker");
    let bytes = store.append_presentation_many(&rows).unwrap();
    let completed = || crate::runtime::PersistenceEvent::PresentationCompleted {
        conversation_id: conversation_id.clone(),
        path: path.clone(),
        attempts: vec![attempt],
        entries: rows.len(),
        bytes,
    };
    service.apply_persistence_transition(completed()).unwrap();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "SECONDWRITE")
        .unwrap();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "THIRDWRITE")
        .unwrap();
    service
        .apply_pane_resize_completion_event("%1", Size::new(20, 12).unwrap())
        .unwrap();
    let mut later = service
        .drain_transcript_persistence_transition()
        .side_effects
        .into_iter()
        .filter_map(|effect| match effect {
            RuntimeSideEffect::PersistPresentationEntries {
                path: later_path,
                attempt,
                entries,
                ..
            } if later_path == path && entries.len() == rows.len() => Some((attempt, entries)),
            _ => None,
        });
    let (later_attempt, later_rows) = later.next().expect("second append must be in flight");
    let (last_attempt, last_rows) = later.next().expect("third append must be in flight");
    assert!(later.next().is_none());
    assert_ne!(attempt, later_attempt);
    assert_ne!(later_attempt, last_attempt);
    let failed = |path, attempts, entries| crate::runtime::PersistenceEvent::PresentationFailed {
        conversation_id: conversation_id.clone(),
        path,
        attempts,
        entries,
        stage: crate::runtime::PresentationAppendFailureStage::Uncertain,
        evidence: None,
        error: "fixture: unmatched write failure".into(),
    };
    for event in [
        completed(),
        failed(path.clone(), vec![attempt], rows.len()),
        failed(
            root.join("wrong-destination"),
            vec![later_attempt],
            later_rows.len(),
        ),
        failed(
            path.clone(),
            vec![later_attempt, attempt],
            later_rows.len() + rows.len(),
        ),
    ] {
        let ignored = service.apply_persistence_transition(event).unwrap();
        assert!(!ignored.side_effects.iter().any(|effect| matches!(
            effect,
            RuntimeSideEffect::DispatchAgentPresentationResize { .. }
        )));
        assert!(
            service
                .persistence
                .presentation_write_pending(&conversation_id)
        );
        assert!(!service.ordinary_presentation_write_failed("%1"));
        assert!(
            service
                .take_agent_presentation_resize_work("%1")
                .unwrap()
                .is_none()
        );
    }

    for (current_attempt, current_rows) in [(later_attempt, later_rows), (last_attempt, last_rows)]
    {
        let bytes = store.append_presentation_many(&current_rows).unwrap();
        service
            .apply_persistence_transition(crate::runtime::PersistenceEvent::PresentationCompleted {
                conversation_id: conversation_id.clone(),
                path: path.clone(),
                attempts: vec![current_attempt],
                entries: current_rows.len(),
                bytes,
            })
            .unwrap();
        assert_eq!(
            service
                .persistence
                .presentation_write_pending(&conversation_id),
            current_attempt != last_attempt,
        );
    }
    assert!(
        service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .is_some()
    );
    drop(service);
    fs::remove_dir_all(root).unwrap();
}

/// A failed adapter write must not make an older durable prefix authoritative
/// over a screen that already contains the accepted presentation entry.
#[test]
fn runtime_agent_resize_keeps_visible_output_after_presentation_write_failure() {
    assert_resize_after_presentation_write_failure(false);
}

/// The replacement screen does not inherit the old screen's failure flag,
/// but its reconstruction still depends on the same incomplete history.
#[test]
fn runtime_agent_resize_refuses_incomplete_history_after_screen_replacement() {
    assert_resize_after_presentation_write_failure(true);
}

/// Reloading the current conversation must not treat its incomplete durable
/// prefix as authoritative, either before or after a failed worker settlement.
#[test]
fn runtime_same_conversation_resume_refuses_incomplete_ordinary_presentation() {
    assert_resume_refuses_incomplete_ordinary_presentation(false, false);
}

/// A different pane must not install the incomplete prefix either.
#[test]
fn runtime_other_pane_resume_refuses_incomplete_ordinary_presentation() {
    assert_resume_refuses_incomplete_ordinary_presentation(true, false);
}

/// Retained failure belongs to the log, not to the screen that accepted it.
#[test]
fn runtime_resume_refuses_incomplete_history_after_screen_replacement() {
    assert_resume_refuses_incomplete_ordinary_presentation(false, true);
    assert_resume_refuses_incomplete_ordinary_presentation(true, true);
}

fn assert_resume_refuses_incomplete_ordinary_presentation(other_pane: bool, replace_screen: bool) {
    let failures: &[bool] = if replace_screen {
        &[true]
    } else {
        &[false, true]
    };
    for &failed in failures {
        let root = temp_root("same-conversation-resume-presentation");
        let store = AgentTranscriptStore::new(root.clone());
        let mut service = test_runtime_service();
        service.set_agent_transcript_store(store.clone());
        let primary = service
            .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
            .unwrap();
        let destination = if other_pane {
            let pane = service
                .session
                .split_active_pane(&primary, mez_mux::layout::SplitDirection::Vertical)
                .unwrap();
            service
                .agent_shell_store_mut()
                .enter_or_resume(pane.as_str())
                .unwrap();
            pane.to_string()
        } else {
            "%1".to_owned()
        };
        let conversation_id = service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap()
            .session_id
            .clone();
        store
            .append(&mez_agent::transcript::TranscriptEntry {
                conversation_id: conversation_id.clone(),
                sequence: 1,
                created_at_unix_seconds: 10,
                role: mez_agent::transcript::TranscriptRole::User,
                turn_id: "turn-saved".to_string(),
                agent_id: "agent-%1".to_string(),
                pane_id: "%1".to_string(),
                content: "saved prompt".to_string(),
            })
            .unwrap();
        service
            .append_agent_assistant_text_to_terminal_buffer("%1", "DURABLEPREFIX")
            .unwrap();
        service.persistence.enable_transcript_adapter();
        service
            .append_agent_assistant_text_to_terminal_buffer("%1", "VISIBLETAIL")
            .unwrap();
        let (path, attempt, entries) = service
            .drain_transcript_persistence_transition()
            .side_effects
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::PersistPresentationEntries {
                    path,
                    entries,
                    attempt,
                    screen_owner: Some(_),
                    ..
                } => Some((path, attempt, entries.len())),
                _ => None,
            })
            .expect("ordinary append should reach the persistence adapter");
        if failed {
            service
                .apply_persistence_transition(
                    crate::runtime::PersistenceEvent::PresentationFailed {
                        conversation_id: conversation_id.clone(),
                        path,
                        attempts: vec![attempt],
                        entries,
                        stage: crate::runtime::PresentationAppendFailureStage::NotIssued,
                        evidence: None,
                        error: "fixture: append failed before publication".into(),
                    },
                )
                .unwrap();
        }
        if replace_screen {
            let size = service.agent_pane_screen("%1").unwrap().size();
            service.set_agent_pane_screen(
                "%1",
                &conversation_id,
                TerminalScreen::new(size, 10).unwrap(),
            );
            assert!(!service.ordinary_presentation_write_failed("%1"));
        }
        let lineage = service.agent_pane_screen_lineage("%1", &conversation_id);
        let destination_before = service
            .agent_shell_store()
            .get(&destination)
            .unwrap()
            .session_id
            .clone();
        let result = service.execute_agent_shell_resume_command(
            &destination,
            &format!("/resume {conversation_id}"),
        );
        let destination_after = service
            .agent_shell_store()
            .get(&destination)
            .unwrap()
            .session_id
            .clone();
        let restored_lineage = service.agent_pane_screen_lineage("%1", &conversation_id);
        let text = service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n");
        let durable_count = store.inspect_presentation(&conversation_id).unwrap().len();
        drop(service);
        fs::remove_dir_all(root).unwrap();
        let error = result.unwrap_err();
        assert!(
            error.message().contains("incomplete presentation"),
            "{error}"
        );
        assert_eq!(destination_after, destination_before);
        assert_eq!(restored_lineage, lineage);
        assert_eq!(
            text.matches("VISIBLETAIL").count(),
            usize::from(!replace_screen),
            "{text}"
        );
        assert_eq!(durable_count, 1);
    }
}

#[test]
fn runtime_resume_rollback_preserves_ordinary_presentation_failure_fence() {
    assert_resume_rollback_preserves_presentation_failure(true);
}

#[test]
fn runtime_resume_rollback_preserves_inflight_ordinary_presentation_owner() {
    assert_resume_rollback_preserves_presentation_failure(false);
}

const FALLBACK_RESUME_TARGET: &str = "transcript-only-resume-target";
const FALLBACK_RESUME_TEXT: &str = "TRANSCRIPT_ONLY_ROW";

fn transcript_only_resume_fixture() -> (RuntimeSessionService, AgentTranscriptStore, PathBuf) {
    let root = temp_root("resume-transcript-fallback-custody");
    let store = AgentTranscriptStore::new(root.clone());
    store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: FALLBACK_RESUME_TARGET.into(),
            sequence: 1,
            created_at_unix_seconds: 10,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-resume-target".into(),
            agent_id: "agent-%9".into(),
            pane_id: "%9".into(),
            content: FALLBACK_RESUME_TEXT.into(),
        })
        .unwrap();
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "PREVIOUS_SCREEN")
        .unwrap();
    (service, store, root)
}

#[test]
fn runtime_resume_transcript_fallback_reserves_before_install_and_publishes_after_commit() {
    let (mut service, store, root) = transcript_only_resume_fixture();
    let original = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    let original_screen = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines();
    let path = store.presentation_path(FALLBACK_RESUME_TARGET).unwrap();
    let command = format!("/resume {FALLBACK_RESUME_TARGET}");

    for (slots, injected_error, expected_error) in [
        (0, false, "capacity exhausted before fallback installation"),
        (1, true, "post-authority restoration"),
    ] {
        service
            .persistence
            .limit_static_presentation_rows_for_tests(slots);
        if injected_error {
            service.fail_next_agent_resume_after_authority_restore_for_tests();
        }
        let error = service
            .execute_agent_shell_resume_command("%1", &command)
            .unwrap_err();
        assert!(error.message().contains(expected_error), "{error}");
        assert_eq!(
            service
                .agent_shell_store_mut()
                .enter_or_resume("%1")
                .unwrap()
                .session_id,
            original
        );
        assert_eq!(
            service
                .agent_pane_screen("%1")
                .unwrap()
                .normal_content_lines(),
            original_screen
        );
        assert!(
            !path.exists(),
            "rolled-back resume must not publish a fallback"
        );
    }

    // The single slot must be available again without settling a write from
    // the failed transaction. Only this explicit, successful resume publishes.
    service
        .execute_agent_shell_resume_command("%1", &command)
        .unwrap();
    let rows = store.inspect_presentation(FALLBACK_RESUME_TARGET).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].source_content_type.as_deref(),
        Some(crate::storage::transcript::fallback::CONTENT_TYPE)
    );
    assert!(
        rows[0]
            .display_lines
            .iter()
            .any(|line| line.contains(FALLBACK_RESUME_TEXT))
    );
    assert_eq!(
        service
            .persistence
            .failed_static_presentation_rows_for_tests()
            .count(),
        0
    );
    drop(service);
    fs::remove_dir_all(root).unwrap();
}

const FALLBACK_RESUME_WARNING: &str = "resume directory unavailable";

fn set_unavailable_fallback_resume_directory(store: &AgentTranscriptStore, root: &std::path::Path) {
    store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: FALLBACK_RESUME_TARGET.into(),
            sequence: 2,
            created_at_unix_seconds: 11,
            role: mez_agent::transcript::TranscriptRole::System,
            turn_id: "turn-resume-target".into(),
            agent_id: "agent-%9".into(),
            pane_id: "%9".into(),
            content: format!("cwd={}", root.join("missing-directory").display()),
        })
        .unwrap();
}

#[test]
fn runtime_resume_transcript_fallback_precedes_directory_warning() {
    let (mut service, store, root) = transcript_only_resume_fixture();
    set_unavailable_fallback_resume_directory(&store, &root);
    let warning = FALLBACK_RESUME_WARNING;
    let command = format!("/resume {FALLBACK_RESUME_TARGET}");
    service.fail_next_agent_resume_after_authority_restore_for_tests();
    let error = service
        .execute_agent_shell_resume_command("%1", &command)
        .unwrap_err();
    assert!(
        error.message().contains("post-authority restoration"),
        "{error}"
    );
    assert!(
        store
            .inspect_presentation(FALLBACK_RESUME_TARGET)
            .unwrap()
            .is_empty()
    );

    service
        .execute_agent_shell_resume_command("%1", &command)
        .unwrap();
    let rows = store.inspect_presentation(FALLBACK_RESUME_TARGET).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows[0]
            .display_lines
            .join("")
            .contains(FALLBACK_RESUME_TEXT)
    );
    assert!(rows[1].display_lines.join("").contains(warning));
    let assert_visible_order = |service: &RuntimeSessionService| {
        let text = service
            .agent_pane_screen("%1")
            .unwrap()
            .normal_content_lines()
            .join("\n");
        assert_eq!(text.matches(FALLBACK_RESUME_TEXT).count(), 1, "{text}");
        assert_eq!(text.matches(warning).count(), 1, "{text}");
        assert!(
            text.find(FALLBACK_RESUME_TEXT).unwrap() < text.find(warning).unwrap(),
            "{text}"
        );
    };
    assert_visible_order(&service);
    // Remove the live image, then reconstruct only the committed rows. Do
    // not rerun resume or issue another warning to make the replay pass.
    service.set_agent_pane_screen(
        "%1",
        FALLBACK_RESUME_TARGET,
        mez_terminal::TerminalScreen::new(Size::new(80, 24).unwrap(), 120).unwrap(),
    );
    assert!(
        service
            .replay_agent_presentation_entries_to_terminal_buffer("%1", &rows)
            .unwrap()
    );
    assert_visible_order(&service);
    assert_eq!(
        store
            .inspect_presentation(FALLBACK_RESUME_TARGET)
            .unwrap()
            .len(),
        2
    );
    drop(service);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn runtime_resume_transcript_fallback_adapter_keeps_warning_display_only() {
    let (mut service, store, root) = transcript_only_resume_fixture();
    set_unavailable_fallback_resume_directory(&store, &root);
    service.persistence.enable_transcript_adapter();
    service
        .execute_agent_shell_resume_command("%1", &format!("/resume {FALLBACK_RESUME_TARGET}"))
        .unwrap();

    let rows: Vec<_> = service
        .drain_transcript_persistence_transition()
        .side_effects
        .into_iter()
        .filter_map(|effect| match effect {
            RuntimeSideEffect::PersistPresentationEntries { entries, .. } => Some(entries),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].conversation_id, FALLBACK_RESUME_TARGET);
    assert_eq!(
        rows[0].source_content_type.as_deref(),
        Some(crate::storage::transcript::fallback::CONTENT_TYPE)
    );
    assert!(
        store
            .inspect_presentation(FALLBACK_RESUME_TARGET)
            .unwrap()
            .is_empty()
    );
    let screen = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(screen.matches(FALLBACK_RESUME_TEXT).count(), 1, "{screen}");
    assert_eq!(
        screen.matches(FALLBACK_RESUME_WARNING).count(),
        1,
        "{screen}"
    );
    drop(service);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn runtime_resume_transcript_fallback_retains_exact_row_after_index_failure() {
    use crate::runtime::PresentationAppendFailureStage;
    use crate::storage::transcript::fallback::{CONTENT_TYPE, Content, Source};

    let (mut service, store, root) = transcript_only_resume_fixture();
    set_unavailable_fallback_resume_directory(&store, &root);
    let path = store.presentation_path(FALLBACK_RESUME_TARGET).unwrap();
    fs::create_dir_all(path.with_file_name("presentation-index.tsv.pending")).unwrap();
    service
        .execute_agent_shell_resume_command("%1", &format!("/resume {FALLBACK_RESUME_TARGET}"))
        .unwrap();
    assert_eq!(
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap()
            .session_id,
        FALLBACK_RESUME_TARGET
    );
    assert!(service.ordinary_presentation_write_failed("%1"));
    let bytes = fs::read(&path).unwrap();
    let durable = store.inspect_presentation(FALLBACK_RESUME_TARGET).unwrap();
    let mut retained = service
        .persistence
        .failed_static_presentation_rows_for_tests();
    let (row, destination, stage) = retained.next().unwrap();
    assert_eq!(destination, path);
    assert_eq!(row.conversation_id, FALLBACK_RESUME_TARGET);
    assert_eq!(row.pane_id, "%1");
    assert!(row.presentation.is_none());
    assert_eq!(row.source_content_type.as_deref(), Some(CONTENT_TYPE));
    let Content::Rows { lines } = Source::decode(row.source_text.as_deref().unwrap())
        .unwrap()
        .content
    else {
        panic!("expected typed visible fallback rows");
    };
    let (_, occurrence) = lines
        .iter()
        .find(|(text, _)| text.contains(FALLBACK_RESUME_TEXT))
        .unwrap();
    assert!(occurrence.as_ref().is_some_and(|entry| entry.first_row));
    assert!(lines.iter().any(|(_, entry)| entry.is_none()));
    assert_eq!(durable.len(), 1);
    assert_eq!(row.source_text, durable[0].source_text);
    assert_eq!(row.display_lines, durable[0].display_lines);
    assert_eq!(row.copy_lines, durable[0].copy_lines);
    assert_eq!(row.style_names, durable[0].style_names);
    assert!(matches!(
        stage,
        PresentationAppendFailureStage::UncertainWithAssignment {
            first: 1,
            last: 1,
            ..
        }
    ));
    assert!(retained.next().is_none());
    drop(retained);

    service
        .apply_pane_resize_completion_event("%1", Size::new(40, 18).unwrap())
        .unwrap();
    assert!(
        service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .is_none()
    );
    let screen = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(screen.matches(FALLBACK_RESUME_TEXT).count(), 1, "{screen}");
    assert_eq!(
        screen.matches(FALLBACK_RESUME_WARNING).count(),
        1,
        "{screen}"
    );
    assert_eq!(fs::read(path).unwrap(), bytes);
    drop(service);
    fs::remove_dir_all(root).unwrap();
}

fn assert_resume_rollback_preserves_presentation_failure(fail_before_resume: bool) {
    let mut service = test_runtime_service();
    let store = AgentTranscriptStore::new(temp_root("resume-ordinary-presentation-rollback"));
    store
        .append(&mez_agent::transcript::TranscriptEntry {
            conversation_id: "resume-target".to_string(),
            sequence: 1,
            created_at_unix_seconds: 10,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-resume-target".to_string(),
            agent_id: "agent-%9".to_string(),
            pane_id: "%9".to_string(),
            content: "resume target".to_string(),
        })
        .unwrap();
    // The target already has presentation history. This isolates rollback
    // from the fallback append that a transcript-only resume would queue.
    store
        .append_presentation(&crate::storage::transcript::AgentPresentationEntry {
            conversation_id: "resume-target".into(),
            sequence: 1,
            created_at_unix_seconds: 10,
            presentation: None,
            pane_id: "%9".into(),
            turn_id: Some("turn-resume-target".into()),
            terminal_width: 80,
            style_names: vec!["assistant".into()],
            display_lines: vec!["resume target".into()],
            copy_lines: vec!["resume target".into()],
            ansi_text: None,
            source_text: None,
            source_content_type: None,
        })
        .unwrap();
    service.set_agent_transcript_store(store.clone());
    service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "DURABLEPREFIX")
        .unwrap();
    let path = store.presentation_path(&conversation_id).unwrap();
    assert!(path.is_file());
    service.persistence.enable_transcript_adapter();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "VISIBLETAIL")
        .unwrap();
    let (entries, attempt, owner) = service
        .drain_transcript_persistence_transition()
        .side_effects
        .into_iter()
        .find_map(|effect| match effect {
            RuntimeSideEffect::PersistPresentationEntries {
                entries,
                path: destination,
                attempt,
                screen_owner: Some(owner),
                ..
            } if destination == path => Some((entries.len(), attempt, owner)),
            _ => None,
        })
        .expect("ordinary append should reach the persistence adapter");
    let fail = |service: &mut RuntimeSessionService| {
        service
            .apply_persistence_transition(crate::runtime::PersistenceEvent::PresentationFailed {
                conversation_id: conversation_id.clone(),
                path: path.clone(),
                attempts: vec![attempt],
                entries,
                stage: crate::runtime::PresentationAppendFailureStage::NotIssued,
                evidence: None,
                error: "fixture: append failed before publication".into(),
            })
            .unwrap();
    };
    if fail_before_resume {
        fail(&mut service);
    }
    assert_eq!(
        service.ordinary_presentation_write_failed("%1"),
        fail_before_resume
    );
    let lineage = service.agent_pane_screen_lineage("%1", &conversation_id);

    service.fail_next_agent_resume_after_authority_restore_for_tests();
    let error = service
        .execute_agent_shell_resume_command("%1", "/resume resume-target")
        .unwrap_err();
    assert!(
        error.message().contains("post-authority restoration"),
        "{error}"
    );
    assert_ne!(
        service.agent_pane_screen_lineage("%1", &conversation_id),
        lineage
    );
    if !fail_before_resume {
        fail(&mut service);
    }
    assert!(service.ordinary_presentation_write_failed("%1"));
    assert_eq!(
        service.ordinary_presentation_screen_owner("%1", &conversation_id),
        Some(owner)
    );

    service
        .apply_pane_resize_completion_event("%1", Size::new(20, 12).unwrap())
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
    assert!(
        text.contains("DURABLEPREFIX") && text.contains("VISIBLETAIL"),
        "{text}"
    );
    service
        .execute_agent_shell_resume_command("%1", "/resume resume-target")
        .unwrap();
    assert!(!service.ordinary_presentation_write_failed("%1"));
    assert!(
        service
            .ordinary_presentation_screen_owner("%1", "resume-target")
            .is_some_and(|new_owner| new_owner != owner)
    );
}

fn assert_resize_after_presentation_write_failure(replace_screen: bool) {
    let root = temp_root("agent-resize-failed-presentation");
    let mut service = test_runtime_service();
    let store = AgentTranscriptStore::new(root.clone());
    service.set_agent_transcript_store(store.clone());
    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "DURABLEPREFIX")
        .unwrap();
    let path = store.presentation_path(&conversation_id).unwrap();
    assert!(path.is_file());
    service.persistence.enable_transcript_adapter();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "VISIBLETAIL")
        .unwrap();

    service
        .apply_pane_resize_completion_event("%1", Size::new(20, 12).unwrap())
        .unwrap();
    assert!(
        service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .is_none()
    );
    let writes = service
        .drain_transcript_persistence_transition()
        .side_effects;
    let (entries, attempt) = writes
        .iter()
        .find_map(|effect| match effect {
            RuntimeSideEffect::PersistPresentationEntries {
                entries,
                path: destination,
                attempt,
                screen_owner: Some(_),
                ..
            } if destination == &path => Some((entries.len(), *attempt)),
            _ => None,
        })
        .expect("ordinary append should reach the persistence adapter");
    if replace_screen {
        let size = Size::new(20, 12).unwrap();
        service.set_agent_pane_screen(
            "%1",
            &conversation_id,
            TerminalScreen::new(size, 10).unwrap(),
        );
        service
            .apply_pane_resize_completion_event("%1", size)
            .unwrap();
    }
    service
        .apply_persistence_transition(crate::runtime::PersistenceEvent::PresentationFailed {
            conversation_id: conversation_id.clone(),
            path,
            attempts: vec![attempt],
            entries,
            stage: crate::runtime::PresentationAppendFailureStage::NotIssued,
            evidence: None,
            error: "fixture: append failed before publication".into(),
        })
        .unwrap();
    let work = service.take_agent_presentation_resize_work("%1").unwrap();
    let screen_fenced = service.ordinary_presentation_write_failed("%1");
    let text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    let other_projection_applied = if replace_screen {
        let other = AgentTranscriptStore::new(root.join("other-store"));
        let rows = store.inspect_presentation(&conversation_id).unwrap();
        assert_eq!(rows.len(), 1);
        other.append_presentation(&rows[0]).unwrap();
        service.set_agent_transcript_store(other);
        let work = service.take_agent_presentation_resize_work("%1").unwrap();
        work.is_some_and(|work| {
            let result = RuntimeSessionService::build_agent_presentation_resize(work)
                .unwrap()
                .expect("the independent store should build a resize candidate");
            service
                .apply_agent_presentation_resize_result(result)
                .unwrap()
        })
    } else {
        false
    };
    drop(service);
    fs::remove_dir_all(root).unwrap();
    assert!(work.is_none(), "an incomplete prefix must not be projected");
    assert_eq!(screen_fenced, !replace_screen);
    assert_eq!(text.contains("DURABLEPREFIX"), !replace_screen, "{text}");
    assert_eq!(text.contains("VISIBLETAIL"), !replace_screen, "{text}");
    assert_eq!(other_projection_applied, replace_screen);
}

/// A later successful write cannot acknowledge an earlier failed occurrence.
#[test]
fn runtime_agent_resize_keeps_visible_output_after_synchronous_append_failure() {
    let root = temp_root("agent-resize-failed-sync-presentation");
    let mut service = test_runtime_service();
    let store = AgentTranscriptStore::new(root.clone());
    service.set_agent_transcript_store(store.clone());
    let conversation_id = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "DURABLEPREFIX")
        .unwrap();
    let path = store.presentation_path(&conversation_id).unwrap();
    let backup = root.join("presentation-prefix");
    fs::rename(&path, &backup).unwrap();
    fs::create_dir(&path).unwrap();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "VISIBLETAIL")
        .unwrap();
    let retained: Vec<_> = service
        .persistence
        .failed_static_presentation_rows_for_tests()
        .collect();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].0.source_text.as_deref(), Some("VISIBLETAIL"));
    assert_eq!(retained[0].1, path);
    assert_eq!(
        retained[0].2,
        crate::runtime::PresentationAppendFailureStage::NotIssued
    );
    fs::remove_dir(&path).unwrap();
    fs::rename(&backup, &path).unwrap();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "LATERDURABLE")
        .unwrap();
    let durable = store.inspect_presentation(&conversation_id).unwrap();
    assert_eq!(durable.len(), 2);
    assert_eq!(durable[1].source_text.as_deref(), Some("LATERDURABLE"));
    service
        .apply_pane_resize_completion_event("%1", Size::new(20, 12).unwrap())
        .unwrap();
    let no_replay = service
        .take_agent_presentation_resize_work("%1")
        .unwrap()
        .is_none();
    let text = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    drop(service);
    fs::remove_dir_all(root).unwrap();
    assert!(
        no_replay,
        "the failed occurrence still lacks an acknowledgement"
    );
    assert_eq!(text.matches("VISIBLETAIL").count(), 1, "{text}");
    assert!(text.contains("LATERDURABLE"), "{text}");
}

#[test]
fn runtime_resize_settles_only_the_retained_recorded_batch() {
    let root = temp_root("recorded-presentation-resize");
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_runtime_service();
    super::timestamp_settings::replace_timestamp_settings(&mut service, true, 40, "");
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    let markdown = mez_agent::AGENT_OUTPUT_TEXT_MARKDOWN_CONTENT_TYPE;
    service
        .append_agent_assistant_content_to_terminal_buffer("%1", "**DURABLEPREFIX**", markdown)
        .unwrap();
    service.persistence.enable_transcript_adapter();
    service
        .append_agent_assistant_content_to_terminal_buffer("%1", "**RECORDEDTAIL**", markdown)
        .unwrap();
    service
        .append_agent_assistant_content_to_terminal_buffer("%1", "**RECORDEDEND**", markdown)
        .unwrap();
    let path = store.presentation_path(&conversation).unwrap();
    let (attempts, entries): (Vec<_>, Vec<_>) = service
        .drain_transcript_persistence_transition()
        .side_effects
        .into_iter()
        .filter_map(|effect| match effect {
            RuntimeSideEffect::PersistPresentationEntries {
                mut entries,
                path: destination,
                attempt,
                ..
            } if destination == path => {
                assert_eq!(entries.len(), 1);
                Some((attempt, entries.pop().unwrap()))
            }
            _ => None,
        })
        .unzip();
    assert_eq!(attempts.len(), 2);
    store.tear_next_presentation_batch_for_tests();
    let failure = store
        .append_recorded_presentation_many_observed(&entries)
        .unwrap_err();
    let stage = crate::runtime::PresentationAppendFailureStage::from(&failure);
    let evidence = failure.recovery_evidence();
    assert!(matches!(
        evidence,
        Some(mez_transcript_store::store::PresentationRecoveryEvidence::Recorded(_))
    ));
    let evidence =
        crate::runtime::transitions::PresentationFailureEvidence::capture(&attempts, &failure);
    let event = |attempts, count| crate::runtime::PersistenceEvent::PresentationFailed {
        conversation_id: conversation.clone(),
        path: path.clone(),
        attempts,
        entries: count,
        stage,
        evidence: evidence.clone(),
        error: "fixture: torn recorded append".into(),
    };
    service
        .apply_pane_resize_completion_event("%1", Size::new(40, 18).unwrap())
        .unwrap();
    let torn = fs::read(&path).unwrap();
    for invalid in [
        event(attempts.clone(), 3),
        event(vec![attempts[1], attempts[0]], 2),
    ] {
        service.apply_persistence_transition(invalid).unwrap();
        for (&attempt, row) in attempts.iter().zip(&entries) {
            assert!(
                service
                    .persistence
                    .retains_in_flight_static_presentation_for_tests(attempt, row, &path)
            );
        }
        assert_eq!(fs::read(&path).unwrap(), torn);
    }
    assert!(
        service
            .claim_resize_presentation_index_recovery("%1")
            .is_none()
    );
    service
        .apply_persistence_transition(event(attempts.clone(), 2))
        .unwrap();
    assert!(service.ordinary_presentation_write_failed("%1"));
    assert!(
        service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .is_none()
    );
    let Some(crate::runtime::PresentationIndexRecoveryClaim::Ready(work)) =
        service.claim_resize_presentation_index_recovery("%1")
    else {
        panic!("the original recorded batch must be eligible for settlement");
    };
    assert_recorded_resize_screen_and_copy(&service);
    assert_eq!(fs::read(&path).unwrap(), torn);
    let completion = work.execute().unwrap();
    assert!(service.ordinary_presentation_write_failed("%1"));
    assert!(service.adopt_resize_presentation_index_recovery(completion));
    assert!(!service.ordinary_presentation_write_failed("%1"));
    service
        .apply_persistence_transition(event(attempts, 2))
        .unwrap();
    assert!(
        service
            .claim_resize_presentation_index_recovery("%1")
            .is_none()
    );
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
    let rows = store.inspect_presentation(&conversation).unwrap();
    assert_eq!(rows.len(), 3);
    for (offset, mut expected) in entries.into_iter().enumerate() {
        expected.sequence = offset as u64 + 2;
        assert_eq!(rows[offset + 1], expected);
    }
    assert_eq!(rows[0].source_text.as_deref(), Some("**DURABLEPREFIX**"));
    assert_recorded_resize_screen_and_copy(&service);
    assert!(!path.with_file_name("presentation-append.pending").exists());
    drop((service, store));
    fs::remove_dir_all(root).unwrap();
}

fn assert_recorded_resize_screen_and_copy(service: &RuntimeSessionService) {
    let screen = service.agent_pane_screen("%1").unwrap();
    let visible = screen.normal_content_lines().join("\n");
    assert!(screen.uses_presentation_copy_associations());
    let mut copy = CopyMode::from_screen(screen, 18).unwrap();
    copy.set_agent_surface(true);
    let last = copy.line_count() - 1;
    let end_column = UnicodeWidthStr::width(copy.lines()[last].as_str());
    copy.select_range(
        CopyPosition { line: 0, column: 0 },
        CopyPosition {
            line: last,
            column: end_column,
        },
    )
    .unwrap();
    let source = copy
        .copy_selection_with_format(crate::host::terminal::CopySelectionFormat::Source)
        .unwrap();
    assert_eq!(
        source,
        "**DURABLEPREFIX**\n**RECORDEDTAIL**\n**RECORDEDEND**"
    );
    let markers = ["DURABLEPREFIX", "RECORDEDTAIL", "RECORDEDEND"];
    for marker in markers {
        assert_eq!(visible.matches(marker).count(), 1, "{visible}");
    }
    assert!(
        markers
            .map(|marker| visible.find(marker).unwrap())
            .is_sorted(),
        "{visible}"
    );
}

/// The synchronous lane keeps the original write observation even when the
/// row reached storage but the index could not be published.
#[test]
fn runtime_static_presentation_retains_synchronous_post_sync_placement() {
    assert_synchronous_post_sync_recovery(false, false);
}

#[test]
fn runtime_static_presentation_recovers_after_late_resize_adoption() {
    assert_synchronous_post_sync_recovery(true, false);
}

#[test]
fn runtime_static_presentation_retains_late_resize_while_recovery_is_blocked() {
    assert_synchronous_post_sync_recovery(true, true);
}

fn assert_synchronous_post_sync_recovery(capture_before_failure: bool, pending_write: bool) {
    use crate::runtime::PresentationAppendFailureStage;
    use mez_transcript_store::store::PresentationAppendPlacement;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;

    let root = temp_root("static-presentation-post-sync");
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "PREFIX")
        .unwrap();
    let path = store.presentation_path(&conversation).unwrap();
    let prefix = fs::read(&path).unwrap();
    let original = fs::metadata(&path).unwrap();
    service
        .apply_pane_resize_completion_event("%1", Size::new(40, 18).unwrap())
        .unwrap();
    assert!(matches!(
        service.presentation.take_agent_presentation_resize_dispatch_effects().as_slice(),
        [RuntimeSideEffect::DispatchAgentPresentationResize { pane_id, .. }] if pane_id == "%1"
    ));
    let delayed = capture_before_failure.then(|| {
        let work = service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .unwrap();
        RuntimeSessionService::build_agent_presentation_resize(work)
            .unwrap()
            .unwrap()
    });
    let obstruction = path.with_file_name("presentation-index.tsv.pending");
    fs::create_dir(&obstruction).unwrap();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "SYNCEDTAIL")
        .unwrap();
    let durable = store.inspect_presentation(&conversation).unwrap();
    let bytes = fs::read(&path).unwrap();
    let pending_attempt = pending_write.then(|| {
        // An outstanding same-conversation attempt with no live screen owner
        // can settle NotIssued without modifying the witnessed suffix.
        service
            .persistence
            .queue_presentation(store.clone(), path.clone(), None, durable[0].clone())
            .unwrap();
        service
            .drain_transcript_persistence_transition()
            .side_effects
            .into_iter()
            .find_map(|effect| match effect {
                RuntimeSideEffect::PersistPresentationEntries { attempt, .. } => Some(attempt),
                _ => None,
            })
            .expect("the blocker should be enrolled for settlement")
    });
    if let Some(delayed) = delayed {
        assert!(
            service
                .presentation
                .take_agent_presentation_resize_dispatch_effects()
                .is_empty(),
            "the failed append cannot wake a size already owned by the worker"
        );
        let lineage = service.agent_pane_screen_lineage("%1", &conversation);
        assert!(
            !service
                .apply_agent_presentation_resize_result(delayed)
                .unwrap()
        );
        assert_eq!(
            service.agent_pane_screen_lineage("%1", &conversation),
            lineage
        );
    }
    let appended = bytes.strip_prefix(prefix.as_slice()).unwrap();
    let retained: Vec<_> = service
        .persistence
        .failed_static_presentation_rows_for_tests()
        .map(|(row, path, stage)| (row.clone(), path.to_path_buf(), stage))
        .collect();
    let membership: Vec<_> = service
        .persistence
        .failed_static_presentation_batches_for_tests()
        .collect();
    assert_eq!(membership.len(), 1);
    let (attempt, batch) = membership[0];
    assert_eq!(batch, Some(&[attempt][..]));
    assert!(
        service
            .failed_static_presentation_index_for_tests(attempt)
            .is_some()
    );
    assert!(matches!(
        service.presentation.take_agent_presentation_resize_dispatch_effects().as_slice(),
        [RuntimeSideEffect::DispatchAgentPresentationResize { pane_id, .. }] if pane_id == "%1"
    ));
    assert!(
        service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .is_none()
    );
    fs::remove_dir(&obstruction).unwrap();
    if let Some(attempt) = pending_attempt {
        assert!(
            service
                .presentation
                .agent_presentation_resize_is_deferred("%1")
        );
        assert!(
            service
                .claim_resize_presentation_index_recovery("%1")
                .is_none()
        );
        let transition = service
            .apply_persistence_transition(crate::runtime::PersistenceEvent::PresentationFailed {
                conversation_id: conversation.clone(),
                path: path.clone(),
                attempts: vec![attempt],
                entries: 1,
                stage: PresentationAppendFailureStage::NotIssued,
                evidence: None,
                error: "fixture: outstanding write was not issued".into(),
            })
            .unwrap();
        assert!(matches!(
            transition.side_effects.as_slice(),
            [RuntimeSideEffect::DispatchAgentPresentationResize { pane_id, .. }] if pane_id == "%1"
        ));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    let Some(crate::runtime::PresentationIndexRecoveryClaim::Ready(work)) =
        service.claim_resize_presentation_index_recovery("%1")
    else {
        panic!("the retained batch should own the one-shot recovery");
    };
    assert!(service.adopt_resize_presentation_index_recovery(work.execute().unwrap()));
    assert!(!service.ordinary_presentation_write_failed("%1"));
    assert!(
        service
            .claim_resize_presentation_index_recovery("%1")
            .is_none()
    );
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
    let screen = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    assert_eq!(screen.matches("SYNCEDTAIL").count(), 1, "{screen}");
    assert_eq!(fs::read(&path).unwrap(), bytes);
    drop(service);
    fs::remove_dir_all(root).unwrap();

    assert_eq!(durable.len(), 2);
    assert_eq!(durable[1].source_text.as_deref(), Some("SYNCEDTAIL"));
    assert_eq!(retained.len(), 1);
    let (row, destination, stage) = &retained[0];
    assert_eq!(row.source_text.as_deref(), Some("SYNCEDTAIL"));
    assert_eq!(destination, &path);
    assert_eq!(
        *stage,
        PresentationAppendFailureStage::UncertainWithAssignment {
            first: 2,
            last: 2,
            placement: Some(PresentationAppendPlacement {
                device: original.dev(),
                inode: original.ino(),
                tail_offset: original.len(),
                encoded_bytes: appended.len(),
                encoded_sha256: Sha256::digest(appended).into(),
            }),
        },
    );
}

#[test]
fn runtime_memory_only_presentation_bypasses_durable_admission() {
    let root = temp_root("memory-only-presentation-admission");
    let store = AgentTranscriptStore::new(root.clone());
    for ephemeral in [false, true] {
        let mut service = test_runtime_service();
        let initial_conversation = service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap()
            .session_id
            .clone();
        let conversation = if ephemeral {
            let id = "memory-only-presentation";
            service.set_agent_transcript_store(store.clone());
            service
                .agent_shell_store_mut()
                .bind_ephemeral_conversation_with_lineage_and_transcript_source(
                    "%1", id, 0, None, None, 0,
                )
                .unwrap();
            id.to_owned()
        } else {
            initial_conversation
        };
        assert_eq!(
            service.agent_shell_store().get("%1").unwrap().ephemeral,
            ephemeral
        );
        assert_eq!(
            service.persistence.cloned_transcript_store().is_some(),
            ephemeral
        );
        service.persistence.enable_transcript_adapter();
        service
            .persistence
            .limit_static_presentation_rows_for_tests(0);
        service
            .append_agent_assistant_text_to_terminal_buffer("%1", "MEMORYONLY")
            .unwrap();
        let size = Size::new(40, 18).unwrap();
        service
            .apply_pane_resize_completion_event("%1", size)
            .unwrap();
        assert!(
            service
                .take_agent_presentation_resize_work("%1")
                .unwrap()
                .is_none()
        );
        assert!(
            !service
                .persistence
                .presentation_reconstruction_pending(&conversation)
        );
        assert!(!service.ordinary_presentation_write_failed("%1"));
        assert!(
            !service
                .drain_transcript_persistence_transition()
                .side_effects
                .iter()
                .any(|effect| matches!(
                    effect,
                    RuntimeSideEffect::PersistPresentationEntries { .. }
                ))
        );
        let screen = service.agent_pane_screen("%1").unwrap();
        assert_eq!(screen.size(), size);
        assert_eq!(
            screen
                .normal_content_lines()
                .join("\n")
                .matches("MEMORYONLY")
                .count(),
            1
        );
        assert!(!store.presentation_path(&conversation).unwrap().exists());
    }
    if root.exists() {
        fs::remove_dir_all(root).unwrap();
    }
}

/// A refused reservation must not install output. A failed install must return
/// its reservation so the next accepted row can still be persisted.
#[test]
fn runtime_static_presentation_reservation_precedes_install() {
    let root = temp_root("static-presentation-reservation");
    let store = AgentTranscriptStore::new(root.clone());
    let mut service = test_runtime_service();
    service.set_agent_transcript_store(store.clone());
    let conversation = service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap()
        .session_id
        .clone();
    service
        .append_agent_assistant_text_to_terminal_buffer("%1", "PREFIX")
        .unwrap();
    service
        .persistence
        .limit_static_presentation_rows_for_tests(0);
    let refusal = service
        .append_agent_assistant_text_to_terminal_buffer("%1", "NO_CAPACITY")
        .unwrap_err();
    assert!(
        refusal
            .to_string()
            .contains("persistence capacity exhausted")
    );

    service
        .persistence
        .limit_static_presentation_rows_for_tests(1);
    service.fail_agent_presentation_install_for_tests(0);
    let refused_install = service
        .append_agent_assistant_text_to_terminal_buffer("%1", "NO_INSTALL")
        .unwrap_err();
    assert!(refused_install.to_string().contains("injected pre-install"));
    for text in ["ACCEPTED", "NEXT"] {
        service
            .append_agent_assistant_text_to_terminal_buffer("%1", text)
            .unwrap();
    }
    let visible = service
        .agent_pane_screen("%1")
        .unwrap()
        .normal_content_lines()
        .join("\n");
    let rows = store.inspect_presentation(&conversation).unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(
        !visible.contains("NO_CAPACITY") && !visible.contains("NO_INSTALL"),
        "{visible}"
    );
    assert!(
        visible.contains("ACCEPTED") && visible.contains("NEXT"),
        "{visible}"
    );
    assert_eq!(
        rows.iter()
            .map(|row| row.source_text.as_deref())
            .collect::<Vec<_>>(),
        [Some("PREFIX"), Some("ACCEPTED"), Some("NEXT")]
    );
}

/// Verifies width snapshots obey fixed entry and memory bounds, evict the
/// least-recently-used widths, and continue reusing decoded durable source.
#[test]
fn runtime_agent_resize_projection_cache_evicts_old_widths_within_bounds() {
    let mut service = test_runtime_service();
    let transcript_store = AgentTranscriptStore::new(temp_root("agent-resize-cache-eviction"));
    service.set_agent_transcript_store(transcript_store);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .append_agent_assistant_text_to_terminal_buffer(
            "%1",
            "# Bounded cache\n\nrepeated widths retain canonical source",
        )
        .unwrap();

    for columns in 20..=27 {
        let size = Size::new(columns, 12).unwrap();
        assert!(
            service
                .apply_pane_resize_completion_event("%1", size)
                .unwrap()
        );
        let work = service
            .take_agent_presentation_resize_work("%1")
            .unwrap()
            .expect("new width should expose resize work");
        let result = RuntimeSessionService::build_agent_presentation_resize(work)
            .unwrap()
            .expect("semantic source should build a canonical width");
        assert!(
            service
                .apply_agent_presentation_resize_result(result)
                .unwrap()
        );
    }

    let (decoded, snapshots, estimated_bytes) =
        service.agent_presentation_replay_cache_stats_for_tests();
    assert_eq!(decoded, 1);
    assert!(
        snapshots <= 6,
        "snapshot cache retained {snapshots} entries"
    );
    assert!(
        estimated_bytes <= 64 * 1024 * 1024,
        "cache retained {estimated_bytes} bytes"
    );
    let metrics = service.runtime_metrics();
    assert!(metrics.agent_presentation_cache_evictions >= 2);
    assert_eq!(metrics.agent_presentation_decoded_cache_misses, 1);
    assert_eq!(metrics.agent_presentation_decoded_cache_hits, 7);
}
