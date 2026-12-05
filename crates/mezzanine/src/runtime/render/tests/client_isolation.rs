//! Exact-client runtime presentation isolation regressions.

use super::super::{RuntimePresentationComponent, default_runtime_agent_prompt_input};
use crate::host::terminal::CopyMode;
use crate::runtime::PaneSurfaceKind;
use mez_core::ids::ClientId;
use mez_mux::layout::Size;
use mez_terminal::TerminalScreen;

/// Verifies switching the compatibility projection preserves each client's
/// prefix, error, and copy-mode state without leaking it to another client.
#[test]
fn client_presentation_projection_isolates_transient_interaction_state() {
    let first = ClientId::new('c', 1);
    let second = ClientId::new('c', 2);
    let key = ("%1".to_string(), PaneSurfaceKind::Process);
    let screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 16).unwrap();
    let copy_mode = CopyMode::from_visible_screen(&screen, 4).unwrap();
    let mut presentation = RuntimePresentationComponent::default();

    presentation.activate_client_state(&first);
    presentation.primary_prefix_key_pending = true;
    presentation.primary_error_status_overlay = Some("first-error".to_string());
    presentation
        .copy
        .active_copy_modes
        .insert(key.clone(), copy_mode);
    presentation.capture_projected_client_state();

    presentation.activate_client_state(&second);
    assert!(!presentation.primary_prefix_key_pending);
    assert!(presentation.primary_error_status_overlay.is_none());
    assert!(presentation.copy.active_copy_modes.is_empty());
    presentation.primary_error_status_overlay = Some("second-error".to_string());
    presentation.capture_projected_client_state();

    presentation.activate_client_state(&first);
    assert!(presentation.primary_prefix_key_pending);
    assert_eq!(
        presentation.primary_error_status_overlay.as_deref(),
        Some("first-error")
    );
    assert!(presentation.copy.active_copy_modes.contains_key(&key));

    presentation.activate_client_state(&second);
    assert!(!presentation.primary_prefix_key_pending);
    assert_eq!(
        presentation.primary_error_status_overlay.as_deref(),
        Some("second-error")
    );
    assert!(presentation.copy.active_copy_modes.is_empty());
}

/// Verifies detaching one client drops only that client's transient state.
#[test]
fn removing_client_presentation_retains_other_client_state() {
    let first = ClientId::new('c', 3);
    let second = ClientId::new('c', 4);
    let mut presentation = RuntimePresentationComponent::default();

    presentation.activate_client_state(&first);
    presentation.primary_prefix_key_pending = true;
    presentation.capture_projected_client_state();
    presentation.activate_client_state(&second);
    presentation.primary_error_status_overlay = Some("retained".to_string());
    presentation.capture_projected_client_state();

    presentation.remove_client_state(&first);
    assert!(!presentation.client_states.contains_key(&first));
    presentation.activate_client_state(&second);
    assert_eq!(
        presentation.primary_error_status_overlay.as_deref(),
        Some("retained")
    );
}

/// Verifies pane-agent drafts are client-local and pane teardown removes the
/// matching draft and copy state from every retained client.
#[test]
fn client_agent_drafts_are_isolated_and_removed_with_their_pane() {
    let first = ClientId::new('c', 5);
    let second = ClientId::new('c', 6);
    let key = ("%1".to_string(), PaneSurfaceKind::Process);
    let screen = TerminalScreen::new(Size::new(20, 4).unwrap(), 16).unwrap();
    let copy_mode = CopyMode::from_visible_screen(&screen, 4).unwrap();
    let mut presentation = RuntimePresentationComponent::default();

    presentation.activate_client_state(&first);
    let mut first_prompt = default_runtime_agent_prompt_input();
    first_prompt.prompt.buffer.set_line("first draft");
    presentation
        .agent_prompt_inputs
        .insert("%1".to_string(), first_prompt.into());
    presentation
        .copy
        .active_copy_modes
        .insert(key.clone(), copy_mode.clone());
    presentation.capture_projected_client_state();

    presentation.activate_client_state(&second);
    let mut second_prompt = default_runtime_agent_prompt_input();
    second_prompt.prompt.buffer.set_line("second draft");
    presentation
        .agent_prompt_inputs
        .insert("%1".to_string(), second_prompt.into());
    presentation
        .copy
        .active_copy_modes
        .insert(key.clone(), copy_mode);
    presentation.capture_projected_client_state();

    presentation.activate_client_state(&first);
    assert_eq!(
        presentation.agent_prompt_inputs["%1"].prompt.buffer.line(),
        "first draft"
    );
    presentation.remove_pane_state_for_all_clients("%1");

    for client_id in [&first, &second] {
        presentation.activate_client_state(client_id);
        assert!(!presentation.agent_prompt_inputs.contains_key("%1"));
        assert!(!presentation.copy.active_copy_modes.contains_key(&key));
    }
}

/// Projecting a retained client before its next input must not expose an old
/// catalog, even though its exact editable draft still belongs to that client.
#[test]
fn client_isolation_hides_stale_selector_hints_before_input() {
    use crate::ui::selector::{SelectorExtraCandidate, SelectorSurface};
    use mez_mux::selector::{SelectorCandidate, SelectorCandidateKind};

    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let first = service
        .attach_primary("first", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    let second = ClientId::new('c', 99);
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .hold_agent_prompt_selector_refresh_for_tests("%1")
        .send(vec![SelectorExtraCandidate::new(
            SelectorSurface::AgentCommand,
            "$",
            SelectorCandidate::new("$retained-fixture", SelectorCandidateKind::Value, true),
        )])
        .unwrap();
    service
        .apply_attached_agent_prompt_input_for_pane(&first, "%1", b"$retained-fix")
        .unwrap();
    let installed = &service.presentation.agent_prompt_inputs["%1"].prompt;
    let projected = service.agent_prompt_for_render("%1");
    assert!(!installed.selector_catalog_for_tests().is_empty());
    assert_eq!(
        installed.selector_catalog_for_tests().as_ptr(),
        projected.selector_catalog_for_tests().as_ptr(),
        "an unchanged render projection must not copy the catalog"
    );
    assert!(
        service
            .agent_prompt_for_render("%1")
            .render_with_shadow_hint()
            .contains("$retained-fixture")
    );

    service.presentation.activate_client_state(&second);
    service
        .show_primary_notice_overlay(vec!["second client".into()])
        .unwrap();
    service.set_project_trust_store(Default::default(), None);
    service.presentation.activate_client_state(&first);
    let projected = service.agent_prompt_for_render("%1");
    assert_eq!(projected.buffer.line(), "$retained-fix");
    assert!(projected.rendered_shadow_hint_columns().is_none());
    assert!(service.primary_error_status_overlay().is_none());
    service.presentation.activate_client_state(&second);
    assert!(service.presentation.agent_prompt_inputs.is_empty());
    assert_eq!(
        service.primary_error_status_overlay(),
        Some("mez: second client")
    );
}

/// Active cycling carries a full matching plan. Rendering cannot copy it or
/// allow a later Tab to mutate the already captured editor state.
#[test]
fn client_projection_shares_active_selector_until_input_changes_it() {
    use crate::ui::selector::{SelectorExtraCandidate, SelectorSurface};
    use mez_mux::selector::{SelectorCandidate, SelectorCandidateKind};

    let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
    let client = service
        .attach_primary("primary", true, Size::new(80, 24).unwrap(), 120)
        .unwrap();
    service
        .agent_shell_store_mut()
        .enter_or_resume("%1")
        .unwrap();
    service
        .hold_agent_prompt_selector_refresh_for_tests("%1")
        .send(
            (0..200)
                .map(|index| {
                    SelectorExtraCandidate::new(
                        SelectorSurface::AgentCommand,
                        "$",
                        SelectorCandidate::new(
                            format!("$retained-{index:03}"),
                            SelectorCandidateKind::Value,
                            true,
                        )
                        .with_detail("x".repeat(1024)),
                    )
                })
                .collect(),
        )
        .unwrap();
    for input in [b"$retained-".as_slice(), b"\t"] {
        service
            .apply_attached_agent_prompt_input_for_pane(&client, "%1", input)
            .unwrap();
    }
    let held = service.agent_prompt_for_render("%1");
    let selected = held.selector.as_ref().unwrap();
    assert_eq!(selected.plan.candidates.len(), 200);
    let snapshot = held.render_snapshot();
    for _ in 0..4 {
        let projected = service.agent_prompt_for_render("%1");
        assert_eq!(projected.render_snapshot(), snapshot);
        assert_eq!(
            projected
                .selector
                .as_ref()
                .unwrap()
                .plan
                .candidates
                .as_ptr(),
            selected.plan.candidates.as_ptr()
        );
    }
    service
        .apply_attached_agent_prompt_input_for_pane(&client, "%1", b"\t")
        .unwrap();
    let next = service.agent_prompt_for_render("%1");
    assert_eq!(selected.selected_index, 0);
    assert_eq!(next.selector.as_ref().unwrap().selected_index, 1);
    assert_ne!(held.buffer.line(), next.buffer.line());
}

/// Verifies capturing a client projection shares untouched pane prompt storage
/// rather than duplicating its editable draft payload.
#[test]
fn client_projection_shares_untouched_prompt_storage() {
    let client = ClientId::new('c', 7);
    let mut presentation = RuntimePresentationComponent::default();

    presentation.activate_client_state(&client);
    let mut prompt = default_runtime_agent_prompt_input();
    prompt.prompt.buffer.set_line("retained draft");
    presentation
        .agent_prompt_inputs
        .insert("%retained".to_string(), prompt.into());
    presentation.capture_projected_client_state();

    let stored = presentation.client_states[&client]
        .agent_prompt_inputs
        .get("%retained")
        .unwrap();
    let projected = presentation.agent_prompt_inputs.get("%retained").unwrap();
    assert!(stored.shares_storage_with(projected));
    assert_eq!(projected.prompt.buffer.line(), "retained draft");

    presentation
        .agent_prompt_inputs
        .get_mut("%retained")
        .unwrap()
        .prompt
        .buffer
        .set_line("edited draft");
    assert_eq!(
        presentation.client_states[&client].agent_prompt_inputs["%retained"]
            .prompt
            .buffer
            .line(),
        "retained draft"
    );
    assert_eq!(
        presentation.agent_prompt_inputs["%retained"]
            .prompt
            .buffer
            .line(),
        "edited draft"
    );
}
