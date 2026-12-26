//! Exact shell, approved-external, filesystem and persistence budget claims in the accounting
//! writer transaction. The existing offer owns its atomic cell; the original
//! query owns the only reservation guard. There is no second execution queue,
//! inference registration, durable effect replay or lock over actor handoff.

use super::*;
use crate::runtime::RuntimeNativeShellDispatch;
use std::sync::atomic::{AtomicU8, Ordering};

mod config;
pub(in crate::runtime::agent) use config::RuntimeBudgetConfigEffectPermit;
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "metadata claim transport remains staged")
)]
mod metadata;
pub(in crate::runtime::agent) use metadata::RuntimeBudgetMetadataEffectPermit;
mod stored_message;
pub(crate) use stored_message::RuntimeBudgetStoredMessagePermit;

/// Shared identity of ONE original effect offer. States are available (0),
/// preparing (1), natively claimed (2), and transferred to the actor (3).
/// A snapshot/clone cannot perform or recreate the sealed claim transition.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeBudgetEffectClaim(
    Arc<AtomicU8>,
    #[cfg(test)] Arc<std::sync::atomic::AtomicBool>,
);

impl PartialEq for RuntimeBudgetEffectClaim {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for RuntimeBudgetEffectClaim {}

impl RuntimeBudgetEffectClaim {
    pub(in crate::runtime::agent) fn new() -> Self {
        Self(
            Arc::new(AtomicU8::new(0)),
            #[cfg(test)]
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
    }

    fn reserve(&self) -> Option<ClaimReservation> {
        self.0
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .ok()?;
        Some(ClaimReservation {
            intent: self.clone(),
            handed_off: false,
        })
    }

    /// Only the writer-ordered callback invokes this transition.
    fn claim(&self) {
        let _ = self
            .0
            .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst);
    }

    pub(in crate::runtime::agent) fn transferred(&self) -> bool {
        self.0.load(Ordering::SeqCst) == 3
    }

    pub(in crate::runtime::agent) fn available(&self) -> bool {
        self.0.load(Ordering::SeqCst) == 0
    }

    /// Observes reservation custody only, not blocking-thread entry, a numeric
    /// grant, actor transfer, executor issuance or physical retirement.
    #[cfg(test)]
    pub(crate) fn preparing_for_tests(&self) -> bool {
        self.0.load(Ordering::SeqCst) == 1
    }

    /// Actual original blocking reader entry, not SQLite entry or a grant.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn reader_entered_for_tests(&self) -> bool {
        self.1.load(Ordering::SeqCst)
    }
}

#[derive(Debug)]
struct ClaimReservation {
    intent: RuntimeBudgetEffectClaim,
    handed_off: bool,
}

impl Drop for ClaimReservation {
    fn drop(&mut self) {
        if !self.handed_off {
            // One CAS only: after releasing this reservation a new owner may
            // reserve immediately, and this guard must never touch its state.
            let state = self.intent.0.load(Ordering::SeqCst);
            if (1..=3).contains(&state) {
                let _ =
                    self.intent
                        .0
                        .compare_exchange(state, 0, Ordering::SeqCst, Ordering::SeqCst);
            }
        }
    }
}

#[derive(Debug)]
pub(crate) enum RuntimeBudgetNativeClaimPreparation {
    Disabled,
    Refused,
    Work(Box<RuntimeBudgetNativeClaimWork>),
}

/// Disabled assembly performs the unchanged synchronous producer claim in the
/// first actor request. Enabled assembly transfers only sealed writer work.
#[derive(Debug)]
pub(crate) enum RuntimeBudgetFilesystemClaimPreparation {
    Complete(bool),
    Refused,
    Work(Box<RuntimeBudgetNativeClaimWork>),
}

#[derive(Debug)]
pub(crate) struct RuntimeBudgetNativeClaimWork {
    work: Box<RuntimeBudgetActivityWork>,
    reservation: ClaimReservation,
    action: String,
    source: ClaimSource,
    #[cfg(test)]
    writer_gate: Option<(Arc<tokio::sync::Notify>, std::sync::mpsc::Receiver<()>)>,
}

/// Noncloneable original result. Dropping it before actor acceptance positively
/// withdraws only this never-transferred claim; it never executes an effect.
#[derive(Debug)]
pub(crate) struct RuntimeBudgetNativeClaim {
    read: Box<RuntimeBudgetActivityRead>,
    reservation: ClaimReservation,
    action: String,
    source: ClaimSource,
}

/// One adopted writer result for the original workload. Holding it prevents
/// another staged claim on the pane; dropping it cannot issue input.
pub(crate) struct RuntimeBudgetPaneWorkloadPermit {
    reservation: ClaimReservation,
    revoked: Arc<std::sync::atomic::AtomicBool>,
    identity: Weak<()>,
    turn: mez_agent::AgentTurnRecord,
    candidate: Box<crate::runtime::agent::shell_state::BudgetPaneWorkloadCandidate>,
    marker: mez_agent::MarkerToken,
}

/// Native budget authority binds either the exact shell marker/cancellation or
/// the original external approval allocation, never just action identifier text.
#[derive(Debug)]
enum ClaimSource {
    Config {
        offer: Weak<()>,
    },
    Metadata {
        offer: Weak<()>,
        target: crate::runtime::agent::metadata_effects::MetadataClaimTarget,
        observation_only: bool,
        fork_probe: Option<Box<ForkTargetProbe>>,
    },
    Persistence {
        generation: u64,
        issuance: crate::runtime::agent_state::RuntimeProviderPersistenceIssuance,
    },
    Shell {
        marker: String,
        cancellation: crate::runtime::processes::native_cancellation::NativeActionCancellation,
    },
    External {
        offer: Weak<()>,
    },
    StoredMessage {
        offer: Weak<()>,
    },
    ProviderReadiness {
        observer: Weak<()>,
        revoked: Arc<std::sync::atomic::AtomicBool>,
        config_generation: u64,
        probe: Box<crate::runtime::processes::PreparedReadinessProbe>,
    },
    PaneAction {
        revoked: Arc<std::sync::atomic::AtomicBool>,
        config_generation: u64,
        owner: Box<crate::runtime::service_state::BudgetCapabilityProbeOwner>,
        phase: PreparedPaneActionPhase,
    },
    #[allow(dead_code, reason = "workload grant transport remains staged")]
    PaneWorkload {
        revoked: Arc<std::sync::atomic::AtomicBool>,
        candidate: Box<crate::runtime::agent::shell_state::BudgetPaneWorkloadCandidate>,
        marker: mez_agent::MarkerToken,
    },
    Filesystem {
        attempt: crate::runtime::agent::native_filesystem::NativeFilesystemAttempt,
        offer: Weak<crate::runtime::agent::native_filesystem::NativeFilesystemWork>,
        cancellation: crate::runtime::processes::native_cancellation::NativeActionCancellation,
    },
}

/// Retained storage selection for the original ordered fork destination.
/// The lease cannot execute a spawn without the separate one-use grant.
#[derive(Debug)]
struct ForkTargetProbe {
    issuance: crate::runtime::agent_state::RuntimeProviderPersistenceIssuance,
    result: Option<Result<mez_transcript_store::SubagentForkTargetLease>>,
}

/// A single generated prerequisite, never permission for the next phase.
#[derive(Debug)]
enum PreparedPaneActionPhase {
    Readiness(Box<crate::runtime::processes::PreparedReadinessProbe>),
    Resolution(Box<crate::runtime::processes::PreparedBudgetPathResolution>),
    Capability(Box<crate::runtime::processes::PreparedBudgetBubblewrapCapability>),
}

impl ClaimSource {
    fn is_live(&self) -> bool {
        match self {
            Self::Config { offer } => offer.strong_count() > 0,
            Self::Metadata { offer, .. } => offer.strong_count() > 0,
            Self::Persistence { issuance, .. } => issuance.unclaimed(),
            Self::Shell { cancellation, .. } => !cancellation.flag().load(Ordering::SeqCst),
            Self::External { offer } => offer.strong_count() > 0,
            Self::StoredMessage { offer } => offer.strong_count() > 0,
            Self::ProviderReadiness {
                observer, revoked, ..
            } => observer.strong_count() > 0 && !revoked.load(Ordering::SeqCst),
            Self::PaneAction { revoked, .. } => !revoked.load(Ordering::SeqCst),
            Self::PaneWorkload { revoked, .. } => !revoked.load(Ordering::SeqCst),
            Self::Filesystem {
                offer,
                cancellation,
                ..
            } => offer.strong_count() > 0 && !cancellation.flag().load(Ordering::SeqCst),
        }
    }
}

impl RuntimeBudgetNativeClaim {
    pub(crate) fn is_inline_effect(&self) -> bool {
        matches!(
            self.source,
            ClaimSource::Config { .. } | ClaimSource::Metadata { .. }
        )
    }

    pub(in crate::runtime::agent) fn is_metadata_effect(&self) -> bool {
        matches!(self.source, ClaimSource::Metadata { .. })
    }
    /// Original source identity for settling only its actor offer bookkeeping.
    pub(crate) fn subject(&self) -> (&str, &str) {
        (&self.read.work.turn.turn_id, &self.action)
    }

    /// Generated prerequisites and final pane input have distinct grants.
    pub(crate) fn is_pane_workload(&self) -> bool {
        matches!(self.source, ClaimSource::PaneWorkload { .. })
    }

    /// Observes only the sealed writer transition, not actor transfer,
    /// executor issuance, or physical retirement. Never supplies a permit.
    #[cfg(test)]
    pub(crate) fn writer_claimed_for_tests(&self) -> bool {
        self.reservation.intent.0.load(Ordering::SeqCst) == 2
    }

    #[cfg(test)]
    pub(crate) fn writer_numerically_denied_for_tests(&self) -> bool {
        self.reservation.intent.0.load(Ordering::SeqCst) == 1
            && self.read.observed.as_ref().is_ok_and(|state| {
                state.limits.is_some_and(|limits| {
                    limits.input.exhausted(state.known.input)
                        || limits.output.exhausted(state.known.output)
                })
            })
    }

    /// Read-only evidence of the original accounting transaction failure.
    /// This does not adopt the observation or release its reservation.
    #[cfg(test)]
    pub(crate) fn read_error_for_tests(&self) -> Option<&MezError> {
        self.read.observed.as_ref().err()
    }
}

impl RuntimeBudgetNativeClaimWork {
    pub(crate) fn failure_capture(&self) -> RuntimeBudgetActivityFailure {
        self.work.failure_capture()
    }

    #[cfg(test)]
    pub(crate) fn gate_native_writer_for_tests(
        &mut self,
    ) -> (Arc<tokio::sync::Notify>, std::sync::mpsc::Sender<()>) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let (release, receiver) = std::sync::mpsc::channel();
        self.writer_gate = Some((entered.clone(), receiver));
        (entered, release)
    }

    /// Runs on the original blocking worker, never on the actor. The callback
    /// changes only the original offer's atomic state while writers are ordered.
    pub(crate) fn execute(self) -> Box<RuntimeBudgetNativeClaim> {
        let Self {
            work,
            reservation,
            action,
            mut source,
            #[cfg(test)]
            writer_gate,
        } = self;
        #[cfg(test)]
        reservation.intent.1.store(true, Ordering::SeqCst);
        #[cfg(test)]
        if let Some((entered, receiver)) = writer_gate {
            entered.notify_one();
            assert!(
                receiver
                    .recv_timeout(std::time::Duration::from_secs(8))
                    .is_ok(),
                "native claim fixture gate unavailable"
            );
        }
        #[cfg(test)]
        if work.panic_reader {
            panic!("private budget activity reader fixture panic");
        }
        let observed = if matches!(
            source,
            ClaimSource::Metadata {
                observation_only: true,
                ..
            }
        ) {
            work.owner.store.budget_admission_wait_state(
                &work.owner.member,
                &work.owner.binding_owner,
                &work.owner.lease,
            )
        } else {
            work.owner.store.claim_budget_activity(
                &work.owner.member,
                &work.owner.binding_owner,
                &work.owner.lease,
                || {
                    if work.identity.strong_count() > 0 && source.is_live() {
                        reservation.intent.claim();
                    }
                },
            )
        };
        if observed.is_ok()
            && reservation.intent.0.load(Ordering::SeqCst) == 2
            && let ClaimSource::Metadata {
                fork_probe: Some(probe),
                ..
            } = &mut source
            && !probe.issuance.withdrawn()
            && let Some(route) = probe.issuance.fork_spawn_route()
        {
            probe.result = Some(
                route
                    .store
                    .reserve_fresh_subagent_fork_target(&route.child)
                    .map_err(Into::into),
            );
        }
        Box::new(RuntimeBudgetNativeClaim {
            read: Box::new(RuntimeBudgetActivityRead { work, observed }),
            reservation,
            action,
            source,
        })
    }
}

impl RuntimeSessionService {
    /// Pause supersedes unissued probes even if the same turn later resumes.
    pub(in crate::runtime::agent) fn revoke_budget_provider_readiness_claim(&mut self, pane: &str) {
        if let Some(revoked) = self
            .agent
            .budget_memberships
            .provider_readiness_revocations
            .remove(pane)
            .and_then(|revoked| revoked.upgrade())
        {
            revoked.store(true, Ordering::SeqCst);
        }
    }

    /// The preparation worker carries one rendered occurrence and no PTY
    /// authority. Its caller witness can withdraw before the writer grants it.
    pub(in crate::runtime) fn prepare_budget_provider_readiness_claim(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        observer: &Arc<()>,
    ) -> Result<Option<Box<RuntimeBudgetNativeClaimWork>>> {
        let revocations = &mut self.agent.budget_memberships.provider_readiness_revocations;
        revocations.retain(|_, revoked| revoked.strong_count() > 0);
        if revocations.contains_key(&turn.pane_id) {
            return Ok(None);
        }
        let RuntimeBudgetActivityPreparation::Read(work) =
            self.prepare_budget_activity_claim(&turn.turn_id)
        else {
            return Ok(None);
        };
        let probe = self.prepare_pane_readiness_probe(turn)?;
        let reservation = RuntimeBudgetEffectClaim::new()
            .reserve()
            .ok_or_else(|| MezError::invalid_state("new readiness claim is already reserved"))?;
        let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.agent
            .budget_memberships
            .provider_readiness_revocations
            .insert(turn.pane_id.clone(), Arc::downgrade(&revoked));
        Ok(Some(Box::new(RuntimeBudgetNativeClaimWork {
            work,
            reservation,
            action: String::new(),
            source: ClaimSource::ProviderReadiness {
                observer: Arc::downgrade(observer),
                revoked,
                config_generation: self.session.config_generation,
                probe: Box::new(probe),
            },
            #[cfg(test)]
            writer_gate: None,
        })))
    }

    /// Adopt the original writer observation even if transfer is withdrawn.
    /// The grant is consumed here, never reused to seed a provider or resolver.
    pub(crate) fn finish_budget_provider_readiness_claim(
        &mut self,
        agent: &mez_core::ids::AgentId,
        turn_id: &str,
        claim: RuntimeBudgetNativeClaim,
    ) -> Result<()> {
        let RuntimeBudgetNativeClaim {
            read,
            reservation,
            source,
            ..
        } = claim;
        let ClaimSource::ProviderReadiness {
            observer,
            revoked,
            config_generation,
            probe,
        } = source
        else {
            return Ok(());
        };
        let original = read.work.turn.clone();
        let transaction_ok = read.observed.is_ok();
        if !self.apply_budget_activity_read(*read) {
            return Ok(());
        }
        if revoked.load(Ordering::SeqCst) {
            // Resume may have queued this turn while the original read still
            // held root admission. Pump normal fair selection after settlement;
            // the retired occurrence never gets another chance to transfer.
            self.start_ready_agent_turns()?;
            return Ok(());
        }
        if !transaction_ok
            || original.turn_id != turn_id
            || original.agent_id != agent.as_str()
            || observer.strong_count() == 0
            || self.session.config_generation != config_generation
            || self.budget_activity_operationally_inhibits_turn(turn_id)
            || !self.persistence_budget_subject_is_current(&original)
            || reservation.intent.0.load(Ordering::SeqCst) != 2
        {
            return Ok(());
        }
        let Some(current) = self.ready_agent_provider_turn_after_readiness_grant(agent, turn_id)?
        else {
            return Ok(());
        };
        if !self.provider_needs_budget_readiness_probe(&current)?
            || reservation
                .intent
                .0
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return Ok(());
        }
        self.transfer_claimed_pane_readiness_probe(&current, *probe)
    }

    /// Select one generated prerequisite of a retained pane action in stable
    /// rotation. The writer grant belongs to that phase, not the payload.
    pub(crate) fn prepare_budget_action_readiness_claim(
        &mut self,
    ) -> Option<Box<RuntimeBudgetNativeClaimWork>> {
        if !self.runtime_budget_assembly_enabled() {
            return None;
        }
        let budgets = &self.agent.budget_memberships;
        let cursor = budgets.action_readiness_cursor.as_deref();
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| {
                turn.state == mez_agent::AgentTurnState::Running
                    && self.persistence_budget_subject_is_current(turn)
                    && self.budget_activity_key_for_turn(&turn.turn_id).is_some()
                    && !self.budget_activity_read_is_in_flight(&turn.turn_id)
                    && budgets
                        .provider_readiness_revocations
                        .get(&turn.pane_id)
                        .is_none_or(|revoked| revoked.strong_count() == 0)
                    && self
                        .budget_pane_shell_slot(turn)
                        .is_some_and(|(_, action, slot)| {
                            self.budget_pane_readiness_slot(turn).is_some()
                                || self
                                    .budget_pane_resolution_request(turn, action, slot)
                                    .is_some()
                                || (self.budget_bubblewrap_capability_is_missing(turn, &action.id)
                                    && self
                                        .budget_pane_capability_scopes(turn, action, slot)
                                        .is_some())
                                || self.select_budget_pane_workload_plan(turn).is_ok()
                        })
            })
            .min_by_key(|turn| {
                (
                    cursor.is_some_and(|id| turn.turn_id.as_str() <= id),
                    &turn.turn_id,
                )
            })?
            .clone();
        self.agent.budget_memberships.action_readiness_cursor = Some(turn.turn_id.clone());
        let (execution, action, slot) = self.budget_pane_shell_slot(&turn)?;
        let group =
            crate::runtime::agent::provider_execution::provider_log_execution_group_id(execution)
                .ok()?;
        let owner = Box::new(crate::runtime::service_state::BudgetCapabilityProbeOwner {
            agent_id: turn.agent_id.clone(),
            conversation_id: turn.conversation_id.clone(),
            group,
            action: action.clone(),
            slot: slot.clone(),
        });
        let phase = if let Some(request) = self.budget_pane_resolution_request(&turn, action, slot)
        {
            PreparedPaneActionPhase::Resolution(Box::new(
                self.prepare_budget_path_resolution(&turn, &action.id, &request)
                    .ok()?,
            ))
        } else if self.budget_pane_readiness_slot(&turn).is_some() {
            PreparedPaneActionPhase::Readiness(Box::new(
                self.prepare_pane_readiness_probe(&turn).ok()?,
            ))
        } else if self.budget_bubblewrap_capability_is_missing(&turn, &action.id) {
            let scopes = self.budget_pane_capability_scopes(&turn, action, slot)?;
            PreparedPaneActionPhase::Capability(Box::new(
                self.prepare_budget_bubblewrap_capability(
                    &turn,
                    &action.id,
                    scopes,
                    *owner.clone(),
                )
                .ok()??,
            ))
        } else {
            return self
                .prepare_budget_pane_workload_claim(&turn.turn_id)
                .ok()?;
        };
        let RuntimeBudgetActivityPreparation::Read(work) =
            self.prepare_budget_activity_claim(&turn.turn_id)
        else {
            return None;
        };
        let reservation = RuntimeBudgetEffectClaim::new().reserve()?;
        let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let revocations = &mut self.agent.budget_memberships.provider_readiness_revocations;
        revocations.retain(|_, witness| witness.strong_count() > 0);
        revocations.insert(turn.pane_id, Arc::downgrade(&revoked));
        Some(Box::new(RuntimeBudgetNativeClaimWork {
            work,
            reservation,
            action: owner.slot.action_id.clone(),
            source: ClaimSource::PaneAction {
                revoked,
                config_generation: self.session.config_generation,
                owner,
                phase,
            },
            #[cfg(test)]
            writer_gate: None,
        }))
    }

    /// Adopt accounting separately from dispatch. Only the original slot and
    /// permit may transfer the prepared bytes; a fresh slot never inherits it.
    pub(crate) fn finish_budget_action_readiness_claim(
        &mut self,
        claim: RuntimeBudgetNativeClaim,
    ) -> Result<()> {
        let RuntimeBudgetNativeClaim {
            read,
            reservation,
            source,
            ..
        } = claim;
        let ClaimSource::PaneAction {
            revoked,
            config_generation,
            owner,
            phase,
        } = source
        else {
            return Ok(());
        };
        let original = read.work.turn.clone();
        let turn_id = &original.turn_id;
        if !self.apply_budget_activity_read(*read) {
            return Ok(());
        }
        if revoked.load(Ordering::SeqCst) {
            self.start_ready_agent_turns()?;
            return Ok(());
        }
        if self.session.config_generation != config_generation
            || self.budget_activity_operationally_inhibits_turn(turn_id)
            || !self.persistence_budget_subject_is_current(&original)
            || reservation.intent.0.load(Ordering::SeqCst) != 2
        {
            return Ok(());
        }
        let Some(current) = self.agent_turn_ledger().turn(turn_id).cloned() else {
            return Ok(());
        };
        let Some((execution, action, current_slot)) = self.budget_pane_shell_slot(&current) else {
            return Ok(());
        };
        if !owner.matches_occurrence(&current, execution, action, current_slot)
            || reservation
                .intent
                .0
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return Ok(());
        }
        match phase {
            PreparedPaneActionPhase::Readiness(probe) => {
                if self.budget_pane_readiness_slot(&current).is_none() {
                    return Ok(());
                }
                self.transfer_claimed_pane_readiness_probe(&current, *probe)
            }
            PreparedPaneActionPhase::Resolution(prepared) => {
                let Some(request) =
                    self.budget_pane_resolution_request(&current, action, current_slot)
                else {
                    return Ok(());
                };
                if let Err(error) =
                    self.transfer_claimed_budget_path_resolution(&current, &request, *prepared)
                {
                    // A transfer error can follow registration or enqueue. There
                    // is no provider offer to fail and no permission to replay.
                    let Some(source) = self.capture_provider_failure_source(turn_id) else {
                        return Err(error);
                    };
                    self.retain_provider_failure_refusal(
                        source,
                        &error,
                        MezError::invalid_state(
                            "pane path resolution transfer failed; original action retained without replay",
                        ),
                    );
                }
                Ok(())
            }
            PreparedPaneActionPhase::Capability(prepared) => {
                let Some(scopes) =
                    self.budget_pane_capability_scopes(&current, action, current_slot)
                else {
                    return Ok(());
                };
                if let Err(error) =
                    self.transfer_claimed_budget_bubblewrap_capability(&current, &scopes, *prepared)
                {
                    let Some(source) = self.capture_provider_failure_source(turn_id) else {
                        return Err(error);
                    };
                    self.retain_provider_failure_refusal(
                        source, &error, MezError::invalid_state(
                            "pane capability probe transfer failed; original action retained without replay",
                        ),
                    );
                }
                Ok(())
            }
        }
    }

    /// Captures the current workload separately from any generated prerequisite.
    /// The marker identifies the proposed transaction but is not registered here.
    #[allow(dead_code, reason = "workload grant transport remains staged")]
    pub(crate) fn prepare_budget_pane_workload_claim(
        &mut self,
        turn_id: &str,
    ) -> Result<Option<Box<RuntimeBudgetNativeClaimWork>>> {
        if !self.runtime_budget_assembly_enabled() {
            return Ok(None);
        }
        let Some(turn) = self.agent_turn_ledger().turn(turn_id).cloned() else {
            return Ok(None);
        };
        let revocations = &mut self.agent.budget_memberships.provider_readiness_revocations;
        revocations.retain(|_, witness| witness.strong_count() > 0);
        if revocations.contains_key(&turn.pane_id) {
            return Ok(None);
        }
        self.refresh_project_trust_store_from_disk_if_changed()?;
        let candidate = self.select_budget_pane_workload_plan(&turn)?;
        let action = candidate.action_id().to_owned();
        let marker = crate::runtime::config::runtime_marker_for_action(&turn, &action)?;
        self.ensure_new_pane_shell_input_owner(marker.as_str(), Some(candidate.endpoint()))?;
        let RuntimeBudgetActivityPreparation::Read(work) =
            self.prepare_budget_activity_claim(turn_id)
        else {
            return Ok(None);
        };
        let reservation = RuntimeBudgetEffectClaim::new()
            .reserve()
            .ok_or_else(|| MezError::invalid_state("new workload claim is already reserved"))?;
        let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.agent
            .budget_memberships
            .provider_readiness_revocations
            .insert(turn.pane_id, Arc::downgrade(&revoked));
        Ok(Some(Box::new(RuntimeBudgetNativeClaimWork {
            work,
            reservation,
            action,
            source: ClaimSource::PaneWorkload {
                revoked,
                candidate: Box::new(candidate),
                marker,
            },
            #[cfg(test)]
            writer_gate: None,
        })))
    }

    /// Adopts accounting and retains the joined writer reservation for one
    /// final actor-side check. No resources or pane input are acquired here.
    #[allow(dead_code, reason = "workload grant transport remains staged")]
    pub(crate) fn finish_budget_pane_workload_claim(
        &mut self,
        claim: RuntimeBudgetNativeClaim,
    ) -> Option<RuntimeBudgetPaneWorkloadPermit> {
        let RuntimeBudgetNativeClaim {
            read,
            reservation,
            source,
            ..
        } = claim;
        let ClaimSource::PaneWorkload {
            revoked,
            candidate,
            marker,
        } = source
        else {
            return None;
        };
        let permit = RuntimeBudgetPaneWorkloadPermit {
            reservation,
            revoked,
            identity: read.work.identity.clone(),
            turn: read.work.turn.clone(),
            candidate,
            marker,
        };
        (self.apply_budget_activity_read(*read)
            && self.budget_pane_workload_permit_is_current(&permit))
        .then_some(permit)
    }

    fn budget_pane_workload_permit_is_current(
        &self,
        permit: &RuntimeBudgetPaneWorkloadPermit,
    ) -> bool {
        let turn_id = &permit.turn.turn_id;
        let budgets = &self.agent.budget_memberships;
        if !self.runtime_budget_assembly_enabled()
            || permit.revoked.load(Ordering::SeqCst)
            || permit.reservation.intent.0.load(Ordering::SeqCst) != 2
            || budgets
                .provider_readiness_revocations
                .get(&permit.turn.pane_id)
                .is_none_or(|current| !current.ptr_eq(&Arc::downgrade(&permit.revoked)))
            || budgets
                .entries
                .get(&permit.turn.conversation_id)
                .is_none_or(|entry| !permit.identity.ptr_eq(&Arc::downgrade(&entry.identity)))
            || self.budget_activity_inhibits_turn(turn_id)
        {
            return false;
        }
        let Some(live_turn) = self.agent_turn_ledger().turn(turn_id) else {
            return false;
        };
        // Revalidation can revoke readiness without replacing the entry.
        if !self.runtime_budget_membership_is_ready(live_turn) {
            return false;
        }
        self.select_budget_pane_workload_plan(live_turn)
            .is_ok_and(|current| current == *permit.candidate)
            && self
                .ensure_new_pane_shell_input_owner(
                    permit.marker.as_str(),
                    Some(permit.candidate.endpoint()),
                )
                .is_ok()
    }

    /// Borrow only the original render inputs and only while the permit is
    /// current. The caller must still consume the permit at transfer.
    pub(in crate::runtime::agent) fn budget_pane_workload_render_source<'a>(
        &self,
        permit: &'a RuntimeBudgetPaneWorkloadPermit,
    ) -> Option<(
        &'a crate::runtime::agent::shell_state::BudgetPaneWorkloadCandidate,
        &'a mez_agent::MarkerToken,
    )> {
        self.budget_pane_workload_permit_is_current(permit)
            .then_some((&permit.candidate, &permit.marker))
    }

    /// Requalifies and consumes this permit by value. Until transfer is wired,
    /// this is an inert checkpoint; it cannot register a transaction or send.
    #[allow(dead_code, reason = "workload grant transport remains staged")]
    pub(crate) fn consume_budget_pane_workload_permit(
        &self,
        mut permit: RuntimeBudgetPaneWorkloadPermit,
    ) -> bool {
        if !self.budget_pane_workload_permit_is_current(&permit) {
            return false;
        }
        let consumed = permit
            .reservation
            .intent
            .0
            .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        permit.reservation.handed_off = consumed;
        consumed
    }

    /// Reserves the exact actor-retained action phase, never a caller-created
    /// replacement. Refusal leaves that original unissued work in actor custody
    /// and returns the serialized persistence lane immediately.
    pub(crate) fn prepare_budget_persistence_claim(
        &mut self,
        offered: &crate::runtime::RuntimeAgentProviderPersistenceWork,
    ) -> RuntimeBudgetNativeClaimPreparation {
        use crate::runtime::agent_state::RuntimeProviderPersistencePhase;
        match offered.phase {
            RuntimeProviderPersistencePhase::Metadata => {
                return self.prepare_budget_metadata_phase(offered);
            }
            RuntimeProviderPersistencePhase::Config => {
                return self.prepare_budget_config_phase(offered);
            }
            RuntimeProviderPersistencePhase::Worker => {}
        }
        let turn = &offered.turn.turn_id;
        let eligible = self.persistence_budget_subject_is_current(&offered.turn);
        let Some(owner) = self
            .agent
            .agent_provider_persistence_generations
            .get_mut(turn)
        else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        if owner.budget_work.as_deref() != Some(offered)
            || !owner.issuance.unclaimed()
            || !owner.matches_turn(&offered.turn)
        {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        owner.budget_reoffer_queued = false;
        owner.budget_retry_after =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
        if !eligible {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        let Some(reservation) = owner
            .budget_claim
            .as_ref()
            .and_then(RuntimeBudgetEffectClaim::reserve)
        else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        // Writer observation is active work, even when retrying a numeric hold.
        owner.budget_held = false;
        let source = ClaimSource::Persistence {
            generation: owner.generation,
            issuance: owner.issuance.clone(),
        };
        if self
            .resume_agent_turn_deadline(turn, super::super::super::current_unix_millis())
            .is_err()
        {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        match self.prepare_budget_activity_claim(turn) {
            RuntimeBudgetActivityPreparation::Read(work) => {
                RuntimeBudgetNativeClaimPreparation::Work(Box::new(RuntimeBudgetNativeClaimWork {
                    work,
                    reservation,
                    action: String::new(),
                    source,
                    #[cfg(test)]
                    writer_gate: None,
                }))
            }
            _ => RuntimeBudgetNativeClaimPreparation::Refused,
        }
    }

    /// Transfers an already writer-ordered grant to the original phase only.
    /// Numeric crossing after its writer claim does not revoke it. Pause,
    /// Stop/replacement, native qualification and original binding still do.
    pub(crate) fn finish_budget_persistence_claim(
        &mut self,
        claim: RuntimeBudgetNativeClaim,
    ) -> Option<Box<crate::runtime::RuntimeAgentProviderPersistenceWork>> {
        let RuntimeBudgetNativeClaim {
            read,
            mut reservation,
            source,
            ..
        } = claim;
        let ClaimSource::Persistence {
            generation,
            issuance,
        } = source
        else {
            return None;
        };
        let turn = read.work.turn.clone();
        let budget_root = super::key(&read.work.owner.member);
        let transaction_ok = read.observed.is_ok();
        let numerically_denied = read.observed.as_ref().is_ok_and(|state| {
            state.limits.is_some_and(|limits| {
                limits.input.exhausted(state.known.input)
                    || limits.output.exhausted(state.known.output)
            })
        });
        if !self.apply_budget_activity_read(*read)
            || !transaction_ok
            || self.budget_activity_operationally_inhibits_turn(&turn.turn_id)
            || !self.persistence_budget_subject_is_current(&turn)
        {
            return None;
        }
        let owner = self
            .agent
            .agent_provider_persistence_generations
            .get_mut(&turn.turn_id)?;
        if owner.generation != generation
            || owner.issuance != issuance
            || !owner.issuance.unclaimed()
            || !owner.matches_turn(&turn)
            || owner.budget_claim.as_ref() != Some(&reservation.intent)
        {
            return None;
        }
        // Only the original successful denial can park this allowance. A
        // dropped/failed query or a crossing AFTER claim is not such evidence.
        if numerically_denied && reservation.intent.0.load(Ordering::SeqCst) == 1 {
            owner.budget_held = true;
            // This is the first positively nonwriting boundary. Neither a
            // query in flight nor its uncollected result earns inactive time.
            // Never revive a whole-turn allowance spent before the denial.
            let now = super::super::super::current_unix_millis();
            if self
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .is_some_and(|current| {
                    current.deadline_at_unix_millis == 0 || now < current.deadline_at_unix_millis
                })
            {
                self.park_agent_turn_deadline(&turn.turn_id, now);
            }
            return None;
        }
        let work = owner.budget_work.as_ref()?;
        if reservation
            .intent
            .0
            .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return None;
        }
        reservation.handed_off = true;
        let work = work.clone();
        self.agent.persistence_custody.bind_budget_root(
            &turn.turn_id,
            generation,
            &issuance,
            budget_root,
        );
        Some(work)
    }

    /// Current human/turn/session gates are independent of numeric permission.
    pub(in crate::runtime::agent) fn persistence_budget_subject_is_current(
        &self,
        turn: &mez_agent::AgentTurnRecord,
    ) -> bool {
        !self.agent_turn_is_human_paused(&turn.turn_id)
            && self.persistence_budget_binding_is_current(turn)
    }

    /// Human Pause can overlap a numeric hold; losing the original binding
    /// cannot. Detached owners must retain their finite cleanup allowance.
    fn persistence_budget_binding_is_current(&self, turn: &mez_agent::AgentTurnRecord) -> bool {
        self.agent_turn_ledger()
            .turn(&turn.turn_id)
            .is_some_and(|current| {
                current.state == mez_agent::AgentTurnState::Running
                    && current.agent_id == turn.agent_id
                    && current.pane_id == turn.pane_id
                    && current.conversation_id == turn.conversation_id
            })
            && self
                .agent_shell_store()
                .get(&turn.pane_id)
                .is_some_and(|session| session.session_id == turn.conversation_id)
    }

    /// Positive nonwriting custody only. A live writer reservation, an
    /// uncollected writer result, transferred permission, or claimed executor
    /// remains issued/ambiguous and must still block human Resume.
    pub(crate) fn budget_persistence_claim_is_quiescent(&self, turn: &str) -> bool {
        self.agent
            .agent_provider_persistence_generations
            .get(turn)
            .is_some_and(|owner| {
                owner.budget_work.is_some()
                    && owner.issuance.unclaimed()
                    && owner
                        .budget_claim
                        .as_ref()
                        .is_some_and(RuntimeBudgetEffectClaim::available)
            })
    }

    /// Positive numeric refusal plus exact unissued custody. Query/result loss,
    /// operational inhibition and other roots cannot manufacture inactive time.
    pub(crate) fn budget_persistence_is_numerically_held(&self, turn: &str) -> bool {
        self.budget_persistence_claim_is_quiescent(turn)
            && self
                .agent
                .agent_provider_persistence_generations
                .get(turn)
                .is_some_and(|owner| {
                    owner.budget_held && self.persistence_budget_binding_is_current(&owner.turn)
                })
    }

    /// The original active interval excludes a collected numeric hold and a
    /// proved, nonwriting capacity wait. A live query always consumes time.
    pub(crate) fn budget_persistence_deadline_is_held(&self, turn: &str) -> bool {
        self.budget_persistence_is_numerically_held(turn)
            || (self.budget_persistence_claim_is_quiescent(turn)
                && self
                    .agent
                    .agent_turn_peer_wait_started_at_ms
                    .contains_key(turn)
                && self
                    .agent
                    .agent_provider_persistence_generations
                    .get(turn)
                    .is_some_and(|owner| {
                        owner.budget_capacity_parked
                            && self.persistence_budget_binding_is_current(&owner.turn)
                    }))
    }

    /// Returns the exact nonwriting response and terminal observation order,
    /// not whichever earlier execution remains cached under this turn. Human
    /// Resume publishes original results before cancellation and withdrawal.
    pub(crate) fn budget_persistence_quiescent_source(
        &self,
        turn: &str,
    ) -> Result<Option<(mez_agent::AgentTurnExecution, Vec<mez_agent::ActionResult>)>> {
        if !self.budget_persistence_claim_is_quiescent(turn) {
            return Ok(None);
        }
        let Some(work) = self
            .agent
            .agent_provider_persistence_generations
            .get(turn)
            .and_then(|owner| owner.budget_work.as_deref())
        else {
            return Ok(None);
        };
        if work.is_actor_phase() {
            return self.quiescent_inline_response_source(work).map(Some);
        }
        Ok(Some((
            work.execution.clone(),
            work.settled_action_results_before_persistence.clone(),
        )))
    }

    /// Keeps existing idle reconciliation alive for retained unissued phases.
    /// This is a wake obligation, not a grant or evidence of physical retirement.
    pub(crate) fn budget_persistence_recovery_needed(&self) -> bool {
        self.agent
            .agent_provider_persistence_generations
            .values()
            .any(|owner| {
                owner.budget_work.is_some()
                    && owner.issuance.unclaimed()
                    && owner
                        .budget_claim
                        .as_ref()
                        .is_some_and(|claim| !claim.transferred())
            })
    }

    /// Hold retry pacing away from wall time in revision-wake regressions.
    #[cfg(test)]
    pub(crate) fn defer_budget_persistence_reoffer_for_tests(&mut self, turn: &str) {
        let owner = self
            .agent
            .agent_provider_persistence_generations
            .get_mut(turn)
            .expect("original test phase");
        owner.budget_retry_after =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
    }

    /// Bounded reoffers through the existing phase queue, not effect retries.
    /// At most one descriptor per original phase is queued; a live query or
    /// transferred claim is never reoffered. The first absolute phase deadline
    /// remains actor-owned and Stop/replacement removes this retained source.
    pub(crate) fn reoffer_budget_persistence_work(&mut self) -> usize {
        self.reconcile_budget_policy_notices();
        let ready: Vec<_> = self
            .agent
            .agent_scheduler
            .waiting_turns()
            .filter_map(|wait| {
                let id = &wait.turn_id;
                let owner = self.agent.agent_provider_persistence_generations.get(id)?;
                (owner.budget_capacity_parked
                    && !owner.budget_reoffer_queued
                    && self.budget_persistence_deadline_is_held(id)
                    && self.persistence_budget_subject_is_current(&owner.turn)
                    && !self.budget_activity_inhibits_turn(id))
                .then(|| id.clone())
            })
            .collect();
        for id in ready {
            // Queue pressure leaves the same scheduler wait and phase intact.
            let _ = self.agent.agent_scheduler.requeue_waiting(&id);
        }
        if self.agent.agent_scheduler.reacquiring_turns().any(|work| {
            self.agent
                .agent_provider_persistence_generations
                .get(&work.turn_id)
                .is_some_and(|owner| owner.budget_capacity_parked)
        }) && let Err(error) = self.start_ready_agent_turns()
        {
            eprintln!(
                "mezzanine: budget persistence scheduler wake refused ({:?})",
                error.kind()
            );
        }
        let now = std::time::Instant::now();
        // A qualified capacity wait needs no probe while policy is sufficient.
        // A lost or failed probe instead leaves active time running: even a
        // shared lift cannot replace its missing proof of a clean wait.
        let probe_needed: std::collections::BTreeSet<_> = self
            .agent
            .agent_provider_persistence_generations
            .iter()
            .filter(|(id, owner)| {
                if !owner.budget_capacity_parked
                    || !self.persistence_budget_subject_is_current(&owner.turn)
                {
                    return false;
                }
                if self.budget_persistence_deadline_is_held(id) {
                    return self.budget_activity_inhibits_turn(id);
                }
                self.agent_turn_ledger().turn(id).is_some_and(|turn| {
                    turn.deadline_at_unix_millis == 0
                        || crate::runtime::current_unix_millis() < turn.deadline_at_unix_millis
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut offers = Vec::new();
        for (id, owner) in self.agent.agent_provider_persistence_generations.iter_mut() {
            if !owner.budget_reoffer_queued
                && (!owner.budget_capacity_parked || probe_needed.contains(id))
                && owner.issuance.unclaimed()
                && owner
                    .budget_claim
                    .as_ref()
                    .is_some_and(RuntimeBudgetEffectClaim::available)
                && owner.budget_retry_after.is_some_and(|at| now >= at)
                && let Some(work) = &owner.budget_work
            {
                owner.budget_reoffer_queued = true;
                offers.push(work.clone());
            }
        }
        let count = offers.len();
        for work in offers {
            self.persistence.queue_provider_settlement(
                crate::runtime::RuntimeSideEffect::SettleAgentProviderPersistence { work },
            );
        }
        count
    }

    /// Registers original producer custody before preparing a budget claim.
    /// Refusal is unissued/pending, not a terminal patch result or permission.
    pub(crate) fn prepare_budget_filesystem_claim(
        &mut self,
        producer: &crate::runtime::native_filesystem::NativeFilesystemProducer,
    ) -> Result<RuntimeBudgetFilesystemClaimPreparation> {
        if !self.agent.budget_memberships.enabled {
            return self
                .claim_native_filesystem_producer(producer)
                .map(RuntimeBudgetFilesystemClaimPreparation::Complete);
        }
        if producer.is_closed()? {
            return Ok(RuntimeBudgetFilesystemClaimPreparation::Refused);
        }
        let Some(source) = self.prepare_budget_filesystem_source(producer)? else {
            return Ok(RuntimeBudgetFilesystemClaimPreparation::Refused);
        };
        let Some(reservation) = source.budget_claim.reserve() else {
            return Ok(RuntimeBudgetFilesystemClaimPreparation::Refused);
        };
        let turn = source.owner.turn.turn_id.clone();
        Ok(match self.prepare_budget_activity_claim(&turn) {
            RuntimeBudgetActivityPreparation::Read(work) => {
                RuntimeBudgetFilesystemClaimPreparation::Work(Box::new(
                    RuntimeBudgetNativeClaimWork {
                        work,
                        reservation,
                        action: source.owner.action.id.clone(),
                        source: ClaimSource::Filesystem {
                            attempt: producer.attempt().non_owning(),
                            offer: Arc::downgrade(&source),
                            cancellation: producer.attempt().cancellation(),
                        },
                        #[cfg(test)]
                        writer_gate: None,
                    },
                ))
            }
            _ => RuntimeBudgetFilesystemClaimPreparation::Refused,
        })
    }

    /// Transfers the exact prior writer claim into the already retained original
    /// producer. Scope, hook, completion and endpoint leases remain mandatory.
    pub(crate) fn finish_budget_filesystem_claim(
        &mut self,
        producer: &crate::runtime::native_filesystem::NativeFilesystemProducer,
        claim: RuntimeBudgetNativeClaim,
    ) -> Result<bool> {
        let RuntimeBudgetNativeClaim {
            read,
            mut reservation,
            action: _,
            source,
        } = claim;
        let ClaimSource::Filesystem { attempt, offer, .. } = source else {
            return Ok(false);
        };
        if producer.attempt() != &attempt
            || !self
                .retained_native_filesystem_producer(&attempt)
                .is_some_and(|original| original.same(producer))
        {
            return Ok(false);
        }
        let turn = read.work.turn.turn_id.clone();
        let budget_root = super::key(&read.work.owner.member);
        let transaction_ok = read.observed.is_ok();
        if !self.apply_budget_activity_read(*read)
            || !transaction_ok
            || self.budget_activity_operationally_inhibits_turn(&turn)
            || reservation
                .intent
                .0
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return Ok(false);
        }
        producer.claim_with(|attempt| {
            let dispatch = self.claim_native_filesystem_action_with_budget(
                attempt,
                &offer,
                &reservation.intent,
                budget_root,
            )?;
            // Closing may retain an issued dispatch yet report false. Only the
            // actual actor issuance, not its acceptance reply, consumes authority.
            reservation.handed_off = dispatch.is_some();
            Ok(dispatch)
        })
    }

    pub(crate) fn prepare_budget_native_shell_claim(
        &mut self,
        turn: &str,
        action: &str,
    ) -> RuntimeBudgetNativeClaimPreparation {
        if !self.agent.budget_memberships.enabled {
            return RuntimeBudgetNativeClaimPreparation::Disabled;
        }
        let Some(candidate) = self.budget_native_shell_candidate(turn, action) else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        let marker = candidate.marker.clone();
        let cancellation = candidate.cancellation.clone();
        let Some(pending) = self
            .agent
            .pending_native_shell_dispatches
            .get_mut(&(turn.into(), action.into()))
        else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        let intent = pending
            .budget_claim
            .get_or_insert_with(RuntimeBudgetEffectClaim::new);
        let Some(reservation) = intent.reserve() else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        match self.prepare_budget_activity_claim(turn) {
            RuntimeBudgetActivityPreparation::Read(work) => {
                RuntimeBudgetNativeClaimPreparation::Work(Box::new(RuntimeBudgetNativeClaimWork {
                    work,
                    reservation,
                    action: action.into(),
                    source: ClaimSource::Shell {
                        marker,
                        cancellation,
                    },
                    #[cfg(test)]
                    writer_gate: None,
                }))
            }
            _ => RuntimeBudgetNativeClaimPreparation::Refused,
        }
    }

    /// Adopts the original observation and transfers only an already claimed
    /// exact offer. A later numeric crossing cannot revoke this issued budget
    /// claim; human pause, cancellation and all ordinary owner gates still do.
    pub(crate) fn finish_budget_native_shell_claim(
        &mut self,
        claim: RuntimeBudgetNativeClaim,
    ) -> Result<Option<RuntimeNativeShellDispatch>> {
        let RuntimeBudgetNativeClaim {
            read,
            mut reservation,
            action,
            source,
        } = claim;
        let ClaimSource::Shell { marker, .. } = source else {
            return Ok(None);
        };
        let turn = read.work.turn.turn_id.clone();
        let budget_root = super::key(&read.work.owner.member);
        let transaction_ok = read.observed.is_ok();
        if !self.apply_budget_activity_read(*read)
            || !transaction_ok
            || self.budget_activity_operationally_inhibits_turn(&turn)
            || reservation
                .intent
                .0
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return Ok(None);
        }
        let result = self.claim_native_shell_action_with_budget(
            &turn,
            &action,
            &marker,
            &reservation.intent,
            budget_root,
        )?;
        reservation.handed_off = result.is_some();
        Ok(result)
    }

    pub(crate) fn prepare_budget_external_claim(
        &mut self,
        turn: &str,
        action: &str,
    ) -> Result<RuntimeBudgetNativeClaimPreparation> {
        if !self.agent.budget_memberships.enabled {
            return Ok(RuntimeBudgetNativeClaimPreparation::Disabled);
        }
        if !self.budget_external_candidate(turn, action)? {
            return Ok(RuntimeBudgetNativeClaimPreparation::Refused);
        }
        let Some(pending) = self
            .agent
            .pending_approved_external_actions
            .get_mut(&(turn.into(), action.into()))
        else {
            return Ok(RuntimeBudgetNativeClaimPreparation::Refused);
        };
        let offer = Arc::downgrade(&pending.identity);
        let Some(reservation) = pending
            .budget_claim
            .get_or_insert_with(RuntimeBudgetEffectClaim::new)
            .reserve()
        else {
            return Ok(RuntimeBudgetNativeClaimPreparation::Refused);
        };
        Ok(match self.prepare_budget_activity_claim(turn) {
            RuntimeBudgetActivityPreparation::Read(work) => {
                RuntimeBudgetNativeClaimPreparation::Work(Box::new(RuntimeBudgetNativeClaimWork {
                    work,
                    reservation,
                    action: action.into(),
                    source: ClaimSource::External { offer },
                    #[cfg(test)]
                    writer_gate: None,
                }))
            }
            _ => RuntimeBudgetNativeClaimPreparation::Refused,
        })
    }

    pub(crate) fn finish_budget_external_claim(
        &mut self,
        claim: RuntimeBudgetNativeClaim,
    ) -> Result<Option<crate::runtime::RuntimeApprovedExternalActionDispatch>> {
        let RuntimeBudgetNativeClaim {
            read,
            mut reservation,
            action,
            source,
        } = claim;
        let ClaimSource::External { offer } = source else {
            return Ok(None);
        };
        let turn = read.work.turn.turn_id.clone();
        let budget_root = super::key(&read.work.owner.member);
        let transaction_ok = read.observed.is_ok();
        if !self.apply_budget_activity_read(*read)
            || !transaction_ok
            || self.budget_activity_operationally_inhibits_turn(&turn)
            || reservation
                .intent
                .0
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return Ok(None);
        }
        let result = self.claim_approved_external_action_with_budget(
            &turn,
            &action,
            &offer,
            &reservation.intent,
            budget_root,
        )?;
        reservation.handed_off = result.is_some();
        Ok(result)
    }
}
