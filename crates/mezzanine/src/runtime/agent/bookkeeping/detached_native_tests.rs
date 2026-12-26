//! Failure scope for a checked append of late shell evidence.

use super::*;
use crate::runtime::{RuntimeNativeShellOutcome, RuntimeNativeWorkerRetirement};
use crate::test_support::runtime::RuntimeServiceFixture;
use mez_agent::{AgentTurnState, AgentTurnTrigger, ShellExecutionOutput};

/// The inline writer can refuse the original late row without blocking new
/// completion owners. Required archival failures still close admission.
#[test]
fn late_native_inline_append_refusal_does_not_inhibit_independent_admission() {
    let root =
        std::env::temp_dir().join(format!("mez-late-archive-{}", new_token_usage_event_id()));
    std::fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let cleanup = Cleanup(root.clone());
    for diagnostic in [true, false] {
        let mut service = RuntimeServiceFixture::new()
            .control_socket(root.join("control.sock"))
            .build();
        let store =
            crate::storage::transcript::AgentTranscriptStore::new(root.join(if diagnostic {
                "late"
            } else {
                "required"
            }));
        let turn = AgentTurnRecord {
            turn_id: "stopped-turn".into(),
            conversation_id: "original-conversation".into(),
            agent_id: "agent-1".into(),
            pane_id: "%1".into(),
            trigger: AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 1,
            deadline_at_unix_millis: 0,
            policy_profile: "default".into(),
            model_profile: "default".into(),
            parent_turn_id: None,
            state: AgentTurnState::Interrupted,
            cooperation_mode: None,
            initial_capability: None,
        };
        let read = RuntimeBookkeepingTranscriptReadWork {
            store: store.clone(),
            conversation_id: turn.conversation_id.clone(),
            pane_id: turn.pane_id.clone(),
            turn_id: turn.turn_id.clone(),
            transcript_entries: 0,
            transcript_high_water: 0,
            compaction_epoch: 0,
            committed_prefix_required: false,
            pending: Vec::new(),
            occurrences: BTreeSet::new(),
            budget_root: None,
            joined_terminal: false,
            reuse_terminal: false,
            frozen_completion: true,
        };
        let outcome = RuntimeNativeShellOutcome {
            turn_id: turn.turn_id.clone(),
            action_id: "action".into(),
            marker: "attempt".into(),
            command: "printf evidence".into(),
            started_at_unix_ms: 1,
            sandbox_capability: None,
            capability_probe_only: false,
            launch_counts: None,
            direct_workload_cleanup_verified: true,
            worker_retirement: RuntimeNativeWorkerRetirement::JoinedWithOutcome,
            budget_worker_join: None,
            result: Ok(ShellExecutionOutput::new(
                Some(0),
                "evidence".into(),
                String::new(),
                false,
                false,
            )),
        };
        let mut candidate =
            RuntimeSessionService::detached_native_bookkeeping_candidate(&turn, read, &outcome)
                .unwrap();
        // Same failing append, differing only in the actor-assigned purpose.
        candidate.detached_native_diagnostic = diagnostic;
        let issued = service
            .persistence
            .retain_completion_bookkeeping_candidate(candidate)
            .unwrap();
        let witness = issued.witness();
        store.fail_transcript_append_attempts(u8::MAX);
        let failure = service
            .complete_completion_candidate_inline(witness.generation())
            .unwrap_err();
        assert_eq!(failure.kind(), crate::MezErrorKind::Io);
        assert!(witness.checked_source().failure().is_some());
        assert!(!witness.checked_source().append_settled());
        assert_eq!(
            service.ensure_completion_admission_open().is_ok(),
            diagnostic
        );
    }
    drop(cleanup);
    assert!(!root.exists());
}
