//! Actor filesystem-attempt ownership against real canonical execution slots.
//!
//! Direct fixtures register running results without shell lowering to isolate
//! actor queue, claim, cancellation and outcome ownership. Focused child modules
//! exercise actual asynchronous producers, exact leases and durable retirement;
//! selector cases additionally accept real provider batches before execution.

use super::*;
use crate::runtime::processes::native_patch::worker::NativePatchWorkerOutcome;
#[cfg(target_os = "linux")]
use crate::runtime::processes::native_patch::worker::{
    NativePatchWorkerRequest, execute_native_patch,
};
use mez_agent::native_action::NativeEffectCertainty;
use std::sync::Arc;

/// Exact canonical actor fixture, without a native effect producer at setup.
struct Fixture {
    /// Runtime actor state holding canonical groups and action slots.
    service: RuntimeSessionService,
    /// Original running turn, independent of later current projections.
    turn: AgentTurnRecord,
    /// Actual authored action in the original execution group.
    action: mez_agent::AgentAction,
    /// Complete original group supplied to native queue admission.
    execution: mez_agent::AgentTurnExecution,
    /// Unique private fixture subtree.
    root: PathBuf,
    /// Budget tests retain the subtree on unwind until explicit reader/actor
    /// retirement and binding-lease release have been positively observed.
    retain_root: bool,
}

impl Fixture {
    /// Admits a saved turn with its original store already installed. Installing
    /// a store after admission must not change the turn's captured save policy.
    fn with_transcript_store(directory: &str) -> Self {
        Self::with_context_and_store(
            Some(directory),
            false,
            |root| {
                vec![mez_agent::AgentAction {
                    id: "native-file".into(),
                    payload: mez_agent::AgentActionPayload::ApplyPatch {
                        patch: format!(
                            "*** Begin Patch\n*** Add File: {}\n+native data\n*** End Patch",
                            root.join("file").display(),
                        ),
                        strip: None,
                    },
                }]
            },
            |_, _| {},
        )
    }

    /// Installs a real canonical pending patch slot and explicit path authority.
    /// The pane root is a fixture process; queue/claim starts no patch child.
    fn new() -> Self {
        Self::with_owned_directory(false)
    }

    /// Establishes optional owned navigation before starting the original turn.
    fn with_owned_directory(owned_directory: bool) -> Self {
        Self::with_patch(owned_directory, |root| {
            format!(
                "*** Begin Patch\n*** Add File: {}\n+native data\n*** End Patch",
                root.join("file").display(),
            )
        })
    }

    /// Installs one canonical source with purpose-specific patch semantics.
    fn with_patch(owned_directory: bool, patch: impl FnOnce(&std::path::Path) -> String) -> Self {
        Self::with_actions(owned_directory, |root| {
            vec![mez_agent::AgentAction {
                id: "native-file".into(),
                payload: mez_agent::AgentActionPayload::ApplyPatch {
                    patch: patch(root),
                    strip: None,
                },
            }]
        })
    }

    /// Installs one actual authored group with optional earlier inert siblings.
    /// The first patch is the fixture's effect owner; all results start running.
    fn with_actions(
        owned_directory: bool,
        actions: impl FnOnce(&std::path::Path) -> Vec<mez_agent::AgentAction>,
    ) -> Self {
        Self::with_context(owned_directory, actions, |_, _| {})
    }

    /// Prepares canonical source before the original patch assistant is accepted.
    /// Fixture source may include imported-boundary or actual compaction cases.
    fn with_context(
        owned_directory: bool,
        actions: impl FnOnce(&std::path::Path) -> Vec<mez_agent::AgentAction>,
        prepare: impl FnOnce(&mut RuntimeSessionService, &AgentTurnRecord),
    ) -> Self {
        Self::with_context_and_store(None, owned_directory, actions, prepare)
    }

    /// Captures the optional original archive before constructing the turn;
    /// later controlled source preparation cannot invent its admitted target.
    fn with_context_and_store(
        directory: Option<&str>,
        owned_directory: bool,
        actions: impl FnOnce(&std::path::Path) -> Vec<mez_agent::AgentAction>,
        prepare: impl FnOnce(&mut RuntimeSessionService, &AgentTurnRecord),
    ) -> Self {
        Self::with_history_and_context(directory, owned_directory, actions, |_| {}, prepare)
    }

    /// Prepares actual earlier tasks before admitting the native task. History
    /// setup precedes this task's explicit permissions and source capture, so a
    /// configured provider cannot replace its already admitted authority.
    fn with_history_and_context(
        directory: Option<&str>,
        owned_directory: bool,
        actions: impl FnOnce(&std::path::Path) -> Vec<mez_agent::AgentAction>,
        history: impl FnOnce(&mut RuntimeSessionService),
        prepare: impl FnOnce(&mut RuntimeSessionService, &AgentTurnRecord),
    ) -> Self {
        let root = temp_root("native-filesystem-attempt");
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let mut service = test_runtime_service();
        if let Some(directory) = directory {
            service.set_agent_transcript_store(AgentTranscriptStore::new(root.join(directory)));
        }
        service
            .start_initial_pane_process_with_launch_context(Some("cat"), Some(&root), None)
            .unwrap();
        service.set_agent_native_shell_mode_for_tests("%1");
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        if owned_directory {
            let owned = root.join("owned");
            fs::create_dir(&owned).unwrap();
            service
                .agent_shell_store_mut()
                .ensure_session("%1")
                .unwrap()
                .record_native_working_directory(owned, 0)
                .unwrap();
        }
        history(&mut service);
        let permissions = crate::runtime::config::runtime_configured_permissions_from_config(
            &serde_json::json!({"permissions":{"read_scopes":[root],"write_scopes":[root]}}),
        )
        .unwrap();
        service
            .integration
            .replace_configured_permissions(permissions);
        service.permission_policy_mut().set_approval_bypass(true);
        let started = service
            .start_agent_prompt_turn("%1", "create a native file")
            .unwrap();
        let turn = service
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == started.turn_id)
            .cloned()
            .unwrap();
        service.remove_pending_agent_provider_task(&turn.turn_id);
        let actions = actions(&root);
        let action = actions
            .iter()
            .find(|action| {
                matches!(
                    action.payload,
                    mez_agent::AgentActionPayload::ApplyPatch { .. }
                )
            })
            .unwrap()
            .clone();
        let results = actions
            .iter()
            .map(|action| mez_agent::ActionResult::running(&turn, action, Vec::new(), None))
            .collect();
        let execution = mez_agent::AgentTurnExecution {
            request: runtime_model_request_fixture_for_agent(&turn.turn_id, &turn.agent_id),
            response: mez_agent::ModelResponse {
                provider: "runtime-batch".into(),
                model: "test".into(),
                raw_text: "native filesystem fixture".into(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: Some(mez_agent::MaapBatch {
                    rationale: "native actor ownership".into(),
                    actions,
                }),
                provider_transcript_events: Vec::new(),
            },
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: Default::default(),
            action_results: results,
            final_turn: false,
            terminal_state: AgentTurnState::Running,
        };
        prepare(&mut service, &turn);
        append_test_execution_assistant_context(&mut service, &turn, &execution);
        service
            .agent_turn_executions_mut()
            .insert(turn.turn_id.clone(), execution.clone());
        Self {
            service,
            turn,
            action,
            execution,
            root,
            retain_root: false,
        }
    }

    /// Registers the actual original canonical slot, without shell lowering.
    fn queue(&mut self) -> crate::runtime::agent::native_filesystem::NativeFilesystemAttempt {
        self.service
            .queue_native_filesystem_action(&self.turn, &self.action, &self.execution)
            .unwrap()
    }

    /// Installs a distinct current response and presentation CID while the
    /// original turn/registered filesystem owner remains live. This isolates
    /// projection changes from actual cancellation or a replacement actor.
    fn advance_projection(&mut self) {
        let mut next = self.execution.clone();
        let action = mez_agent::AgentAction {
            id: "later-view".into(),
            payload: mez_agent::AgentActionPayload::Say {
                text: "later response".into(),
                content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string(),
                status: mez_agent::SayStatus::Progress,
            },
        };
        next.response.raw_text = "later provider response".into();
        next.response.action_batch.as_mut().unwrap().actions = vec![action.clone()];
        next.action_results = vec![mez_agent::ActionResult::running(
            &self.turn,
            &action,
            Vec::new(),
            None,
        )];
        append_test_execution_assistant_context(&mut self.service, &self.turn, &next);
        self.service
            .agent_turn_executions_mut()
            .insert(self.turn.turn_id.clone(), next);
        self.service
            .agent_shell_store_mut()
            .ensure_session("%1")
            .unwrap()
            .session_id = "later-presentation-cid".into();
    }
}
impl Drop for Fixture {
    /// Stops only the fixture root and removes its unique owned subtree.
    fn drop(&mut self) {
        let _ = self.service.terminate_all_pane_processes();
        if self.retain_root {
            eprintln!(
                "native budget filesystem fixture retained pending verified cleanup: {}",
                self.root.display()
            );
            return;
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A real admitted canonical slot can be claimed once; a duplicate claim and
/// duplicate original-slot queue cannot create another producer or transaction.
/// Physical worker integration below is conditional on supported root evidence.
#[test]
fn native_filesystem_actor_claims_exact_original_slot_once() {
    let mut fixture = Fixture::new();
    let attempt = fixture.queue();
    assert!(
        fixture
            .service
            .queue_native_filesystem_action(&fixture.turn, &fixture.action, &fixture.execution)
            .is_err()
    );
    let dispatch = fixture
        .service
        .claim_native_filesystem_action(&attempt)
        .unwrap()
        .unwrap();
    assert_eq!(dispatch.work.owner.turn.turn_id, fixture.turn.turn_id);
    assert_eq!(dispatch.work.owner.action, fixture.action);
    assert!(
        fixture
            .service
            .claim_native_filesystem_action(&attempt)
            .unwrap()
            .is_none()
    );
    assert!(
        fixture
            .service
            .take_unissued_native_filesystem_owner(&attempt)
            .is_err()
    );
    assert!(!fixture.root.join("file").exists());
}

/// Matching numeric labels from another actor allocation cannot claim work or
/// read its scopes. The real original owner remains independently claimable.
#[test]
fn native_filesystem_actor_rejects_foreign_allocation_attempts() {
    let mut first = Fixture::new();
    let first_attempt = first.queue();
    let mut second = Fixture::new();
    let second_attempt = second.queue();
    assert_ne!(first_attempt, second_attempt);
    assert!(
        second
            .service
            .claim_native_filesystem_action(&first_attempt)
            .unwrap()
            .is_none()
    );
    assert!(
        second
            .service
            .claim_native_filesystem_action(&second_attempt)
            .unwrap()
            .is_some()
    );
    assert!(
        first
            .service
            .claim_native_filesystem_action(&first_attempt)
            .unwrap()
            .is_some()
    );
}

/// Changed authored payloads cannot reuse an old canonical slot at queue time.
/// Changing the current execution before claim rejects that queued owner with
/// explicit unissued failure evidence instead of silently rebasing its effects.
#[test]
fn native_filesystem_actor_rejects_changed_original_action_and_group() {
    let mut fixture = Fixture::new();
    let mut different = fixture.action.clone();
    if let mez_agent::AgentActionPayload::ApplyPatch { patch, .. } = &mut different.payload {
        patch.push('\n');
    }
    assert!(
        fixture
            .service
            .queue_native_filesystem_action(&fixture.turn, &different, &fixture.execution)
            .is_err()
    );
    let attempt = fixture.queue();
    fixture
        .service
        .agent_turn_executions_mut()
        .get_mut(&fixture.turn.turn_id)
        .unwrap()
        .response
        .action_batch
        .as_mut()
        .unwrap()
        .actions[0] = different;
    assert!(
        fixture
            .service
            .claim_native_filesystem_action(&attempt)
            .is_err()
    );
    assert!(
        fixture
            .service
            .native_filesystem_attempt_failure(&attempt)
            .is_some()
    );
    let owner = fixture
        .service
        .take_unissued_native_filesystem_owner(&attempt)
        .unwrap();
    assert_eq!(owner.owner.action, fixture.action);
    assert!(!fixture.root.join("file").exists());
}

/// The ordinary actor cancellation prefix reaches a queued filesystem fence.
/// No claim can start after that cancellation, and only the known unissued
/// metadata may transfer for refusal settlement; no worker outcome is invented.
#[test]
fn native_filesystem_actor_cancellation_prevents_unissued_work() {
    let mut fixture = Fixture::new();
    let attempt = fixture.queue();
    fixture
        .service
        .request_agent_worker_cancellation_for_turn(&fixture.turn.turn_id);
    assert!(
        fixture
            .service
            .claim_native_filesystem_action(&attempt)
            .is_err()
    );
    assert!(
        fixture
            .service
            .take_unissued_native_filesystem_owner(&attempt)
            .is_ok()
    );
    assert!(
        fixture
            .service
            .claim_native_filesystem_action(&attempt)
            .unwrap()
            .is_none()
    );
    assert!(!fixture.root.join("file").exists());
}

/// Actual descriptor-worker results retain their original immutable allocation
/// once. Cancellation after positive completion does not erase known effects;
/// repeated delivery of the same producer object is idempotent, not replay.
#[cfg(target_os = "linux")]
#[test]
fn native_filesystem_actor_retains_actual_worker_outcome_after_cancellation() {
    let mut fixture = Fixture::new();
    let attempt = fixture.queue();
    let dispatch = fixture
        .service
        .claim_native_filesystem_action(&attempt)
        .unwrap()
        .unwrap();
    let request = NativePatchWorkerRequest {
        identity: dispatch.work.identity.clone(),
        root: dispatch.work.source.capture_root().unwrap(),
        scopes: dispatch.scopes,
        fence: dispatch.fence,
    };
    let outcome = Arc::new(execute_native_patch(
        request,
        crate::runtime::agent::native_filesystem::authority::RuntimeNativeFilesystemAuthority::new(
            &mut fixture.service,
            &attempt,
        ),
        |_| {},
    ));
    assert_eq!(outcome.result.certainty, NativeEffectCertainty::Confirmed);
    fixture.advance_projection();
    fixture
        .service
        .request_agent_worker_cancellation_for_turn(&fixture.turn.turn_id);
    assert!(
        fixture
            .service
            .retain_native_filesystem_outcome(&attempt, Arc::clone(&outcome))
            .unwrap()
    );
    assert!(
        !fixture
            .service
            .retain_native_filesystem_outcome(&attempt, Arc::clone(&outcome))
            .unwrap()
    );
    let retained = fixture
        .service
        .retained_native_filesystem_outcome(&attempt)
        .unwrap();
    assert!(Arc::ptr_eq(&retained, &outcome));
    assert_eq!(retained.receipts.len(), 1);
    assert_eq!(
        fs::read(fixture.root.join("file")).unwrap(),
        b"native data\n"
    );
    assert!(
        fixture
            .service
            .take_unissued_native_filesystem_owner(&attempt)
            .is_err()
    );
}

/// A malformed worker identity cannot replace its admitted semantic owner, but
/// original raw evidence remains retained for diagnosis. Retrying that exact
/// failed delivery must preserve the first failure rather than become a pass.
#[test]
fn native_filesystem_actor_preserves_mismatched_result_and_failure() {
    let mut fixture = Fixture::new();
    let attempt = fixture.queue();
    let dispatch = fixture
        .service
        .claim_native_filesystem_action(&attempt)
        .unwrap()
        .unwrap();
    let mut identity = dispatch.work.identity.clone();
    identity.transaction.push_str("-wrong");
    let outcome = Arc::new(NativePatchWorkerOutcome {
        result: mez_agent::native_action::NativePatchOutcome {
            identity,
            phase: mez_agent::native_action::NativePatchPhase::Settle,
            certainty: NativeEffectCertainty::Unknown,
            confirmed_effects: Vec::new(),
            diagnostic: Some("untrusted outcome identity".into()),
        },
        receipts: Vec::new(),
        completed_operations: Vec::new(),
    });
    assert!(
        fixture
            .service
            .retain_native_filesystem_outcome(&attempt, Arc::clone(&outcome))
            .is_err()
    );
    assert!(
        fixture
            .service
            .retain_native_filesystem_outcome(&attempt, Arc::clone(&outcome))
            .is_err()
    );
    assert!(Arc::ptr_eq(
        &fixture
            .service
            .retained_native_filesystem_outcome(&attempt)
            .unwrap(),
        &outcome
    ));
    assert!(
        fixture
            .service
            .native_filesystem_attempt_failure(&attempt)
            .is_some()
    );
    assert!(!fixture.root.join("file").exists());
}

/// A previously accepted queued slot retains its original canonical owner when
/// another response becomes current. Claiming must not replace its group or
/// payload with that later response, nor discard it merely due to projection.
#[test]
fn native_filesystem_actor_claims_original_queue_after_projection_changes() {
    let mut fixture = Fixture::new();
    let attempt = fixture.queue();
    fixture.advance_projection();
    let dispatch = fixture
        .service
        .claim_native_filesystem_action(&attempt)
        .unwrap()
        .unwrap();
    assert_eq!(dispatch.work.owner.action, fixture.action);
    assert_eq!(
        dispatch.work.owner.turn.conversation_id,
        fixture.turn.conversation_id
    );
}

/// An issued owner retains its frozen owned operation cwd across a later
/// presentation CID/response. Only its actual registered attempt can request
/// clipped current scopes; copied display labels never grant this authority.
#[test]
fn native_filesystem_actor_keeps_issued_source_after_projection_changes() {
    let mut fixture = Fixture::with_owned_directory(true);
    let owned = fixture.root.join("owned");
    let attempt = fixture.queue();
    let dispatch = fixture
        .service
        .claim_native_filesystem_action(&attempt)
        .unwrap()
        .unwrap();
    fixture.advance_projection();
    let scopes = fixture
        .service
        .native_filesystem_scope_snapshot(&attempt, &dispatch.work.identity)
        .unwrap();
    assert_eq!(PathBuf::from(&scopes.current_directory), owned);
    #[cfg(target_os = "linux")]
    {
        let request = NativePatchWorkerRequest {
            identity: dispatch.work.identity.clone(),
            root: dispatch.work.source.capture_root().unwrap(),
            scopes: dispatch.scopes,
            fence: dispatch.fence,
        };
        let outcome = Arc::new(execute_native_patch(
            request,
            crate::runtime::agent::native_filesystem::authority::RuntimeNativeFilesystemAuthority::new(
                &mut fixture.service,
                &attempt,
            ),
            |_| {},
        ));
        assert_eq!(outcome.result.certainty, NativeEffectCertainty::Confirmed);
        assert!(
            fixture
                .service
                .retain_native_filesystem_outcome(&attempt, Arc::clone(&outcome))
                .unwrap()
        );
        assert_eq!(
            fs::read(fixture.root.join("file")).unwrap(),
            b"native data\n"
        );
    }
}

/// Admission remains bounded by live/untransferred original owners, not by
/// growing historical result lists. A known unissued ownership transfer frees
/// its slot, while no overflow path creates a producer or mutates fixture files.
#[test]
fn native_filesystem_actor_bounds_attempts_before_producer_admission() {
    let mut fixture = Fixture::new();
    let actions = (0..5)
        .map(|index| mez_agent::AgentAction {
            id: format!("bounded-{index}"),
            payload: mez_agent::AgentActionPayload::ApplyPatch {
                patch: format!(
                    "*** Begin Patch\n*** Add File: {}\n+bounded\n*** End Patch",
                    fixture.root.join(format!("bounded-{index}")).display()
                ),
                strip: None,
            },
        })
        .collect::<Vec<_>>();
    fixture.execution.response.raw_text = "bounded actor group".into();
    fixture
        .execution
        .response
        .action_batch
        .as_mut()
        .unwrap()
        .actions = actions.clone();
    fixture.execution.action_results = actions
        .iter()
        .map(|action| mez_agent::ActionResult::running(&fixture.turn, action, Vec::new(), None))
        .collect();
    append_test_execution_assistant_context(
        &mut fixture.service,
        &fixture.turn,
        &fixture.execution,
    );
    fixture
        .service
        .agent_turn_executions_mut()
        .insert(fixture.turn.turn_id.clone(), fixture.execution.clone());
    let mut attempts = Vec::new();
    for action in &actions[..4] {
        attempts.push(
            fixture
                .service
                .queue_native_filesystem_action(&fixture.turn, action, &fixture.execution)
                .unwrap(),
        );
    }
    assert!(
        fixture
            .service
            .queue_native_filesystem_action(&fixture.turn, &actions[4], &fixture.execution)
            .is_err()
    );
    fixture
        .service
        .take_unissued_native_filesystem_owner(&attempts[0])
        .unwrap();
    assert!(
        fixture
            .service
            .queue_native_filesystem_action(&fixture.turn, &actions[4], &fixture.execution)
            .is_ok()
    );
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 0);
}

/// Builds a real held missing-entry proposal for the canonical add fixture.
/// This is preparation only; the actor must separately admit its exact endpoint.
#[cfg(target_os = "linux")]
fn commit_proposal(
    dispatch: &crate::runtime::agent::native_filesystem::RuntimeNativeFilesystemDispatch,
    root: &std::path::Path,
    endpoint: usize,
) -> (
    crate::security::filesystem::capability::NativeFileCapability,
    crate::runtime::processes::native_patch::lease::NativePatchCommitProposal,
) {
    use crate::runtime::processes::native_patch::lease::NativePatchCommitProposal;
    use crate::security::filesystem::capability::NativeFileCapability;
    use mez_agent::semantic_patch_planning::{ApplyPatchFileChange, ApplyPatchOriginalState};
    let physical = dispatch.work.source.capture_root().unwrap();
    let path = root.join("file").to_str().unwrap().to_owned();
    let capability =
        NativeFileCapability::capture(&physical, &dispatch.scopes, &path, true).unwrap();
    let change = ApplyPatchFileChange {
        path: path.clone(),
        resolved_path: path,
        original: ApplyPatchOriginalState::Missing,
        final_bytes: Some(b"native data\n".to_vec()),
    };
    let proposal = NativePatchCommitProposal::capture(&capability, &change, 0, endpoint).unwrap();
    (capability, proposal)
}

/// Actual actor admission spends an endpoint once and owns the in-flight guard
/// before lease delivery. Cancellation cannot report stopped effects while that
/// lease exists; cancellation before entry rejects the write and releases it.
#[cfg(target_os = "linux")]
#[test]
fn native_filesystem_actor_commit_lease_spends_once_and_fences_cancelled_delivery() {
    use crate::runtime::processes::native_patch::commit::NativePatchFenceStatus;
    let mut fixture = Fixture::new();
    let attempt = fixture.queue();
    let dispatch = fixture
        .service
        .claim_native_filesystem_action(&attempt)
        .unwrap()
        .unwrap();
    let (_capability, proposal) = commit_proposal(&dispatch, &fixture.root, 0);
    let lease = fixture
        .service
        .authorize_native_filesystem_commit(&attempt, &dispatch.work.identity, &proposal)
        .unwrap();
    assert!(
        fixture
            .service
            .authorize_native_filesystem_commit(&attempt, &dispatch.work.identity, &proposal)
            .is_err()
    );
    fixture
        .service
        .request_agent_worker_cancellation_for_turn(&fixture.turn.turn_id);
    assert_eq!(dispatch.fence.cancel(), NativePatchFenceStatus::InFlight);
    assert!(lease.enter(&proposal, &dispatch.fence).is_err());
    assert_eq!(dispatch.fence.cancel(), NativePatchFenceStatus::Fenced);
    assert!(!fixture.root.join("file").exists());
}

/// Actor leases require the original accepted effect and current authority.
/// An invalid endpoint cannot consume the valid endpoint's admission; after a
/// valid grant is dropped it remains spent without permitting mutation replay.
#[cfg(target_os = "linux")]
#[test]
fn native_filesystem_actor_commit_lease_rejects_wrong_effect_and_spent_admission() {
    let mut fixture = Fixture::new();
    let attempt = fixture.queue();
    let dispatch = fixture
        .service
        .claim_native_filesystem_action(&attempt)
        .unwrap()
        .unwrap();
    let (_invalid_capability, invalid) = commit_proposal(&dispatch, &fixture.root, 1);
    assert!(
        fixture
            .service
            .authorize_native_filesystem_commit(&attempt, &dispatch.work.identity, &invalid)
            .is_err()
    );
    let (_capability, proposal) = commit_proposal(&dispatch, &fixture.root, 0);
    let lease = fixture
        .service
        .authorize_native_filesystem_commit(&attempt, &dispatch.work.identity, &proposal)
        .unwrap();
    drop(lease);
    assert!(
        fixture
            .service
            .authorize_native_filesystem_commit(&attempt, &dispatch.work.identity, &proposal)
            .is_err()
    );
    assert!(!fixture.root.join("file").exists());
}

/// Fresh permission contraction between producer claim and commit admission
/// denies an otherwise unspent valid endpoint, independently of duplicate gates.
/// The actual attempt fence closes and no file effect is produced.
#[cfg(target_os = "linux")]
#[test]
fn native_filesystem_actor_commit_lease_rejects_fresh_authority_contraction() {
    let mut fixture = Fixture::new();
    let attempt = fixture.queue();
    let dispatch = fixture
        .service
        .claim_native_filesystem_action(&attempt)
        .unwrap()
        .unwrap();
    let (_capability, proposal) = commit_proposal(&dispatch, &fixture.root, 0);
    let permissions = crate::runtime::config::runtime_configured_permissions_from_config(
        &serde_json::json!({"permissions":{"read_scopes":[],"write_scopes":[]}}),
    )
    .unwrap();
    fixture
        .service
        .integration
        .replace_configured_permissions(permissions);
    assert!(
        fixture
            .service
            .authorize_native_filesystem_commit(&attempt, &dispatch.work.identity, &proposal)
            .is_err()
    );
    assert!(dispatch.fence.check().is_err());
    assert!(!fixture.root.join("file").exists());
}

/// Switching a pane to policy-only does not authorize an already claimed
/// confined patch to reuse its original physical commit proposal.
#[cfg(target_os = "linux")]
#[test]
fn native_filesystem_actor_commit_rejects_filter_mode_change() {
    let mut fixture = Fixture::new();
    fixture.service.set_pane_sandbox_override_for_tests(
        "%1",
        crate::runtime::SandboxConfig::default_bubblewrap(),
    );
    let attempt = fixture.queue();
    let dispatch = fixture
        .service
        .claim_native_filesystem_action(&attempt)
        .unwrap()
        .unwrap();
    let (_capability, proposal) = commit_proposal(&dispatch, &fixture.root, 0);
    fixture
        .service
        .set_pane_sandbox_override_for_tests("%1", crate::runtime::SandboxConfig::PolicyOnly);
    assert!(
        fixture
            .service
            .authorize_native_filesystem_commit(&attempt, &dispatch.work.identity, &proposal)
            .is_err()
    );
    assert!(dispatch.fence.check().is_err());
    assert!(!fixture.root.join("file").exists());
}

mod async_producer;

#[cfg(target_os = "linux")]
mod budget;

#[cfg(target_os = "linux")]
mod canonical;

#[cfg(target_os = "linux")]
mod line_accounting;

mod hooks;

#[cfg(target_os = "linux")]
mod completion_hooks;

#[cfg(target_os = "linux")]
mod audit;

#[cfg(target_os = "linux")]
mod audit_physical;

#[cfg(target_os = "linux")]
mod publication;

#[cfg(target_os = "linux")]
mod progress;

#[cfg(target_os = "linux")]
mod archive;

/// Qualified physical archive facts retain original actor and root custody.
#[cfg(target_os = "linux")]
mod archive_storage;
#[cfg(target_os = "linux")]
mod checked_archive;

/// Exact original source and actual joined producer transfer controls.
#[cfg(target_os = "linux")]
mod archive_transfer;

/// Positive unissued custody remains separate from actual native joins.
#[cfg(target_os = "linux")]
mod refusal;

/// Real provider selection precedes native descriptor work and settlement.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod selector;

#[cfg(target_os = "linux")]
mod parent_integration;
#[cfg(target_os = "linux")]
mod parents;
