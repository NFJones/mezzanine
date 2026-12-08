//! Provider-service task retirement and cancellation-safe request ownership.
//!
//! The service retains task identities outside monitor futures. Retirement first
//! observes producer destruction, then conserves reported expense and submits one
//! captured failure. Normal completed outcomes keep their original authority;
//! shared monitor/actor failures remain fatal. Registries live only as long as
//! their bounded in-flight workers and never authorize another provider request.
//! Native requests retain actual blocking handles and original outcomes in a
//! separate per-request owner; model observation journals never impersonate
//! native completion, process custody or replay authority.

use super::native_ownership::NativeWorkerOwner;
use super::{
    AsyncAgentProviderWorkerResult, ProviderObservationDrain, ProviderObservationDrains,
    flush_pending_provider_observations, record_joined_agent_provider_worker,
    submit_authoritative_runtime_event,
};
use crate::error::{MezError, Result};
use crate::host::async_runtime::{AsyncAgentProviderPollReport, AsyncRuntimeSessionHandle};
use crate::integrations::agent::provider::ProviderReportedUsage;
use crate::runtime::{
    AgentCompactionEvent, AgentProviderEvent, AgentRememberEvent, AgentSessionTitleEvent,
    AgentSessionTitleOutcome, RuntimeAgentCompactionDispatch, RuntimeAgentProviderDispatch,
    RuntimeAgentRememberDispatch, RuntimeAgentSessionTitleDispatch,
    RuntimeApprovedExternalActionDispatch, RuntimeCompactionDeliveryObserver, RuntimeEvent,
    RuntimeExternalBudgetCustody,
};
use mez_core::ids::AgentId;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use tokio::task::JoinSet;

/// Collision-free owner of one retained observation producer.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ProviderObservationOwner {
    /// Ordinary inference retains its issued turn generation.
    Inference(String, u64),
    /// Compaction retains its pane and exact task generation.
    Compaction(String, u64),
    /// Memory observations are minted once by the owning scheduler.
    Remember(String),
    /// A title attempt is distinct from its unissued dispatch descriptor.
    Title(String),
}

/// Immutable request identity retained before its monitor can be polled.
#[derive(Debug, Clone)]
pub(super) enum ProviderWorkerOwner {
    /// Inference retains its validated agent and actual issued claim.
    Inference(
        AgentId,
        String,
        u64,
        Option<RuntimeCompactionDeliveryObserver>,
    ),
    /// Exact completion and optional actual dispatch delivery witness.
    Compaction(String, u64, Option<RuntimeCompactionDeliveryObserver>),
    /// Exact memory completion destination.
    Remember(String, String, Option<RuntimeCompactionDeliveryObserver>),
    /// Exact optional title completion destination.
    Title(String, String),
}

impl ProviderWorkerOwner {
    /// Captures a genuinely admitted inference request. Wire checkpointing
    /// remains authoritative for its expense; cancellation supplies no new bill.
    pub(super) fn inference(agent_id: AgentId, dispatch: &RuntimeAgentProviderDispatch) -> Self {
        Self::Inference(
            agent_id,
            dispatch.turn.turn_id.clone(),
            dispatch.claim_generation,
            dispatch
                .delivery
                .as_ref()
                .map(|delivery| delivery.observer()),
        )
    }

    /// Captures a genuinely admitted compaction dispatch without mutable state.
    pub(super) fn compaction(dispatch: &RuntimeAgentCompactionDispatch) -> Self {
        Self::Compaction(
            dispatch.task.pane_id.clone(),
            dispatch.task.task_generation,
            Some(dispatch.delivery.observer()),
        )
    }

    /// Captures a genuinely admitted memory dispatch.
    pub(super) fn remember(dispatch: &RuntimeAgentRememberDispatch) -> Self {
        Self::Remember(
            dispatch.task.pane_id.clone(),
            dispatch.task.observation_id.clone(),
            dispatch
                .delivery
                .as_ref()
                .map(|delivery| delivery.observer()),
        )
    }

    /// Captures an issued title attempt, never its queued dispatch id.
    pub(super) fn title(dispatch: &RuntimeAgentSessionTitleDispatch) -> Self {
        Self::Title(
            dispatch.task.conversation_id.clone(),
            dispatch.task.attempt_id.clone(),
        )
    }

    /// Locates the producer retained independently of monitor cancellation.
    fn key(&self) -> ProviderObservationOwner {
        match self {
            Self::Inference(_, turn, generation, _) => {
                ProviderObservationOwner::Inference(turn.clone(), *generation)
            }
            Self::Compaction(pane, generation, _) => {
                ProviderObservationOwner::Compaction(pane.clone(), *generation)
            }
            Self::Remember(_, observation, _) => {
                ProviderObservationOwner::Remember(observation.clone())
            }
            Self::Title(_, attempt) => ProviderObservationOwner::Title(attempt.clone()),
        }
    }

    /// Builds failure against the captured owner with only actually reported cost.
    fn event(&self, cause: RetirementCause, usage: mez_agent::ModelTokenUsage) -> RuntimeEvent {
        match self {
            Self::Inference(agent, turn, generation, _) => {
                RuntimeEvent::AgentProvider(AgentProviderEvent::Failed {
                    agent_id: agent.clone(),
                    turn_id: turn.clone(),
                    claim_generation: *generation,
                    kind: "invalid_state".into(),
                    message: cause.message().into(),
                    provider_failure_json: None,
                    provider_raw_text: None,
                    provider_output_limit_state: None,
                })
            }
            Self::Compaction(pane, generation, _) => {
                RuntimeEvent::AgentCompaction(AgentCompactionEvent::Failed {
                    pane_id: pane.clone(),
                    task_generation: *generation,
                    usage,
                    kind: "invalid_state".into(),
                    message: cause.message().into(),
                    provider_failure_json: None,
                    provider_raw_text: None,
                })
            }
            Self::Remember(pane, observation, _) => {
                RuntimeEvent::AgentRemember(AgentRememberEvent::Failed {
                    pane_id: pane.clone(),
                    observation_id: observation.clone(),
                    usage,
                    kind: "invalid_state".into(),
                    message: cause.message().into(),
                    provider_failure_json: None,
                    provider_raw_text: None,
                })
            }
            Self::Title(conversation, attempt) => {
                RuntimeEvent::AgentSessionTitle(AgentSessionTitleEvent::WorkerSettled {
                    conversation_id: conversation.clone(),
                    attempt_id: attempt.clone(),
                    usage,
                    outcome: AgentSessionTitleOutcome::Rejected(cause.title_reason().into()),
                })
            }
        }
    }
}

/// Bounded cause kept separately from arbitrary panic payloads.
#[derive(Debug, Clone, Copy)]
enum RetirementCause {
    /// Service cancellation destroyed the monitor without a terminal result.
    Cancelled,
    /// A monitor unwind compromises its service and remains fatal.
    MonitorPanic,
    /// A monitor returned a shared actor/observation error before completion.
    MonitorError,
}

impl RetirementCause {
    /// Supplies public failure text without task debug data or payloads.
    fn message(self) -> &'static str {
        match self {
            Self::Cancelled => "provider worker join failed: cancelled",
            Self::MonitorPanic => "provider monitor failed: panic",
            Self::MonitorError => "provider monitor failed before completion",
        }
    }

    /// Supplies optional-title rejection vocabulary without ordinary turn failure.
    fn title_reason(self) -> &'static str {
        use crate::session_title::SessionTitleFailureReason;
        match self {
            Self::Cancelled => SessionTitleFailureReason::WorkerCancelled.as_str(),
            Self::MonitorPanic => SessionTitleFailureReason::MonitorPanic.as_str(),
            Self::MonitorError => SessionTitleFailureReason::MonitorFailed.as_str(),
        }
    }
}

/// Work retained independently of a request monitor's lifetime.
enum OwnedAgentWork {
    /// Inference or auxiliary request with its observation custody.
    Provider(ProviderWorkerOwner),
    /// Native dispatch with its actual blocking handle and original result.
    Native(NativeWorkerOwner),
    /// Actual filesystem producer retained before its first actor claim poll.
    Filesystem(super::filesystem_ownership::FilesystemRootOwner),
    /// Original budget external result slot, qualified only at actual task join.
    External(ExternalWorkerOwner),
    /// Already joined exchange, with its actor delivery running independently.
    ExternalDelivery(ExternalWorkerOwner),
}

#[derive(Clone)]
struct ExternalWorkerOwner {
    key: (String, String, String),
    custody: RuntimeExternalBudgetCustody,
    #[cfg(test)]
    observer: Option<crate::runtime::RuntimeExternalAcceptedResultObserverForTests>,
}

/// One registered task, including explicit non-request ownership.
pub(super) struct WorkerOwnership {
    /// Request metadata whose lifetime precedes the monitor future.
    request: Option<OwnedAgentWork>,
    /// Fatal monitor loss is retained through cleanup without changing its cause.
    cause: RetirementCause,
}

/// Exact same-actor writer leases shared with actual filesystem recovery tasks.
pub(super) type PersistenceDependencies = std::sync::Arc<
    std::sync::Mutex<
        Vec<crate::host::async_runtime::persistence_retirement::PersistenceDependency>,
    >,
>;

/// Signals only captured writers through short synchronous control access.
/// Poison recovery conserves reduce-only stop access and grants no new writes.
pub(super) fn stop_persistence_dependencies(dependencies: &PersistenceDependencies) {
    let dependencies = match dependencies.lock() {
        Ok(dependencies) => dependencies,
        Err(poisoned) => poisoned.into_inner(),
    };
    for dependency in dependencies.iter() {
        dependency.request_stop();
    }
}

/// Every root provider task is registered, so missing identity remains fatal.
#[derive(Default)]
pub(super) struct AgentProviderWorkerOwners {
    /// Exact live/unadopted task registrations, excluding settled history.
    entries: HashMap<tokio::task::Id, WorkerOwnership>,
    /// External stop access never depends on this driver's async mutex.
    filesystem: std::sync::Arc<super::filesystem_ownership::FilesystemRootStops>,
    /// Shared writer health/custody outlives monitor and cleanup observers.
    persistence: PersistenceDependencies,
}
impl std::ops::Deref for AgentProviderWorkerOwners {
    type Target = HashMap<tokio::task::Id, WorkerOwnership>;
    /// Preserves existing bounded non-filesystem registry operations.
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}
impl std::ops::DerefMut for AgentProviderWorkerOwners {
    /// Mutations remain exclusive to the retained service driver.
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}
impl AgentProviderWorkerOwners {
    /// Shares original writer leases without borrowing the driver's async lock.
    pub(super) fn persistence_dependencies(&self) -> PersistenceDependencies {
        self.persistence.clone()
    }

    /// Shares reduce-only controls without borrowing driver state across stop.
    pub(super) fn filesystem_stops(
        &self,
    ) -> std::sync::Arc<super::filesystem_ownership::FilesystemRootStops> {
        self.filesystem.clone()
    }
    /// Finds only the retained original allocation for this opaque source token.
    pub(super) fn known_filesystem(
        &self,
        offer: &crate::runtime::RuntimeNativeFilesystemOffer,
    ) -> Option<crate::runtime::native_filesystem::NativeFilesystemProducer> {
        self.values()
            .filter_map(filesystem_owner)
            .find(|owner| owner.producer().attempt() == offer.attempt())
            .map(|owner| owner.producer().clone())
    }

    /// Removes an acknowledged original owner and its reduce-only stop metadata.
    fn remove_filesystem(&mut self, id: tokio::task::Id) {
        self.filesystem.remove(id);
        self.entries.remove(&id);
    }
}

/// Cleanup evidence retained outside an abortable provider-service future.
#[derive(Default)]
pub(super) struct ProviderCleanupFailures {
    /// First actual cleanup failure, including its original typed facts.
    first: Option<MezError>,
    /// Bounded count of further failures while sibling retirement continues.
    additional: usize,
}

/// Observed task identity paired with its unmodified monitor result.
pub(super) type AgentProviderJoined = std::result::Result<
    (tokio::task::Id, Result<AsyncAgentProviderWorkerResult>),
    tokio::task::JoinError,
>;

/// Registers identity before an inference or compaction monitor's first poll. A delivery
/// reservation prevents duplicate roots from retiring a live original owner.
pub(super) fn spawn_owned_agent_provider_worker<F>(
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
    owners: &mut AgentProviderWorkerOwners,
    request: Option<ProviderWorkerOwner>,
    future: F,
) -> Option<tokio::task::AbortHandle>
where
    F: Future<Output = Result<AsyncAgentProviderWorkerResult>> + Send + 'static,
{
    if let Some(
        ProviderWorkerOwner::Compaction(_, _, Some(delivery))
        | ProviderWorkerOwner::Inference(_, _, _, Some(delivery))
        | ProviderWorkerOwner::Remember(_, _, Some(delivery)),
    ) = request.as_ref()
    {
        let registration = delivery.reserve_producer()?;
        let (release, registered) = tokio::sync::oneshot::channel();
        let task = spawn_owned_worker(
            workers,
            owners,
            request.map(OwnedAgentWork::Provider),
            async move {
                if registered.await.is_err() {
                    return Ok(None);
                }
                future.await
            },
        );
        registration.commit();
        let _ = release.send(());
        return Some(task);
    }
    Some(spawn_owned_worker(
        workers,
        owners,
        request.map(OwnedAgentWork::Provider),
        future,
    ))
}

/// Registers actual native custody before its monitor can be polled.
pub(super) fn spawn_owned_native_agent_worker<F>(
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
    owners: &mut AgentProviderWorkerOwners,
    request: NativeWorkerOwner,
    future: F,
) -> tokio::task::AbortHandle
where
    F: Future<Output = Result<AsyncAgentProviderWorkerResult>> + Send + 'static,
{
    spawn_owned_worker(
        workers,
        owners,
        Some(OwnedAgentWork::Native(request)),
        future,
    )
}

/// Registers the budget exchange under the same task identity whose join
/// qualifies the outcome. Unbudgeted work keeps its ordinary callback path.
pub(super) fn spawn_owned_external_agent_worker(
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
    owners: &mut AgentProviderWorkerOwners,
    handle: AsyncRuntimeSessionHandle,
    mut dispatch: RuntimeApprovedExternalActionDispatch,
) {
    dispatch.disarm_unenrolled_budget_http();
    if let (Some(custody), Some(mcp)) = (&dispatch.budget_custody, &mut dispatch.mcp) {
        custody.bind_stdio(mcp);
    }
    let owner = dispatch.budget_custody.clone().map(|custody| {
        OwnedAgentWork::External(ExternalWorkerOwner {
            key: (
                dispatch.turn.turn_id.clone(),
                dispatch.action.id.clone(),
                dispatch.attempt.clone(),
            ),
            custody,
            #[cfg(test)]
            observer: dispatch.accepted_result_for_tests.clone(),
        })
    });
    spawn_owned_worker(
        workers,
        owners,
        owner,
        super::execute_approved_external_action(handle, dispatch),
    );
}

/// Registers the exact producer in its original source and host root before
/// releasing the monitor gate. An enrollment error spawns/polls no monitor.
#[cfg(test)]
pub(super) fn spawn_owned_filesystem_agent_worker<F>(
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
    owners: &mut AgentProviderWorkerOwners,
    producer: crate::runtime::native_filesystem::NativeFilesystemProducer,
    future: F,
) -> Result<tokio::task::AbortHandle>
where
    F: Future<Output = Result<AsyncAgentProviderWorkerResult>> + Send + 'static,
{
    spawn_filesystem_monitor(workers, owners, producer, |_| future)
}

/// Gives the monitor its exact registered root, including the failure slot it
/// must install before returning a nonfatal retained disposition.
pub(super) fn spawn_filesystem_monitor<F>(
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
    owners: &mut AgentProviderWorkerOwners,
    producer: crate::runtime::native_filesystem::NativeFilesystemProducer,
    monitor: impl FnOnce(super::filesystem_ownership::FilesystemRootOwner) -> F,
) -> Result<tokio::task::AbortHandle>
where
    F: Future<Output = Result<AsyncAgentProviderWorkerResult>> + Send + 'static,
{
    producer.register_root()?;
    let stop_control = producer.clone();
    let (registered, admission) = tokio::sync::oneshot::channel();
    let root = super::filesystem_ownership::FilesystemRootOwner::new(
        producer,
        owners.persistence_dependencies(),
    );
    let future = monitor(root.clone());
    let task = spawn_owned_worker(
        workers,
        owners,
        Some(OwnedAgentWork::Filesystem(root)),
        async move {
            admission.await.map_err(|_| {
                MezError::invalid_state("filesystem root registration lost before claim")
            })?;
            future.await
        },
    );
    // Tokio may poll concurrently on another thread immediately after spawn.
    // Only this send, after map insertion, releases the monitor's first poll.
    owners.filesystem.register(task.id(), &stop_control);
    let _ = registered.send(());
    Ok(task)
}

/// Clones only actual filesystem custody while its root map entry stays installed.
fn filesystem_owner(
    ownership: &WorkerOwnership,
) -> Option<super::filesystem_ownership::FilesystemRootOwner> {
    match &ownership.request {
        Some(OwnedAgentWork::Filesystem(producer)) => Some(producer.clone()),
        _ => None,
    }
}

/// Installs every root task identity synchronously before a service await.
fn spawn_owned_worker<F>(
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
    owners: &mut AgentProviderWorkerOwners,
    request: Option<OwnedAgentWork>,
    future: F,
) -> tokio::task::AbortHandle
where
    F: Future<Output = Result<AsyncAgentProviderWorkerResult>> + Send + 'static,
{
    let task = workers.spawn(future);
    owners.insert(
        task.id(),
        WorkerOwnership {
            request,
            cause: RetirementCause::Cancelled,
        },
    );
    task
}

/// Exposes the real retained allocation for isolated root-custody controls.
#[cfg(all(test, target_os = "linux"))]
pub(super) fn filesystem_owner_for_tests(
    owners: &AgentProviderWorkerOwners,
    id: tokio::task::Id,
) -> Option<crate::runtime::native_filesystem::NativeFilesystemProducer> {
    owners
        .get(&id)
        .and_then(filesystem_owner)
        .map(|owner| owner.producer().clone())
}

/// Exposes the actual recovery-handle owner for cancellation qualification.
#[cfg(all(test, target_os = "linux"))]
pub(super) fn filesystem_recovery_for_tests(
    owners: &AgentProviderWorkerOwners,
    id: tokio::task::Id,
) -> Option<super::filesystem_ownership::FilesystemRootOwner> {
    owners.get(&id).and_then(filesystem_owner)
}

/// Takes the expense of an already joined auxiliary producer. Missing retained
/// identity is corruption, not evidence of zero usage or permission to continue.
pub(super) fn take_completed_auxiliary_usage(
    drains: &ProviderObservationDrains,
    key: &ProviderObservationOwner,
) -> Result<mez_agent::ModelTokenUsage> {
    let drain = drains
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(key)
        .ok_or_else(|| {
            MezError::invalid_state("completed auxiliary worker has no retained observation owner")
        })?;
    let reported = drain.reported.ok_or_else(|| {
        MezError::invalid_state("completed auxiliary worker has no retained reported expense")
    })?;
    let usage = reported
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .usage;
    Ok(usage)
}

/// Reconciles retained expense with an original failed auxiliary result. These
/// are overlapping request totals, so take component maxima rather than sum.
/// This also covers local timeout after partial SSE, without a provider error.
/// Unexpected success/event kinds remain fatal under a mismatched owner.
pub(super) fn with_reported_auxiliary_failure_usage(
    completion: (RuntimeEvent, bool),
    reported: mez_agent::ModelTokenUsage,
) -> Result<(RuntimeEvent, bool)> {
    let (mut event, completed) = completion;
    if completed {
        return Err(MezError::invalid_state(
            "lost auxiliary request produced a successful completion",
        ));
    }
    match &mut event {
        RuntimeEvent::AgentCompaction(AgentCompactionEvent::Failed { usage, .. })
        | RuntimeEvent::AgentRemember(AgentRememberEvent::Failed { usage, .. })
        | RuntimeEvent::AgentSessionTitle(AgentSessionTitleEvent::WorkerSettled {
            usage,
            outcome: AgentSessionTitleOutcome::Rejected(_),
            ..
        }) => {
            usage.input_tokens = usage.input_tokens.max(reported.input_tokens);
            usage.output_tokens = usage.output_tokens.max(reported.output_tokens);
            usage.reasoning_tokens = usage.reasoning_tokens.max(reported.reasoning_tokens);
            usage.cached_input_tokens = usage.cached_input_tokens.max(reported.cached_input_tokens);
            usage.cache_write_input_tokens = usage
                .cache_write_input_tokens
                .max(reported.cache_write_input_tokens);
        }
        _ => {
            return Err(MezError::invalid_state(
                "lost auxiliary request produced an unexpected failure event",
            ));
        }
    }
    Ok((event, false))
}

/// Observes destruction before reading final counters. The caller retains the
/// original map entry throughout this borrow, including failed/canceled flushes.
/// This signal alone never proves physical inference retirement or releases it.
async fn retire_observation_drain(
    handle: &AsyncRuntimeSessionHandle,
    drain: &ProviderObservationDrain,
) -> (ProviderReportedUsage, Result<()>) {
    drain.abort.abort();
    drain.completed.observe().await;
    let reported = drain
        .reported
        .as_ref()
        .map_or_else(ProviderReportedUsage::default, |reported| {
            *reported.lock().unwrap_or_else(|error| error.into_inner())
        });
    let delivery = flush_pending_provider_observations(handle, &drain.pending).await;
    // This result may next cross the cancellable actor-settlement await. Keep
    // its first cause with the original map-owned source before returning it.
    drain.completed.retain_failure(&delivery);
    (reported, delivery)
}

/// Remove only the successfully handed-off original, never a same-key successor.
pub(super) fn release_observation_drain(
    drains: &ProviderObservationDrains,
    key: &ProviderObservationOwner,
    original: &ProviderObservationDrain,
) {
    let mut retained = drains.lock().unwrap_or_else(|error| error.into_inner());
    if retained
        .get(key)
        .is_some_and(|current| current.completed.same_source(&original.completed))
    {
        retained.remove(key);
    }
}

/// Retires a captured request producer and attempts both diagnostic delivery
/// and exact failure accounting even if one of those independent operations fails.
async fn retire_request_owner(
    handle: &AsyncRuntimeSessionHandle,
    owner: OwnedAgentWork,
    cause: RetirementCause,
    drains: &ProviderObservationDrains,
) -> Result<()> {
    let owner = match owner {
        OwnedAgentWork::Provider(owner) => owner,
        OwnedAgentWork::Native(owner) => return retire_native_owner(handle, owner, cause).await,
        OwnedAgentWork::External(_) | OwnedAgentWork::ExternalDelivery(_) => {
            return Err(MezError::invalid_state(
                "external retirement must retain its registered custody",
            ));
        }
        OwnedAgentWork::Filesystem(_) => {
            return Err(MezError::invalid_state(
                "filesystem retirement must retain root map custody",
            ));
        }
    };
    let drain = {
        drains
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&owner.key())
            .cloned()
    };
    let (reported, delivery) = match drain {
        Some(drain) => {
            let result = retire_observation_drain(handle, &drain).await;
            if result.1.is_ok() {
                release_observation_drain(drains, &owner.key(), &drain);
            }
            result
        }
        None => (ProviderReportedUsage::default(), Ok(())),
    };
    let closed = handle.lifecycle_state_watcher().has_changed().is_err();
    let settlement = if closed && reported.known_observations == 0 {
        // The actor is already destroyed, not merely terminal or temporarily
        // busy. No reported expense or live claim can be adopted there.
        Ok(())
    } else {
        submit_authoritative_runtime_event(handle, owner.event(cause, reported.usage)).await
    };
    finish_provider_service_result(delivery, settlement)
}

/// Observes actual native producer retirement and adopts its original outcome.
/// Actor ingress failure remains fatal after resources have actually joined;
/// known native outcomes are not silently discarded as successful cleanup.
async fn retire_native_owner(
    handle: &AsyncRuntimeSessionHandle,
    owner: NativeWorkerOwner,
    cause: RetirementCause,
) -> Result<()> {
    let message = match cause {
        RetirementCause::Cancelled => "native shell worker retired: cancelled",
        RetirementCause::MonitorPanic => "native shell monitor failed: panic",
        RetirementCause::MonitorError => "native shell monitor failed before completion",
    };
    let outcome = owner.retire(message).await?;
    submit_authoritative_runtime_event(handle, RuntimeEvent::NativeShell(outcome)).await
}

/// Delivers the joined slot once and retires only its detached local transport.
async fn deliver_joined_external_owner(
    handle: &AsyncRuntimeSessionHandle,
    owner: &ExternalWorkerOwner,
) -> Result<()> {
    owner.custody.observe_join();
    #[cfg(test)]
    let observation = owner.custody.joined_observation_for_tests();
    let delivery = handle
        .submit_joined_budget_external_action(owner.key.clone(), owner.custody.clone())
        .await;
    let response = match delivery {
        Ok((adoption, response)) => {
            // A lost adoption signal is not cleanup or archive evidence. The
            // retained slot, not the signal, determines what can be retired.
            let _ = adoption.await;
            Ok(response)
        }
        Err(error) => Err(error),
    };
    // Both a clean retirement and a sticky local failure belong to the actor's
    // original receipt. Only RPC failure is a shared service error here.
    if !matches!(
        owner.custody.observe_detached_stdio_retirement().await,
        Ok(false)
    ) {
        handle
            .observe_budget_external_stdio_retirement(owner.key.clone(), owner.custody.clone())
            .await?;
    }
    let disposition = response?
        .await
        .map_err(|_| MezError::invalid_state("async runtime session actor reply was dropped"))??;
    use crate::host::async_runtime::actor_types::ExternalActionCompletion;
    let _accepted = match disposition {
        ExternalActionCompletion::Applied(applied) => applied,
        ExternalActionCompletion::RetainedAuditRefusal(_cause) => return Ok(()),
    };
    #[cfg(test)]
    if _accepted && let Some(observer) = &owner.observer {
        *observer.lock().unwrap() = observation;
    }
    Ok(())
}

/// A healthy exchange join can hand the slot to a registered delivery task.
/// The driver must not await transcript admission on behalf of that task.
pub(super) async fn record_agent_provider_driver_join(
    joined: AgentProviderJoined,
    handle: &AsyncRuntimeSessionHandle,
    report: &mut AsyncAgentProviderPollReport,
    owners: &mut AgentProviderWorkerOwners,
    drains: &ProviderObservationDrains,
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
) -> Result<()> {
    let id = match &joined {
        Ok((id, _)) => *id,
        Err(error) => error.id(),
    };
    let ordinary_join = matches!(&joined, Ok((_, Ok(None))))
        || matches!(&joined, Err(error) if error.is_cancelled());
    if ordinary_join
        && let Some(OwnedAgentWork::External(owner)) = owners
            .get(&id)
            .and_then(|ownership| ownership.request.as_ref())
    {
        let owner = owner.clone();
        owner.custody.observe_join();
        let delivery_owner = owner.clone();
        let handle = handle.clone();
        spawn_owned_worker(
            workers,
            owners,
            Some(OwnedAgentWork::ExternalDelivery(owner)),
            async move {
                deliver_joined_external_owner(&handle, &delivery_owner).await?;
                Ok(None)
            },
        );
        owners.remove(&id);
        return Ok(());
    }
    record_owned_agent_provider_worker(joined, handle, report, owners, drains).await
}

/// Preserves fatal shared errors while retaining their cleanup-only identity.
/// A normal returned event is removed before submission, so an unknown/applied
/// actor error can never trigger replay or a fabricated cancellation over it.
pub(super) async fn record_owned_agent_provider_worker(
    joined: AgentProviderJoined,
    handle: &AsyncRuntimeSessionHandle,
    report: &mut AsyncAgentProviderPollReport,
    owners: &mut AgentProviderWorkerOwners,
    drains: &ProviderObservationDrains,
) -> Result<()> {
    let id = match &joined {
        Ok((id, _)) => *id,
        Err(error) => error.id(),
    };
    if let Some(OwnedAgentWork::ExternalDelivery(owner)) = owners
        .get(&id)
        .and_then(|ownership| ownership.request.as_ref())
    {
        // Keep custody during shutdown cancellation. The retirement pass can
        // submit the same joined slot; actor consumption is single-use.
        return match joined {
            Ok((_, Ok(None))) => {
                if !owner.custody.detached_stdio_observation_pending() {
                    owners.remove(&id);
                }
                Ok(())
            }
            Err(error) if error.is_cancelled() => Ok(()),
            Ok((_, Ok(Some(_)))) => Err(MezError::invalid_state(
                "external delivery task returned an unrelated runtime event",
            )),
            other => {
                record_joined_agent_provider_worker(other.map(|(_, result)| result), handle, report)
                    .await
            }
        };
    }
    if let Some(owner) = owners.get(&id).and_then(filesystem_owner) {
        // Keep map custody while starting recovery. Its actual task handle is
        // retained separately; serial monitor draining must not wait on siblings.
        let result = match joined {
            Err(error) if !error.is_cancelled() => {
                Err(MezError::invalid_state(if error.is_panic() {
                    "filesystem monitor failed: panic; original owner retained"
                } else {
                    "filesystem monitor join failed; original owner retained"
                }))
            }
            Ok((_, Err(error))) => Err(error),
            Ok((_, Ok(Some(_)))) => Err(MezError::invalid_state(
                "filesystem monitor returned an unrelated runtime event",
            )),
            Ok((_, Ok(None))) if owner.failure_is_retained() => {
                return ensure_filesystem_failure_has_no_transfer(&owner);
            }
            _ => {
                if !owner.acknowledged()? {
                    owner.start_recovery(handle).await;
                }
                Ok(())
            }
        };
        if result.is_ok() && owner.acknowledged()? {
            owners.remove_filesystem(id);
        }
        return result;
    }
    if let Some(OwnedAgentWork::External(owner)) = owners
        .get(&id)
        .and_then(|ownership| ownership.request.as_ref())
    {
        let owner = owner.clone();
        let delivery = deliver_joined_external_owner(handle, &owner).await;
        if delivery.is_ok() && !owner.custody.detached_stdio_observation_pending() {
            owners.remove(&id);
        }
        let worker = match joined {
            Err(error) if error.is_cancelled() => Ok(()),
            Ok((_, Ok(None))) => Ok(()),
            Ok((_, Ok(Some(_)))) => Err(MezError::invalid_state(
                "external worker returned an unrelated runtime event",
            )),
            other => {
                record_joined_agent_provider_worker(other.map(|(_, result)| result), handle, report)
                    .await
            }
        };
        return finish_provider_service_result(worker, delivery);
    }
    let mut ownership = owners.remove(&id).ok_or_else(|| {
        MezError::invalid_state("provider worker completion has no retained ownership")
    })?;
    match joined {
        Err(error) if error.is_cancelled() => {
            if let Some(owner) = ownership.request {
                retire_request_owner(handle, owner, ownership.cause, drains).await
            } else {
                Ok(())
            }
        }
        Err(error) => {
            ownership.cause = if error.is_panic() {
                RetirementCause::MonitorPanic
            } else {
                RetirementCause::MonitorError
            };
            owners.insert(id, ownership);
            record_joined_agent_provider_worker(Err(error), handle, report).await
        }
        Ok((_, Err(error))) => {
            ownership.cause = RetirementCause::MonitorError;
            owners.insert(id, ownership);
            Err(error)
        }
        Ok((_, Ok(None))) => match ownership.request {
            Some(owner) => retire_request_owner(handle, owner, ownership.cause, drains).await,
            None => Ok(()),
        },
        Ok((_, result)) => record_joined_agent_provider_worker(Ok(result), handle, report).await,
    }
}

/// Adopts only completed recovery joins; live I/O never blocks unrelated dispatch.
pub(super) async fn drain_filesystem_recoveries(
    handle: &AsyncRuntimeSessionHandle,
    owners: &mut AgentProviderWorkerOwners,
) -> Result<()> {
    let completed: Vec<_> = owners
        .iter()
        .filter_map(|(id, ownership)| {
            filesystem_owner(ownership)
                .filter(|owner| owner.recovery_ready())
                .map(|owner| (*id, owner))
        })
        .collect();
    for (id, owner) in completed {
        let retired = owner.observe_recovery(handle).await;
        if matches!(
            &retired,
            Ok(super::filesystem_ownership::FilesystemRetirement::RetainedFailure(_))
        ) {
            ensure_filesystem_failure_has_no_transfer(&owner)?;
            continue;
        }
        // A failed observer cannot invalidate a later genuine transfer. Observe
        // its actual join first, release qualified custody, then report the
        // original failure rather than keeping an already transferred owner.
        let released = release_filesystem_custody(owners, id, &owner);
        finish_provider_service_result(retired, released)?;
    }
    Ok(())
}

/// A parked root still owns its source. Contradictory receipt state is not a
/// qualified local failure and must not be silently classified as one.
fn ensure_filesystem_failure_has_no_transfer(
    owner: &super::filesystem_ownership::FilesystemRootOwner,
) -> Result<()> {
    if owner.acknowledged()? {
        return Err(MezError::invalid_state(
            "retained filesystem settlement failure has a transfer acknowledgement",
        ));
    }
    Ok(())
}

/// Releases only a qualified transfer after the caller observes the retained
/// recovery join. Missing acknowledgement remains an explicit cleanup failure;
/// acknowledgement-read failures cannot override an earlier observer error.
fn release_filesystem_custody(
    owners: &mut AgentProviderWorkerOwners,
    id: tokio::task::Id,
    owner: &super::filesystem_ownership::FilesystemRootOwner,
) -> Result<()> {
    if !owner.acknowledged()? {
        return Err(MezError::invalid_state(
            "filesystem root retains source awaiting original transfer acknowledgement",
        ));
    }
    owners.remove_filesystem(id);
    Ok(())
}

/// Keeps the original failure classification and typed facts when cleanup also
/// fails. Secondary details are bounded categories rather than panic payloads.
pub(super) fn finish_provider_service_result<T>(
    primary: Result<T>,
    cleanup: Result<()>,
) -> Result<T> {
    match (primary, cleanup) {
        (Err(error), Err(cleanup)) => Err(error.with_context(format!(
            "provider worker cleanup incomplete; secondary_kind={:?}",
            cleanup.kind()
        ))),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(value), Ok(())) => Ok(value),
    }
}

/// Finishes every owned task and producer even after a cleanup error. Completed
/// outcomes are adopted once; cancellation never impersonates a successful result.
pub(super) async fn retire_agent_provider_workers(
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
    handle: &AsyncRuntimeSessionHandle,
    drains: &ProviderObservationDrains,
    owners: &mut AgentProviderWorkerOwners,
    failures: &mut ProviderCleanupFailures,
) -> Result<u64> {
    owners.filesystem.request_stop();
    workers.abort_all();
    let mut report = AsyncAgentProviderPollReport {
        polls: 0,
        executions: 0,
        idle_polls: 0,
        terminal_state: *handle.lifecycle_state_watcher().borrow(),
    };
    while let Some(joined) = workers.join_next_with_id().await {
        keep_cleanup_error(
            failures,
            record_owned_agent_provider_worker(joined, handle, &mut report, owners, drains).await,
        );
    }
    // Fatal monitor failures were observed above but remain retained until their
    // producer is destroyed. Other root producers use the same expense drain.
    // Clone bounded owner handles, not receipt payloads. Never take the map into
    // an abortable local future: later supervisor retirement must find failures.
    let retained: Vec<_> = drains
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .map(|(key, drain)| (key.clone(), drain.clone()))
        .collect();
    let mut reported = BTreeMap::new();
    for (key, drain) in retained {
        // Transfer previously observed refusal before any new await or journal
        // release. Recovery can finish handoff, not rewrite failure as success.
        if let Some(error) = drain.completed.failure() {
            keep_cleanup_error(failures, Err(error));
        }
        let (usage, delivery) = retire_observation_drain(handle, &drain).await;
        if delivery.is_ok() {
            release_observation_drain(drains, &key, &drain);
        }
        reported.insert(key, usage);
        keep_cleanup_error(failures, delivery);
    }
    // Never move filesystem owners into a local drain: a driver panic must
    // leave every not-yet-transferred producer in supervisor-visible state.
    let recoveries: Vec<_> = owners.values().filter_map(filesystem_owner).collect();
    for owner in recoveries {
        owner.start_recovery(handle).await;
    }
    let retained_ids: Vec<_> = owners.keys().copied().collect();
    for id in retained_ids {
        if let Some(owner) = owners.get(&id).and_then(filesystem_owner) {
            let retired = match owner.observe_recovery(handle).await {
                Ok(super::filesystem_ownership::FilesystemRetirement::RetainedFailure(error)) => {
                    keep_cleanup_error(failures, Err(error.with_context(
                        "filesystem root retains unarchived source after required settlement failure",
                    )));
                    keep_cleanup_error(failures, ensure_filesystem_failure_has_no_transfer(&owner));
                    continue;
                }
                other => other,
            };
            let released = release_filesystem_custody(owners, id, &owner);
            keep_cleanup_error(
                failures,
                finish_provider_service_result(retired.map(|_| ()), released),
            );
            continue;
        }
        if let Some(OwnedAgentWork::External(owner) | OwnedAgentWork::ExternalDelivery(owner)) =
            owners
                .get(&id)
                .and_then(|ownership| ownership.request.as_ref())
        {
            let owner = owner.clone();
            let delivery = deliver_joined_external_owner(handle, &owner).await;
            if delivery.is_ok() && !owner.custody.detached_stdio_observation_pending() {
                owners.remove(&id);
            }
            keep_cleanup_error(failures, delivery);
            if owner.custody.detached_stdio_observation_pending() {
                keep_cleanup_error(
                    failures,
                    Err(MezError::invalid_state(
                        "original budget MCP stdio still has unobserved retirement handles",
                    )),
                );
            }
            continue;
        }
        let Some(ownership) = owners.remove(&id) else {
            continue;
        };
        match ownership.request {
            Some(OwnedAgentWork::Native(owner)) => {
                keep_cleanup_error(
                    failures,
                    retire_native_owner(handle, owner, ownership.cause).await,
                );
            }
            Some(OwnedAgentWork::External(_) | OwnedAgentWork::ExternalDelivery(_)) => {
                unreachable!("external join delivery retains its map entry")
            }
            Some(OwnedAgentWork::Provider(owner)) => {
                let usage = reported.remove(&owner.key()).unwrap_or_default();
                let closed = handle.lifecycle_state_watcher().has_changed().is_err();
                if !closed || usage.known_observations != 0 {
                    keep_cleanup_error(
                        failures,
                        submit_authoritative_runtime_event(
                            handle,
                            owner.event(ownership.cause, usage.usage),
                        )
                        .await,
                    );
                }
            }
            Some(OwnedAgentWork::Filesystem(producer)) => {
                // The serialized map was checked above; retain rather than
                // discard if a future owner variant changes this drain shape.
                owners.insert(
                    id,
                    WorkerOwnership {
                        request: Some(OwnedAgentWork::Filesystem(producer)),
                        cause: ownership.cause,
                    },
                );
            }
            None => {}
        }
    }
    match failures.first.as_ref() {
        Some(error) => Err(error.clone().with_context(format!(
            "provider worker cleanup incomplete; additional_failures={}",
            failures.additional
        ))),
        None => Ok(report.executions),
    }
}

/// Accumulates bounded cleanup uncertainty while continuing sibling retirement.
fn keep_cleanup_error(failures: &mut ProviderCleanupFailures, result: Result<()>) {
    if let Err(error) = result {
        if failures.first.is_none() {
            failures.first = Some(error);
        } else {
            failures.additional = failures.additional.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Ownership-corruption, fatal-monitor and primary-error retirement controls.

    use super::*;
    use crate::error::MezErrorKind;
    use crate::runtime::RuntimeLifecycleState;

    /// Actor ingress loss after a real ordinary MCP exchange is not a
    /// turn-local refusal. No fabricated result or cancellation drives the join.
    #[test]
    fn ordinary_mcp_completion_reply_loss_remains_fatal() {
        let mut body = heap_pinned_ordinary_mcp_reply_loss();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(body.as_mut());
    }

    #[inline(never)]
    fn heap_pinned_ordinary_mcp_reply_loss()
    -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
        Box::pin(ordinary_mcp_reply_loss())
    }

    async fn ordinary_mcp_reply_loss() {
        use crate::host::async_runtime::{AsyncRuntimeRequest, AsyncRuntimeSessionActor};
        use crate::runtime::claim_counted_mcp_archive_fixture;
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let (root, service, dispatch) = Box::pin(claim_counted_mcp_archive_fixture()).await;
        let key = (
            dispatch.turn.turn_id.clone(),
            dispatch.action.id.clone(),
            dispatch.attempt.clone(),
        );
        let cancelled = dispatch.cancellation.flag();
        assert!(dispatch.budget_custody.is_none());
        let (handle, mut actor) =
            AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
        let mut workers = JoinSet::new();
        let mut owners = AgentProviderWorkerOwners::default();
        let drains = ProviderObservationDrains::default();
        let mut report = AsyncAgentProviderPollReport {
            polls: 0,
            executions: 0,
            idle_polls: 0,
            terminal_state: RuntimeLifecycleState::Running,
        };
        spawn_owned_external_agent_worker(&mut workers, &mut owners, handle.clone(), dispatch);
        let result = tokio::time::timeout(Duration::from_secs(8), async {
            let produced = loop {
                let notified = actor.request_ingress_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let observed = {
                    let ingress = actor.request_ingress.lock().unwrap();
                    ingress
                        .normal_requests
                        .iter()
                        .chain(&ingress.interactive_requests)
                        .chain(&ingress.urgent_requests)
                        .chain(&ingress.maintenance_requests)
                        .find_map(|queued| match &queued.envelope.request {
                            AsyncRuntimeRequest::CompleteApprovedExternalAction {
                                outcome, ..
                            } => {
                                assert_eq!(
                                    (&outcome.turn_id, &outcome.action_id, &outcome.attempt),
                                    (&key.0, &key.1, &key.2)
                                );
                                Some(outcome.result.clone())
                            }
                            _ => None,
                        })
                };
                if let Some(observed) = observed {
                    break observed.unwrap();
                }
                notified.await;
            };
            assert_eq!(produced.status, mez_agent::ActionStatus::Succeeded);
            assert!(produced.content_text().contains("hello from mcp"));
            assert!(!cancelled.load(Ordering::SeqCst));
            // Closing the real sender drops the queued response without
            // submitting it to the reducer or cancelling the external action.
            actor.sender.close();
            let joined = workers.join_next_with_id().await.unwrap();
            record_agent_provider_driver_join(
                joined,
                &handle,
                &mut report,
                &mut owners,
                &drains,
                &mut workers,
            )
            .await
        })
        .await;
        let applied = actor.service.agent_turn_executions()[&key.0].action_results[0].status;
        let calls = std::fs::read_to_string(root.join("calls"));
        actor.service.terminate_all_pane_processes().unwrap();
        drop(actor);
        std::fs::remove_dir_all(root).unwrap();

        let failure = result
            .expect("the original external worker must join")
            .unwrap_err();
        assert_eq!(failure.kind(), MezErrorKind::InvalidState);
        assert_eq!(
            failure.message(),
            "async runtime session actor reply was dropped"
        );
        assert_eq!(applied, mez_agent::ActionStatus::Running);
        assert!(workers.is_empty());
        assert_eq!(report.executions, 0);
        assert_eq!(calls.unwrap().lines().count(), 1);
    }

    /// The inference branch must commit ownership before polling its monitor.
    /// Dropping the last dispatch value after that point is not abandonment.
    #[tokio::test]
    async fn registered_inference_dispatch_drop_is_not_abandonment() {
        let delivery = crate::runtime::RuntimeCompactionDispatchDelivery::new();
        let observer = delivery.observer();
        let owner = ProviderWorkerOwner::Inference(
            AgentId::opaque("agent-%1").unwrap(),
            "turn-1".into(),
            1,
            Some(observer.clone()),
        );
        let mut workers = JoinSet::new();
        let mut owners = AgentProviderWorkerOwners::default();
        let task = spawn_owned_agent_provider_worker(
            &mut workers,
            &mut owners,
            Some(owner.clone()),
            async move {
                assert!(delivery.producer_registered());
                Ok(None)
            },
        )
        .expect("original inference must register");
        assert!(
            spawn_owned_agent_provider_worker(&mut workers, &mut owners, Some(owner), async {
                panic!("duplicate inference must never be polled")
            },)
            .is_none()
        );
        let (joined, result) = workers.join_next_with_id().await.unwrap().unwrap();
        assert_eq!(joined, task.id());
        assert!(result.unwrap().is_none());
        assert!(workers.is_empty());
        assert!(!observer.abandoned());
    }

    /// Hold the completion RPC at ingress, not the actor. The same driver
    /// must issue independent title work before the external RPC gets a reply.
    #[tokio::test]
    async fn joined_external_reply_does_not_park_provider_driver() {
        use crate::host::async_runtime::{AsyncRuntimeRequest, AsyncRuntimeSessionActor};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let (mut service, primary) = super::super::tests::incomplete::offline_service_fixture();
        let mut root = super::super::tests::budget_custody::FixtureRoot(Some(
            service
                .agent_transcript_store()
                .unwrap()
                .root()
                .parent()
                .unwrap()
                .to_owned(),
        ));
        let mut layers = service.config_layers().to_vec();
        layers[0].text = layers[0].text.replace("http://127.0.0.1:1/v1", &endpoint);
        service.replace_config_layers(layers).unwrap();
        let (handle, mut actor) =
            AsyncRuntimeSessionActor::new(service, Default::default()).unwrap();
        let retirement = super::super::AgentProviderWorkRetirement::new(handle.clone());
        let producer = {
            let mut state = retirement.state.lock().await;
            let super::super::ProviderServiceState {
                workers, owners, ..
            } = &mut *state;
            spawn_owned_worker(
                workers,
                owners,
                Some(OwnedAgentWork::External(ExternalWorkerOwner {
                    key: (
                        "fixture-turn".into(),
                        "fixture-action".into(),
                        "fixture-attempt".into(),
                    ),
                    custody: RuntimeExternalBudgetCustody::default(),
                    observer: None,
                })),
                async { Ok(None) },
            )
        };
        let deadline = Duration::from_secs(5);
        tokio::time::timeout(deadline, async {
            while !producer.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let driver_stop = stop.clone();
        let driver_handle = handle.clone();
        let driver = tokio::spawn(async move {
            super::super::run_async_agent_provider_service_owned(
                &driver_handle,
                Default::default(),
                |_, _| driver_stop.load(Ordering::Acquire),
                retirement,
            )
            .await
        });
        // Keep the genuine, unanswered RPC alive while the actor serves all
        // other requests. This tests provider-loop liveness, not disk writes.
        let held = tokio::time::timeout(deadline, async {
            loop {
                actor.request_ingress_notify.notified().await;
                let mut ingress = actor.request_ingress.lock().unwrap();
                let requests = &mut *ingress;
                for queue in [
                    &mut requests.normal_requests,
                    &mut requests.interactive_requests,
                    &mut requests.urgent_requests,
                    &mut requests.maintenance_requests,
                ] {
                    // The driver queries recovery before observing any worker
                    // joins. This empty fixture has no filesystem producers.
                    if let Some(index) = queue.iter().position(|queued| {
                        matches!(
                            queued.envelope.request,
                            AsyncRuntimeRequest::RecoverNativeFilesystemProducers { .. }
                        )
                    }) {
                        let AsyncRuntimeRequest::RecoverNativeFilesystemProducers { reply } =
                            queue.remove(index).unwrap().envelope.request
                        else {
                            unreachable!()
                        };
                        let _ = reply.send(Vec::new());
                    }
                    if let Some(index) = queue.iter().position(|queued| {
                        matches!(
                            queued.envelope.request,
                            AsyncRuntimeRequest::CompleteJoinedBudgetExternalAction { .. }
                        )
                    }) {
                        return queue.remove(index).unwrap().envelope.request;
                    }
                }
            }
        })
        .await
        .unwrap();
        let pane = actor
            .service
            .session_mut_for_tests()
            .split_active_pane(&primary, mez_mux::layout::SplitDirection::Vertical)
            .unwrap();
        let conversation = actor
            .service
            .agent_shell_store_mut()
            .enter_or_resume(pane.as_str())
            .unwrap()
            .session_id
            .clone();
        actor.service.cancel_agent_session_title_task(&conversation);
        actor
            .service
            .schedule_runtime_agent_session_title(&conversation, Some("Independent title witness"))
            .unwrap();
        assert_eq!(actor.queue_provider_offers_for_tests().unwrap(), 1);
        let actor = tokio::spawn(actor.run());
        let live = tokio::time::timeout(deadline, async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            while !bytes.windows(b"Independent title witness".len()).any(|bytes| bytes == b"Independent title witness") {
                let mut chunk = [0; 4096];
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0 && bytes.len() + read < 1024 * 1024);
                bytes.extend_from_slice(&chunk[..read]);
            }
            let body = r#"{"model":"test-model","choices":[{"index":0,"message":{"role":"assistant","content":"Independent title"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}}"#;
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        }).await;
        let AsyncRuntimeRequest::CompleteJoinedBudgetExternalAction { reply, .. } = held else {
            unreachable!("only the joined delivery request was removed");
        };
        // There is no actor receipt for this synthetic task; false is the
        // ordinary stale delivery reply, not a fabricated accepted outcome.
        let _ = reply.send(Ok(
            crate::host::async_runtime::actor_types::ExternalActionCompletion::Applied(false),
        ));
        stop.store(true, Ordering::Release);
        let report = tokio::time::timeout(deadline, driver).await;
        handle.shutdown().await.unwrap();
        let mut exit = actor.await.unwrap();
        exit.service.terminate_all_pane_processes().unwrap();
        drop((exit, handle));
        root.cleanup();
        report.unwrap().unwrap().unwrap();
        assert!(
            live.is_ok(),
            "independent title did not issue before the external completion reply"
        );
    }

    /// Missing retained identity must fail even for a nominally successful task;
    /// optional cleanup cannot turn corrupted ownership into a silent success.
    #[tokio::test]
    async fn missing_provider_worker_identity_remains_fatal() {
        let service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        let (handle, _actor) =
            crate::host::async_runtime::AsyncRuntimeSessionActor::new(service, Default::default())
                .unwrap();
        let mut workers = JoinSet::new();
        workers.spawn(async { Ok(None) });
        let joined = workers.join_next_with_id().await.unwrap();
        let mut report = AsyncAgentProviderPollReport {
            polls: 0,
            executions: 0,
            idle_polls: 0,
            terminal_state: RuntimeLifecycleState::Running,
        };
        let error = record_owned_agent_provider_worker(
            joined,
            &handle,
            &mut report,
            &mut Default::default(),
            &Default::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), MezErrorKind::InvalidState);
        assert!(error.message().contains("no retained ownership"));
    }

    /// A monitor panic still fails its provider service and retains identity for
    /// cleanup. Neither its arbitrary payload nor a fake task-local success may
    /// replace that primary failure while sibling owners are drained.
    #[tokio::test]
    async fn provider_monitor_panic_is_fatal_and_payload_free() {
        let service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        let (handle, _actor) =
            crate::host::async_runtime::AsyncRuntimeSessionActor::new(service, Default::default())
                .unwrap();
        let mut workers = JoinSet::new();
        let mut owners = AgentProviderWorkerOwners::default();
        let drains: ProviderObservationDrains = Default::default();
        spawn_owned_agent_provider_worker(&mut workers, &mut owners, None, async {
            panic!("private monitor panic payload");
        });
        let joined = workers.join_next_with_id().await.unwrap();
        let mut report = AsyncAgentProviderPollReport {
            polls: 0,
            executions: 0,
            idle_polls: 0,
            terminal_state: RuntimeLifecycleState::Running,
        };
        let error =
            record_owned_agent_provider_worker(joined, &handle, &mut report, &mut owners, &drains)
                .await
                .unwrap_err();
        assert_eq!(
            error.message(),
            "async agent provider worker task failed: panic"
        );
        assert_eq!(owners.len(), 1);
        assert_eq!(
            retire_agent_provider_workers(
                &mut workers,
                &handle,
                &drains,
                &mut owners,
                &mut ProviderCleanupFailures::default()
            )
            .await
            .unwrap(),
            0
        );
        assert!(owners.is_empty());
    }

    /// Cleanup failure adds bounded uncertainty while the primary classification
    /// and typed provider evidence remain intact. Secondary arbitrary text must
    /// not be copied over the original causal failure.
    #[test]
    fn provider_cleanup_preserves_primary_error_and_typed_facts() {
        let primary = MezError::conflict("original primary cause")
            .with_provider_failure_json(r#"{"code":"original"}"#);
        let cleanup = MezError::forbidden("private secondary diagnostic");
        let error = finish_provider_service_result::<()>(Err(primary), Err(cleanup)).unwrap_err();
        assert_eq!(error.kind(), MezErrorKind::Conflict);
        assert!(error.message().contains("original primary cause"));
        assert!(error.message().contains("secondary_kind=Forbidden"));
        assert!(!error.message().contains("private secondary diagnostic"));
        assert_eq!(
            error.provider_failure_json(),
            Some(r#"{"code":"original"}"#)
        );
    }
}
