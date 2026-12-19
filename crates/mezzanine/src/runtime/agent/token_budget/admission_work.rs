//! Retained authorization work for one original planned physical exchange.
//!
//! This owns the actual blocking authorization handle, not another admission
//! queue or expense ledger. Cancellation drops only a borrowed wait. One new
//! native grant can be delivered once; database reconciliation is evidence
//! only. A positively held, nonwriting attempt may be explicitly reconsidered
//! under current policy, with pacing and ordinary lifecycle checks owned by the
//! caller. Failed/uncertain authorization is never automatically repeated.

use super::request::{
    RuntimeBudgetAttemptAdmission, RuntimeBudgetAttemptWork, RuntimeBudgetUnusedAttempt,
};
use crate::error::{MezError, Result};
use crate::storage::token_usage::budget::admission::{
    BudgetAdmissionHold, BudgetAdmissionOutcome, BudgetAdmissionWaitState, BudgetSendPermit,
};
use crate::storage::token_usage::budget::membership::BudgetMembership;
use std::sync::{Arc, Weak};
use tokio::{sync::Mutex, task::JoinHandle};

#[derive(Debug)]
enum Outcome {
    Queued,
    Grant(BudgetSendPermit),
    Evidence(BudgetAdmissionOutcome),
    Held(BudgetAdmissionHold),
}

impl Outcome {
    fn capture(result: RuntimeBudgetAttemptAdmission) -> Self {
        match result {
            RuntimeBudgetAttemptAdmission::Queued => Self::Queued,
            RuntimeBudgetAttemptAdmission::Authorized(permit) => Self::Grant(permit.into_native()),
            RuntimeBudgetAttemptAdmission::PreviouslyAuthorized(outcome) => Self::Evidence(outcome),
            RuntimeBudgetAttemptAdmission::Held(reason) => Self::Held(reason),
        }
    }
}

#[derive(Debug, Default)]
enum Writer {
    #[default]
    Unstarted,
    Running(JoinHandle<Result<Outcome>>),
    Completed(Result<Outcome>),
}

#[derive(Debug, Default)]
struct State {
    writer: Writer,
    query: Option<JoinHandle<Result<Option<BudgetAdmissionOutcome>>>>,
    wait_query: Option<JoinHandle<Result<BudgetAdmissionWaitState>>>,
    recovered: Option<BudgetAdmissionOutcome>,
    retry_after_absence: bool,
    /// Only the retained Held state owns this epoch. Captures borrow it weakly
    /// so reconsideration revokes them before any new native writer can run.
    hold_epoch: Option<Arc<()>>,
    /// The actual running writer, not its cancellable observer, owns this
    /// ordering lifetime until join. It carries no source or send authority.
    reconsideration_window: Option<Arc<()>>,
}

/// Contains no idle reverse reference to the original AttemptSource. Even a
/// completed but unobserved worker result stores only native permit custody.
#[derive(Debug, Clone, Default)]
pub(super) struct SharedAdmission(Arc<Mutex<State>>);

/// Keep in the existing request/journal owner, outside cancellable observers.
/// Destruction is not actual join, safe retirement, or exposure-release proof.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeBudgetAdmissionWork {
    work: RuntimeBudgetAttemptWork,
    shared: SharedAdmission,
}

/// Sealed, revocable capture of a local unstarted queue or observed nonwriting
/// native hold on one original attempt. It supplies no native refusal evidence
/// for a local queue, nor grant, retry, or scheduler-resume authority. The
/// actor must still validate its current claim and original membership owner.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeBudgetHeldAttempt {
    work: RuntimeBudgetAttemptWork,
    epoch: Weak<()>,
}

#[derive(Debug)]
pub(super) struct WeakHeldAttempt {
    work: super::request::WeakAttemptWork,
    epoch: Weak<()>,
}

impl WeakHeldAttempt {
    pub(super) fn upgrade(&self) -> Option<RuntimeBudgetHeldAttempt> {
        self.epoch.upgrade()?;
        Some(RuntimeBudgetHeldAttempt {
            work: self.work.upgrade()?,
            epoch: self.epoch.clone(),
        })
    }
}

impl RuntimeBudgetHeldAttempt {
    pub(super) fn downgrade(&self) -> WeakHeldAttempt {
        WeakHeldAttempt {
            work: self.work.downgrade(),
            epoch: self.epoch.clone(),
        }
    }

    pub(super) fn root(&self) -> &mez_agent::token_budget::BudgetRootId {
        self.work.root()
    }

    pub(super) fn original_budget_member(&self) -> &BudgetMembership {
        self.work.original_budget_member()
    }

    pub(super) fn ordinary_subject(&self) -> Option<(&str, &str, u64)> {
        self.work.ordinary_subject()
    }

    pub(crate) fn compaction_subject(&self) -> Option<(&str, u64)> {
        match self.auxiliary_claim()? {
            super::auxiliary::RuntimeBudgetAuxiliaryClaim::Compaction { pane, generation } => {
                Some((pane, *generation))
            }
            _ => None,
        }
    }

    pub(super) fn matches_live_auxiliary_owner(
        &self,
        owner: &super::request::RuntimeBudgetRequestOwner,
    ) -> bool {
        self.matches_owner(owner) && self.work.matches_live_auxiliary_owner(owner)
    }

    pub(crate) fn is_remember(&self) -> bool {
        matches!(
            self.work.auxiliary_claim(),
            Some(super::auxiliary::RuntimeBudgetAuxiliaryClaim::Remember { .. })
        )
    }

    pub(crate) fn is_title(&self) -> bool {
        matches!(
            self.work.auxiliary_claim(),
            Some(super::auxiliary::RuntimeBudgetAuxiliaryClaim::Title { .. })
        )
    }

    pub(super) fn auxiliary_claim(&self) -> Option<&super::auxiliary::RuntimeBudgetAuxiliaryClaim> {
        self.work.auxiliary_claim()
    }

    pub(crate) fn matches_owner(&self, owner: &super::request::RuntimeBudgetRequestOwner) -> bool {
        self.epoch.upgrade().is_some() && self.work.matches_owner(owner)
    }

    pub(super) fn matches_claim(&self, agent: &str, turn: &str, generation: u64) -> bool {
        self.epoch.upgrade().is_some() && self.work.matches_claim(agent, turn, generation)
    }

    pub(super) fn same_capture(&self, other: &Self) -> bool {
        self.epoch.ptr_eq(&other.epoch) && self.epoch.upgrade().is_some()
    }
}

impl RuntimeBudgetAdmissionWork {
    pub(super) fn new(work: RuntimeBudgetAttemptWork, shared: SharedAdmission) -> Self {
        Self { work, shared }
    }

    /// Capture a local unstarted queue or joined nonwriting native hold.
    /// Local queuing supplies no native refusal/grant evidence. All clones
    /// share the same epoch until explicit native authorization.
    pub(crate) async fn capture_held(&self) -> Result<RuntimeBudgetHeldAttempt> {
        let mut state = self.shared.0.lock().await;
        if state.recovered.is_some()
            || !matches!(
                state.writer,
                Writer::Completed(Ok(Outcome::Held(_) | Outcome::Queued))
            )
        {
            return Err(MezError::invalid_state(
                "budget parking requires original hold",
            ));
        }
        let epoch = Arc::downgrade(state.hold_epoch.get_or_insert_with(|| Arc::new(())));
        Ok(RuntimeBudgetHeldAttempt {
            work: self.work.clone(),
            epoch,
        })
    }

    /// Observe dependencies for a local queue or positively nonwriting hold.
    /// Retains the actual reader across cancellation; clones join that reader
    /// instead of spawning replacements. Caller owns pacing, fair reacquisition
    /// and lifecycle checks; this method never retries authorization or sends.
    pub(crate) async fn observe_held(&self) -> Result<BudgetAdmissionWaitState> {
        let work = self.work.clone();
        self.observe_held_using(move || work.observe_admission_wait())
            .await
    }

    async fn observe_held_using<F>(&self, query: F) -> Result<BudgetAdmissionWaitState>
    where
        F: FnOnce() -> Result<BudgetAdmissionWaitState> + Send + 'static,
    {
        let mut state = self.shared.0.lock().await;
        if state.recovered.is_some()
            || !matches!(
                state.writer,
                Writer::Completed(Ok(Outcome::Held(_) | Outcome::Queued))
            )
        {
            return Err(MezError::invalid_state(
                "budget wait observation requires original hold",
            ));
        }
        if state.wait_query.is_none() {
            state.wait_query = Some(tokio::task::spawn_blocking(query));
        }
        observe_wait_query(&mut state)
            .await?
            .ok_or_else(|| MezError::invalid_state("budget wait observation unavailable"))
    }

    /// Queue this original before any native writer. Only the existing actor
    /// park/select/resume path may then proceed to native authorization. This
    /// does not allocate durable registration, numeric hold or send authority.
    pub(crate) async fn queue_initial(&self) -> Result<RuntimeBudgetAttemptAdmission> {
        let mut state = self.shared.0.lock().await;
        match state.writer {
            Writer::Unstarted => state.writer = Writer::Completed(Ok(Outcome::Queued)),
            Writer::Completed(Ok(Outcome::Queued)) => {}
            _ => return Err(MezError::conflict("initial budget work already started")),
        }
        self.take_outcome(&mut state)
    }

    /// Delivers at most one original permit. Clones share its actual worker;
    /// later claims return only evidence, the original hold, or sticky failure.
    pub(crate) async fn claim(&self) -> Result<RuntimeBudgetAttemptAdmission> {
        let work = self.work.clone();
        self.claim_using(move || work.authorize()).await
    }

    async fn claim_using<F>(&self, authorize: F) -> Result<RuntimeBudgetAttemptAdmission>
    where
        F: FnOnce() -> Result<RuntimeBudgetAttemptAdmission> + Send + 'static,
    {
        let mut state = self.shared.0.lock().await;
        observe_query(&mut state).await?;
        if let Some(outcome) = &state.recovered {
            return Ok(RuntimeBudgetAttemptAdmission::PreviouslyAuthorized(
                outcome.clone(),
            ));
        }
        if matches!(state.writer, Writer::Unstarted) {
            state.writer = spawn(authorize);
        }
        observe_writer(&mut state).await;
        self.take_outcome(&mut state)
    }

    /// Join the actual writer and withdraw ONLY its retained original permit.
    /// Evidence from a prior handoff/query cannot prove unused send authority.
    /// No await separates withdrawal from transfer into non-send custody.
    pub(crate) async fn retire_unused(&self) -> Result<Option<RuntimeBudgetUnusedAttempt>> {
        let mut state = self.shared.0.lock().await;
        observe_writer(&mut state).await;
        if !matches!(state.writer, Writer::Completed(Ok(Outcome::Grant(_)))) {
            return Ok(None);
        }
        match self.take_outcome(&mut state)? {
            RuntimeBudgetAttemptAdmission::Authorized(permit) => Ok(Some(permit.retire_unused())),
            _ => Err(MezError::invalid_state(
                "budget unused permit custody changed",
            )),
        }
    }

    fn take_outcome(&self, state: &mut State) -> Result<RuntimeBudgetAttemptAdmission> {
        match &state.writer {
            Writer::Completed(Ok(Outcome::Grant(permit))) => {
                let evidence = permit.outcome().clone();
                let previous = std::mem::replace(
                    &mut state.writer,
                    Writer::Completed(Ok(Outcome::Evidence(evidence))),
                );
                // No await separates taking the original permit and delivering
                // it. The replaced state can never mint a second permit.
                if let Writer::Completed(Ok(Outcome::Grant(permit))) = previous {
                    Ok(RuntimeBudgetAttemptAdmission::Authorized(
                        self.work.wrap_permit(permit),
                    ))
                } else {
                    Err(MezError::invalid_state(
                        "budget authorization result changed",
                    ))
                }
            }
            Writer::Completed(Ok(Outcome::Evidence(outcome))) => Ok(
                RuntimeBudgetAttemptAdmission::PreviouslyAuthorized(outcome.clone()),
            ),
            Writer::Completed(Ok(Outcome::Queued)) => Ok(RuntimeBudgetAttemptAdmission::Queued),
            Writer::Completed(Ok(Outcome::Held(reason))) => {
                Ok(RuntimeBudgetAttemptAdmission::Held(*reason))
            }
            Writer::Completed(Err(error)) => Err(error.clone()),
            _ => Err(MezError::invalid_state(
                "budget authorization worker not observed",
            )),
        }
    }

    /// Start an unstarted local queue or reconsider a joined nonwriting hold.
    /// No internal timer/loop, fresh identity, or retry of an uncertain grant.
    pub(crate) async fn retry_held(&self) -> Result<RuntimeBudgetAttemptAdmission> {
        self.retry_held_with_window(None).await
    }

    /// Transfer ordering custody only when the exact native writer starts.
    /// Cancellation before that point releases promptly; afterward the shared
    /// writer retains the window until actual join, never grants send authority.
    pub(crate) async fn retry_held_with_window(
        &self,
        window: Option<Arc<()>>,
    ) -> Result<RuntimeBudgetAttemptAdmission> {
        let work = self.work.clone();
        self.retry_held_using(window, move || {
            let result = work.authorize();
            #[cfg(test)]
            work.gate_reconsidered_grant_for_tests(&result)?;
            result
        })
        .await
    }

    async fn retry_held_using<F>(
        &self,
        window: Option<Arc<()>>,
        authorize: F,
    ) -> Result<RuntimeBudgetAttemptAdmission>
    where
        F: FnOnce() -> Result<RuntimeBudgetAttemptAdmission> + Send + 'static,
    {
        let mut state = self.shared.0.lock().await;
        observe_wait_query(&mut state).await?;
        observe_query(&mut state).await?;
        if state.recovered.is_some()
            || !matches!(
                state.writer,
                Writer::Completed(Ok(Outcome::Held(_) | Outcome::Queued))
            )
        {
            return Err(MezError::invalid_state(
                "budget authorization retry requires an observed hold",
            ));
        }
        state.hold_epoch = None;
        state.reconsideration_window = window;
        state.writer = spawn(authorize);
        observe_writer(&mut state).await;
        self.take_outcome(&mut state)
    }

    /// Join the original authorization before querying exact durable evidence.
    /// Positive recovery can NEVER reconstruct a lost/dropped spend permit.
    pub(crate) async fn reconcile(&self) -> Result<Option<BudgetAdmissionOutcome>> {
        let work = self.work.clone();
        self.reconcile_using(move || work.reconcile_admission())
            .await
    }

    async fn reconcile_using<F>(&self, query: F) -> Result<Option<BudgetAdmissionOutcome>>
    where
        F: FnOnce() -> Result<Option<BudgetAdmissionOutcome>> + Send + 'static,
    {
        let mut state = self.shared.0.lock().await;
        // The original journal's cancellation drain also joins a retained wait
        // reader before its native source/store can be retired.
        observe_wait_query(&mut state).await?;
        observe_writer(&mut state).await;
        if let Some(outcome) = &state.recovered {
            return Ok(Some(outcome.clone()));
        }
        match &state.writer {
            Writer::Completed(Ok(Outcome::Grant(permit))) => {
                return Ok(Some(permit.outcome().clone()));
            }
            Writer::Completed(Ok(Outcome::Evidence(outcome))) => return Ok(Some(outcome.clone())),
            _ => {}
        }
        if state.query.is_none() {
            state.retry_after_absence = false;
            state.query = Some(tokio::task::spawn_blocking(query));
        }
        observe_query(&mut state).await
    }

    /// Retry only this authorization transaction after a joined failure and a
    /// fresh positive absence query. Never retries a send, or a lost grant.
    pub(crate) async fn retry_after_absence(&self) -> Result<RuntimeBudgetAttemptAdmission> {
        let mut state = self.shared.0.lock().await;
        observe_query(&mut state).await?;
        if !state.retry_after_absence || !matches!(state.writer, Writer::Completed(Err(_))) {
            return Err(MezError::invalid_state(
                "budget authorization retry requires joined failure and original absence",
            ));
        }
        state.retry_after_absence = false;
        let work = self.work.clone();
        state.writer = spawn(move || work.authorize());
        observe_writer(&mut state).await;
        self.take_outcome(&mut state)
    }

    #[cfg(test)]
    pub(crate) async fn claim_with_for_test<F>(
        &self,
        authorize: F,
    ) -> Result<RuntimeBudgetAttemptAdmission>
    where
        F: FnOnce() -> Result<RuntimeBudgetAttemptAdmission> + Send + 'static,
    {
        self.claim_using(authorize).await
    }

    #[cfg(test)]
    pub(crate) async fn retry_held_with_for_test<F>(
        &self,
        window: Option<Arc<()>>,
        authorize: F,
    ) -> Result<RuntimeBudgetAttemptAdmission>
    where
        F: FnOnce() -> Result<RuntimeBudgetAttemptAdmission> + Send + 'static,
    {
        self.retry_held_using(window, authorize).await
    }

    #[cfg(test)]
    pub(crate) async fn reconcile_with_for_test<F>(
        &self,
        query: F,
    ) -> Result<Option<BudgetAdmissionOutcome>>
    where
        F: FnOnce() -> Result<Option<BudgetAdmissionOutcome>> + Send + 'static,
    {
        self.reconcile_using(query).await
    }

    #[cfg(test)]
    pub(crate) async fn observe_held_with_for_test<F>(
        &self,
        query: F,
    ) -> Result<BudgetAdmissionWaitState>
    where
        F: FnOnce() -> Result<BudgetAdmissionWaitState> + Send + 'static,
    {
        self.observe_held_using(query).await
    }

    /// Scheduling-only probe: never joins or takes a completed grant result.
    #[cfg(test)]
    pub(crate) async fn worker_finished_for_test(&self) -> bool {
        matches!(&self.shared.0.lock().await.writer, Writer::Running(handle) if handle.is_finished())
    }
}

fn spawn<F>(authorize: F) -> Writer
where
    F: FnOnce() -> Result<RuntimeBudgetAttemptAdmission> + Send + 'static,
{
    Writer::Running(tokio::task::spawn_blocking(move || {
        authorize().map(Outcome::capture)
    }))
}

async fn observe_wait_query(state: &mut State) -> Result<Option<BudgetAdmissionWaitState>> {
    let Some(handle) = &mut state.wait_query else {
        return Ok(None);
    };
    let result = handle.await;
    state.wait_query = None;
    result
        .map_err(|_| MezError::invalid_state("budget wait reader join failed"))?
        .map(Some)
}

async fn observe_writer(state: &mut State) {
    if let Writer::Running(handle) = &mut state.writer {
        let result = handle.await.unwrap_or_else(|_| {
            Err(MezError::invalid_state(
                "budget authorization worker join failed",
            ))
        });
        state.writer = Writer::Completed(result);
        state.reconsideration_window = None;
    }
}

async fn observe_query(state: &mut State) -> Result<Option<BudgetAdmissionOutcome>> {
    let Some(handle) = &mut state.query else {
        return Ok(state.recovered.clone());
    };
    let result = handle.await.unwrap_or_else(|_| {
        Err(MezError::invalid_state(
            "budget authorization query join failed",
        ))
    });
    state.query = None;
    state.retry_after_absence =
        matches!(&result, Ok(None)) && matches!(state.writer, Writer::Completed(Err(_)));
    if let Ok(Some(outcome)) = &result {
        state.hold_epoch = None;
        state.recovered = Some(outcome.clone());
    }
    result
}
