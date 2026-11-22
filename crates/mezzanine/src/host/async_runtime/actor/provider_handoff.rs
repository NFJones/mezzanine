//! Source-owned provider-lane dispatch transfer under transient pressure.
//!
//! The service retains provider, external, native, compaction, memory and title work;
//! this owner retains only refused/offered identities, never payloads or rights.
//! Eligibility is separate from ownership: temporarily blocked external work
//! must not lose recovery metadata while waiting for a persistence barrier or
//! another action. Normal poll/retry scheduling and strict producer admission
//! remain unchanged. Offers last until actual preparation/claim settlement.
//! Native identity includes the existing immutable transaction marker: an old
//! phase refusal cannot accelerate a later phase of the same logical action.

use super::{AsyncRuntimeSessionActor, Result, RuntimeSideEffect};
use crate::runtime::RuntimeSessionService;

/// Existing service source identity, not a claim or permission to execute.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SourceDispatch {
    /// One pending provider turn; its claim captures the actual generation.
    Provider(String),
    /// One approved action; its claim allocates the actual external attempt.
    External(String, String),
    /// One exact native phase, fenced by its existing transaction marker.
    Native(String, String, String),
    /// One opaque filesystem source; registered producers own paused retries.
    Filesystem(crate::runtime::RuntimeNativeFilesystemOffer),
    /// One queued compactor, fenced by its existing task generation.
    Compaction(String, u64),
    /// One memory request, fenced by its existing observation identity.
    Remember(String, String),
    /// One unissued title request, independent of its issued accounting attempts.
    Title(String, String),
}

/// Non-owning retirement witnesses only: neither a worker nor a request payload.
/// The caller and physical work/result each retain their sole strong reference.
#[derive(Debug)]
pub(crate) struct BudgetPreparation {
    observer: std::sync::Weak<()>,
    worker: std::sync::Weak<()>,
}

impl SourceDispatch {
    /// Extracts only supported source-owned descriptor families.
    fn from_effect(effect: &RuntimeSideEffect, service: &RuntimeSessionService) -> Option<Self> {
        match effect {
            RuntimeSideEffect::DispatchAgentProvider { turn_id, .. } => {
                Some(Self::Provider(turn_id.clone()))
            }
            RuntimeSideEffect::DispatchApprovedExternalAction { turn_id, action_id } => {
                Some(Self::External(turn_id.clone(), action_id.clone()))
            }
            RuntimeSideEffect::DispatchNativeShellAction { turn_id, action_id } => service
                .pending_native_shell_action_marker(turn_id, action_id)
                .map(|marker| Self::Native(turn_id.clone(), action_id.clone(), marker.to_string())),
            RuntimeSideEffect::DispatchNativeFilesystemAction { offer } => {
                Some(Self::Filesystem(offer.clone()))
            }
            RuntimeSideEffect::DispatchAgentCompaction {
                pane_id,
                task_generation,
            } => Some(Self::Compaction(pane_id.clone(), *task_generation)),
            RuntimeSideEffect::DispatchAgentRemember {
                pane_id,
                observation_id,
            } => Some(Self::Remember(pane_id.clone(), observation_id.clone())),
            RuntimeSideEffect::DispatchAgentSessionTitle {
                conversation_id,
                dispatch_id,
            } => Some(Self::Title(conversation_id.clone(), dispatch_id.clone())),
            _ => None,
        }
    }

    /// Tests unclaimed source custody independently of temporary readiness.
    fn is_owned(&self, service: &RuntimeSessionService) -> bool {
        match self {
            Self::Provider(turn_id) => service.agent_provider_task_is_pending(turn_id),
            Self::External(turn_id, action_id) => {
                service.approved_external_action_is_unclaimed(turn_id, action_id)
            }
            Self::Native(turn_id, action_id, marker) => {
                service.pending_native_shell_action_marker(turn_id, action_id)
                    == Some(marker.as_str())
            }
            Self::Filesystem(offer) => service
                .pending_native_filesystem_actions()
                .iter()
                .any(|pending| pending == offer),
            Self::Compaction(pane, generation) => {
                service.pending_agent_compaction_task_generation(pane) == Some(*generation)
                    && service.agent_compaction_task_is_current(pane, *generation)
            }
            Self::Remember(pane, observation) => {
                service.pending_agent_remember_observation_id(pane) == Some(observation.as_str())
            }
            Self::Title(conversation, dispatch) => {
                service.pending_agent_session_title_dispatch_id(conversation)
                    == Some(dispatch.as_str())
            }
        }
    }
}

impl AsyncRuntimeSessionActor {
    /// Captures eligible, not-yet-queued source identities before an accepted
    /// worker completion. This is readiness evidence, not ownership or a claim:
    /// bookkeeping may release an existing blocked source as well as start one.
    pub(super) fn ready_dispatch_sources(
        &self,
    ) -> Result<std::collections::BTreeSet<SourceDispatch>> {
        Ok(self
            .pending_provider_dispatch_side_effects()?
            .iter()
            .filter_map(|effect| SourceDispatch::from_effect(effect, &self.service))
            .collect())
    }

    /// Transfers only sources that became ready across one serialized accepted
    /// completion. Previously eligible work retains ordinary producer scheduling;
    /// stale callbacks must not call this helper. The service still owns every
    /// payload and existing committed admission retains exact refused identities.
    /// Projection/admission diagnostics are bounded and best effort, never a
    /// substitute for source custody or permission to replay completed work.
    pub(super) fn queue_newly_ready_dispatch_sources(
        &mut self,
        previous: Result<std::collections::BTreeSet<SourceDispatch>>,
    ) {
        let transfer = previous.and_then(|previous| {
            let effects = self
                .pending_provider_dispatch_side_effects()?
                .into_iter()
                .filter(|effect| {
                    SourceDispatch::from_effect(effect, &self.service)
                        .is_some_and(|source| !previous.contains(&source))
                })
                .collect();
            self.admit_committed_side_effects(effects)
        });
        if let Err(error) = transfer {
            let _ = self.service.append_runtime_diagnostic_event(format!(
                r#"{{"kind":"accepted_completion_dispatch_transfer_failed","error_kind":"{:?}"}}"#,
                error.kind(),
            ));
        }
    }

    /// Retains identities only after committed admission refuses descriptors.
    /// Ordinary pending tasks keep their established poll/retry scheduling.
    pub(super) fn record_refused_provider_sources(&mut self, effects: &[RuntimeSideEffect]) {
        self.refused_dispatch_sources
            .retain(|source| source.is_owned(&self.service));
        for source in effects
            .iter()
            .filter_map(|effect| SourceDispatch::from_effect(effect, &self.service))
        {
            if source.is_owned(&self.service) {
                self.refused_dispatch_sources.insert(source);
            }
        }
    }

    /// Releases a provider offer at its real preparation/claim boundary.
    pub(super) fn settle_provider_offer(&mut self, turn_id: &str) {
        self.settle_source_offer(SourceDispatch::Provider(turn_id.to_string()));
    }

    /// A no-work Prepare must not settle another caller's live preparation.
    pub(super) fn provider_preparation_is_retained(&self, turn_id: &str) -> bool {
        self.budget_preparations
            .contains_key(&SourceDispatch::Provider(turn_id.to_owned()))
    }

    /// A returned result must carry the original caller allocation. A failed
    /// worker join has no physical result to match, but still has that caller
    /// witness and can settle only the original preparation.
    pub(super) fn provider_preparation_result_is_current(
        &self,
        turn_id: &str,
        preparation: &crate::runtime::RuntimeAgentProviderPreparationOutcome,
    ) -> bool {
        let retained = self
            .budget_preparations
            .get(&SourceDispatch::Provider(turn_id.to_owned()));
        match (retained, &preparation._budget_preparation_observer) {
            (Some(owner), Some(observer)) => {
                owner.observer.ptr_eq(&std::sync::Arc::downgrade(observer))
                    && preparation._budget_preparation_worker.as_ref().map_or_else(
                        || owner.worker.strong_count() == 0,
                        |worker| owner.worker.ptr_eq(&std::sync::Arc::downgrade(worker)),
                    )
            }
            (None, None) => preparation.budget_readiness.is_none(),
            _ => false,
        }
    }

    /// Releases offered native phases after the service's actual claim attempt.
    /// A successful claim excludes its marker; a no-work claim may retain the
    /// same unclaimed phase. Retired/replaced markers cannot follow a new phase.
    pub(super) fn settle_native_offer(&mut self, turn_id: &str, action_id: &str) {
        let sources: Vec<_> = self.offered_dispatch_sources.iter()
            .filter(|source| matches!(source, SourceDispatch::Native(owner, action, _) if owner == turn_id && action == action_id))
            .cloned().collect();
        for source in sources {
            self.settle_source_offer(source);
        }
    }

    /// Returns still-owned work to its source; successful claims remain excluded
    /// by the existing service readiness checks, not by guessed worker outcomes.
    pub(super) fn settle_source_offer(&mut self, source: SourceDispatch) {
        if self.offered_dispatch_sources.remove(&source) && source.is_owned(&self.service) {
            self.refused_dispatch_sources.insert(source);
        }
    }

    /// Ordinary membership publication uses the same bounded retirement owner
    /// as auxiliary preparation. Capture must be registered before reply, since
    /// a lost reply is not proof that physical work or its result has retired.
    pub(super) fn prepare_provider_budget_source(
        &mut self,
        agent: &mez_core::ids::AgentId,
        turn: &str,
    ) -> Result<Option<crate::runtime::RuntimeAgentProviderPreparationWork>> {
        self.recover_retired_budget_preparations();
        let key = SourceDispatch::Provider(turn.to_owned());
        if self.budget_preparations.contains_key(&key) {
            return Ok(None);
        }
        let Some(mut work) = self
            .service
            .prepare_pending_agent_provider_work(agent, turn)?
        else {
            return Ok(None);
        };
        // The witness follows actual accounting work, not MCP/auth.
        if work.budget_membership.is_some() || work.budget_readiness.is_some() {
            self.retain_budget_preparation_source(key, &mut work)?;
        }
        Ok(Some(work))
    }

    /// Register custody before returning the work. A lost reply or cancelled
    /// public handle cannot leave a source offered forever. Do not reoffer it
    /// while either the original observer or physical worker/result survives.
    pub(super) fn prepare_auxiliary_budget_source(
        &mut self,
        source: &crate::runtime::RuntimeBudgetAuxiliarySource,
    ) -> Result<Option<crate::runtime::RuntimeAgentProviderPreparationWork>> {
        self.recover_retired_budget_preparations();
        use crate::runtime::RuntimeBudgetAuxiliarySource;
        let key = match source {
            RuntimeBudgetAuxiliarySource::Compaction { pane, generation } => {
                SourceDispatch::Compaction(pane.clone(), *generation)
            }
            RuntimeBudgetAuxiliarySource::Remember { pane, observation } => {
                SourceDispatch::Remember(pane.clone(), observation.clone())
            }
            RuntimeBudgetAuxiliarySource::Title {
                conversation,
                dispatch,
            } => SourceDispatch::Title(conversation.clone(), dispatch.clone()),
        };
        // No unbounded backlog of cancelled observers or abandoned publications.
        if self.budget_preparations.contains_key(&key) || self.budget_preparations.len() >= 4096 {
            return Err(crate::error::MezError::conflict(
                "original auxiliary budget preparation is still retained or at capacity",
            ));
        }
        let Some(mut work) = self.service.prepare_runtime_budget_auxiliary(source)? else {
            return Ok(None);
        };
        self.retain_budget_preparation_source(key, &mut work)?;
        Ok(Some(work))
    }

    /// One finite owner shared by ordinary and auxiliary membership work. It
    /// contains no payload and confers no provider/MCP/effect replay authority.
    fn retain_budget_preparation_source(
        &mut self,
        key: SourceDispatch,
        work: &mut crate::runtime::RuntimeAgentProviderPreparationWork,
    ) -> Result<()> {
        if self.budget_preparations.contains_key(&key) || self.budget_preparations.len() >= 4096 {
            return Err(crate::error::MezError::conflict(
                "original budget preparation is still retained or at capacity",
            ));
        }
        let observer = work
            .budget_preparation_observer
            .take()
            .unwrap_or_else(|| std::sync::Arc::new(()));
        let worker = std::sync::Arc::new(());
        self.budget_preparations.insert(
            key.clone(),
            BudgetPreparation {
                observer: std::sync::Arc::downgrade(&observer),
                worker: std::sync::Arc::downgrade(&worker),
            },
        );
        self.offered_dispatch_sources.insert(key);
        work.budget_preparation_observer = Some(observer);
        work.budget_preparation_worker = Some(worker);
        Ok(())
    }

    /// Existing refill/timer progress observes physical retirement; there is no
    /// detached callback, provider replay, deadline guess or new recovery queue.
    pub(super) fn recover_retired_budget_preparations(&mut self) -> usize {
        let retired: Vec<_> = self
            .budget_preparations
            .iter()
            .filter(|(_, custody)| {
                custody.observer.strong_count() == 0 && custody.worker.strong_count() == 0
            })
            .map(|(source, _)| source.clone())
            .collect();
        let count = retired.len();
        for source in retired {
            self.budget_preparations.remove(&source);
            self.settle_source_offer(source);
        }
        count
    }

    /// Fences recovered descriptors before drain-triggered refill can see their
    /// still-pending service sources. Arbitrary adapter records cannot grow it.
    pub(super) fn record_provider_offers(&mut self, effects: &[RuntimeSideEffect]) {
        for source in effects
            .iter()
            .filter_map(|effect| SourceDispatch::from_effect(effect, &self.service))
        {
            let refused = self.refused_dispatch_sources.remove(&source);
            // Filesystem root registration deliberately precedes async claim.
            // Fence every drained offer during that window, not only retries.
            if (refused || matches!(source, SourceDispatch::Filesystem(_)))
                && source.is_owned(&self.service)
            {
                self.offered_dispatch_sources.insert(source);
            }
        }
    }

    /// Selects a fitting prefix using ordinary service eligibility/deduplication.
    /// Only genuinely refused sources participate; no work payload is removed
    /// from the service and no action/provider/event is replayed.
    pub(super) fn queue_fitting_provider_sources(&mut self) -> Result<usize> {
        self.recover_retired_budget_preparations();
        self.offered_dispatch_sources
            .retain(|source| source.is_owned(&self.service));
        self.refused_dispatch_sources
            .retain(|source| source.is_owned(&self.service));
        if self.refused_dispatch_sources.is_empty()
            || self.available_committed_side_effect_capacity() == 0
        {
            return Ok(0);
        }
        let effects: Vec<_> = self
            .pending_provider_dispatch_side_effects()?
            .into_iter()
            .filter(|effect| {
                SourceDispatch::from_effect(effect, &self.service)
                    .is_some_and(|source| self.refused_dispatch_sources.contains(&source))
            })
            .take(self.available_committed_side_effect_capacity())
            .collect();
        let count = effects.len();
        if count > 0 {
            self.admit_committed_side_effects(effects)?;
        }
        Ok(count)
    }
}
