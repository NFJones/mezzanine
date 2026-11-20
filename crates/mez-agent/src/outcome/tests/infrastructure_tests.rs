//! Infrastructure classification must not interpret quoted tool/source text as
//! runtime provenance. Keep genuine dispatch failures terminal without blocking
//! correction of patch, network, or tool diagnostics containing the same words.

use super::*;

#[test]
fn infrastructure_failures_require_canonical_runtime_diagnostics() {
    for (code, message, infrastructure) in [
        ("not_found", "pane process not found", true),
        ("not_found", "shell_dispatch: pane process not found", true),
        (
            "not_found",
            "readiness_probe_dispatch: pane process not found",
            true,
        ),
        ("not_found", "shell_dispatch: missing runtime owner", true),
        ("not_found", "PANE PROCESS NOT FOUND", true),
        (
            "not_found",
            "sandbox_capability_probe: pane process not found",
            true,
        ),
        (
            "not_found",
            "bubblewrap_path_resolution: pane process not found. Run `mez sandbox status --verbose` to inspect the executable, authority, and configuration remedies.",
            true,
        ),
        (
            "bubblewrap_probe_write_failed",
            "pane input write failed while sending Bubblewrap capability probe: pane process not found. Run `mez sandbox status --verbose` to inspect the executable, authority, and configuration remedies.",
            true,
        ),
        (
            "seatbelt_probe_write_failed",
            "pane input write failed while sending Seatbelt capability probe: pane process not found",
            true,
        ),
        (
            "bubblewrap_probe_write_failed",
            "pane input write failed while sending Bubblewrap capability probe: broken pipe",
            false,
        ),
        (
            "seatbelt_probe_write_failed",
            "pane input write failed while sending Seatbelt capability probe: quoted \"pane process not found\"",
            false,
        ),
        (
            "pane_input_write_failed",
            "pane input write failed while sending shell action: pane process not found",
            true,
        ),
        (
            "pane_input_write_failed",
            "pane input write failed while sending shell readiness probe: pane process not found",
            true,
        ),
        (
            "pane_input_write_failed",
            "pane input write failed while sending shell action: broken pipe",
            false,
        ),
        (
            "pane_input_write_failed",
            "pane input write failed while sending shell action: quoted \"pane process not found\"",
            false,
        ),
        ("native_patch_partial", "pane process not found", false),
        (
            "native_patch_unexecuted",
            "shell_dispatch: missing file",
            false,
        ),
        ("mcp_tool_error", "pane process not found", false),
        (
            "not_found",
            "apply_patch: file pane process not found.rs does not exist",
            false,
        ),
        (
            "invalid_params",
            "apply_patch: failed old context follows:\napply_patch: shell_dispatch: pane process not found",
            false,
        ),
    ] {
        let result = ActionResult::failed(
            &turn(),
            &shell_action(),
            ActionStatus::Failed,
            code,
            message,
        )
        .unwrap();
        assert_eq!(
            runtime_action_result_is_runtime_infrastructure_failure(&result),
            infrastructure,
            "{code}: {message}"
        );
        if infrastructure {
            assert!(!runtime_action_result_is_feedback_candidate(&result));
        } else if code == "pane_input_write_failed" {
            assert!(runtime_action_result_is_feedback_candidate(&result));
        }
    }
}

/// Probe failures are generally correctable for a patch, but a complete
/// missing-pane producer diagnostic must remain terminal for that action too.
#[test]
fn sandbox_probe_missing_pane_is_terminal_for_patch_actions() {
    let action = AgentAction {
        id: "probe-patch".into(),
        payload: AgentActionPayload::ApplyPatch {
            patch: "*** Begin Patch\n*** End Patch".into(),
            strip: None,
        },
    };
    for (code, message) in [
        (
            "not_found",
            "sandbox_capability_probe: pane process not found",
        ),
        (
            "not_found",
            "bubblewrap_path_resolution: pane process not found",
        ),
        (
            "bubblewrap_probe_write_failed",
            "pane input write failed while sending Bubblewrap capability probe: pane process not found",
        ),
        (
            "seatbelt_probe_write_failed",
            "pane input write failed while sending Seatbelt capability probe: pane process not found",
        ),
    ] {
        let result =
            ActionResult::failed(&turn(), &action, ActionStatus::Failed, code, message).unwrap();
        assert!(
            !runtime_action_result_is_feedback_candidate(&result),
            "{code}"
        );
        let mut ordinary = result;
        ordinary.error.as_mut().unwrap().message =
            message.replace("pane process not found", "broken pipe");
        assert!(
            runtime_action_result_is_feedback_candidate(&ordinary),
            "{code}"
        );
    }
}

/// Partial native results retain positive effects and no-replay metadata while
/// the diagnostic remains eligible for fresh-context model correction. Neither
/// a quoted source string nor unused bounded retry capacity may end this turn.
#[test]
fn patch_source_excerpt_allows_correction_without_erasing_partial_effects() {
    let action = AgentAction {
        id: "partial-patch".into(),
        payload: AgentActionPayload::ApplyPatch {
            patch: "*** Begin Patch\n*** End Patch".into(),
            strip: None,
        },
    };
    for code in [
        "native_patch_partial",
        "native_patch_unexecuted",
        "invalid_params",
    ] {
        let mut result = ActionResult::failed(
            &turn(),
            &action,
            ActionStatus::Failed,
            code,
            "apply_patch: hunk did not match: input_delivery.rs\n\
             apply_patch: failure_code=HUNK_CONTEXT_AMBIGUOUS\n\
             apply_patch: current file context follows:\n\
             apply_patch: 83: \"pane process not found\",",
        )
        .unwrap();
        if code.starts_with("native_patch_") {
            let partial = code == "native_patch_partial";
            result.structured_content_json = Some(serde_json::json!({
                "execution_target": "native_runtime",
                "effect_certainty": if partial { "partial" } else { "unexecuted" },
                "automatic_replay_allowed": false,
                "confirmed_endpoints": if partial { vec![serde_json::json!({"path":"earlier.rs"})] } else { Vec::new() },
            }).to_string());
        } else {
            result.content.push(ActionContentBlock::text(
                result.error.as_ref().unwrap().message.clone(),
            ));
        }
        let original = result.clone();
        assert!(
            runtime_action_result_is_feedback_candidate(&result),
            "{code}"
        );
        let mut execution = execution();
        execution.terminal_state = AgentTurnState::Failed;
        execution.final_turn = true;
        execution.action_results.push(result);
        assert!(runtime_execution_can_feed_failure_to_model(&execution));
        assert_eq!(
            runtime_action_feedback_admission_reason(&execution),
            "admission_eligible"
        );
        assert!(runtime_execution_uses_unbounded_apply_patch_recovery(
            &execution
        ));
        assert_eq!(execution.action_results[0], original);

        // Policy/user boundaries and an unfinished sibling still inhibit
        // admission even when the patch diagnostic contains correctable text.
        for code in [
            "forbidden",
            "policy_forbidden",
            "approval_denied",
            "cancelled",
        ] {
            let mut blocked = execution.clone();
            blocked.action_results[0].error.as_mut().unwrap().code = code.into();
            assert!(!runtime_execution_can_feed_failure_to_model(&blocked));
        }
        execution.action_results.push(ActionResult::running(
            &turn(),
            &shell_action(),
            Vec::new(),
            None,
        ));
        assert!(!runtime_execution_can_feed_failure_to_model(&execution));
    }
}
