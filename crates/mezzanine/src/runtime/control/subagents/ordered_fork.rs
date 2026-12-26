//! Ordered publication of one fresh delegated conversation. Preparation and
//! adoption belong to the session actor; only the ordered writer may execute
//! or compensate the exact target selected by the original budget claim.

use super::*;
use crate::runtime::agent_state::RuntimeProviderPersistenceIssuance;
use mez_transcript_store::{
    AgentModelProfileSelection, SubagentForkTargetLease, TranscriptAppendBatch,
};

/// Actor-local setup retained until the exact ordered publication returns.
#[derive(Debug)]
pub(crate) struct RuntimePreparedOrderedFork {
    pub(super) child: PreparedSubagentSpawn,
    pub(super) read: RuntimeSubagentForkReadWork,
    pub(super) process: ForkPaneProcess,
    pub(super) published: PublishedForkChild,
}

/// Pure child inputs corresponding to the exact durable worker payload.
#[derive(Debug)]
pub(super) struct PublishedForkChild {
    pub(super) conversation: String,
    pub(super) entries: u64,
    pub(super) prompt_cache_lineage: Option<String>,
    pub(super) history: Option<crate::runtime::control::RuntimeAgentTranscriptContext>,
    pub(super) model: Option<String>,
}

/// A configured model name and optional generated profile definition.
pub(super) type ForkModelIdentity = (String, Option<AgentModelProfileSelection>);

/// Witness of the process originally allocated for an unbound pane.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ForkPaneProcess {
    Adapter(crate::runtime::PaneProcessInstance),
    Manager(u32),
}

impl ForkPaneProcess {
    pub(super) fn capture(service: &RuntimeSessionService, pane: &str) -> Option<Self> {
        service
            .adapter_owned_pane_process_instance(pane)
            .map(Self::Adapter)
            .or_else(|| {
                service
                    .manager_owned_pane_process_pid(pane)
                    .map(Self::Manager)
            })
    }
}

/// A fresh child has either completed locally or requires the ordered writer.
#[derive(Debug)]
pub(crate) enum RuntimeSubagentSpawnProgress {
    Complete(String),
    Publish(Box<RuntimeOrderedForkWork>),
}

/// Immutable storage payload, without actor or pane mutation authority.
#[derive(Debug)]
pub(super) struct ForkPayload {
    pub(super) lineage: mez_agent::SubagentSessionLineage,
    pub(super) actions: AllowedActionSet,
    pub(super) persistent: Option<(String, String, SubagentScopeDeclaration)>,
    pub(super) history: Option<TranscriptAppendBatch>,
    pub(super) model: Option<ForkModelIdentity>,
}

/// One ordered publication offer. The original writer retains the lease across
/// the actor decision; dropping a descriptor never deletes or retries anything.
#[derive(Debug)]
pub(crate) struct RuntimeOrderedForkWork {
    pub(crate) turn_id: String,
    pub(crate) issuance: RuntimeProviderPersistenceIssuance,
    pub(super) lease: SubagentForkTargetLease,
    pub(super) payload: ForkPayload,
    pub(super) child: RuntimePreparedOrderedFork,
    #[cfg(test)]
    gate: Option<OrderedForkTestGate>,
}

/// Storage result and custody returned to the ordered writer, not the actor.
#[derive(Debug)]
pub(crate) struct RuntimeOrderedForkPublication {
    pub(crate) turn_id: String,
    pub(crate) issuance: RuntimeProviderPersistenceIssuance,
    pub(crate) result: Result<()>,
    pub(crate) child: Option<RuntimePreparedOrderedFork>,
    lease: SubagentForkTargetLease,
    #[cfg(test)]
    rollback_gate: Option<ForkTestBarrier>,
}

/// Test-only holds at the actual blocking operations, after lease acquisition.
#[cfg(test)]
pub(crate) type ForkTestBarrier = (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

#[cfg(test)]
pub(crate) type OrderedForkTestGate = (ForkTestBarrier, ForkTestBarrier);

#[cfg(test)]
fn hold_at_boundary((entered, resume): ForkTestBarrier) {
    let _ = entered.send(());
    let _ = resume.recv();
}

/// An exact actor decision. Retention is fail-closed if a different live owner
/// has bound the destination; only an unadopted private generation is deleted.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RuntimeOrderedForkDecision {
    Adopted,
    Compensate,
    Retain,
}

impl RuntimeOrderedForkWork {
    /// Runs only on the ordered blocking worker. Losing the race with expiry
    /// is a positive withdrawal; a write already issued is never replayed.
    pub(crate) fn publish(mut self) -> RuntimeOrderedForkPublication {
        #[cfg(test)]
        let (publish_gate, rollback_gate) = self.gate.take().unzip();
        let result = if self.issuance.claim() {
            let _returned = self.issuance.observe_worker_return();
            #[cfg(test)]
            if let Some(gate) = publish_gate {
                hold_at_boundary(gate);
            }
            self.publish_claimed()
        } else {
            Err(MezError::conflict("ordered fork publication was withdrawn"))
        };
        RuntimeOrderedForkPublication {
            turn_id: self.turn_id,
            issuance: self.issuance,
            result,
            child: Some(self.child),
            lease: self.lease,
            #[cfg(test)]
            rollback_gate,
        }
    }

    /// Publishes restrictive authority first, then the checked initial receipt
    /// and model identity. Requalify the target under its original lease.
    fn publish_claimed(&mut self) -> Result<()> {
        let route = self
            .issuance
            .fork_spawn_route()
            .ok_or_else(|| MezError::invalid_state("ordered fork publication lost its route"))?;
        self.lease.check_target(&route.store, &route.child)?;
        self.lease.publish_contract(
            self.payload.lineage.clone(),
            self.payload.actions.clone(),
            self.payload
                .persistent
                .as_ref()
                .map(|(parent, objective, scope)| {
                    (parent.as_str(), objective.as_str(), scope.clone())
                }),
        )?;
        if let Some(history) = &self.payload.history {
            self.lease.publish_history(history)?;
        }
        if let Some((name, selection)) = &self.payload.model {
            self.lease
                .publish_model_identity(name, selection.as_ref())?;
        }
        Ok(())
    }
}

impl RuntimeOrderedForkPublication {
    /// Compensates only this leased directory, preserving unresolved receipts.
    pub(crate) fn compensate(self) -> Result<()> {
        #[cfg(test)]
        if let Some(gate) = self.rollback_gate {
            hold_at_boundary(gate);
        }
        self.lease.compensate()?;
        Ok(())
    }
}

impl RuntimeSessionService {
    /// Builds the exact initial payload without enrolling a visible conversation.
    pub(super) fn prepare_ordered_subagent_fork(
        &mut self,
        mut child: PreparedSubagentSpawn,
        turn_id: &str,
        issuance: &RuntimeProviderPersistenceIssuance,
        read: &RuntimeSubagentForkReadWork,
        lease: SubagentForkTargetLease,
    ) -> Result<RuntimeSubagentSpawnProgress> {
        let pane = child.started.pane_id.clone();
        let result = (|| {
            let route = issuance
                .fork_spawn_route()
                .ok_or_else(|| MezError::conflict("ordered fork route is unavailable"))?;
            let process = ForkPaneProcess::capture(self, &pane)
                .ok_or_else(|| MezError::conflict("prepared fork pane has no process owner"))?;
            let snapshot = child
                .fork_snapshot
                .take()
                .ok_or_else(|| MezError::conflict("prepared fork snapshot is unavailable"))?;
            let history =
                snapshot.child_batch(&route.child, &pane, current_unix_seconds().max(1))?;
            let model = self.prepare_subagent_model_identity(
                &child.spawn.parent_agent_id,
                child.initial_selection.as_ref(),
                child.role_model_profile.take(),
            )?;
            let published = PublishedForkChild {
                conversation: route.child.clone(),
                entries: history
                    .as_ref()
                    .map_or(0, |batch| batch.entries().len() as u64),
                prompt_cache_lineage: Some(snapshot.prompt_cache_lineage_id),
                history: Some(match history.as_ref() {
                    Some(batch) => {
                        fork_source::child_history(&pane, batch, Some(route.store.clone()))?
                    }
                    None => fork_source::empty_child_history(&pane, &route.child),
                }),
                model: model.as_ref().map(|(name, _)| name.clone()),
            };
            let payload = ForkPayload {
                lineage: mez_agent::SubagentSessionLineage {
                    parent_agent_id: child.child_lineage.parent_agent_id.clone(),
                    root_agent_id: child.child_lineage.root_agent_id.clone(),
                    depth: child.child_lineage.depth,
                    display_name: child.child_lineage.display_name.clone(),
                    terminal: child.child_lineage.terminal,
                },
                actions: child.child_allowed_actions.clone(),
                persistent: child.persistent.as_ref().map(|(parent, objective)| {
                    (parent.clone(), objective.clone(), child.child_scope.clone())
                }),
                history,
                model,
            };
            Ok(RuntimeSubagentSpawnProgress::Publish(Box::new(
                RuntimeOrderedForkWork {
                    turn_id: turn_id.to_owned(),
                    issuance: issuance.clone(),
                    lease,
                    payload,
                    child: RuntimePreparedOrderedFork {
                        child,
                        read: read.clone(),
                        process,
                        published,
                    },
                    #[cfg(test)]
                    gate: issuance.take_ordered_fork_gate(),
                },
            )))
        })();
        if result.is_err() {
            self.discard_unbound_ordered_fork_pane(&pane);
        }
        result
    }

    /// Refuses cleanup if the pane now has another incarnation or binding.
    pub(crate) fn ordered_fork_pane_is_owned(&self, pending: &RuntimePreparedOrderedFork) -> bool {
        let pane = &pending.child.started.pane_id;
        self.find_pane_descriptor(pane).is_some()
            && self.agent_shell_store().get(pane).is_none()
            && ForkPaneProcess::capture(self, pane).as_ref() == Some(&pending.process)
    }

    /// Rechecks the original parent's checked source and the current store.
    pub(crate) fn validate_ordered_fork_adoption(
        &self,
        pending: &RuntimePreparedOrderedFork,
        issuance: &RuntimeProviderPersistenceIssuance,
    ) -> Result<()> {
        pending.read.check_owner(self)?;
        let parent = &pending.child.spawn.parent_agent_id;
        let lineage = self.validate_subagent_spawn_capacity(parent, false)?;
        if lineage.root_agent_id != pending.child.child_lineage.root_agent_id
            || lineage.depth != pending.child.child_lineage.depth
            || self.subagent_descendant_is_fenced(parent)
            || (self.subagent_lineage(parent).is_some()
                && !self.subagent_lineage_has_live_parent_authority(parent))
        {
            return Err(MezError::conflict("ordered fork parent authority changed"));
        }
        let route = issuance
            .fork_spawn_route()
            .ok_or_else(|| MezError::conflict("ordered fork route is unavailable"))?;
        if pending.published.conversation != route.child
            || !self.ordered_fork_pane_is_owned(pending)
            || self.ordered_fork_target_is_live(issuance)
            || !self
                .agent_transcript_store()
                .is_some_and(|store| store.shares_handle_identity(&route.store))
            || route.source.as_deref().is_some_and(|source| {
                self.persistence.bookkeeping_pending(source)
                    || self.persistence.bookkeeping_failure(source).is_some()
            })
            || self
                .persistence
                .bookkeeping_failure(pending.read.parent_conversation())
                .is_some()
            || self.persistence.bookkeeping_failure(&route.child).is_some()
            || self
                .persistence
                .has_pending_transcript_entries(&route.child)
        {
            return Err(MezError::conflict(
                "ordered fork ownership changed before adoption",
            ));
        }
        Ok(())
    }

    /// Prevents deletion by either retired or current results once a live
    /// session owns the destination, even if it belongs to a different pane.
    pub(crate) fn ordered_fork_target_is_live(
        &self,
        issuance: &RuntimeProviderPersistenceIssuance,
    ) -> bool {
        issuance.fork_spawn_route().is_none_or(|route| {
            self.agent_shell_store()
                .sessions()
                .any(|session| session.session_id.eq_ignore_ascii_case(&route.child))
        })
    }

    /// Removes only the exact originally prepared, still unbound pane.
    pub(crate) fn discard_ordered_fork_pane(&mut self, pending: RuntimePreparedOrderedFork) {
        if self.ordered_fork_pane_is_owned(&pending) {
            self.discard_unbound_ordered_fork_pane(&pending.child.started.pane_id);
        }
    }

    /// Retires an unbound pane without deleting any conversation storage.
    fn discard_unbound_ordered_fork_pane(&mut self, pane: &str) {
        self.cleanup_failed_subagent_spawn_with_origin(
            None,
            pane,
            &format!("agent-{pane}"),
            None,
            crate::runtime::PaneCloseLifecycleOrigin::for_spawn(true),
            false,
        );
    }

    /// Installs a child whose exact durable writes already completed.
    pub(crate) fn adopt_ordered_fork_pane(
        &mut self,
        pending: RuntimePreparedOrderedFork,
    ) -> Result<String> {
        self.finish_runtime_subagent_spawn(None, pending.child, Some(pending.published))
    }
}
